//! Spaces around a login name are not part of it: `Nova `, `Nova  ` and
//! ` Nova` all log in as `Nova`, so nobody can pose as another player with a
//! name that only differs by a space no one sees. SubspaceServer's
//! `CleanupPlayerName` trims the same way.

use oss_proto::Packet;
use oss_proto::c2s::{self, Login};
use oss_proto::s2c::{self, LoginResponse};
use oss_proto::wire::FixedStr;

use oss_server::config::MemSource;
use oss_server::modules::core::{self as core_mod, auth_code};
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
    /// An open zone: any name, any password.
    fn new() -> Self {
        let src = MemSource::new([
            (
                "conf/global.conf",
                "[Chat]\nMessageReliable = 1\n".to_owned(),
            ),
            (
                "conf/passwd.conf",
                "[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n[Users]\n".to_owned(),
            ),
            ("conf/groupdef.conf", "[default]\ncmd_go = 1\n".to_owned()),
            ("conf/staff.conf", "[(global)]\n".to_owned()),
            ("arenas/(default)/arena.conf", String::new()),
        ]);
        Self {
            zone: ServerBuilder::with_source(src).build_zone().expect("zone"),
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

    /// Logs `name` in; returns the player and the login result code.
    fn login(&mut self, name: &str) -> (PlayerId, u8) {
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
        let code = self
            .lo
            .take(p)
            .iter()
            .find(|(d, _)| d[0] == s2c::kind::LOGIN_RESPONSE)
            .map(|(d, _)| LoginResponse::decode(d).expect("login response").code)
            .expect("no login response");
        (p, code)
    }

    fn name(&self, p: PlayerId) -> Option<String> {
        self.zone.players.get(p).map(|p| p.name.clone())
    }

    /// Whether `p` is still on (a duplicate login kicks the older one).
    fn on(&self, p: PlayerId) -> bool {
        self.zone.players.get(p).is_some_and(|p| p.name == "Nova")
    }
}

#[test]
fn spaces_around_a_name_are_trimmed() {
    for typed in ["Nova", "Nova ", "Nova  ", " Nova", "  Nova  "] {
        let mut h = H::new();
        let (p, code) = h.login(typed);
        assert!(auth_code::is_ok(code), "{typed:?} logs in");
        assert_eq!(h.name(p).as_deref(), Some("Nova"), "{typed:?} is Nova");
    }
}

#[test]
fn a_trailing_space_is_the_same_player() {
    for typed in ["Nova ", "Nova  ", " Nova"] {
        let mut h = H::new();
        let (first, _) = h.login("Nova");
        let (second, code) = h.login(typed);
        assert!(auth_code::is_ok(code), "{typed:?} logs in");
        assert_eq!(h.name(second).as_deref(), Some("Nova"));
        // the same name: the older login is kicked, as for any duplicate
        h.tick(200);
        assert!(
            !h.on(first),
            "{typed:?} replaced the first Nova rather than joining beside it"
        );
        assert!(h.on(second));
    }
}

#[test]
fn a_name_of_only_spaces_is_refused() {
    let mut h = H::new();
    assert_eq!(h.login("   ").1, auth_code::BAD_NAME);
}
