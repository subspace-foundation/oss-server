//! The `packsettings` module (spec page `pack-settings` 0.1.0) with the
//! `extension` module: granted clients get every pack's settings on entering
//! an arena; staff writes reach everyone in the arena and survive a restart;
//! everyone else is refused on the first chunk; a write from an earlier
//! arena entry is stale; dropped writes are answered; arenas share by base
//! name. Every name here is invented for the test.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::settings::{
    self, Assembler, Chunk, Entries, ListKind, Settings, SettingsResult, SettingsSet, Status, Store,
};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::wire::FixedStr;
use sha2::{Digest, Sha256};

use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::pack_archive;
use oss_server::modules::packsettings;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const RACE: &str = "example.race";
const OTHER: &str = "example.other";
static ARCHIVE_RACE: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(RACE, "1.0.0", "", &[]));
static ARCHIVE_OTHER: LazyLock<Vec<u8>> =
    LazyLock::new(|| pack_archive::build_archive(OTHER, "1.0.0", "", &[]));
/// `passwd.conf`'s hash of the invented staff login `keeper` / `x`.
const KEEPER_HASH: &str = "ed2e7ed23c22c5651ce22dffe5a737e2";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone(extra_global: &str) -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oss-packsettings-{}-{nanos}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let global = format!("[Packs]\nOptional = {RACE} 1.0.0, {OTHER} 1.0.0\n{extra_global}\n");
    let files: Vec<(String, Vec<u8>)> = vec![
        ("conf/global.conf".into(), global.into_bytes()),
        (
            "conf/passwd.conf".into(),
            format!("[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\nkeeper = {KEEPER_HASH}\n")
                .into_bytes(),
        ),
        (
            "conf/groupdef.conf".into(),
            b"[default]\ncmd_go = 1\n[mod]\ncmd_go = 1\npacksettings = 1\n".to_vec(),
        ),
        ("conf/staff.conf".into(), b"[(global)]\nkeeper = mod\n".to_vec()),
        ("arenas/(default)/arena.conf".into(), b"[Misc]\nA = 1\n".to_vec()),
        ("arenas/duel/arena.conf".into(), b"[Misc]\nA = 1\n".to_vec()),
        (format!("packs/{RACE}-1.0.0.zip"), ARCHIVE_RACE.to_vec()),
        (format!("packs/{OTHER}-1.0.0.zip"), ARCHIVE_OTHER.to_vec()),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// A settings list a client assembled: (pack_idx, revision, can_write).
type Got = ((u16, u32, bool), Entries);

/// What a client saw, in order.
#[derive(Debug, PartialEq)]
enum Seen {
    Settings(Got),
    Result(SettingsResult),
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    asm: std::collections::HashMap<PlayerId, Assembler<(u16, u32, u32, bool)>>,
    /// The epoch of the last settings each client got.
    epoch: std::collections::HashMap<PlayerId, u32>,
}

impl H {
    fn open(dir: &Path, with_store: bool) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.push("extension");
        if with_store {
            modules.push("packsettings");
        }
        let zone = ServerBuilder::new(dir)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            asm: Default::default(),
            epoch: Default::default(),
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

    fn login(&mut self, name: &str) -> PlayerId {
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
        p
    }

    fn go(&mut self, p: PlayerId, arena: Option<&str>) {
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: if arena.is_some() { -3 } else { -1 },
            arena: FixedStr::new(arena.unwrap_or("").as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(10);
    }

    fn frame(&mut self, p: PlayerId, f: Frame) {
        let bytes = f.encode(Via::DATAGRAM).expect("encode");
        self.zone.handle_packet(p, &bytes);
        self.tick(2);
    }

    /// Logs in, offers `pack_settings` (when `offer`) holding both packs, and
    /// enters `arena`. Staff log in as `keeper`, whom `staff.conf` puts in
    /// `mod`; `name` is then ignored.
    fn client(&mut self, name: &str, offer: bool, staff: bool, arena: Option<&str>) -> PlayerId {
        let p = self.login(if staff { "keeper" } else { name });
        let packs = [(RACE, &ARCHIVE_RACE[..]), (OTHER, &ARCHIVE_OTHER[..])]
            .iter()
            .map(|(id, a)| PackEntry {
                id: (*id).into(),
                version: [1, 0, 0],
                sha256: sha256(a),
            })
            .collect();
        self.frame(
            p,
            Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    pack_settings: offer,
                    ..Capabilities::default()
                },
                packs,
            })),
        );
        self.go(p, arena);
        p
    }

    /// Everything about settings `p` was sent since the last call, in order.
    /// Every frame must be a datagram within the default frame limit.
    fn seen(&mut self, p: PlayerId) -> Vec<Seen> {
        let mut out = Vec::new();
        for (d, _) in self.lo.take(p) {
            if d.first() != Some(&ext::TYPE) {
                continue;
            }
            let f = Frame::decode(&d, Via::DATAGRAM).expect("a datagram frame");
            match f.message {
                Message::Settings(b) => {
                    let s = Settings::decode(&b).expect("valid SETTINGS");
                    let asm = self.asm.entry(p).or_default();
                    if let Some(((idx, epoch, rev, w), list)) =
                        asm.push(s.header(), &s.chunk).expect("in order")
                    {
                        let e = settings::decode_list(ListKind::Settings, &list).expect("list");
                        self.epoch.insert(p, epoch);
                        out.push(Seen::Settings(((idx, rev, w), e)));
                    }
                }
                Message::SettingsResult(b) => {
                    out.push(Seen::Result(SettingsResult::decode(&b).expect("valid")));
                }
                _ => {}
            }
        }
        out
    }

    /// Sends a change in chunks of the default frame limit, in the epoch of
    /// the last settings `p` got.
    fn write(&mut self, p: PlayerId, pack_idx: u16, request: u8, base: u32, changes: &Entries) {
        let epoch = self.epoch.get(&p).copied().unwrap_or(0);
        for body in self.set_bodies(pack_idx, request, epoch, base, changes) {
            self.frame(p, Frame::control(Message::SettingsSet(body)));
        }
    }

    /// A change's `SETTINGS_SET` bodies, to send one at a time.
    fn set_bodies(
        &self,
        pack_idx: u16,
        request: u8,
        epoch: u32,
        base: u32,
        changes: &Entries,
    ) -> Vec<Vec<u8>> {
        settings::split_set(
            pack_idx,
            request,
            epoch,
            base,
            changes,
            ext::DEFAULT_FRAME_LIMIT,
        )
        .expect("split")
    }

    fn send_body(&mut self, p: PlayerId, body: Vec<u8>) {
        self.frame(p, Frame::control(Message::SettingsSet(body)));
    }
}

