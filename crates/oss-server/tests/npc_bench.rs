//! Local, simulated 100 Hz load test. See docs/benchmarks/npc.md.
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::ext::{Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::position::{C2SPosition, S2CWeapon, weapon_type};
use oss_proto::{s2c, wire::FixedStr};
use oss_server::lua::hud;
use oss_server::modules::{DEFAULT_MODULES, core as core_mod, npc, pack_archive};
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, time::Instant};

const HZ: usize = 100;
const WARMUP: usize = 15;
const SECONDS: usize = 120;
const RUNS: usize = 3;
// The maintainer's sizing (2026-12-18, #428): NPC arenas are sized for
// about 5-10 players, so the benchmark runs 10 (five granted, five classic).
const BOTS: usize = 10;
// Per-player payload bytes per second, either group, at p50 and in the
// worst second: the 10-player reference run's totals rounded up to the
// next 5 KB/s (docs/benchmarks/npc.md). The bytes do not depend on the
// machine, so these are asserted; the tick times are only reported.
const TOTAL_P50_MAX: i64 = 20_000;
const TOTAL_WORST_MAX: i64 = 20_000;
const HUD: &str = "bench.scope";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    hash: [u8; 32],
    _dir: TempDir,
}

impl H {
    fn new(loaded: bool) -> Self {
        let root = std::env::temp_dir().join(format!("npc-bench-{}-{loaded}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dir = TempDir(root);
        let write = |path: &str, data: &[u8]| {
            let file = dir.0.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, data).unwrap();
        };
        let archive = pack_archive::build_archive(HUD, "1.0.0", "game_hud = \"0.3.0\"", &[]);
        write(&format!("packs/{HUD}-1.0.0.zip"), &archive);
        write(
            "conf/global.conf",
            format!("[Packs]\nOptional = {HUD} 1.0.0\n").as_bytes(),
        );
        write(
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        );
        write("conf/groupdef.conf", b"[default]\n");
        write("conf/staff.conf", b"");
        write("maps/bench.lvl", &oss_formats::Level::default().to_bytes());
        let arena = include_str!("fixtures/npc-bench/arena.conf");
        let arena = if loaded {
            let path = "packs/bench.npcs/server/npcs";
            for entry in fs::read_dir(PathBuf::from("tests/fixtures/npc-bench").join(path)).unwrap()
            {
                let file = entry.unwrap();
                write(
                    &format!("{path}/{}", file.file_name().to_str().unwrap()),
                    &fs::read(file.path()).unwrap(),
                );
            }
            arena
        } else {
            arena.split_once("Packs =").unwrap().0
        };
        write("arenas/(default)/arena.conf", arena.as_bytes());
        let mut modules = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua", "shipvisual", "fake", "npc"]);
        let zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .unwrap();
        Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            hash: Sha256::digest(archive).into(),
            _dir: dir,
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

    /// Logs in (offering `ship_visual` when `granted`) and enters the public
    /// arena in `ship`.
    fn join(&mut self, name: &str, ship: u8, granted: bool) -> PlayerId {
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
        self.send(p, &buf);
        self.tick(10);
        if granted {
            let f = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities {
                    ship_visual: true,
                    ..Capabilities::default()
                },
                packs: vec![PackEntry {
                    id: HUD.into(),
                    version: [1, 0, 0],
                    sha256: self.hash,
                }],
            }));
            self.send(p, &f.encode(Via::DATAGRAM).expect("encode"));
            self.tick(2);
        }
        let mut buf = Vec::new();
        GoArena {
            ship,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            arena: FixedStr::new(b""),
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(p, &buf);
        self.tick(20);
        assert_eq!(hud::npc_pack(&self.zone, p).is_some(), granted);
        p
    }
}

type Bytes = [u64; 6];

fn kind(data: &[u8]) -> usize {
    match data[0] {
        s2c::kind::POSITION => 0,
        s2c::kind::WEAPON => 1,
        _ => match Frame::decode(data, Via::DATAGRAM).map(|f| f.message) {
            Ok(Message::ShipVisual(_)) => 2,
            Ok(Message::Data(b)) if hud::decode(&b).is_ok() => 3,
            _ => 4,
        },
    }
}

#[derive(Default)]
struct Samples {
    nanos: Vec<u64>,
    bytes: [Vec<Bytes>; 2],
    emits: Vec<u64>,
    /// Per tick, from the arena's `npc::world::timings` (#430): the npc
    /// tick (`tick_ns`) plus the hit tracking of the shots in that tick's
    /// packets (`track_ns` while they are handled; the tap's own step is
    /// already inside `tick_ns`).
    npc_ns: Vec<u64>,
    /// Per tick, all hit tracking (`track_ns`): the shots and the tap's step.
    track_ns: Vec<u64>,
    /// The largest per-tick `tick_ns` over the run: 0 where the arena has
    /// no pack, so no world.
    empty_npc_ns: u64,
}

