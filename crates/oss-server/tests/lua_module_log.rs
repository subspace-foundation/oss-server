//! `lua::host::module_log`: the lines a module wrote and its errors, for
//! zone-link's `feature_log`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::wire::FixedStr;
use oss_server::lua::host::{LOG_LINES, LOG_TEXT, LogLevel, module_log};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

/// 100 lines at load, then on each entry 60 more, one too long; once 177
/// have been printed, entering fails (and a failed call's prints go).
const TALK: &str = "for i = 1, 100 do print('line ' .. i) end\n\
local n = 0\n\
on('player.enter', function()\n\
  if n >= 177 then error('entry went wrong') end\n\
  for i = 1, 59 do n = n + 1; print('entry ' .. n) end\n\
  local long = ''\n\
  for i = 1, 400 do long = long .. 'x' end\n\
  print(long)\n\
end)\n";
const TALK_TOML: &str = "id = \"talk\"\nname = \"Talk\"\nversion = \"1.0.0\"\napi = \"0.4.0\"\n\n\
[[setting]]\nkey = \"Count\"\ntype = \"int\"\nlabel = \"Count\"\ndefault = 3\nmin = 1\nmax = 9\n";
const BROKEN: &str = "print('before')\nerror('no config for this arena')\n";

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
    let dir = std::env::temp_dir().join(format!("oss-lua-log-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: [(&str, &[u8]); 8] = [
        ("conf/global.conf", b"[Chat]\nMessageReliable = 1\n"),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        ("conf/groupdef.conf", b"[default]\n"),
        ("conf/staff.conf", b""),
        (
            "arenas/(default)/arena.conf",
            b"[Lua]\nModules = talk broken\n[talk]\nCount = lots\n",
        ),
        ("lua/talk/main.lua", TALK.as_bytes()),
        ("lua/talk/module.toml", TALK_TOML.as_bytes()),
        ("lua/broken/main.lua", BROKEN.as_bytes()),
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

#[test]
fn module_log_keeps_the_last_lines_with_their_level() {
    let dir = temp_zone();
    let mut h = H::new(&dir);
    let p = h.join("alpha-pilot");
    let arena = h
        .zone
        .players
        .get(p)
        .and_then(|pl| pl.arena)
        .expect("in an arena");

    // prints have a budget over time: spread the entries out
    for name in ["bravo-pilot", "charlie-pilot", "delta-pilot", "echo-pilot"] {
        h.tick(200);
        h.join(name);
    }
    let log = module_log(&h.zone, arena, "talk");
    assert_eq!(log.len(), LOG_LINES, "the oldest went");
    assert!(!log.iter().any(|l| l.text == "line 1"), "{:?}", &log[..3]);
    assert!(log.iter().all(|l| l.text.chars().count() <= LOG_TEXT));
    let long = log
        .iter()
        .find(|l| l.text.starts_with("xxx"))
        .expect("the long line");
    assert_eq!(long.text.chars().count(), LOG_TEXT, "cut to the limit");
    let warn: Vec<_> = log.iter().filter(|l| l.level == LogLevel::Warn).collect();
    assert_eq!(warn.len(), 1, "{log:?}");
    assert!(warn[0].text.contains("Count"), "{warn:?}");
    let last = log.last().expect("a line");
    assert_eq!(last.level, LogLevel::Error);
    assert!(last.text.contains("handler failed"), "{last:?}");
    assert!(
        log.iter()
            .filter(|l| l.level == LogLevel::Info)
            .all(|l| ["line ", "entry ", "xxx"]
                .iter()
                .any(|p| l.text.starts_with(p))),
        "{log:?}"
    );

    // a load error comes after what the chunk printed first
    let broken = module_log(&h.zone, arena, "broken");
    assert_eq!(broken.len(), 2, "{broken:?}");
    assert_eq!(
        (broken[0].level, broken[0].text.as_str()),
        (LogLevel::Info, "before")
    );
    assert_eq!(broken[1].level, LogLevel::Error);
    assert!(
        broken[1].text.contains("no config for this arena"),
        "{broken:?}"
    );

    assert!(module_log(&h.zone, arena, "missing").is_empty());
    assert_eq!(LogLevel::Warn.as_str(), "warn");
}
