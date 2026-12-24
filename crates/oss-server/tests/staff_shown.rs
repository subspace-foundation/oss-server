//! Showing staff levels (zone-link 0.37.0) in `STAFF_LEVELS`
//! (extension-packet 0.18.0): the `shown_level` vectors of
//! `zone-link/staff-shown.json`, and what a zone sends over the loopback.
//! The frames' own `decode`, `encode` and `staff_levels` vectors run in
//! oss-core's `oss-proto`.

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, StaffList, Via};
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
            ("conf/groupdef.conf", String::new()),
            (
                "conf/staff.conf",
                "[(global)]\nzed=sysop\nsue=smod\nmo=mod\n[(public)]\nann=sysop\n".to_owned(),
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
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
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
    // ann's list came with her own entry, and later entries as updates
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
