//! The `skins` module (spec page `ship-visual` 0.3.0, "Skins") with
//! `persist`, `extension` and `shipvisual`, over the loopback: who may wear
//! which skin, what each kind of client is sent, grants and revocations by
//! staff, ship changes, an arena's own visual winning, and grants and worn
//! skins surviving a restart. Every name, pack and archive here is invented
//! for the test.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{
    self, Capabilities, Caps, Frame, Message, PackEntry, ShipSprite, ShipVisual, Via,
};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::capman::Groups;
use oss_server::modules::core as core_mod;
use oss_server::modules::grants;
use oss_server::modules::pack_archive;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// An invented pack archive, one the zone's pack checks take.
static ARCHIVE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive("example.test-skins", "1.0.0", "", &[]));
const PACK: &str = "example.test-skins";
/// The pack's index in a holding client's session: the only pack offered.
const PACK_IDX: u16 = 0;
const WARBIRD: u8 = 0;
const JAVELIN: u8 = 1;

const GLOBAL: &str = "\
[Chat]
MessageReliable = 1
[Packs]
Optional = example.test-skins 1.0.0
[Skins]
Pack = example.test-skins
Skin1 = Warbird, Ember
Skin2 = Warbird, Glacier
Skin3 = Warbird Javelin, Gold
Skin4 = Warbird, Silver
Free = 1
Staff = 4
[SkinSquads]
Testers = 2
";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone(arena_conf: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-skins-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", GLOBAL.as_bytes()),
        // The invented staff login `keeper` / `x`, sysop by `staff.conf`.
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nkeeper = ed2e7ed23c22c5651ce22dffe5a737e2\n",
        ),
        (
            "conf/groupdef.conf",
            b"[default]\ncmd_go = 1\ncmd_skin = 1\n[sysop]\ncmd_go = 1\ncmd_skin = 1\ncmd_grant = 1\ncmd_revoke = 1\ncmd_grants = 1\n",
        ),
        ("conf/staff.conf", b"[(global)]\nkeeper = sysop\n"),
        ("arenas/(default)/arena.conf", arena_conf.as_bytes()),
        ("packs/example.test-skins-1.0.0.zip", &ARCHIVE[..]),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// How a test client talks to the zone.
#[derive(Clone, Copy, PartialEq)]
enum Client {
    /// Never sends CAPS: Continuum, for one.
    Classic,
    /// Offers `ship_visual` but doesn't hold the pack.
    Granted,
    /// Offers `ship_visual` and holds the pack.
    Packed,
}

#[derive(Default, Debug)]
struct Got {
    visuals: Vec<ShipVisual>,
    chat: Vec<String>,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["grants", "extension", "shipvisual", "skins"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
        }
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    fn send(&mut self, p: PlayerId, data: &[u8]) {
        self.zone.handle_packet(p, data);
        self.tick(2);
    }

    /// Logs in as `name`, does the handshake `client` does, enters the
    /// public arena and takes a Warbird. What it was sent so far is dropped.
    fn join(&mut self, name: &str, client: Client) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: 1,
            connect_type: 4,
            timezone_bias: 0,
            unknown1: 0,
            client_version: 134,
            field444: 444,
            bound_ip: 0,
            permission_id: 1,
            server_ip: 0,
            bound_port: 0,
            redirect_id: 0,
            using_proxy: 0,
            unused: 0,
            cont_id: None,
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(10);
        if client != Client::Classic {
            let packs = if client == Client::Packed {
                vec![PackEntry {
                    id: PACK.into(),
                    version: [1, 0, 0],
                    sha256: sha256(&ARCHIVE[..]),
                }]
            } else {
                vec![]
            };
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    ship_visual: true,
                    ..Capabilities::default()
                },
                packs,
            }));
            self.send(p, &caps.encode(Via::DATAGRAM).expect("encode"));
        }
        let mut buf = Vec::new();
        GoArena {
            ship: WARBIRD,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        p
    }

    fn ship(&mut self, p: PlayerId, ship: u8) {
        self.send(p, &[c2s::kind::SET_SHIP, ship]);
    }

    fn command(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
    }

    fn take(&mut self, p: PlayerId) -> Got {
        let mut got = Got::default();
        for (d, _) in self.lo.take(p) {
            match d.first() {
                Some(&k) if k == s2c::kind::CHAT => {
                    let c = S2CChat::decode(&d).expect("chat").0;
                    got.chat.push(String::from_utf8_lossy(&c.text).into_owned());
                }
                Some(&ext::TYPE) => {
                    let f = Frame::decode(&d, Via::DATAGRAM).expect("valid frame");
                    if let Message::ShipVisual(v) = f.message {
                        got.visuals.push(v);
                    }
                }
                _ => {}
            }
        }
        got
    }
}

