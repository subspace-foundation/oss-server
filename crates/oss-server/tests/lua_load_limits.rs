//! `lua::host`: a zone loads a module under its own load limits
//! (`lua::engine::zone_limits`), oss-server#600.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::lua::engine::hold_calls_to;
use oss_server::lua::host::{ModuleState, module_state};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// A main chunk well past the 256 interrupts where the sandbox first checks
/// the wall clock.
const HEAVY: &str = "local s = 0 for i = 1, 5000 do s = s + i end\n";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("oss-lua-limits-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 6] = [
        ("conf/global.conf", b"[Chat]\nMessageReliable = 1\n"),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\n"),
        ("conf/staff.conf", b""),
        ("arenas/(default)/arena.conf", b"[Lua]\nModules = heavy\n"),
        ("lua/heavy/main.lua", HEAVY.as_bytes()),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

struct H {
    zone: Zone,
    t: u64,
}

impl H {
    fn new(dir: &TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        Self { zone, t: 0 }
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
        }
    }

    /// A player logs in and enters the default arena, which starts its
    /// modules.
    fn join(&mut self, name: &str) -> PlayerId {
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
        let mut buf = Vec::new();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        p
    }
}

/// Puts back the held call backstop when the test ends, passed or not.
struct Release(Option<Duration>);

impl Drop for Release {
    fn drop(&mut self) {
        hold_calls_to(self.0);
    }
}

/// With calls held to no time at all, the zone's load of a main chunk past
/// the sandbox's first wall-clock check only succeeds under the zone's
/// load backstop, however fast the machine is.
#[test]
fn the_zone_loads_a_module_with_its_load_backstop() {
    let _release = Release(hold_calls_to(Some(Duration::ZERO)));
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot");
    let arena = h
        .zone
        .players
        .get(p)
        .and_then(|pl| pl.arena)
        .expect("in an arena");
    assert_eq!(
        module_state(&h.zone, arena, "heavy"),
        Some(ModuleState {
            running: true,
            last_error: None
        })
    );
}
