//! Game-logic load harness: how much of one core the zone itself (every
//! module of the bundled default zone, without the network transport) needs
//! for N players in one arena.
//!
//! Companion to oss-core's transport harness (`oss-net/examples/soak.rs`):
//! that one measures the transport with a stand-in relay; this one feeds
//! decoded game packets straight into the real zone and drains what it
//! sends, so the two figures add up to the whole server. See
//! `docs/performance.md`.
//!
//! ```sh
//! cargo run --release -p oss-server --example soak -- --peers 500 --seconds 60
//! ```
//!
//! `--pos-ext` has players offer `positions_ext` in an extension `CAPS`, so
//! the zone relays their positions as `POS_EXT` frames, encoded by the real
//! codec; `--compare` runs the original packets, batched positions and
//! `POS_EXT` one after the other.
//!
//! `--position-rate D` has players offer `position_rate` with delay `D`;
//! those the zone grants it send a position every granted delay instead of
//! every `--position-ms`, and the zone thins their extra updates for everyone
//! else. `--compare-rate` runs without it and then with it, and prints the
//! zone's CPU and packets per second side by side. `--compare` with
//! `--position-rate` adds a fourth run, `POS_EXT` and `position_rate`
//! together.
//!
//! `--position-age` records how old each player's view of the others is:
//! for every recipient and every sender on its screen, the time between the
//! updates it receives (see `docs/performance.md`).

// The heap tracker is a global allocator wrapper, which needs `unsafe`; it only
// forwards to `System` and updates counters. Same shape as oss-core's harness,
// so the two sets of figures mean the same thing.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, Via};
use oss_proto::position::{C2SPosition, WeaponInfo, weapon_type};
use oss_proto::s2c::{self, ChatBody};
use oss_proto::wire::FixedStr;

use oss_server::modules::core as core_mod;
use oss_server::modules::extension::{PositionRate, PositionRateRecipients};
use oss_server::player::{ClientKind, PlayerId, PlayerStatus};
use oss_server::prng::Prng;
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

// ---- heap tracking --------------------------------------------------------------
//
// Only allocations made while the zone is running are counted: the simulated
// clients and the harness's own bookkeeping happen with the flag clear, so
// what comes out is the game logic's own allocation traffic.

thread_local! {
    static IN_ZONE: Cell<bool> = const { Cell::new(false) };
}
static ZONE_ALLOCS: AtomicU64 = AtomicU64::new(0);
static ZONE_LIVE: AtomicI64 = AtomicI64::new(0);

fn in_zone() -> bool {
    IN_ZONE.try_with(Cell::get).unwrap_or(false)
}