/// The `SHIP_VISUAL` a skin is sent as: the stock radius, and the sheet only
/// to a client holding the pack.
fn skin(pid: PlayerId, ship: u8, sheet: Option<u16>) -> ShipVisual {
    ShipVisual {
        pid: pid.0,
        radius_px: 0,
        ship_kind: ship,
        sprite: sheet.map(|sprite_id| ShipSprite {
            sprite_id,
            sheet_pack_idx: PACK_IDX,
        }),
    }
}

#[test]
fn a_worn_skin_reaches_every_granted_client() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    let a = h.join("Ace", Client::Packed);
    let b = h.join("Bee", Client::Packed);
    let c = h.join("Cee", Client::Classic);
    let d = h.join("Dee", Client::Granted);
    for p in [a, b, c, d] {
        h.take(p);
    }

    h.command(a, "?skin");
    let got = h.take(a);
    assert!(got.chat[0].contains("Ember (1, Warbird)"), "{:?}", got.chat);
    assert!(!got.chat[0].contains("Gold"), "not granted: {:?}", got.chat);

    h.command(a, "?skin ember");
    assert_eq!(
        h.take(a).visuals,
        [skin(a, WARBIRD, Some(1))],
        "the wearer too"
    );
    assert_eq!(h.take(b).visuals, [skin(a, WARBIRD, Some(1))]);
    assert!(h.take(c).visuals.is_empty(), "classic clients see stock");
    assert_eq!(
        h.take(d).visuals,
        [skin(a, WARBIRD, None)],
        "no pack: no sheet"
    );

    // Only skins the player may wear.
    h.command(a, "?skin Gold");
    let got = h.take(a);
    assert!(got.visuals.is_empty());
    assert!(
        got.chat.iter().any(|l| l.contains("not yours")),
        "{:?}",
        got.chat
    );

    // A newcomer hears it on entering.
    let e = h.join_and_keep("Eve", Client::Packed);
    assert!(e.contains(&skin(a, WARBIRD, Some(1))), "{e:?}");

    // A ship with no skin is stock; changing back sends the skin again.
    h.ship(a, JAVELIN);
    assert!(h.take(b).visuals.is_empty());
    h.ship(a, WARBIRD);
    assert_eq!(h.take(b).visuals, [skin(a, WARBIRD, Some(1))]);

    // Off: back to stock, told to everyone.
    h.command(a, "?skin off");
    assert_eq!(
        h.take(b).visuals,
        [ShipVisual {
            pid: a.0,
            radius_px: 0,
            ship_kind: WARBIRD,
            sprite: None
        }]
    );
}

impl H {
    /// [`H::join`], returning the `SHIP_VISUAL`s the newcomer was sent.
    fn join_and_keep(&mut self, name: &str, client: Client) -> Vec<ShipVisual> {
        let p = self.join(name, client);
        self.take(p).visuals
    }
}

