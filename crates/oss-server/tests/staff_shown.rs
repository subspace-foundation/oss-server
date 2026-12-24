//! Showing staff levels (zone-link 0.37.0) in `STAFF_LEVELS`
//! (extension-packet 0.18.0): the `shown_level` vectors of
//! `zone-link/staff-shown.json`, and what a zone sends over the loopback.
//! The frames' own `decode`, `encode` and `staff_levels` vectors run in
//! oss-core's `oss-proto`.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, StaffList, Via};
use oss_proto::s2c::ChatBody;
use oss_proto::wire::FixedStr;
use oss_server::config::MemSource;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::arenaman;
use oss_server::modules::capman::Groups;
use oss_server::modules::core as core_mod;
use oss_server::modules::stafflevels::{parse_show_levels, shown_level, zone_wide_level};
use oss_server::modules::zonelink::rights::Level;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use serde_json::{Value, json};

// ---- the shown_level vectors ------------------------------------------------

fn shown(input: &Value) -> Value {
    let group = input["staff"]["global"].as_str().unwrap_or("default");
    let level = zone_wide_level(group, |g| {
        input["group_defs"][g]["level"]
            .as_str()
            .and_then(Level::parse)
            .unwrap_or(Level::Default)
    });
    let (show, _) = parse_show_levels(input["show_levels"].as_str());
    json!({ "ok": { "level": shown_level(level, show) } })
}

#[test]
fn shown_level_vectors() {
    let file: Value = serde_json::from_str(include_str!(
        "vectors/extensions/zone-link/staff-shown.json"
    ))
    .expect("json");
    assert!(
        file["spec_version"]
            .as_str()
            .is_some_and(|v| v.starts_with("0.37.")),
        "{}",
        file["spec_version"]
    );
    let cases = file["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 28);
    let failed: Vec<String> = cases
        .iter()
        .filter(|c| {
            assert_eq!(c["op"], "shown_level");
            shown(&c["input"]) != c["expect"]
        })
        .map(|c| format!("{}: expected {}", c["id"], c["expect"]))
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

// ---- over the loopback ------------------------------------------------------

/// How a test client talks to the zone.
#[derive(Clone, Copy, PartialEq)]
enum Client {
    /// Never sends CAPS.
    Classic,
    /// Sends CAPS without `staff_levels`.
    Other,
    /// Offers `staff_levels`.
    Staff,
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new(show: Option<&str>) -> Self {
        let global = match show {
            Some(v) => format!("[Staff]\nShowLevels = {v}\n"),
            None => String::new(),
        };
        let src = MemSource::new([
            ("conf/global.conf", global),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown=yes\nAllowAnyLogin=yes\n".to_owned(),
            ),
            (
                "conf/groupdef.conf",
                "[default]\ncmd_grplogin\ncmd_go\n[smod]\nhigher_than_mod\nhigher_than_default\n[sysop]\ncmd_go\n"
                    .to_owned(),
            ),
            (
                "conf/staff.conf",
                "[(global)]\nzed=sysop\nsue=smod\nmo=mod\ngina=smod\n\
                 [(public)]\nann=sysop\ngina=mod\n[GroupPasswords]\nsysop=letmein\n"
                    .to_owned(),
            ),
            ("arenas/(default)/arena.conf", String::new()),
        ]);
        let zone = ServerBuilder::with_source(src)
            .modules(DEFAULT_MODULES.iter().copied().chain(["extension"]))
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

    /// Logs in as `name` (logged in with a known password), does `client`'s
    /// handshake and enters the public arena.
    fn join(&mut self, name: &str, client: Client) -> PlayerId {
        self.join_to(name, client, None)
    }

    /// [`H::join`], entering arena `arena` by name, or the public arena.
    fn join_to(&mut self, name: &str, client: Client, arena: Option<&str>) -> PlayerId {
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
        if let Some(pl) = self.zone.players.get_mut(p) {
            pl.authenticated = true;
        }
        if client != Client::Classic {
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    staff_levels: client == Client::Staff,
                    commands: client == Client::Other,
                    ..Capabilities::default()
                },
                packs: vec![],
            }));
            self.zone
                .handle_packet(p, &caps.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        self.go(p, arena);
        p
    }

    /// Sends `p` to arena `arena` by name, or to the public arena.
    fn go(&mut self, p: PlayerId, arena: Option<&str>) {
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: if arena.is_some() {
                c2s::arena_type::NAMED
            } else {
                -1
            },
            arena: FixedStr::new(arena.unwrap_or_default().as_bytes()),
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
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
        self.zone.handle_packet(p, &buf);
        self.tick(2);
    }

    /// `?rmgroup` on `p`: capman drops the group `p` is reported in.
    fn rmgroup(&mut self, p: PlayerId) {
        let groups = self.zone.iface::<dyn Groups>().expect("capman");
        groups.remove_group(&mut self.zone, p, "test");
        self.tick(2);
    }

    fn group(&self, p: PlayerId) -> String {
        self.zone
            .iface::<dyn Groups>()
            .expect("capman")
            .group(&self.zone, p)
    }

    /// The `STAFF_LEVELS` bodies sent to `p` since the last call, as
    /// datagrams, and whether its `CAPS_ACK` granted `staff_levels`.
    fn take(&mut self, p: PlayerId) -> (Vec<Vec<u8>>, Option<bool>) {
        let mut frames = Vec::new();
        let mut granted = None;
        for (d, _) in self.lo.take(p) {
            if d.first() != Some(&ext::TYPE) {
                continue;
            }
            match Frame::decode(&d, Via::DATAGRAM)
                .expect("valid frame")
                .message
            {
                Message::StaffLevels(_) => frames.push(d),
                Message::CapsAck(a) => granted = Some(a.caps.staff_levels),
                _ => {}
            }
        }
        (frames, granted)
    }

    fn frames(&mut self, p: PlayerId) -> Vec<ext::StaffLevels> {
        self.take(p)
            .0
            .iter()
            .map(|d| match Frame::decode(d, Via::DATAGRAM).unwrap().message {
                Message::StaffLevels(m) => m,
                _ => unreachable!(),
            })
            .collect()
    }

    fn set_show(&mut self, value: &str) {
        let old = self.zone.cfg.global().clone();
        let new = self
            .zone
            .cfg
            .set(&old, "Staff", "ShowLevels", value, None, false);
        arenaman::config_updated(&mut self.zone, &old, &new);
        self.tick(2);
    }

    fn set_zone_group(&mut self, p: PlayerId, group: &str) {
        let groups = self.zone.iface::<dyn Groups>().expect("capman");
        groups.set_perm_group(&mut self.zone, p, group, true, "test");
        self.tick(2);
    }
}