fn run(loaded: bool, warm: usize, seconds: usize) -> Samples {
    let mut h = H::new(loaded);
    let bots: Vec<_> = (0..BOTS)
        .map(|i| h.join(&format!("Pilot{i}"), 0, i % 2 == 0))
        .collect();
    let [arena] = h.zone.arenas.ids()[..] else {
        panic!("expected one arena")
    };
    for &p in &bots {
        h.lo.take(p);
    }
    let mut samples = Samples::default();
    let mut history = vec![[Bytes::default(); BOTS]; HZ];
    let mut totals = [Bytes::default(); BOTS];
    let mut energy = [1000i16; BOTS];
    let mut hits = 0;
    let mut projectiles = [0; HZ];
    for t in 0..(warm + seconds) * HZ {
        let mut packets = Vec::new();
        for (i, &p) in bots.iter().enumerate() {
            if (t + i) % 10 != 0 {
                continue;
            }
            let phase = ((t + i * 10) % 200) as i16;
            let mut pos = C2SPosition {
                x: 8000 + (i % 10) as i16 * 40,
                y: 8300 + (phase - 100).abs(),
                y_speed: if phase < 100 { -1000 } else { 1000 },
                time: h.t as u32,
                energy: energy[i],
                ..Default::default()
            };
            if (t + i) % 20 == 0 {
                pos.weapon.set_kind(weapon_type::BULLET);
            }
            let mut buf = Vec::new();
            pos.encode(&mut buf);
            packets.push((p, buf));
            energy[i] = (energy[i] + 20).min(1000);
        }
        let before = npc::world::timings(&h.zone, arena);
        let start = Instant::now();
        for (p, buf) in packets {
            h.zone.handle_packet(p, &buf);
        }
        let handled = npc::world::timings(&h.zone, arena);
        h.t += 1;
        h.zone.set_now(Ticks(h.t));
        oss_server::timers::run_due(&mut h.zone);
        let ns = start.elapsed().as_nanos() as u64;
        let after = npc::world::timings(&h.zone, arena);
        assert!(
            after.ticks - before.ticks <= 1,
            "one npc tick per server tick"
        );
        let npc_ns = (after.tick_ns - before.tick_ns) + (handled.track_ns - before.track_ns);
        if !loaded {
            assert_eq!(
                after,
                npc::world::Timings::default(),
                "no pack, no npc time"
            );
            samples.empty_npc_ns = samples.empty_npc_ns.max(after.tick_ns - before.tick_ns);
        }
        assert_eq!(npc::has_world(&h.zone, arena), loaded);
        assert_eq!(npc::tap_registered(&h.zone), loaded);
        h.lo.collect(&mut h.zone);
        if loaded {
            let count = npc::with(&h.zone, |n| n.arenas[&arena].emits.projectiles).unwrap();
            if t + 1 >= (warm + 1) * HZ {
                samples.emits.push(count - projectiles[t % HZ]);
            }
            projectiles[t % HZ] = count;
        }
        if t >= warm * HZ {
            samples.nanos.push(ns);
            if loaded {
                samples.npc_ns.push(npc_ns);
                samples.track_ns.push(after.track_ns - before.track_ns);
            }
        }
        let slot = t % HZ;

        for (i, &p) in bots.iter().enumerate() {
            let mut bytes = Bytes::default();
            for (data, _) in h.lo.take(p) {
                // Script a hit for a southbound NPC bullet in this flight lane.
                if data[0] == s2c::kind::WEAPON {
                    let w = S2CWeapon::decode(&data).unwrap();
                    if w.weapon.kind() == weapon_type::BULLET
                        && w.rotation == 20
                        && w.y <= 8160
                        && w.x == 8000 + (i % 10) as i16 * 40
                    {
                        energy[i] = energy[i].saturating_sub(200).max(1);
                        hits += 1;
                    }
                }
                bytes[kind(&data)] += data.len() as u64;
                bytes[5] += data.len() as u64;
            }
            if !loaded || t < warm * HZ {
                continue;
            }
            for (k, &value) in bytes.iter().enumerate() {
                totals[i][k] = totals[i][k] + value - history[slot][i][k];
            }
            history[slot][i] = bytes;
            if t + 1 >= (warm + 1) * HZ {
                samples.bytes[i % 2].push(totals[i]);
            }
        }
    }
    if loaded {
        assert!(hits > 0);
        npc::with(&h.zone, |n| {
            let st = &n.arenas[&arena];
            assert_eq!(st.alive(), 50);
            assert_eq!(st.fake_count(), 54);
            assert!(st.tap.is_some() && !st.damage.is_empty());
        })
        .unwrap();
    }
    samples
}