#[test]
fn staff_grant_and_revoke_and_it_lasts_a_restart() {
    let dir = temp_zone("");
    {
        let mut h = H::new(&dir);
        let boss = h.join("keeper", Client::Packed);
        let a = h.join("Ace", Client::Packed);
        h.take(boss);
        h.take(a);

        // A player can't grant.
        h.command(a, "?grant skin Ace:Gold");
        assert!(h.take(a).visuals.is_empty());
        assert_eq!(grants::held_by_name(&h.zone, "ace", "skin"), Ok(vec![]));

        // Staff can; the player wears it at once, having nothing on.
        h.command(boss, "?grant skin ace:gold for the test event");
        let got = h.take(boss);
        assert!(
            got.chat.iter().any(|l| l.contains("Granted skin 3 to ace")),
            "{:?}",
            got.chat
        );
        assert_eq!(h.take(a).visuals, [skin(a, WARBIRD, Some(3))]);
        assert_eq!(grants::held_by_name(&h.zone, "ACE", "skin"), Ok(vec![3]));
        h.command(boss, "?grants Ace");
        assert!(
            h.take(boss)
                .chat
                .iter()
                .any(|l| l.contains("skin: Gold (3)")),
            "?grants lists it"
        );
        h.command(boss, "?grant skin Ace:3");
        assert!(h.take(boss).chat.iter().any(|l| l.contains("already has")));

        // It's for the Javelin too.
        h.ship(a, JAVELIN);
        assert_eq!(h.take(boss).visuals, [skin(a, JAVELIN, Some(3))]);
        h.ship(a, WARBIRD);
        h.take(boss);
        h.take(a);
    }
    // After a restart: the grant and what each ship wears are kept.
    {
        let mut h = H::new(&dir);
        let boss = h.join("keeper", Client::Packed);
        h.take(boss);
        let a = h.join("Ace", Client::Packed);
        assert_eq!(h.take(boss).visuals, [skin(a, WARBIRD, Some(3))]);
        h.take(a);

        // Revoked: it comes off, and everyone sees stock.
        h.command(boss, "?revoke skin Ace:Gold");
        assert!(h.take(boss).visuals.contains(&ShipVisual {
            pid: a.0,
            radius_px: 0,
            ship_kind: WARBIRD,
            sprite: None
        }));
        h.command(a, "?skin 3");
        assert!(h.take(a).chat.iter().any(|l| l.contains("not yours")));
        assert_eq!(grants::held_by_name(&h.zone, "Ace", "skin"), Ok(vec![]));
        h.command(boss, "?grant hat Ace:1");
        assert!(h.take(boss).chat.iter().any(|l| l.contains("No such kind")));
    }
}

#[test]
fn an_arena_visual_wins_over_a_skin() {
    let dir = temp_zone("[ShipVisual]\nWarbirdRadius = 20\n[Warbird]\nRadius = 20\n");
    let mut h = H::new(&dir);
    let a = h.join("Ace", Client::Packed);
    let b = h.join("Bee", Client::Packed);
    h.take(a);
    h.take(b);
    h.command(a, "?skin Ember");
    assert!(
        h.take(b).visuals.is_empty(),
        "the arena's Warbird is sent already"
    );
    // On the Javelin the arena gives nothing, so a Javelin skin would show;
    // Ember is for the Warbird only.
    h.ship(a, JAVELIN);
    assert!(h.take(b).visuals.is_empty());
    h.ship(a, WARBIRD);
    assert_eq!(
        h.take(b).visuals,
        [ShipVisual {
            pid: a.0,
            radius_px: 20,
            ship_kind: WARBIRD,
            sprite: None
        }]
    );
}

#[test]
fn the_api_checks_its_input() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    assert_eq!(
        grants::grant(&mut h.zone, "skin", "Ace", 9, "test", ""),
        Err(grants::GrantError::NoSuchItem)
    );
    assert_eq!(
        grants::grant(&mut h.zone, "skin", "", 1, "test", ""),
        Err(grants::GrantError::BadName)
    );
    assert_eq!(
        grants::grant(&mut h.zone, "hat", "Ace", 1, "test", ""),
        Err(grants::GrantError::NoSuchKind)
    );
    assert_eq!(
        grants::grant(&mut h.zone, "skin", "Ace", 2, "test", "x"),
        Ok(true)
    );
    assert_eq!(
        grants::grant(&mut h.zone, "skin", "ace", 2, "test", "x"),
        Ok(false)
    );
    assert_eq!(grants::revoke(&mut h.zone, "skin", "Ace", 2), Ok(true));
    assert_eq!(grants::revoke(&mut h.zone, "skin", "Ace", 2), Ok(false));
}

/// The `SHIP_VISUAL` of a ship back to stock.
fn stock(pid: PlayerId, ship: u8) -> ShipVisual {
    skin(pid, ship, None)
}

impl H {
    fn groups(&self) -> std::sync::Arc<dyn Groups> {
        self.zone.iface::<dyn Groups>().expect("capman")
    }
}