/// `(pid, level)` of each entry.
fn entries(m: &ext::StaffLevels) -> Vec<(u16, u8)> {
    m.entries.iter().map(|e| (e.pid, e.level)).collect()
}

fn sorted(mut v: Vec<(u16, u8)>) -> Vec<(u16, u8)> {
    v.sort();
    v
}

/// The zone-wide level shows, at or above ShowLevels; arena-only staff and
/// plain players never do; a full list on entry, then updates on entry.
#[test]
fn full_list_on_entry_then_updates() {
    let mut h = H::new(Some("mod"));
    let zed = h.join("zed", Client::Classic);
    let ann = h.join("ann", Client::Staff);
    let mo = h.join("mo", Client::Other);
    let viewer = h.join("viewer", Client::Staff);
    let (got, granted) = h.take(viewer);
    assert_eq!(granted, Some(true));
    assert_eq!(got.len(), 1);
    let mut list = StaffList::new();
    list.enter();
    assert!(list.apply_datagram(&got[0], ext::DEFAULT_FRAME_LIMIT));
    assert_eq!(
        (
            list.tag(zed.0),
            list.tag(mo.0),
            list.tag(ann.0),
            list.tag(viewer.0)
        ),
        (Some('Z'), Some('M'), None, None),
        "ann is staff in the public arenas only"
    );
    // ann's list came on entry, and later entries as updates
    let ann_got = h.frames(ann);
    assert!(ann_got[0].full);
    assert_eq!(sorted(entries(&ann_got[0])), sorted(vec![(zed.0, 3)]));
    assert_eq!(
        ann_got[1..]
            .iter()
            .map(|m| (m.full, entries(m)))
            .collect::<Vec<_>>(),
        vec![(false, vec![(mo.0, 1)])],
        "viewer, a plain player, is not announced"
    );

    let sue = h.join("sue", Client::Classic);
    let upd = h.frames(viewer);
    assert_eq!(
        upd.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(false, vec![(sue.0, 2)])]
    );
    // nothing to clients without the grant
    assert_eq!(h.take(mo), (vec![], Some(false)));
    assert_eq!(h.take(zed), (vec![], None));
    let mut h = H::new(Some("mod"));
    h.join("zed", Client::Classic);
    let other = h.join("other", Client::Other);
    assert_eq!(
        h.take(other),
        (vec![], Some(false)),
        "not offered, not granted"
    );
}