fn entries(pairs: &[(&str, &str)]) -> Entries {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
        .collect()
}

/// A course of 41 gates as a pack might write it: two chunks at 480.
fn course() -> String {
    let gates: Vec<String> = (0..41)
        .map(|i| format!("{},{},96", 7000 + 37 * i, 6000 + 53 * i))
        .collect();
    format!("v1|Lake loop|{}", gates.join(";"))
}

fn empty(idx: u16, can_write: bool) -> Seen {
    Seen::Settings(((idx, 0, can_write), Entries::new()))
}

fn result(idx: u16, request: u8, status: Status, revision: u32) -> Seen {
    Seen::Result(SettingsResult {
        pack_idx: idx,
        request,
        status,
        revision,
    })
}

#[test]
fn entering_an_arena_sends_every_packs_settings() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let player = h.client("Pilot", true, false, None);
    assert_eq!(h.seen(player), [empty(0, false), empty(1, false)]);
    let staff = h.client("Keeper", true, true, None);
    assert_eq!(h.seen(staff), [empty(0, true), empty(1, true)]);
}

#[test]
fn nothing_without_the_capability_or_the_module() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let p = h.client("Classic", false, true, None);
    assert!(h.seen(p).is_empty());

    let mut h = H::open(&dir.0, false);
    let p = h.client("Plain", true, true, None);
    assert!(h.seen(p).is_empty(), "no store, no grant");
}

#[test]
fn a_staff_write_reaches_everyone_in_the_arena_before_the_answer() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, Some("duel"));
    let player = h.client("Pilot", true, false, Some("duel"));
    let elsewhere = h.client("Away", true, false, None);
    for p in [staff, player, elsewhere] {
        h.seen(p);
    }

    let c = entries(&[("course.1", &course()), ("mode", "2")]);
    h.write(staff, 0, 7, 0, &c);
    assert_eq!(
        h.seen(staff),
        [
            Seen::Settings(((0, 1, true), c.clone())),
            result(0, 7, Status::Ok, 1)
        ]
    );
    assert_eq!(h.seen(player), [Seen::Settings(((0, 1, false), c.clone()))]);
    assert!(h.seen(elsewhere).is_empty(), "another arena hears nothing");
    let duel = h.zone.arenas.find("duel").expect("duel");
    assert_eq!(packsettings::current(&mut h.zone, duel, RACE).revision, 1);

    // a delete and a replace together
    h.write(
        staff,
        0,
        8,
        1,
        &entries(&[("mode", ""), ("course.1", "v1|Short|1,2,3;4,5,6")]),
    );
    let want = entries(&[("course.1", "v1|Short|1,2,3;4,5,6")]);
    assert_eq!(
        h.seen(staff),
        [
            Seen::Settings(((0, 2, true), want.clone())),
            result(0, 8, Status::Ok, 2)
        ]
    );
    assert_eq!(h.seen(player), [Seen::Settings(((0, 2, false), want))]);
}