#[test]
fn a_staff_skin_comes_off_when_its_wearer_leaves_staff() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    let boss = h.join("keeper", Client::Packed);
    let a = h.join("Ace", Client::Packed);
    h.take(boss);
    h.take(a);

    h.command(boss, "?skin Silver");
    assert_eq!(h.take(a).visuals, [skin(boss, WARBIRD, Some(4))]);

    // Out of staff mid-session: the skin comes off at once, for everyone.
    let g = h.groups();
    g.remove_group(&mut h.zone, boss, "test");
    h.tick(2);
    assert_eq!(h.take(a).visuals, [stock(boss, WARBIRD)]);
    h.command(boss, "?skin Silver");
    assert!(h.take(boss).chat.iter().any(|l| l.contains("not yours")));

    // A player made staff mid-session may wear it.
    h.command(a, "?skin Silver");
    assert!(h.take(a).chat.iter().any(|l| l.contains("not yours")));
    g.set_temp_group(&mut h.zone, a, "sysop");
    h.tick(2);
    h.command(a, "?skin Silver");
    assert_eq!(h.take(boss).visuals, [skin(a, WARBIRD, Some(4))]);
    // ... and it comes off when that ends too.
    g.set_temp_group(&mut h.zone, a, "default");
    h.tick(2);
    assert_eq!(h.take(boss).visuals, [stock(a, WARBIRD)]);
}

#[test]
fn a_squad_skin_follows_a_squad_change() {
    let dir = temp_zone("");
    let mut h = H::new(&dir);
    let a = h.join("Ace", Client::Packed);
    let b = h.join("Bee", Client::Packed);
    h.take(a);
    h.take(b);

    h.command(a, "?skin Glacier");
    assert!(h.take(a).chat.iter().any(|l| l.contains("not yours")));

    // Joining the squad mid-session makes its skin wearable.
    core_mod::set_squad(&mut h.zone, a, "testers");
    h.tick(2);
    h.command(a, "?skin Glacier");
    assert_eq!(h.take(b).visuals, [skin(a, WARBIRD, Some(2))]);

    // Another squad: it comes off, for everyone.
    core_mod::set_squad(&mut h.zone, a, "Others");
    h.tick(2);
    assert_eq!(h.take(b).visuals, [stock(a, WARBIRD)]);
    assert_eq!(
        h.zone.players.get(a).map(|p| p.squad.clone()),
        Some("Others".to_owned())
    );
}

#[test]
fn a_skin_gone_from_the_settings_can_still_be_revoked() {
    let dir = temp_zone("");
    {
        let mut h = H::new(&dir);
        assert_eq!(
            grants::grant(&mut h.zone, "skin", "Ace", 3, "test", "event"),
            Ok(true)
        );
    }
    // Gold (3) is taken out of the settings; Ace's grant of it stays stored.
    let global = GLOBAL.replace("Skin3 = Warbird Javelin, Gold\n", "");
    std::fs::write(dir.0.join("conf/global.conf"), global).expect("write");
    let mut h = H::new(&dir);
    let boss = h.join("keeper", Client::Packed);
    let a = h.join("Ace", Client::Packed);
    h.take(boss);
    assert!(
        h.take(a).visuals.is_empty(),
        "not worn: not in the settings"
    );

    h.command(boss, "?grants Ace skin");
    assert!(
        h.take(boss).chat.iter().any(|l| l.contains("skin: 3")),
        "listed by id"
    );
    // Not by name: the settings no longer know it.
    h.command(boss, "?revoke skin Ace:Gold");
    assert!(
        h.take(boss)
            .chat
            .iter()
            .any(|l| l.contains("No skin called Gold"))
    );
    // An id not granted to that name is still unknown.
    h.command(boss, "?revoke skin Ace:7");
    assert!(
        h.take(boss)
            .chat
            .iter()
            .any(|l| l.contains("No skin called 7"))
    );
    assert_eq!(grants::held_by_name(&h.zone, "ace", "skin"), Ok(vec![3]));
    // By the id the grants table holds: revoked.
    h.command(boss, "?revoke skin ace:3");
    assert!(
        h.take(boss)
            .chat
            .iter()
            .any(|l| l.contains("Took skin 3 back from ace")),
    );
    assert_eq!(grants::held_by_name(&h.zone, "ace", "skin"), Ok(vec![]));
    // Granting it needs the settings to know it.
    h.command(boss, "?grant skin Ace:3");
    assert!(
        h.take(boss)
            .chat
            .iter()
            .any(|l| l.contains("No skin called 3"))
    );
}