fn account(delta: i64, is_alloc: bool) {
    if in_zone() {
        ZONE_LIVE.fetch_add(delta, Ordering::Relaxed);
        if is_alloc {
            ZONE_ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Tracking;

unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        account(layout.size() as i64, true);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        account(-(layout.size() as i64), false);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        account(new_size as i64 - layout.size() as i64, true);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Tracking = Tracking;

/// Runs zone work with its heap use attributed to the zone.
fn zone_heap<T>(f: impl FnOnce() -> T) -> T {
    IN_ZONE.with(|c| c.set(true));
    let r = f();
    IN_ZONE.with(|c| c.set(false));
    r
}

const HELP: &str = "\
Game-logic load harness for oss-server (no network transport).

  --peers N            players in the arena (default 500)
  --seconds S          measured period in simulated seconds (default 60)
  --warmup S           unmeasured warm-up after everyone joined (default 5)
  --position-ms MS     each player sends a position this often (default 100)
  --weapon-every N     every Nth position carries a bullet (default 5; 0 = none)
  --chat-interval MS   each player sends a public chat this often (default 60000)
  --death-interval MS  each player dies this often (default 30000)
  --churn-ms MS        one player leaves and a new one joins this often (default 1000)
  --spread PX          players move within a square this wide (default 16384)
  --max-playing N      raise General:MaxPlaying for the arena (default: the
                       zone's own value, which is ASSS's default of 100)
  --seed N             random seed (default 1)
  --batch-positions    every player advertises batched positions (S2C 0x39/0x3A)
  --pos-ext            players offer positions_ext and get POS_EXT frames
  --pos-ext-share PCT  with --pos-ext, the share of players that offer it
                       (default 100); the rest stay classic
  --position-rate D    players offer position_rate with a delay of D ticks;
                       granted ones send that often (the zone grants at least
                       Extensions:PositionDelay, default 5)
  --position-rate-recipients N
                       Extensions:PositionRateRecipients for the run: at most
                       N fast recipients per not-due update (0 = no cap;
                       default: the zone's, 32)
  --position-rate-share PCT
                       with --position-rate, the share of players that offer
                       it (default 100); the rest stay classic
  --compare-rate       run twice: without and with --position-rate (default
                       2 if not given), and compare CPU and packets per second
  --compare            run three times: original packets, --batch-positions
                       and --pos-ext, and compare the position traffic
                       (--max-cpu applies to every run); with --position-rate,
                       a fourth run has --pos-ext and --position-rate together
  --position-age       record the age of each recipient's view of the players
                       on its screen (slower; the zone's figures are unchanged)
  --json               print one JSON line instead of the table (one per run)
  --max-cpu PCT        exit with status 1 if the zone needs more than PCT % of a core";

#[derive(Debug, Clone)]
struct Opts {
    peers: usize,
    seconds: u64,
    warmup: u64,
    position_ms: u64,
    weapon_every: u64,
    chat_interval_ms: u64,
    death_interval_ms: u64,
    churn_ms: u64,
    spread: i32,
    seed: u64,
    json: bool,
    max_cpu: Option<f64>,
    max_playing: Option<i32>,
    batch_positions: bool,
    pos_ext: bool,
    pos_ext_share: u32,
    compare: bool,
    position_rate: Option<u8>,
    position_rate_share: u32,
    position_rate_recipients: Option<u16>,
    compare_rate: bool,
    position_age: bool,
}

fn parse() -> Result<Opts, String> {
    let mut o = Opts {
        peers: 500,
        seconds: 60,
        warmup: 5,
        position_ms: 100,
        weapon_every: 5,
        chat_interval_ms: 60_000,
        death_interval_ms: 30_000,
        churn_ms: 1000,
        spread: 16384,
        seed: 1,
        json: false,
        max_cpu: None,
        max_playing: None,
        batch_positions: false,
        pos_ext: false,
        pos_ext_share: 100,
        compare: false,
        position_rate: None,
        position_rate_share: 100,
        position_rate_recipients: None,
        compare_rate: false,
        position_age: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().ok_or(format!("{a} needs a value"));
        let num = |s: String| s.parse::<u64>().map_err(|e| format!("{s}: {e}"));
        match a.as_str() {
            "--peers" => o.peers = num(val()?)? as usize,
            "--seconds" => o.seconds = num(val()?)?,
            "--warmup" => o.warmup = num(val()?)?,
            "--position-ms" => o.position_ms = num(val()?)?.max(10),
            "--weapon-every" => o.weapon_every = num(val()?)?,
            "--chat-interval" => o.chat_interval_ms = num(val()?)?,
            "--death-interval" => o.death_interval_ms = num(val()?)?,
            "--churn-ms" => o.churn_ms = num(val()?)?,
            "--spread" => o.spread = num(val()?)?.clamp(16, 16384) as i32,
            "--seed" => o.seed = num(val()?)?,
            "--json" => o.json = true,
            "--batch-positions" => o.batch_positions = true,
            "--pos-ext" => o.pos_ext = true,
            "--pos-ext-share" => o.pos_ext_share = num(val()?)?.min(100) as u32,
            "--compare" => o.compare = true,
            "--position-rate" => o.position_rate = Some(num(val()?)?.clamp(1, 100) as u8),
            "--position-rate-share" => o.position_rate_share = num(val()?)?.min(100) as u32,
            "--compare-rate" => o.compare_rate = true,
            "--position-rate-recipients" => {
                o.position_rate_recipients = Some(num(val()?)?.min(u64::from(u16::MAX)) as u16);
            }
            "--position-age" => o.position_age = true,
            "--max-cpu" => {
                let v = val()?;
                o.max_cpu = Some(v.parse().map_err(|e| format!("{v}: {e}"))?);
            }
            "--max-playing" => o.max_playing = Some(num(val()?)? as i32),
            "-h" | "--help" => return Err(HELP.into()),
            other => return Err(format!("unknown option {other}\n\n{HELP}")),
        }
    }
    Ok(o)
}

struct Sim {
    pid: PlayerId,
    x: i32,
    y: i32,
    vx: i32,
    vy: i32,
    sent: u64,
    /// tick offsets so players don't all act on the same tick
    phase: u64,
    /// ticks between positions when the zone granted `position_rate`
    every: Option<u64>,
}

#[derive(Default)]
struct Totals {
    zone_ns: u64,
    zone_allocs: u64,
    zone_heap: i64,
    packets_in: u64,
    packets_out: u64,
    bytes_out: u64,
    /// position packets out: S2C 0x28/0x05, and 0x39/0x3A
    unbatched_out: u64,
    batched_out: u64,
    /// `POS_EXT` frames out, and the records in them
    posext_out: u64,
    posext_records: u64,
    posext_bytes: u64,
    position_bytes_out: u64,
    ticks: u64,
    tick_max_ns: u64,
    slow_ticks: u64,
}

/// What `--position-age` records: for each (recipient, sender) pair in view
/// of each other, the ticks between the position updates the recipient
/// receives from that sender.
///
/// "In view" is the relay's own test for a recipient's screen with the
/// 1024x768 the simulated players ask for: closer than width + height, 1,792
/// pixels (`modules::game`). A gap counts only when the pair was in view at
/// both ends of it, so an update that brought a sender back from radar range
/// does not count the time it was out of view. The positions are the ones the
/// harness last sent, which is what the zone holds for each player. The
/// harness has no network, so a recipient's view of a sender is as old as the
/// sender's last update to it: the age of a position is the gap since it was
/// sent, and its average over time is (sum of gap squared) / (2 sum of gap).
#[derive(Default)]
struct Ages {
    /// each player's last position sent, by player id
    at: std::collections::HashMap<u16, (i32, i32)>,
    /// (recipient << 16 | sender) -> tick of the last update and whether the
    /// pair was in view then
    last: std::collections::HashMap<u32, (u64, bool)>,
    gaps: u64,
    sum: u64,
    sum_sq: u64,
    /// gaps by length in ticks; the last bucket holds every longer gap
    hist: Vec<u64>,
    /// the senders found in one outgoing packet
    senders: Vec<u16>,
}

/// Gaps of this many ticks and more share the histogram's last bucket.
const AGE_BUCKETS: usize = 201;

/// Closer than this (pixels) is on the screen of a 1024x768 recipient.
const VIEW_PX: i64 = 1024 + 768;

impl Ages {
    fn in_view(&self, a: u16, b: u16) -> bool {
        match (self.at.get(&a), self.at.get(&b)) {
            (Some(&(ax, ay)), Some(&(bx, by))) => {
                let (dx, dy) = (i64::from(ax - bx), i64::from(ay - by));
                dx * dx + dy * dy < VIEW_PX * VIEW_PX
            }
            _ => false,
        }
    }

    /// Records the position updates in one outgoing packet to `to` at tick `t`.
    fn packet(&mut self, to: u16, d: &[u8], t: u64) {
        use oss_proto::Packet as _;
        self.senders.clear();
        match d.first().copied() {
            Some(s2c::kind::POSITION) => {
                if let Ok(p) = oss_proto::position::S2CPosition::decode(d) {
                    self.senders.push(u16::from(p.player_id));
                }
            }
            Some(s2c::kind::WEAPON) => {
                if let Ok(p) = oss_proto::position::S2CWeapon::decode(d) {
                    self.senders.push(p.player_id);
                }
            }
            Some(s2c::kind::BATCHED_SMALL_POSITION) => {
                if let Ok(b) = s2c::BatchedSmallPositions::decode(d) {
                    self.senders
                        .extend(b.entries.iter().map(|e| u16::from(e.pid)));
                }
            }
            Some(s2c::kind::BATCHED_LARGE_POSITION) => {
                if let Ok(b) = s2c::BatchedLargePositions::decode(d) {
                    self.senders.extend(b.entries.iter().map(|e| e.pid));
                }
            }
            Some(ext::TYPE) if d.get(2) == Some(&ext::msg::POS_EXT) => {
                if let Some(body) = d.get(ext::HEADER_LEN..)
                    && let Ok(f) = ext::pos::PosExt::decode(body)
                {
                    self.senders.extend(f.records.iter().map(|r| r.pid));
                }
            }
            _ => return,
        }
        if self.hist.is_empty() {
            self.hist = vec![0; AGE_BUCKETS];
        }
        for k in 0..self.senders.len() {
            let from = self.senders[k];
            let seen = self.in_view(to, from);
            let key = u32::from(to) << 16 | u32::from(from);
            if let Some((then, was)) = self.last.insert(key, (t, seen))
                && was
                && seen
                && t > then
            {
                let gap = t - then;
                self.gaps += 1;
                self.sum += gap;
                self.sum_sq += gap * gap;
                self.hist[(gap as usize).min(AGE_BUCKETS - 1)] += 1;
            }
        }
    }

    /// (mean gap, time-averaged age, 95th-percentile gap), in milliseconds.
    fn summary(&self) -> Option<(f64, f64, f64)> {
        if self.gaps == 0 {
            return None;
        }
        let mean = self.sum as f64 / self.gaps as f64 * 10.0;
        let age = self.sum_sq as f64 / (2.0 * self.sum as f64) * 10.0;
        let want = self.gaps.div_ceil(20) * 19;
        let mut n = 0;
        let p95 = self
            .hist
            .iter()
            .position(|&c| {
                n += c;
                n >= want
            })
            .unwrap_or(AGE_BUCKETS - 1);
        Some((mean, age, p95 as f64 * 10.0))
    }
}

struct H {
    zone: Zone,
    rng: Prng,
    t: u64,
    measuring: bool,
    tot: Totals,
    buf: Vec<u8>,
    next_name: u32,
    features: u16,
    /// share of players (percent) that offer positions_ext; 0 = none
    pos_ext_share: u32,
    /// players that were sent `CAPS` offering `positions_ext`
    offered_pos_ext: usize,
    /// the `position_rate` delay offered, and the share (percent) that offer it
    rate_offer: Option<u8>,
    rate_share: u32,
    /// players that offered `position_rate`, and that were granted it
    offered_rate: usize,
    granted_rate: usize,
    /// with `--position-age`
    ages: Option<Ages>,
}

impl H {
    /// Runs `f` on the zone, timing it when measuring.
    fn timed(&mut self, f: impl FnOnce(&mut Zone)) {
        let zone = &mut self.zone;
        let start = Instant::now();
        zone_heap(|| f(zone));
        if self.measuring {
            self.tot.zone_ns += start.elapsed().as_nanos() as u64;
        }
    }

    fn packet(&mut self, p: PlayerId, data: &[u8]) {
        if self.measuring {
            self.tot.packets_in += 1;
        }
        let data = data.to_vec();
        self.timed(|z| z.handle_packet(p, &data));
    }

    fn join(&mut self) -> Option<Sim> {
        self.next_name += 1;
        let name = format!("soak{:05}", self.next_name);
        let pid = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None)?;
        self.buf.clear();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: self.next_name,
            connect_type: 4,
            timezone_bias: 0,
            unknown1: 0,
            client_version: 134,
            field444: (i32::from(self.features) << 16) | 444,
            bound_ip: 0,
            permission_id: self.next_name,
            server_ip: 0,
            bound_port: 0,
            redirect_id: 0,
            using_proxy: 0,
            unused: 0,
            cont_id: None,
        }
        .encode(&mut self.buf);
        let b = self.buf.clone();
        self.packet(pid, &b);
        Some(Sim {
            pid,
            x: 0,
            y: 0,
            vx: 0,
            vy: 0,
            sent: 0,
            phase: u64::from(self.rng.below(1000)),
            every: None,
        })
    }

    /// Offers `positions_ext` and/or `position_rate` in a `CAPS`, as a
    /// client that implements them does right after login.
    fn caps(&mut self, p: PlayerId, positions_ext: bool, position_rate: Option<u8>) {
        let frame = Frame::control(Message::Caps(Caps {
            ext_protocol: 1,
            api_version: 1,
            caps: Capabilities {
                positions_ext,
                position_rate,
                ..Capabilities::default()
            },
            packs: vec![],
        }));
        if let Ok(b) = frame.encode(Via::DATAGRAM) {
            self.offered_pos_ext += usize::from(positions_ext);
            self.offered_rate += usize::from(position_rate.is_some());
            self.packet(p, &b);
        }
    }

    fn go(&mut self, p: PlayerId) {
        let pos_ext = self.pos_ext_share > 0 && self.rng.below(100) < self.pos_ext_share;
        let rate = self
            .rate_offer
            .filter(|_| self.rate_share > 0 && self.rng.below(100) < self.rate_share);
        if pos_ext || rate.is_some() {
            self.caps(p, pos_ext, rate);
        }
        self.buf.clear();
        GoArena {
            ship: 8,
            allow_audio: 0,
            obscenity_filter: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -3,
            arena: FixedStr::new(b"soak"),
            optional_graphics: None,
        }
        .encode(&mut self.buf);
        let b = self.buf.clone();
        self.packet(p, &b);
    }

    fn tick(&mut self) {
        self.t += 1;
        let t = self.t;
        let zone = &mut self.zone;
        let start = Instant::now();
        let (n, bytes, pos, out) = zone_heap(|| {
            zone.set_now(Ticks(t));
            oss_server::timers::run_due(zone);
            // what a transport would do with the outbox
            let out = zone.take_outbox();
            // 0x28/0x05, 0x39/0x3A, bytes, POS_EXT frames, records, bytes
            let mut pos = [0u64; 6];
            let counted = out.items().iter().fold((0u64, 0u64), |(n, b), i| {
                let d = out.bytes(i);
                match d.first().copied() {
                    Some(s2c::kind::POSITION | s2c::kind::WEAPON) => {
                        pos[0] += 1;
                        pos[2] += d.len() as u64;
                    }
                    Some(s2c::kind::BATCHED_SMALL_POSITION | s2c::kind::BATCHED_LARGE_POSITION) => {
                        pos[1] += 1;
                        pos[2] += d.len() as u64;
                    }
                    // an extension frame whose msg is POS_EXT; the record
                    // count is the body's fifth byte
                    Some(ext::TYPE) if d.get(2) == Some(&ext::msg::POS_EXT) => {
                        pos[3] += 1;
                        pos[4] += u64::from(d.get(ext::HEADER_LEN + 4).copied().unwrap_or(0));
                        pos[2] += d.len() as u64;
                        pos[5] += d.len() as u64;
                    }
                    _ => {}
                }
                (n + 1, b + d.len() as u64)
            });
            (counted.0, counted.1, pos, out)
        });
        let mut ns = start.elapsed().as_nanos() as u64;
        // what the clients receive, read outside the zone's time and
        // allocations
        if self.measuring
            && let Some(ages) = self.ages.as_mut()
        {
            for i in out.items() {
                ages.packet(i.to.0, out.bytes(i), t);
            }
        }
        let start = Instant::now();
        zone_heap(|| zone.return_outbox(out));
        ns += start.elapsed().as_nanos() as u64;
        if self.measuring {
            self.tot.zone_ns += ns;
            self.tot.packets_out += n;
            self.tot.bytes_out += bytes;
            self.tot.unbatched_out += pos[0];
            self.tot.batched_out += pos[1];
            self.tot.position_bytes_out += pos[2];
            self.tot.posext_out += pos[3];
            self.tot.posext_records += pos[4];
            self.tot.posext_bytes += pos[5];
            self.tot.ticks += 1;
            self.tot.tick_max_ns = self.tot.tick_max_ns.max(ns);
            if ns > 10_000_000 {
                self.tot.slow_ticks += 1;
            }
        }
    }
}

fn main() -> std::process::ExitCode {
    let o = match parse() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return std::process::ExitCode::from(2);
        }
    };
    let runs: Vec<Opts> = if o.compare_rate {
        [None, Some(o.position_rate.unwrap_or(2))]
            .into_iter()
            .map(|r| Opts {
                position_rate: r,
                ..o.clone()
            })
            .collect()
    } else if o.compare {
        let mut runs = vec![
            (false, false, None),
            (true, false, None),
            (false, true, None),
        ];
        if o.position_rate.is_some() {
            runs.push((false, true, o.position_rate));
        }
        runs.into_iter()
            .map(|(b, p, r)| Opts {
                batch_positions: b,
                pos_ext: p,
                position_rate: r,
                ..o.clone()
            })
            .collect()
    } else {
        vec![o.clone()]
    };
    let mut results = Vec::new();
    for (i, r) in runs.iter().enumerate() {
        if i > 0 && !o.json {
            println!();
        }
        match run(r) {
            Some(res) => results.push(res),
            None => return std::process::ExitCode::FAILURE,
        }
    }
    if let ([before, after], true) = (&results[..], o.compare_rate) {
        let ratio = |a: f64, b: f64| if a > 0.0 { 100.0 * (b - a) / a } else { 0.0 };
        if o.json {
            println!(
                "{{\"compare\":[\"classic\",\"position_rate\"],\"position_rate_players\":{},\"zone_cpu_percent\":[{:.3},{:.3}],\"packets_in_per_s\":[{:.0},{:.0}],\"packets_out_per_s\":[{:.0},{:.0}],\"position_packets_out_per_s\":[{:.0},{:.0}],\"position_bytes_out_per_s\":[{:.0},{:.0}]}}",
                after.granted_rate,
                before.cpu,
                after.cpu,
                before.packets_in,
                after.packets_in,
                before.packets,
                after.packets,
                before.position_packets,
                after.position_packets,
                before.position_bytes,
                after.position_bytes,
            );
        } else {
            println!();
            println!(
                "before and after position_rate ({} players granted it)",
                after.granted_rate
            );
            println!("{:<22}{:>14}{:>16}", "", "classic", "position_rate");
            let row = |name: &str, a: f64, b: f64, unit: &str| {
                println!(
                    "{name:<22}{a:>11.0}{unit:<3}{b:>11.0}{unit:<3} ({:+6.1}%)",
                    ratio(a, b)
                );
            };
            row(
                "game packets in",
                before.packets_in,
                after.packets_in,
                " /s",
            );
            row("game packets out", before.packets, after.packets, " /s");
            row(
                "position packets out",
                before.position_packets,
                after.position_packets,
                " /s",
            );
            row(
                "position bytes out",
                before.position_bytes,
                after.position_bytes,
                " /s",
            );
            println!(
                "{:<22}{:>11.2} % {:>11.2} %",
                "zone CPU", before.cpu, after.cpu
            );
        }
    }
    if results.iter().any(|r| r.rate_missing) {
        eprintln!("FAILED: players offered position_rate but none was granted it");
        return std::process::ExitCode::FAILURE;
    }
    if let ([plain, batched, posext], false) = (&results[..], o.compare_rate) {
        let ratio = |a: f64, b: f64| if a > 0.0 { 100.0 * (b - a) / a } else { 0.0 };
        if o.json {
            let three = |f: fn(&RunResult) -> f64, digits: usize| {
                format!(
                    "[{:.*},{:.*},{:.*}]",
                    digits,
                    f(plain),
                    digits,
                    f(batched),
                    digits,
                    f(posext)
                )
            };
            println!(
                "{{\"compare\":[\"original\",\"batched\",\"pos_ext\"],\"position_packets_out_per_s\":{},\"position_bytes_out_per_s\":{},\"packets_out_per_s\":{},\"zone_cpu_percent\":{},\"zone_allocs_per_s\":{}}}",
                three(|r| r.position_packets, 0),
                three(|r| r.position_bytes, 0),
                three(|r| r.packets, 0),
                three(|r| r.cpu, 3),
                three(|r| r.allocs, 1),
            );
        } else {
            println!();
            println!("against the original packets (every client asking for the encoding)");
            println!(
                "{:<22}{:>14}{:>22}{:>22}",
                "", "original", "batched 0x39/0x3A", "POS_EXT"
            );
            let row = |name: &str, f: fn(&RunResult) -> f64, unit: &str| {
                let (a, b, c) = (f(plain), f(batched), f(posext));
                println!(
                    "{name:<22}{a:>11.0}{unit:<3}{b:>11.0}{unit:<3} ({:+6.1}%){c:>11.0}{unit:<3} ({:+6.1}%)",
                    ratio(a, b),
                    ratio(a, c)
                );
            };
            row("position packets out", |r| r.position_packets, " /s");
            row("position bytes out", |r| r.position_bytes, " /s");
            row("game packets out", |r| r.packets, " /s");
            row("zone allocations", |r| r.allocs, " /s");
            println!(
                "{:<22}{:>11.2} % {:>11.2} %          {:>11.2} %",
                "zone CPU", plain.cpu, batched.cpu, posext.cpu
            );
        }
    }
    if let ([_, _, _, _], false) = (&results[..], o.compare_rate) {
        compare_four(&results, o.json);
    }
    // a POS_EXT run that sent no POS_EXT measured the original packets
    if results.iter().any(|r| r.pos_ext_missing) {
        eprintln!("FAILED: players offered positions_ext but no POS_EXT frame was sent");
        return std::process::ExitCode::FAILURE;
    }
    // a run nobody played in measures nothing, and would pass any CPU gate
    if results.iter().any(|r| r.in_ships == 0) {
        eprintln!("FAILED: no player was in a ship at the end; the run measured an empty zone");
        return std::process::ExitCode::FAILURE;
    }
    let worst = results.iter().map(|r| r.cpu).fold(0.0, f64::max);
    match o.max_cpu {
        Some(max) if worst > max => {
            eprintln!("FAILED: zone CPU {worst:.2}% is over {max}%");
            std::process::ExitCode::FAILURE
        }
        _ => std::process::ExitCode::SUCCESS,
    }
}

/// One figure of a run, for a row of the comparison.
type Field = fn(&RunResult) -> f64;

/// `--compare --position-rate`: the original packets, batched, `POS_EXT`, and
/// `POS_EXT` with `position_rate`, side by side.
fn compare_four(r: &[RunResult], json: bool) {
    const NAMES: [&str; 4] = ["original", "batched", "pos_ext", "pos_ext_rate"];
    let rows: [(&str, &str, Field, usize); 7] = [
        ("game packets in", "packets_in_per_s", |r| r.packets_in, 0),
        ("game packets out", "packets_out_per_s", |r| r.packets, 0),
        ("game bytes out", "bytes_out_per_s", |r| r.bytes, 0),
        (
            "position packets out",
            "position_packets_out_per_s",
            |r| r.position_packets,
            0,
        ),
        (
            "position bytes out",
            "position_bytes_out_per_s",
            |r| r.position_bytes,
            0,
        ),
        ("zone allocations", "zone_allocs_per_s", |r| r.allocs, 1),
        ("zone CPU %", "zone_cpu_percent", |r| r.cpu, 2),
    ];
    let ages: [(&str, &str, Field); 3] = [
        ("age in view, ms", "position_age_ms", |r| {
            r.age.map_or(f64::NAN, |a| a.1)
        }),
        ("update gap, ms", "position_gap_ms", |r| {
            r.age.map_or(f64::NAN, |a| a.0)
        }),
        ("95% gap within, ms", "position_gap_p95_ms", |r| {
            r.age.map_or(f64::NAN, |a| a.2)
        }),
    ];
    let with_age = r.iter().all(|r| r.age.is_some());
    if json {
        let mut fields: Vec<String> = rows
            .iter()
            .map(|(_, key, f, d)| {
                let v: Vec<String> = r.iter().map(|r| format!("{:.*}", d, f(r))).collect();
                format!("\"{key}\":[{}]", v.join(","))
            })
            .collect();
        if with_age {
            fields.extend(ages.iter().map(|(_, key, f)| {
                let v: Vec<String> = r.iter().map(|r| format!("{:.1}", f(r))).collect();
                format!("\"{key}\":[{}]", v.join(","))
            }));
        }
        println!(
            "{{\"compare\":{:?},\"position_rate_players\":{},{}}}",
            NAMES,
            r[3].granted_rate,
            fields.join(",")
        );
        return;
    }
    println!();
    println!(
        "four encodings ({} players granted position_rate in the last)",
        r[3].granted_rate
    );
    println!(
        "{:<22}{:>14}{:>14}{:>14}{:>16}",
        "", "original", "batched", "POS_EXT", "+position_rate"
    );
    for (name, _, f, d) in rows {
        print!("{name:<22}");
        for r in r {
            print!("{:>14.*}", d, f(r));
        }
        println!();
    }
    if with_age {
        for (name, _, f) in ages {
            print!("{name:<22}");
            for r in r {
                print!("{:>14.0}", f(r));
            }
            println!();
        }
    }
}

/// What one run measured, for the comparison.
struct RunResult {
    cpu: f64,
    /// players offered positions_ext, yet no `POS_EXT` frame went out
    pos_ext_missing: bool,
    allocs: f64,
    in_ships: usize,
    packets: f64,
    position_packets: f64,
    position_bytes: f64,
    packets_in: f64,
    /// players that offered `position_rate`, yet none was granted it
    rate_missing: bool,
    granted_rate: usize,
    /// game bytes out per second
    bytes: f64,
    /// with `--position-age`: mean gap, time-averaged age and 95th-percentile
    /// gap between updates of a player in view, in milliseconds
    age: Option<(f64, f64, f64)>,
}

/// One soak run; prints its own report. `None` if the zone can't be built.
fn run(o: &Opts) -> Option<RunResult> {
    let heap_at_start = ZONE_LIVE.load(Ordering::Relaxed);
    // The bundled zone generates a zone password at start; the simulated
    // players log in openly, as tests/alloc_free_relay.rs does. Without this
    // every login is refused and the run measures an empty zone.
    let mut zone = match ServerBuilder::default_zone()
        .allow_any_login(true)
        .build_zone()
    {
        Ok(z) => z,
        Err(e) => {
            eprintln!("can't build the default zone: {e}");
            return None;
        }
    };
    zone.set_now(Ticks(0));
    if let Some(n) = o.position_rate_recipients {
        zone.res.insert(PositionRateRecipients(n));
    }
    let mut h = H {
        zone,
        rng: Prng::new(o.seed),
        t: 0,
        measuring: false,
        tot: Totals::default(),
        buf: Vec::with_capacity(64),
        next_name: 0,
        features: if o.batch_positions {
            c2s::client_features::BATCH_POSITIONS
        } else {
            0
        },
        pos_ext_share: if o.pos_ext { o.pos_ext_share } else { 0 },
        offered_pos_ext: 0,
        rate_offer: o.position_rate,
        rate_share: o.position_rate_share,
        offered_rate: 0,
        granted_rate: 0,
        ages: o.position_age.then(Ages::default),
    };
    let pos_every = (o.position_ms / 10).max(1);
    let chat_every = (o.chat_interval_ms / 10).max(1);
    let death_every = (o.death_interval_ms / 10).max(1);
    let churn_every = o.churn_ms / 10;
    let join_ticks = 200u64; // joins spread over 2 s
    let warm_end = join_ticks + 100 + o.warmup * 100;
    let end = warm_end + o.seconds * 100;
    let mut sims: Vec<Sim> = Vec::new();
    let mut pending: Vec<(u64, Sim)> = Vec::new();
    let mut joined = 0usize;
    let place = |rng: &mut Prng, s: &mut Sim, spread: i32| {
        let lo = (16384 - spread) / 2;
        s.x = lo + rng.below(spread as u32) as i32;
        s.y = lo + rng.below(spread as u32) as i32;
        s.vx = rng.below(401) as i32 - 200;
        s.vy = rng.below(401) as i32 - 200;
    };

    let mut capped = false;
    let mut allocs_at_start = None;
    while h.t < end {
        let t = h.t + 1;
        h.measuring = t > warm_end;
        if h.measuring && allocs_at_start.is_none() {
            allocs_at_start = Some(ZONE_ALLOCS.load(Ordering::Relaxed));
        }
        // The arena exists once the first player has entered it. Raising
        // General:MaxPlaying then, before the rest take ships, is what lets
        // every peer be in a ship: ASSS's default cap is 100 per arena.
        if let Some(n) = o.max_playing
            && !capped
            && let Some(id) = h.zone.arenas.find("soak")
            && let Some(a) = h.zone.arenas.get_mut(id)
        {
            let mut c = (*a.cfg).clone();
            c.set("General", "MaxPlaying", &n.to_string());
            a.cfg = std::sync::Arc::new(c);
            capped = true;
        }
        // staggered joins
        while joined < o.peers && (joined as u64) * join_ticks / (o.peers as u64).max(1) <= t {
            if let Some(mut s) = h.join() {
                place(&mut h.rng, &mut s, o.spread);
                pending.push((t + 10, s));
            }
            joined += 1;
        }
        // logged in players go to the arena and take a ship
        let mut i = 0;
        while i < pending.len() {
            if pending[i].0 <= t {
                let (_, s) = pending.swap_remove(i);
                if h.zone.players.get(s.pid).map(|p| p.status) == Some(PlayerStatus::LoggedIn) {
                    h.go(s.pid);
                    pending.push((t + 10, s));
                } else if h.zone.players.get(s.pid).map(|p| p.status) == Some(PlayerStatus::Playing)
                {
                    let ship = h.rng.below(8) as u8;
                    h.packet(s.pid, &[c2s::kind::SET_SHIP, ship]);
                    let mut s = s;
                    s.every = h
                        .zone
                        .players
                        .get(s.pid)
                        .and_then(|p| p.ext.get::<PositionRate>())
                        .map(|r| u64::from(r.delay));
                    h.granted_rate += usize::from(s.every.is_some());
                    sims.push(s);
                } else {
                    pending.push((t + 5, s));
                }
            } else {
                i += 1;
            }
        }
        // churn
        if churn_every > 0 && t > join_ticks && t.is_multiple_of(churn_every) && !sims.is_empty() {
            let k = h.rng.below(sims.len() as u32) as usize;
            let gone = sims.swap_remove(k);
            h.timed(|z| core_mod::kick(z, gone.pid));
            // its id is reused: a newcomer's first update is not a gap
            if let Some(a) = h.ages.as_mut() {
                let id = gone.pid.0;
                a.at.remove(&id);
                a.last
                    .retain(|k, _| (k >> 16) as u16 != id && (k & 0xffff) as u16 != id);
            }
            if let Some(mut s) = h.join() {
                place(&mut h.rng, &mut s, o.spread);
                pending.push((t + 10, s));
            }
        }
        // traffic
        for k in 0..sims.len() {
            let phase = sims[k].phase;
            let every = sims[k].every.unwrap_or(pos_every);
            if (t + phase).is_multiple_of(every) {
                let (pid, x, y, vx, vy, n) = {
                    let s = &mut sims[k];
                    s.x += s.vx * every as i32 / 100;
                    s.y += s.vy * every as i32 / 100;
                    let lo = (16384 - o.spread) / 2;
                    let hi = lo + o.spread - 1;
                    if s.x < lo || s.x > hi {
                        s.vx = -s.vx;
                        s.x = s.x.clamp(lo, hi);
                    }
                    if s.y < lo || s.y > hi {
                        s.vy = -s.vy;
                        s.y = s.y.clamp(lo, hi);
                    }
                    s.sent += 1;
                    (s.pid, s.x, s.y, s.vx, s.vy, s.sent)
                };
                if let Some(a) = h.ages.as_mut() {
                    a.at.insert(pid.0, (x, y));
                }
                let mut w = WeaponInfo::default();
                if o.weapon_every > 0 && n % o.weapon_every == 0 {
                    w.set_kind(weapon_type::BULLET);
                }
                h.buf.clear();
                C2SPosition {
                    rotation: (n % 40) as i8,
                    time: Ticks(t).wire(),
                    x_speed: vx as i16,
                    y_speed: vy as i16,
                    x: x as i16,
                    y: y as i16,
                    bounty: 10,
                    energy: 1000,
                    weapon: w,
                    ..Default::default()
                }
                .encode(&mut h.buf);
                let b = h.buf.clone();
                h.packet(pid, &b);
            }
            if (t + phase * 7).is_multiple_of(chat_every) {
                h.buf.clear();
                c2s::C2SChat(ChatBody {
                    kind: chat_type::PUBLIC,
                    sound: 0,
                    pid: 0,
                    text: b"soak test chatter".to_vec(),
                })
                .encode(&mut h.buf);
                let b = h.buf.clone();
                let pid = sims[k].pid;
                h.packet(pid, &b);
            }
            if (t + phase * 13).is_multiple_of(death_every) && sims.len() > 1 {
                let killer =
                    sims[(k + 1 + h.rng.below(sims.len() as u32 - 1) as usize) % sims.len()].pid;
                h.buf.clear();
                c2s::Death {
                    killer: killer.0 as i16,
                    bounty: 10,
                }
                .encode(&mut h.buf);
                let b = h.buf.clone();
                let pid = sims[k].pid;
                h.packet(pid, &b);
            }
        }
        h.tick();
    }

    h.tot.zone_allocs = ZONE_ALLOCS.load(Ordering::Relaxed) - allocs_at_start.unwrap_or(0);
    // a run's own heap: what an earlier run left counted is taken off
    h.tot.zone_heap = ZONE_LIVE.load(Ordering::Relaxed) - heap_at_start;
    let secs = o.seconds as f64;
    let cpu = 100.0 * h.tot.zone_ns as f64 / 1e9 / secs;
    let allocs_per_s = h.tot.zone_allocs as f64 / secs;
    let heap_per_peer = h.tot.zone_heap as f64 / o.peers.max(1) as f64;
    let pkts = (h.tot.packets_in + h.tot.packets_out).max(1);
    let age = h.ages.as_ref().and_then(Ages::summary);
    let in_arena = h
        .zone
        .players
        .iter()
        .filter(|p| p.status == PlayerStatus::Playing)
        .count();
    let in_ships = h
        .zone
        .players
        .iter()
        .filter(|p| p.status == PlayerStatus::Playing && !p.ship.is_spec())
        .count();
    if o.json {
        println!(
            "{{\"peers\":{},\"seconds\":{},\"zone_cpu_percent\":{cpu:.3},\"ns_per_packet\":{:.1},\"packets_in_per_s\":{:.0},\"packets_out_per_s\":{:.0},\"bytes_out_per_s\":{:.0},\"zone_allocs_per_s\":{allocs_per_s:.1},\"zone_heap_bytes\":{},\"heap_per_peer\":{heap_per_peer:.0},\"tick_max_ms\":{:.3},\"slow_ticks\":{},\"playing_at_end\":{in_arena},\"in_ships_at_end\":{in_ships},\"batch_positions\":{},\"pos_ext_players\":{},\"unbatched_positions_out_per_s\":{:.0},\"batched_positions_out_per_s\":{:.0},\"pos_ext_frames_out_per_s\":{:.0},\"pos_ext_records_out_per_s\":{:.0},\"position_bytes_out_per_s\":{:.0},\"position_rate_players\":{},\"position_age_ms\":{}}}",
            o.peers,
            o.seconds,
            h.tot.zone_ns as f64 / pkts as f64,
            h.tot.packets_in as f64 / secs,
            h.tot.packets_out as f64 / secs,
            h.tot.bytes_out as f64 / secs,
            h.tot.zone_heap,
            h.tot.tick_max_ns as f64 / 1e6,
            h.tot.slow_ticks,
            o.batch_positions,
            h.offered_pos_ext,
            h.tot.unbatched_out as f64 / secs,
            h.tot.batched_out as f64 / secs,
            h.tot.posext_out as f64 / secs,
            h.tot.posext_records as f64 / secs,
            h.tot.position_bytes_out as f64 / secs,
            h.granted_rate,
            age.map_or("null".to_string(), |(m, a, p)| format!(
                "{{\"mean_gap\":{m:.1},\"average\":{a:.1},\"p95_gap\":{p:.0}}}"
            )),
        );
    } else {
        println!(
            "oss-server game-logic soak: {} players, {} s measured (seed {}){}",
            o.peers,
            o.seconds,
            o.seed,
            if o.batch_positions {
                ", batched positions".to_string()
            } else if o.pos_ext {
                format!(", POS_EXT offered by {}% of players", o.pos_ext_share)
            } else {
                String::new()
            } + &o.position_rate.map_or(String::new(), |d| format!(
                ", position_rate {d} offered by {}% ({} granted)",
                o.position_rate_share, h.granted_rate
            ))
        );
        println!();
        println!("zone CPU              {cpu:>10.2} % of one core");
        println!(
            "per game packet       {:>10.1} ns (in + out)",
            h.tot.zone_ns as f64 / pkts as f64
        );
        println!(
            "game packets in       {:>10.0} /s",
            h.tot.packets_in as f64 / secs
        );
        println!(
            "game packets out      {:>10.0} /s ({:.1} Mbit/s before transport framing)",
            h.tot.packets_out as f64 / secs,
            h.tot.bytes_out as f64 * 8.0 / secs / 1e6
        );
        println!(
            "position packets out  {:>10.0} /s 0x28/0x05, {:.0} /s 0x39/0x3A ({:.0} bytes/s)",
            h.tot.unbatched_out as f64 / secs,
            h.tot.batched_out as f64 / secs,
            h.tot.position_bytes_out as f64 / secs
        );
        if h.tot.posext_out > 0 {
            let recs = h.tot.posext_records.max(1) as f64;
            println!(
                "POS_EXT               {:>10.0} frames/s, {:.0} records/s, {:.1} records and {:.0} bytes a frame",
                h.tot.posext_out as f64 / secs,
                h.tot.posext_records as f64 / secs,
                recs / h.tot.posext_out as f64,
                h.tot.posext_bytes as f64 / h.tot.posext_out as f64
            );
        }
        println!("zone allocations      {allocs_per_s:>10.1} /s");
        println!(
            "zone heap             {:>10.1} KB ({:.1} KB per player)",
            h.tot.zone_heap as f64 / 1024.0,
            heap_per_peer / 1024.0
        );
        println!(
            "longest tick          {:>10.3} ms ({} over 10 ms)",
            h.tot.tick_max_ns as f64 / 1e6,
            h.tot.slow_ticks
        );
        if let Some((mean, avg, p95)) = age {
            println!(
                "position age          {avg:>10.0} ms on average for players in view (updates {mean:.0} ms apart, 95% within {p95:.0} ms)"
            );
        }
        println!("playing at the end    {in_arena:>10}");
        println!("in a ship at the end  {in_ships:>10}");
    }
    Some(RunResult {
        cpu,
        pos_ext_missing: h.offered_pos_ext > 0 && h.tot.posext_out == 0,
        allocs: allocs_per_s,
        in_ships,
        packets: h.tot.packets_out as f64 / secs,
        position_packets: (h.tot.unbatched_out + h.tot.batched_out + h.tot.posext_out) as f64
            / secs,
        position_bytes: h.tot.position_bytes_out as f64 / secs,
        packets_in: h.tot.packets_in as f64 / secs,
        rate_missing: h.offered_rate > 0 && h.granted_rate == 0,
        granted_rate: h.granted_rate,
        bytes: h.tot.bytes_out as f64 / secs,
        age,
    })
}