#[test]
fn players_without_the_capability_are_denied() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let player = h.client("Pilot", true, false, None);
    let other = h.client("Watcher", true, false, None);
    h.seen(player);
    h.seen(other);
    h.write(player, 0, 1, 0, &entries(&[("course.1", "v1|Mine|1,2,3")]));
    assert_eq!(h.seen(player), [result(0, 1, Status::Denied, 0)]);
    assert!(h.seen(other).is_empty());
}

#[test]
fn stale_too_large_and_broken_chunks_are_refused() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, None);
    h.seen(staff);
    h.write(staff, 1, 1, 0, &entries(&[("a", "1")]));
    assert_eq!(h.seen(staff).last(), Some(&result(1, 1, Status::Ok, 1)));

    // made against revision 0, now 1
    h.write(staff, 1, 2, 0, &entries(&[("a", "2")]));
    assert_eq!(h.seen(staff), [result(1, 2, Status::Stale, 1)]);

    let big = "x".repeat(settings::MAX_VALUE);
    h.write(staff, 1, 3, 1, &entries(&[("b", &big), ("c", &big)]));
    assert_eq!(h.seen(staff), [result(1, 3, Status::TooLarge, 1)]);

    // a continuation chunk with no first chunk
    let body = SettingsSet {
        pack_idx: 1,
        request: 4,
        epoch: h.epoch[&staff],
        base: 1,
        chunk: Chunk {
            total: 10,
            offset: 5,
            data: vec![0; 5],
        },
    };
    let mut b = Vec::new();
    body.encode(&mut b).expect("encode");
    h.frame(staff, Frame::control(Message::SettingsSet(b.clone())));
    assert!(h.seen(staff).is_empty(), "no write in assembly: dropped");

    // a continuation that doesn't continue the write in assembly
    let c = entries(&[("course.1", &course())]);
    let e = h.epoch[&staff];
    let first = h.set_bodies(1, 6, e, 1, &c).swap_remove(0);
    h.send_body(staff, first);
    h.frame(staff, Frame::control(Message::SettingsSet(b)));
    assert_eq!(h.seen(staff), [result(1, 6, Status::Invalid, 1)]);

    // a pack_idx the session doesn't have: dropped
    h.write(staff, 9, 5, 1, &entries(&[("a", "3")]));
    assert!(h.seen(staff).is_empty());
}

#[test]
fn too_many_writes_are_busy() {
    let dir = temp_zone("[PackSettings]\nBurst = 2\nWindow = 10\n");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, None);
    h.seen(staff);
    h.write(staff, 0, 1, 0, &entries(&[("a", "1")]));
    h.write(staff, 0, 2, 1, &entries(&[("a", "2")]));
    h.write(staff, 0, 3, 2, &entries(&[("a", "3")]));
    let results: Vec<Seen> = h
        .seen(staff)
        .into_iter()
        .filter(|s| matches!(s, Seen::Result(_)))
        .collect();
    assert_eq!(
        results,
        [
            result(0, 1, Status::Ok, 1),
            result(0, 2, Status::Ok, 2),
            result(0, 3, Status::Busy, 2)
        ]
    );
    h.tick(1000);
    h.write(staff, 0, 4, 2, &entries(&[("a", "3")]));
    assert_eq!(h.seen(staff).last(), Some(&result(0, 4, Status::Ok, 3)));
}

#[test]
fn settings_survive_a_restart_and_are_shared_by_base_name() {
    let dir = temp_zone("");
    let c = entries(&[("course.1", &course())]);
    {
        let mut h = H::open(&dir.0, true);
        let staff = h.client("Keeper", true, true, Some("duel1"));
        h.seen(staff);
        h.write(staff, 0, 1, 0, &c);
        assert_eq!(h.seen(staff).last(), Some(&result(0, 1, Status::Ok, 1)));
    }
    let file = packsettings::settings_path(&dir.0.join(packsettings::DEFAULT_DIR), "duel", RACE);
    assert!(file.is_file(), "{}", file.display());

    let mut h = H::open(&dir.0, true);
    let p = h.client("Later", true, false, Some("duel2"));
    assert_eq!(
        h.seen(p),
        [Seen::Settings(((0, 1, false), c)), empty(1, false)]
    );
    // and the next write goes on from there
    let staff = h.client("Keeper", true, true, Some("duel2"));
    h.seen(staff);
    h.write(staff, 0, 2, 1, &entries(&[("mode", "1")]));
    assert_eq!(h.seen(staff).last(), Some(&result(0, 2, Status::Ok, 2)));
}