#[test]
fn smoke() {
    let base = run(false, 0, 2);
    assert_eq!(base.empty_npc_ns, 0);
    assert!(base.npc_ns.is_empty() && base.track_ns.is_empty());
    let s = run(true, 1, 2);
    assert_eq!(s.npc_ns.len(), 2 * HZ);
    assert!(
        s.npc_ns.iter().all(|&ns| ns > 0),
        "every loaded tick steps the world"
    );
    assert!(
        s.track_ns.iter().any(|&ns| ns > 0),
        "the players' shots are tracked"
    );
    assert!(s.emits.contains(&160), "{:?}", s.emits);
    assert!(s.bytes[0].iter().any(|b| b[3] > 0));
    assert!(s.bytes[1].iter().all(|b| b[2] + b[3] == 0));
}

fn quantile(values: &[u64], percent: usize) -> u64 {
    values[(values.len() * percent).div_ceil(100) - 1]
}

/// Prints every measure with its verdict, and returns the byte measures
/// over their targets.
fn report(rows: &[Vec<i64>]) -> Vec<String> {
    println!("measure | median run | worst run | target (worst)");
    let mut column = 0;
    let mut over = Vec::new();
    let mut show = |name: &str, range: Option<std::ops::RangeInclusive<i64>>| {
        let mut v: Vec<_> = rows.iter().map(|r| r[column]).collect();
        column += 1;
        v.sort_unstable();
        let worst = if name.ends_with(" min") {
            v[0]
        } else {
            v[RUNS - 1]
        };
        let result = match range {
            None => "-",
            Some(r) if v.iter().all(|x| r.contains(x)) => "PASS",
            _ => {
                if name.contains(" B/s ") || name.starts_with("empty ") {
                    over.push(format!("{name}: {worst}"));
                }
                "FAIL"
            }
        };
        println!("{name} | {} | {worst} | {result}", v[RUNS / 2]);
    };
    for label in ["baseline", "loaded", "paired difference"] {
        for p in ["p50", "p99", "max"] {
            show(
                &format!("{label} ns {p}"),
                (p == "max" && label != "paired difference").then_some(0..=4_999_999),
            );
        }
    }
    for group in ["granted", "classic"] {
        for kind in [
            "position",
            "weapon",
            "SHIP_VISUAL",
            "game-hud",
            "other",
            "total",
        ] {
            for p in ["p50", "max"] {
                let target = if p == "max" {
                    0..=TOTAL_WORST_MAX
                } else {
                    0..=TOTAL_P50_MAX
                };
                show(
                    &format!("{group} {kind} B/s {p}"),
                    (kind == "total").then_some(target),
                );
            }
        }
    }
    show("projectiles/s max", Some(0..=160));
    show("projectiles/s min", Some(160..=160));
    for (label, p99) in [("npc + tracking", 500_000), ("tracking", 300_000)] {
        for p in ["p50", "p99", "max"] {
            show(&format!("{label} ns {p}"), (p == "p99").then_some(0..=p99));
        }
    }
    show("empty npc tick ns max", Some(0..=0));
    println!("no pack | no world or tap | PASS");
    over
}

#[test]
#[ignore = "three paired 120 s runs"]
fn npc_load() {
    let mut rows = Vec::new();
    for _ in 0..RUNS {
        let mut base = run(false, WARMUP, SECONDS);
        let mut loaded = run(true, WARMUP, SECONDS);
        base.nanos.sort_unstable();
        loaded.nanos.sort_unstable();
        let times = |s: &Samples| [50, 99, 100].map(|p| quantile(&s.nanos, p) as i64);
        let a = times(&base);
        let b = times(&loaded);
        let mut row = a.to_vec();
        row.extend(b);
        row.extend(b.iter().zip(a).map(|(b, a)| b - a));
        for group in loaded.bytes {
            for k in 0..6 {
                let mut values: Vec<_> = group.iter().map(|b| b[k]).collect();
                values.sort_unstable();
                row.extend([quantile(&values, 50) as i64, quantile(&values, 100) as i64]);
            }
        }
        row.push(*loaded.emits.iter().max().unwrap() as i64);
        row.push(*loaded.emits.iter().min().unwrap() as i64);
        for mut v in [loaded.npc_ns, loaded.track_ns] {
            v.sort_unstable();
            row.extend([50, 99, 100].map(|p| quantile(&v, p) as i64));
        }
        row.push(base.empty_npc_ns as i64);
        rows.push(row);
    }
    let over = report(&rows);
    assert!(
        over.is_empty(),
        "per-player bytes over their targets, or npc time with no pack (docs/benchmarks/npc.md): {over:?}"
    );
}