/// ShowLevels left out is none: the grant is still given, nothing is sent.
#[test]
fn nothing_while_none() {
    for show in [None, Some("none"), Some("everyone")] {
        let mut h = H::new(show);
        h.join("zed", Client::Staff);
        let viewer = h.join("viewer", Client::Staff);
        h.join("mo", Client::Staff);
        let (got, granted) = h.take(viewer);
        assert_eq!(granted, Some(true), "{show:?}");
        assert!(got.is_empty(), "{show:?}");
    }
}

/// A level below ShowLevels is none.
#[test]
fn below_show_levels() {
    let mut h = H::new(Some("SMOD"));
    let zed = h.join("zed", Client::Staff);
    h.join("mo", Client::Staff);
    let sue = h.join("sue", Client::Staff);
    let viewer = h.join("viewer", Client::Staff);
    let got = h.frames(viewer);
    assert_eq!(got.len(), 1);
    assert_eq!(sorted(entries(&got[0])), vec![(zed.0, 3), (sue.0, 2)]);
}

/// A zone-wide group change and ShowLevels changes reach the arena; turning
/// it off sends one last empty full list, then nothing.
#[test]
fn changes_and_turning_off() {
    let mut h = H::new(Some("mod"));
    let viewer = h.join("viewer", Client::Staff);
    let pat = h.join("pat", Client::Classic);
    let zed = h.join("zed", Client::Classic);
    let mo = h.join("mo", Client::Classic);
    h.frames(viewer);

    h.set_zone_group(pat, "smod");
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(false, vec![(pat.0, 2)])]
    );
    h.set_zone_group(pat, "default");
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(false, vec![(pat.0, 0)])]
    );

    h.set_show("sysop");
    let got = h.frames(viewer);
    assert_eq!(got.len(), 1);
    assert!(got[0].full);
    assert_eq!(entries(&got[0]), vec![(zed.0, 3)]);
    // a group change below ShowLevels says nothing
    h.set_zone_group(mo, "smod");
    assert!(h.frames(viewer).is_empty());

    h.set_show("none");
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(true, vec![])]
    );
    h.set_zone_group(pat, "sysop");
    h.join("sue", Client::Classic);
    h.set_show("off");
    assert!(h.frames(viewer).is_empty(), "nothing more while none");

    h.set_show("mod");
    let got = h.frames(viewer);
    assert_eq!(got.len(), 1);
    assert!(got[0].full);
    assert_eq!(got[0].entries.len(), 4, "zed, mo, pat and sue");
}

/// A list too long for one frame: a full first part, then updates, each
/// within the frame limit.
#[test]
fn long_list_is_split() {
    let mut h = H::new(Some("mod"));
    let mut staff = Vec::new();
    for i in 0..170 {
        let p = h.join(&format!("s{i}"), Client::Classic);
        h.set_zone_group(p, "mod");
        staff.push(p);
    }
    let viewer = h.join("viewer", Client::Staff);
    let (got, _) = h.take(viewer);
    assert!(got.len() >= 2, "{} frames", got.len());
    let mut list = StaffList::new();
    list.enter();
    for (i, d) in got.iter().enumerate() {
        assert!(d.len() <= ext::DEFAULT_FRAME_LIMIT);
        let Message::StaffLevels(m) = Frame::decode(d, Via::DATAGRAM).unwrap().message else {
            unreachable!()
        };
        assert_eq!(m.full, i == 0);
        list.apply(&m);
    }
    assert!(staff.iter().all(|p| list.tag(p.0) == Some('M')));
    assert_eq!(list.iter().count(), 170);
}