#[test]
fn an_unreadable_file_refuses_writes() {
    let dir = temp_zone("");
    let file = packsettings::settings_path(&dir.0.join(packsettings::DEFAULT_DIR), "duel", RACE);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&file, b"not a settings file").expect("write");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, Some("duel"));
    assert_eq!(h.seen(staff), [empty(0, true), empty(1, true)]);
    h.write(staff, 0, 1, 0, &entries(&[("a", "1")]));
    assert_eq!(h.seen(staff), [result(0, 1, Status::Unavailable, 0)]);
    assert_eq!(std::fs::read(&file).expect("kept"), b"not a settings file");
    // the other pack is fine
    h.write(staff, 1, 2, 0, &entries(&[("a", "1")]));
    assert_eq!(h.seen(staff).last(), Some(&result(1, 2, Status::Ok, 1)));
}

#[test]
fn a_course_longer_than_a_frame_goes_in_datagram_chunks() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, None);
    h.seen(staff);
    let c = entries(&[("course.1", &course())]);
    let list = settings::encode_list(ListKind::Settings, &c).expect("list");
    assert!(
        list.len() > ext::DEFAULT_FRAME_LIMIT,
        "needs two chunks at 480"
    );
    h.write(staff, 0, 1, 0, &c);
    // seen() asserts every frame was a datagram within 480 bytes
    assert_eq!(h.seen(staff).len(), 2);
}

#[test]
fn others_are_denied_on_the_first_chunk_and_the_rest_is_dropped() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let player = h.client("Pilot", true, false, None);
    h.seen(player);
    let e = h.epoch[&player];
    let bodies = h.set_bodies(0, 1, e, 0, &entries(&[("course.1", &course())]));
    assert_eq!(bodies.len(), 2);
    let mut it = bodies.into_iter();
    h.send_body(player, it.next().expect("first"));
    assert_eq!(h.seen(player), [result(0, 1, Status::Denied, 0)]);
    h.send_body(player, it.next().expect("second"));
    assert!(h.seen(player).is_empty(), "the rest is dropped unread");
}

#[test]
fn a_write_from_an_earlier_arena_entry_is_stale() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, Some("duel"));
    h.seen(staff);
    let old = h.epoch[&staff];
    h.go(staff, None);
    h.seen(staff);
    assert_ne!(h.epoch[&staff], old, "a new arena entry, a new epoch");
    // Both stores are at revision 0: only the epoch tells them apart.
    for body in h.set_bodies(0, 1, old, 0, &entries(&[("course.1", &course())])) {
        h.send_body(staff, body);
    }
    assert_eq!(h.seen(staff), [result(0, 1, Status::Stale, 0)]);
    let public = h.zone.arenas.find("0").expect("public arena");
    assert_eq!(packsettings::current(&mut h.zone, public, RACE).revision, 0);
    // In the current epoch it is accepted.
    h.write(staff, 0, 2, 0, &entries(&[("a", "1")]));
    assert_eq!(h.seen(staff).last(), Some(&result(0, 2, Status::Ok, 1)));
}

#[test]
fn an_unfinished_write_is_answered_when_dropped() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, Some("duel"));
    h.seen(staff);
    let e = h.epoch[&staff];
    let c = entries(&[("course.1", &course())]);

    // replaced by a new first chunk: busy
    let first = h.set_bodies(0, 1, e, 0, &c).swap_remove(0);
    h.send_body(staff, first);
    assert!(h.seen(staff).is_empty());
    h.write(staff, 0, 2, 0, &entries(&[("a", "1")]));
    assert_eq!(
        h.seen(staff),
        [
            result(0, 1, Status::Busy, 0),
            Seen::Settings(((0, 1, true), entries(&[("a", "1")]))),
            result(0, 2, Status::Ok, 1)
        ]
    );

    // the player leaves the arena: unavailable
    let first = h.set_bodies(0, 3, e, 1, &c).swap_remove(0);
    h.send_body(staff, first);
    h.go(staff, None);
    let seen = h.seen(staff);
    assert_eq!(seen.first(), Some(&result(0, 3, Status::Unavailable, 1)));
}

