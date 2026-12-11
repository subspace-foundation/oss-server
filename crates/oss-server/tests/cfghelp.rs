//! `cfghelp` (ASSS `core/cfghelp.c`) and `?help section:key` (ASSS
//! `core/help.c`).

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::s2c;
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::cfghelp::CfgHelp;
use oss_server::modules::core as core_mod;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
}

impl H {
    fn new() -> Self {
        let src = MemSource::new([
            ("conf/global.conf", ""),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
            ),
            ("conf/groupdef.conf", "[default]\ncmd_help = 1\n"),
            ("conf/staff.conf", ""),
            ("arenas/(default)/arena.conf", ""),
        ]);
        let mut zone = ServerBuilder::with_source(src).build_zone().expect("zone");
        zone.res.insert(oss_server::prng::Prng::new(1));
        oss_server::module::load(&mut zone, "cfghelp").expect("load");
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
        self.lo.collect(&mut self.zone);
    }

    fn take(&mut self, p: PlayerId) -> Vec<Vec<u8>> {
        self.lo.take(p).into_iter().map(|(d, _)| d).collect()
    }

    fn player(&mut self, name: &str) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let login = Login {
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
        };
        let mut buf = Vec::new();
        login.encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        buf.clear();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(10);
        p
    }

    /// Types `text` in public chat and returns the replies.
    fn cmd(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        self.take(p);
        let mut buf = Vec::new();
        c2s::C2SChat(s2c::ChatBody {
            kind: oss_proto::common::chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(p, &buf);
        self.take(p)
            .iter()
            .filter(|d| d[0] == s2c::kind::CHAT)
            .map(|c| {
                String::from_utf8_lossy(&s2c::S2CChat::decode(c).expect("chat").0.text).into_owned()
            })
            .collect()
    }
}

fn lines(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn sections_and_keys() {
    let mut h = H::new();
    let a = h.player("alpha");
    let ch = h.zone.iface::<dyn CfgHelp>().expect("cfghelp");

    // ?help : lists the sections, wrapped
    let r = h.cmd(a, "?help :");
    assert_eq!(r[0], "Known config file sections:");
    assert!(r[1..].iter().all(|l| l.len() <= 80));
    assert_eq!(r[1..].join(" "), ch.all_section_names());
    assert!(r[1].starts_with("All, Arenas, Billing, "));

    // ?help bullet: lists its keys; the section is echoed as typed
    assert_eq!(
        h.cmd(a, "?help bullet:"),
        lines(&[
            "Known keys in section bullet:",
            "BulletAliveTime, BulletDamageLevel, BulletDamageUpgrade, ExactDamage",
        ])
    );
    assert_eq!(
        h.cmd(a, "?help Nonsense:"),
        lines(&["I don't know anything about section Nonsense."])
    );
    assert_eq!(
        h.cmd(a, "?help Nonsense:Key"),
        lines(&["I don't know anything about section Nonsense."])
    );
    assert_eq!(
        h.cmd(a, "?help Bullet:Nonsense"),
        lines(&["I don't know anything about key Nonsense."])
    );
}

#[test]
fn a_setting() {
    let mut h = H::new();
    let a = h.player("alpha");
    // an arena integer with no range, module or default
    assert_eq!(
        h.cmd(a, "?help bullet:bulletdamagelevel"),
        lines(&[
            "Help on setting Bullet:BulletDamageLevel",
            "  Location: Arena",
            "  Type: Integer",
            "Maximum amount of damage that a L1 bullet will cause",
        ])
    );
    // a global one with a default; a leading ? or * is dropped
    assert_eq!(
        h.cmd(a, "?help ?Billing:Port"),
        lines(&[
            "Help on setting Billing:Port",
            "  Location: Global",
            "  Type: Integer",
            "  Default: 1850",
            "The port to connect to on the user database server.",
        ])
    );
    // one with every line, its text wrapped at 80
    assert_eq!(
        h.cmd(a, "?help Legalship:Freq0Mask"),
        lines(&[
            "Help on setting Legalship:Freq0Mask",
            "  Requires module: enf_legalship",
            "  Location: Arena",
            "  Type: Integer",
            "  Range: 0-255",
            "  Default: 255",
            "The ship mask allowed on freq 0. Ships must also be allowed on the arena mask.",
            "You can define a mask for any freq (FreqXMask).",
        ])
    );
    // command help is as before
    let r = h.cmd(a, "?help help");
    assert_eq!(r[0], "Help on '?help':");
    assert!(r.iter().any(|l| l.contains("<setting name (section:key)>")));
}

#[test]
fn without_cfghelp() {
    let mut h = H::new();
    oss_server::module::unload(&mut h.zone, "cfghelp").expect("unload");
    let a = h.player("alpha");
    for t in ["?help :", "?help Bullet:", "?help Bullet:BulletDamageLevel"] {
        assert_eq!(
            h.cmd(a, t),
            lines(&["Config file settings help isn't loaded."]),
            "{t}"
        );
    }
    assert_eq!(h.cmd(a, "?help go")[0], "Help on '?go':");
}