/// `?rmgroup` of a zone-wide smod who also has a staff line for the arena:
/// the arena line is all that counts in the arena now, and it never shows,
/// so the zone-wide level drops to none.
#[test]
fn rmgroup_beside_an_arena_line() {
    let mut h = H::new(Some("mod"));
    let viewer = h.join("viewer", Client::Staff);
    assert_eq!(h.frames(viewer).len(), 1, "its own full list, empty");
    let gina = h.join("gina", Client::Classic);
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(false, vec![(gina.0, 2)])]
    );
    assert_eq!(h.group(gina), "smod");
    h.rmgroup(gina);
    assert_eq!(h.group(gina), "mod", "the arena line is left");
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(false, vec![(gina.0, 0)])]
    );
    // and later lists leave the player out
    let late = h.join("late", Client::Staff);
    let got = h.frames(late);
    assert_eq!(got.len(), 1);
    assert!(entries(&got[0]).iter().all(|&(p, _)| p != gina.0));
}

/// A session group never shows, and taking it away leaves the staff list's
/// zone-wide tag where it was.
#[test]
fn session_group_then_rmgroup() {
    let mut h = H::new(Some("mod"));
    let viewer = h.join("viewer", Client::Staff);
    let zed = h.join("zed", Client::Classic);
    h.frames(viewer);
    {
        let groups = h.zone.iface::<dyn Groups>().expect("capman");
        groups.set_temp_group(&mut h.zone, zed, "default");
    }
    h.tick(2);
    assert_eq!(h.group(zed), "default");
    assert!(h.frames(viewer).is_empty(), "a session group says nothing");
    h.rmgroup(zed);
    assert!(h.frames(viewer).is_empty(), "the tag stays");
    let late = h.join("late", Client::Staff);
    let got = h.frames(late);
    assert_eq!(got.len(), 1);
    assert!(entries(&got[0]).contains(&(zed.0, 3)));
}

/// `?grplogin` into sysop is a session group: it doesn't show.
#[test]
fn grplogin_does_not_show() {
    let mut h = H::new(Some("mod"));
    let viewer = h.join("viewer", Client::Staff);
    let pat = h.join("pat", Client::Classic);
    h.frames(viewer);
    h.command(pat, "?grplogin sysop letmein");
    assert_eq!(h.group(pat), "sysop", "the login worked");
    assert!(h.frames(viewer).is_empty());
    let late = h.join("late", Client::Staff);
    let got = h.frames(late);
    assert_eq!(got.len(), 1);
    assert!(entries(&got[0]).iter().all(|&(p, _)| p != pat.0));
}

/// Moving between arenas: each entry brings that arena's full list, and a
/// player who comes in is announced to those already there.
#[test]
fn moving_between_arenas() {
    let mut h = H::new(Some("mod"));
    let viewer = h.join("viewer", Client::Staff);
    assert_eq!(h.frames(viewer).len(), 1, "its own full list, empty");
    let zed = h.join("zed", Client::Classic);
    let mo = h.join_to("mo", Client::Classic, Some("duel"));
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(false, vec![(zed.0, 3)])],
        "mo is in another arena"
    );
    h.go(viewer, Some("duel"));
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(true, vec![(mo.0, 1)])]
    );
    h.go(zed, Some("duel"));
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(false, vec![(zed.0, 3)])]
    );
    // back to the public arena, where nobody is staff now
    h.go(viewer, None);
    let got = h.frames(viewer);
    assert_eq!(
        got.iter().map(|m| (m.full, entries(m))).collect::<Vec<_>>(),
        vec![(true, vec![])]
    );
}