#[test]
fn a_write_that_changes_nothing_is_ok_and_not_sent() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, Some("duel"));
    let player = h.client("Pilot", true, false, Some("duel"));
    h.seen(staff);
    h.seen(player);
    h.write(staff, 0, 1, 0, &entries(&[("a", "1")]));
    h.seen(staff);
    h.seen(player);
    h.write(staff, 0, 2, 1, &entries(&[("a", "1"), ("gone", "")]));
    assert_eq!(h.seen(staff), [result(0, 2, Status::Ok, 1)]);
    assert!(h.seen(player).is_empty());
}

#[test]
fn stores_past_the_cap_are_unavailable() {
    let dir = temp_zone("[PackSettings]\nMaxStores = 1\n");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, None);
    h.seen(staff);
    h.write(staff, 0, 1, 0, &entries(&[("a", "1")]));
    assert_eq!(h.seen(staff).last(), Some(&result(0, 1, Status::Ok, 1)));
    h.write(staff, 1, 2, 0, &entries(&[("a", "1")]));
    assert_eq!(h.seen(staff), [result(1, 2, Status::Unavailable, 0)]);
    // the store it has still takes writes
    h.write(staff, 0, 3, 1, &entries(&[("a", "2")]));
    assert_eq!(h.seen(staff).last(), Some(&result(0, 3, Status::Ok, 2)));
}

#[test]
fn refused_writes_count_toward_the_rate_limit() {
    let dir = temp_zone("[PackSettings]\nBurst = 2\nWindow = 10\n");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, None);
    h.seen(staff);
    let old = h.epoch[&staff].wrapping_sub(1);
    for request in [1, 2] {
        for body in h.set_bodies(0, request, old, 0, &entries(&[("a", "1")])) {
            h.send_body(staff, body);
        }
    }
    h.write(staff, 0, 3, 0, &entries(&[("a", "1")]));
    assert_eq!(
        h.seen(staff),
        [
            result(0, 1, Status::Stale, 0),
            result(0, 2, Status::Stale, 0),
            result(0, 3, Status::Busy, 0)
        ]
    );
}

#[test]
fn arenas_with_nothing_stored_are_not_kept_in_memory() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let player = h.client("Pilot", true, false, None);
    for i in 0..40 {
        h.go(player, Some(&format!("roam{i}")));
    }
    h.seen(player);
    assert_eq!(
        packsettings::cached(&mut h.zone),
        0,
        "nothing stored, nothing kept"
    );
    let staff = h.client("Keeper", true, true, Some("duel"));
    h.seen(staff);
    h.write(staff, 0, 1, 0, &entries(&[("a", "1")]));
    assert_eq!(h.seen(staff).last(), Some(&result(0, 1, Status::Ok, 1)));
    assert_eq!(packsettings::cached(&mut h.zone), 1);
    // and it is still read back for a later entry
    let later = h.client("Later", true, false, Some("duel"));
    assert_eq!(
        h.seen(later),
        [
            Seen::Settings(((0, 1, false), entries(&[("a", "1")]))),
            empty(1, false)
        ]
    );
}

// ---- zone keys (0.2.0) ----------------------------------------------------------

#[test]
fn a_store_the_zone_wrote_reaches_the_arena_at_once() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let p = h.client("Pilot", true, false, Some("duel1"));
    let elsewhere = h.client("Other", true, false, Some("turf"));
    h.seen(p);
    h.seen(elsewhere);
    let keys = std::collections::BTreeMap::from([("feature.layout".into(), "minimal".into())]);
    let bytes = packsettings::zone_store_bytes(&Store::default(), &keys).expect("a change");
    let file = packsettings::settings_path(&dir.0.join(packsettings::DEFAULT_DIR), "duel", RACE);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&file, bytes).expect("write");
    packsettings::reload(&mut h.zone, &[file]);
    h.tick(1);
    assert_eq!(
        h.seen(p),
        [Seen::Settings((
            (0, 1, false),
            entries(&[("feature.layout", "minimal")])
        ))]
    );
    assert_eq!(h.seen(elsewhere), [], "another base name's store is apart");
}

#[test]
fn a_player_write_naming_a_zone_key_is_denied_even_for_staff() {
    let dir = temp_zone("");
    let mut h = H::open(&dir.0, true);
    let staff = h.client("Keeper", true, true, Some("duel1"));
    h.seen(staff);
    h.write(staff, 0, 1, 0, &entries(&[("feature.layout", "big")]));
    assert_eq!(h.seen(staff), [result(0, 1, Status::Denied, 0)]);
    h.write(staff, 0, 2, 0, &entries(&[("featurelayout", "big")]));
    assert_eq!(h.seen(staff).last(), Some(&result(0, 2, Status::Ok, 1)));
}
