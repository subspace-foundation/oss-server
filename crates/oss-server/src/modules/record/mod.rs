//! `record` (ASSS `funky/record.c`): records an arena's game to an ASSS game
//! file, and plays one back in the arena through fake players.
//!
//! `?gamerecord` (or `?rec`) takes `status | record <file> | play <file> |
//! pause | stop`, with ASSS's replies and arena messages. Files live in
//! `recordings/` under the zone directory; a name that already starts with
//! `recordings/` is used as it is. See [`mod@format`] for the file layout.
//!
//! Recording writes an enter event for each player in the arena, then every
//! enter, leave, ship and freq change, kill, position packet, and public,
//! arena and spectator-team chat. Playback creates a fake player (named
//! `~` and the recorded name) for each enter event and replays the rest at
//! the recorded times, while the arena's players are held in spectator mode.
//!
//! Kept from ASSS: `?rec play` with no file resumes a paused game, `?rec
//! pause` toggles, `restart` (listed in the help) falls through to status,
//! the help text is ASSS's "TODO", and the header's event count leaves out
//! the players already in the arena when recording started.
//!
//! Differs from ASSS:
//! - file names with `..`, a backslash or a leading `/` are refused (ASSS
//!   writes wherever the name points);
//! - the header's `recorded` field is written as 8 bytes, and files with
//!   either 4 or 8 bytes are read (see [`mod@format`]);
//! - unloading the module or destroying the arena stops recording and
//!   playback at once (ASSS refuses to unload while either runs);
//! - only position packets of 22, 24 or 32 bytes are recorded, the lengths
//!   playback accepts;
//! - the recorded date is shown in UTC.

pub mod format;

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;

use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use oss_proto::Packet;
use oss_proto::common::chat_type;
use oss_proto::position::C2SPosition;
use oss_proto::s2c;

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::net::SendFlags;
use crate::player::{ClientKind, PlayerId, PlayerStatus, Ship};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind};
use super::chat::{Chat, ChatMessage, message};
use super::core::{Action, PlayerAction};
use super::fake::Fake;
use super::game::{ChangeAdvisor, KillAnnounced, ShipFreqChange};
use format::{Bad, Event, Header, Reader};

/// ASSS `MODMAN_MAGIC`, the key for the map checksum.
const MODMAN_MAGIC: u32 = 0x4669_2018;

const GAMERECORD_HELP: &str = "Targets: none\n\
Args: status | record <file> | play <file> | pause | restart | stop\n\
TODO: write more here.";

/// ASSS caps a playback's pid map at `maxpid + 1`; pids are 16-bit.
const MAX_PIDS: usize = 1 << 15;

struct Recording {
    out: GzEncoder<File>,
    /// The path as ASSS shows it (`recordings/<file>`).
    fname: String,
    path: PathBuf,
    events: u32,
    maxpid: u32,
    started: u64,
    specfreq: u16,
}

enum Control {
    Stop,
    Pause,
    Resume,
}

struct Playing {
    reader: Reader<MultiGzDecoder<BufReader<File>>>,
    /// The file name as typed.
    fname: String,
    total: u32,
    started: u64,
    paused: u64,
    ispaused: bool,
    curpos: f64,
    pidmap: Vec<Option<PlayerId>>,
    next: Option<(u32, Event)>,
    controls: std::collections::VecDeque<Control>,
}

#[derive(Default)]
enum State {
    #[default]
    None,
    Recording(Box<Recording>),
    Playing(Box<Playing>),
}

fn state(zone: &mut Zone, a: ArenaId) -> Option<&mut State> {
    zone.arenas
        .get_mut(a)
        .map(|x| x.ext.get_or_default::<State>())
}

fn take(zone: &mut Zone, a: ArenaId) -> State {
    state(zone, a).map(std::mem::take).unwrap_or_default()
}

fn put(zone: &mut Zone, a: ArenaId, s: State) {
    if let Some(st) = state(zone, a) {
        *st = s;
    }
}

fn arena_name(zone: &Zone, a: ArenaId) -> String {
    zone.arenas
        .get(a)
        .map(|x| x.name.clone())
        .unwrap_or_default()
}

/// ASSS `lm->LogA(L_INFO, "record", a, ...)`.
fn log_info(zone: &Zone, a: ArenaId, msg: &str) {
    tracing::info!(target: "record", "{{{}}} {msg}", arena_name(zone, a));
}

fn log_warn(zone: &Zone, a: ArenaId, msg: &str) {
    tracing::warn!(target: "record", "{{{}}} {msg}", arena_name(zone, a));
}

fn arena_message(zone: &mut Zone, a: ArenaId, text: &str) {
    if let Some(c) = zone.iface::<dyn Chat>() {
        c.send_arena_message(zone, a, text);
    }
}

fn now(zone: &Zone) -> u64 {
    zone.now().0
}

/// Whether a game is being played back in `a`, which holds the arena's
/// balls at none until it ends.
pub fn playing_back(zone: &Zone, a: ArenaId) -> bool {
    zone.arenas
        .get(a)
        .and_then(|x| x.ext.get::<State>())
        .is_some_and(|s| matches!(s, State::Playing(_)))
}

fn map_checksum(zone: &Zone, a: ArenaId) -> u32 {
    super::mapdata::arena_map(zone, a).map_or(MODMAN_MAGIC, |m| m.checksum(MODMAN_MAGIC))
}

fn spec_freq(zone: &Zone, a: ArenaId) -> u16 {
    zone.arenas.get(a).map_or(8025, super::arenaman::spec_freq)
}

/// `recordings/<file>`, or `file` if it already starts with `recordings/`.
fn full_path(file: &str) -> String {
    if file.starts_with("recordings/") {
        file.to_owned()
    } else {
        format!("recordings/{file}")
    }
}

fn zone_path(zone: &Zone, rel: &str) -> PathBuf {
    super::filetrans::zone_root(zone)
        .unwrap_or_default()
        .join(rel)
}

/// D1: a name that would leave `recordings/`.
fn bad_name(file: &str) -> bool {
    file.starts_with('/')
        || file.contains('\\')
        || file.split('/').any(|part| part == "..")
        || std::path::Path::new(file).is_absolute()
}

/// The humans playing in `a` (ASSS `get_watching_set`).
fn watchers(zone: &Zone, a: ArenaId) -> Vec<PlayerId> {
    zone.players
        .iter()
        .filter(|p| {
            p.status == PlayerStatus::Playing && p.arena == Some(a) && p.kind != ClientKind::Fake
        })
        .map(|p| p.id)
        .collect()
}

/// `seconds` since 1970 as `strftime("%a %b %d %H:%M:%S %Y")` gives it, in
/// UTC.
fn format_date(seconds: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{} {} {:02} {:02}:{:02}:{:02} {}",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(m - 1) as usize],
        d,
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
        y
    )
}

// ---------- recording ----------

/// Writes one event, as ASSS's recorder thread does.
fn write_event(zone: &mut Zone, me: Owner, a: ArenaId, ev: Event) {
    let t = now(zone);
    let failed = {
        let Some(State::Recording(r)) = state(zone, a) else {
            return;
        };
        let mut buf = Vec::new();
        ev.encode(t.wrapping_sub(r.started) as u32, &mut buf);
        if r.out.write_all(&buf).is_ok() {
            let pid = ev.pid();
            if pid > i64::from(r.maxpid) {
                r.maxpid = pid as u32;
            }
            r.events += 1;
            false
        } else {
            true
        }
    };
    if failed {
        log_warn(
            zone,
            a,
            "write to game file failed. stopping recorder. out of disk space?",
        );
        stop_recording(zone, me, a);
    }
}

fn recording(zone: &mut Zone, a: ArenaId) -> bool {
    matches!(state(zone, a), Some(State::Recording(_)))
}

fn start_recording(zone: &mut Zone, me: Owner, a: ArenaId, file: &str, recorder: &str) -> bool {
    let _ = std::fs::create_dir(zone_path(zone, "recordings"));
    let fname = full_path(file);
    if !matches!(state(zone, a), Some(State::None)) {
        log_info(zone, a, "tried to record game, but state wasn't none");
        return false;
    }
    let path = zone_path(zone, &fname);
    let Ok(mut f) = File::create(&path) else {
        log_info(zone, a, &format!("can't open '{fname}' for writing"));
        return false;
    };
    let specfreq = spec_freq(zone, a);
    let header = Header {
        magic: *format::MAGIC_UNFINISHED,
        version: format::VERSION,
        offset: format::HEADER_LEN as u32,
        events: 0,
        endtime: 0,
        maxpid: 0,
        specfreq: u32::from(specfreq),
        recorded: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64),
        mapchecksum: map_checksum(zone, a),
        recorder: recorder.to_owned(),
        arenaname: arena_name(zone, a),
    };
    if f.write_all(&header.encode()).is_err() {
        log_warn(zone, a, "gzdopen failed");
        return false;
    }
    let mut out = GzEncoder::new(f, Compression::new(9));
    // enter events for the players already here
    let mut maxpid = 0u32;
    let here: Vec<Event> = zone
        .players
        .iter()
        .filter(|p| p.arena == Some(a) && p.status == PlayerStatus::Playing)
        .map(|p| {
            maxpid = maxpid.max(u32::from(p.id.0));
            Event::Enter {
                pid: p.id.0 as i16,
                name: p.name.clone(),
                squad: p.squad.clone(),
                ship: u16::from(p.ship.0),
                freq: p.freq,
            }
        })
        .collect();
    let mut buf = Vec::new();
    for e in &here {
        e.encode(0, &mut buf);
    }
    let _ = out.write_all(&buf);

    zone.on::<PlayerAction>(me, Scope::Arena(a), move |z, ev| {
        let Some(arena) = ev.arena else { return };
        let e = match ev.action {
            Action::EnterArena => {
                let Some(p) = z.players.get(ev.player) else {
                    return;
                };
                Event::Enter {
                    pid: p.id.0 as i16,
                    name: p.name.clone(),
                    squad: p.squad.clone(),
                    ship: u16::from(p.ship.0),
                    freq: p.freq,
                }
            }
            Action::LeaveArena => Event::Leave {
                pid: ev.player.0 as i16,
            },
            _ => return,
        };
        write_event(z, me, arena, e);
    });
    zone.on::<ShipFreqChange>(me, Scope::Arena(a), move |z, ev| {
        let pid = ev.player.0 as i16;
        let e = if ev.ship == ev.old_ship {
            Event::FreqChange {
                pid,
                freq: ev.freq as i16,
            }
        } else {
            Event::ShipChange {
                pid,
                ship: i16::from(ev.ship.0),
                freq: ev.freq as i16,
            }
        };
        write_event(z, me, ev.arena, e);
    });
    zone.on::<KillAnnounced>(me, Scope::Arena(a), move |z, ev| {
        let e = Event::Kill {
            killer: ev.killer.0 as i16,
            killed: ev.killed.0 as i16,
            pts: ev.points as i16,
            flags: ev.flags,
        };
        write_event(z, me, ev.arena, e);
    });
    zone.on::<ChatMessage>(me, Scope::Arena(a), move |z, ev| {
        let Some(arena) = ev.arena else { return };
        let spec = match state(z, arena) {
            Some(State::Recording(r)) => r.specfreq,
            _ => return,
        };
        if ev.kind == chat_type::ARENA
            || ev.kind == chat_type::PUBLIC
            || (ev.kind == chat_type::FREQ && ev.freq == Some(spec))
        {
            let e = Event::Chat {
                pid: ev.from.0 as i16,
                kind: ev.kind,
                sound: ev.sound,
                msg: ev.text.as_bytes().to_vec(),
            };
            write_event(z, me, arena, e);
        }
    });

    put(
        zone,
        a,
        State::Recording(Box::new(Recording {
            out,
            fname,
            path,
            events: 0,
            maxpid,
            started: now(zone),
            specfreq,
        })),
    );
    arena_message(zone, a, "Starting game recording");
    true
}

/// Stops recording; the file's size (ASSS's reply), or None if not
/// recording.
fn stop_recording(zone: &mut Zone, me: Owner, a: ArenaId) -> Option<u64> {
    if !recording(zone, a) {
        return None;
    }
    let State::Recording(r) = take(zone, a) else {
        return None;
    };
    zone.reg.remove_owner_in_arena(me, a);
    let _ = r.out.finish();
    arena_message(zone, a, "Game recording stopped");
    let endtime = now(zone).wrapping_sub(r.started) as u32;
    let mut size = u64::from(r.events);
    match OpenOptions::new().write(true).open(&r.path) {
        Ok(mut f) => {
            let mut fields = Vec::with_capacity(12);
            for v in [r.events, endtime, r.maxpid] {
                fields.extend_from_slice(&v.to_le_bytes());
            }
            let _ = f.seek(SeekFrom::Start(format::EVENTS_FIELD));
            let _ = f.write_all(&fields);
            let _ = f.seek(SeekFrom::Start(0));
            let _ = f.write_all(format::MAGIC);
            size = f.metadata().map_or(0, |m| m.len());
        }
        Err(_) => log_warn(
            zone,
            a,
            &format!("can't finalize recorded game file '{}'", r.fname),
        ),
    }
    Some(size)
}

fn on_position(zone: &mut Zone, me: Owner, pid: PlayerId, pkt: &[u8]) {
    let Some(a) = zone.players.get(pid).and_then(|p| p.arena) else {
        return;
    };
    if !recording(zone, a) || !matches!(pkt.len(), 22 | 24 | 32) {
        return;
    }
    let mut d = pkt.to_vec();
    d[0] = pkt.len() as u8;
    d[2..6].copy_from_slice(&u32::from(pid.0).to_le_bytes());
    write_event(zone, me, a, Event::Pos(d));
}

// ---------- playback ----------

/// Holds humans in spectator mode during playback (ASSS's `lockspec`
/// enforcer).
struct LockSpec;

impl ChangeAdvisor for LockSpec {
    fn allow_ship(&self, zone: &mut Zone, player: PlayerId, _ship: Ship) -> bool {
        message(zone, player, "Ships are disabled for playback.");
        false
    }

    fn allow_freq(&self, zone: &mut Zone, player: PlayerId, _freq: u16) -> bool {
        message(zone, player, "Teams are locked for playback.");
        false
    }
}

fn start_playback(zone: &mut Zone, me: Owner, a: ArenaId, file: &str) -> bool {
    let fname = full_path(file);
    if !matches!(state(zone, a), Some(State::None)) {
        log_info(zone, a, "tried to play game, but state wasn't none");
        return false;
    }
    let Ok(mut f) = File::open(zone_path(zone, &fname)) else {
        log_info(zone, a, &format!("can't open game file '{fname}'"));
        return false;
    };
    let mut buf = Vec::with_capacity(format::HEADER_LEN);
    let _ = (&mut f)
        .take(format::HEADER_LEN as u64)
        .read_to_end(&mut buf);
    let Some(header) = Header::decode(&buf) else {
        log_info(zone, a, "can't read header");
        return false;
    };
    if &header.magic != format::MAGIC {
        log_info(zone, a, "bad header in game file");
        return false;
    }
    if header.version != format::VERSION {
        log_info(zone, a, "bad version number in game file");
        return false;
    }
    if header.mapchecksum != map_checksum(zone, a) {
        log_info(zone, a, "map checksum mismatch in game file");
        return false;
    }
    if f.seek(SeekFrom::Start(u64::from(header.offset))).is_err() {
        log_warn(zone, a, "gzdopen failed");
        return false;
    }
    if let Some(b) = zone.iface::<dyn super::balls::Balls>() {
        b.set_ball_count(zone, a, 0);
    }
    arena_message(zone, a, &format!("Starting game playback: {file}"));
    arena_message(
        zone,
        a,
        &format!(
            "Game recorded in arena {} by {} on {}",
            header.arenaname,
            header.recorder,
            format_date(header.recorded)
        ),
    );
    let specfreq = header.specfreq as u16;
    let pids = (header.maxpid as usize).saturating_add(1).min(MAX_PIDS);
    put(
        zone,
        a,
        State::Playing(Box::new(Playing {
            reader: Reader::new(MultiGzDecoder::new(BufReader::new(f))),
            fname: file.to_owned(),
            total: header.endtime,
            started: now(zone),
            paused: 0,
            ispaused: false,
            curpos: 0.0,
            pidmap: vec![None; pids],
            next: None,
            controls: Default::default(),
        })),
    );
    // lock everyone to spec so they don't interfere with the playback
    zone.reg
        .provide::<dyn ChangeAdvisor>(me, Scope::Arena(a), Arc::new(LockSpec));
    for p in watchers(zone, a) {
        super::game::set_ship_and_freq(zone, p, Ship(8), specfreq);
    }
    zone.set_timer(me, 1, 1, move |z| play_tick(z, me, a));
    true
}

/// Ends playback (ASSS's `out:`): the fake players leave and the arena's
/// players are free again.
fn finish_playback(zone: &mut Zone, me: Owner, a: ArenaId, play: Box<Playing>) {
    for p in play.pidmap.iter().flatten() {
        end_fake(zone, *p);
    }
    if let Some(b) = zone.iface::<dyn super::balls::Balls>() {
        b.set_ball_count(zone, a, 0);
    }
    arena_message(zone, a, "Game playback stopped");
    zone.reg.remove_owner_in_arena(me, a);
}

fn end_fake(zone: &mut Zone, p: PlayerId) {
    if let Some(f) = zone.iface::<dyn Fake>() {
        f.end(zone, p);
    }
}

/// One pass of ASSS's playback loop; false once playback has ended.
fn play_tick(zone: &mut Zone, me: Owner, a: ArenaId) -> bool {
    if !matches!(state(zone, a), Some(State::Playing(_))) {
        return false;
    }
    let State::Playing(mut play) = take(zone, a) else {
        return false;
    };
    let t = now(zone);
    match play.controls.pop_front() {
        Some(Control::Stop) => {
            finish_playback(zone, me, a, play);
            return false;
        }
        Some(Control::Pause) => {
            play.paused = t;
            play.ispaused = true;
            arena_message(zone, a, "Game playback paused");
        }
        Some(Control::Resume) => {
            play.ispaused = false;
            if play.paused != 0 {
                play.started += t.wrapping_sub(play.paused);
            }
            arena_message(zone, a, "Game playback resumed");
        }
        None => {}
    }
    loop {
        if play.next.is_none() {
            match play.reader.next_event() {
                Ok(Some((_, Event::Null))) => continue,
                Ok(Some(e)) => play.next = Some(e),
                Ok(None) => {
                    finish_playback(zone, me, a, play);
                    return false;
                }
                Err(Bad(line)) => {
                    log_warn(zone, a, &line);
                    finish_playback(zone, me, a, play);
                    return false;
                }
            }
        }
        let elapsed = t.wrapping_sub(play.started);
        if !play.ispaused {
            play.curpos = 100.0 * elapsed as f64 / f64::from(play.total.max(1));
        }
        let Some((tm, _)) = &play.next else { break };
        if play.ispaused || elapsed < u64::from(*tm) {
            break;
        }
        let (_, ev) = play.next.take().expect("an event");
        if !play_event(zone, a, &mut play, ev) {
            finish_playback(zone, me, a, play);
            return false;
        }
    }
    put(zone, a, State::Playing(play));
    true
}

/// ASSS's `CHECK`: a pid inside the map, else the playback stops.
fn check(zone: &Zone, a: ArenaId, play: &Playing, pid: i64) -> Option<usize> {
    if pid < 0 || pid as usize >= play.pidmap.len() {
        log_warn(zone, a, &format!("bad pid in game file: {pid}"));
        None
    } else {
        Some(pid as usize)
    }
}

fn no_mapping(zone: &Zone, a: ArenaId, pid: i64) {
    log_warn(zone, a, &format!("no mapping for pid {pid}"));
}

/// Plays one event; false when the file is bad and playback must stop.
fn play_event(zone: &mut Zone, a: ArenaId, play: &mut Playing, ev: Event) -> bool {
    match ev {
        Event::Null => {}
        Event::Enter {
            pid,
            name,
            ship,
            freq,
            ..
        } => {
            let Some(i) = check(zone, a, play, i64::from(pid)) else {
                return false;
            };
            let short: String =
                String::from_utf8_lossy(&name.as_bytes()[..name.len().min(19)]).into_owned();
            let made = zone
                .iface::<dyn Fake>()
                .and_then(|f| f.create(zone, &format!("~{short}"), a, Ship(ship as u8), freq));
            match made {
                Some(p) => {
                    // a second enter for the same pid: don't leave the first behind
                    if let Some(old) = play.pidmap[i].replace(p) {
                        end_fake(zone, old);
                    }
                }
                None => log_warn(zone, a, &format!("can't create fake player for pid {pid}")),
            }
        }
        Event::Leave { pid } => {
            let Some(i) = check(zone, a, play, i64::from(pid)) else {
                return false;
            };
            match play.pidmap[i].take() {
                Some(p) => end_fake(zone, p),
                None => no_mapping(zone, a, i64::from(pid)),
            }
        }
        Event::ShipChange { pid, ship, freq } => {
            let Some(i) = check(zone, a, play, i64::from(pid)) else {
                return false;
            };
            match play.pidmap[i] {
                Some(p) => super::game::set_ship_and_freq(zone, p, Ship(ship as u8), freq as u16),
                None => no_mapping(zone, a, i64::from(pid)),
            }
        }
        Event::FreqChange { pid, freq } => {
            let Some(i) = check(zone, a, play, i64::from(pid)) else {
                return false;
            };
            match play.pidmap[i] {
                Some(p) => super::game::set_freq(zone, p, freq as u16),
                None => no_mapping(zone, a, i64::from(pid)),
            }
        }
        Event::Kill {
            killer,
            killed,
            pts,
            flags,
        } => {
            let (Some(i), Some(j)) = (
                check(zone, a, play, i64::from(killer)),
                check(zone, a, play, i64::from(killed)),
            ) else {
                return false;
            };
            match (play.pidmap[i], play.pidmap[j]) {
                (Some(p1), Some(p2)) => super::game::fake_kill(zone, p1, p2, pts, flags),
                _ => no_mapping(zone, a, i64::from(killer)),
            }
        }
        Event::Chat {
            pid,
            kind,
            sound,
            msg,
        } => {
            let text = String::from_utf8_lossy(&msg).into_owned();
            let Some(chat) = zone.iface::<dyn Chat>() else {
                return true;
            };
            if kind == chat_type::ARENA {
                let to: Vec<PlayerId> = zone.players.in_arena(a).map(|p| p.id).collect();
                chat.send_any_message(zone, &to, chat_type::ARENA, sound, -1, &text);
            } else if kind == chat_type::PUBLIC || kind == chat_type::FREQ {
                let Some(i) = check(zone, a, play, i64::from(pid)) else {
                    return false;
                };
                match play.pidmap[i] {
                    Some(p) => {
                        let to = watchers(zone, a);
                        chat.send_any_message(zone, &to, kind, sound, p.0 as i16, &text);
                    }
                    None => no_mapping(zone, a, i64::from(pid)),
                }
            }
        }
        Event::Pos(mut d) => {
            let pid = i64::from(u32::from_le_bytes([d[2], d[3], d[4], d[5]]));
            let Some(i) = check(zone, a, play, pid) else {
                return false;
            };
            match play.pidmap[i] {
                Some(p) => {
                    d[0] = C2SPosition::TYPE;
                    d[2..6].copy_from_slice(&(now(zone) as u32).to_le_bytes());
                    if let Ok(pos) = C2SPosition::decode(&d) {
                        super::game::fake_position(zone, p, &pos);
                    }
                }
                None => no_mapping(zone, a, pid),
            }
        }
        Event::Packet { reliable, data } => play_packet(zone, a, play, reliable, data),
    }
    true
}

/// ASSS `process_packet_event`: pids are mapped to the fake players, times
/// set to now, and the packet sent to the arena.
fn play_packet(zone: &mut Zone, a: ArenaId, play: &Playing, reliable: bool, mut d: Vec<u8>) {
    let cvt = |d: &mut Vec<u8>, at: usize| -> bool {
        if d.len() < at + 2 {
            return false;
        }
        let pid = i16::from_le_bytes([d[at], d[at + 1]]);
        match usize::try_from(pid)
            .ok()
            .and_then(|i| play.pidmap.get(i).copied().flatten())
        {
            Some(p) => {
                d[at..at + 2].copy_from_slice(&(p.0 as i16).to_le_bytes());
                true
            }
            None => false,
        }
    };
    let t = (now(zone) as u32).to_le_bytes();
    let set_time = |d: &mut Vec<u8>, at: usize| {
        if d.len() >= at + 4 {
            d[at..at + 4].copy_from_slice(&t);
        }
    };
    let ok = match d[0] {
        s2c::kind::TURRET => cvt(&mut d, 1) && cvt(&mut d, 3),
        s2c::kind::SETTINGS
        | s2c::kind::FLAG_LOCATION
        | s2c::kind::FLAG_VICTORY
        | s2c::kind::FLAG_DROP
        | s2c::kind::TURF_FLAGS => true,
        s2c::kind::FLAG_PICKUP => cvt(&mut d, 3),
        s2c::kind::BRICK => {
            set_time(&mut d, 13);
            true
        }
        s2c::kind::BALL => {
            let ok = cvt(&mut d, 10);
            set_time(&mut d, 12);
            ok
        }
        other => {
            log_warn(zone, a, &format!("unknown packet type in event {other}"));
            false
        }
    };
    if ok {
        let flags = if reliable {
            SendFlags::RELIABLE
        } else {
            SendFlags::UNRELIABLE
        };
        zone.send_to_arena(a, None, &d, flags);
    }
}

fn stop_playback(zone: &mut Zone, a: ArenaId) -> bool {
    match state(zone, a) {
        Some(State::Playing(p)) => {
            p.controls.push_back(Control::Stop);
            true
        }
        _ => false,
    }
}

/// Ends whatever runs in `a` at once (module unload, arena destroyed).
fn end_now(zone: &mut Zone, me: Owner, a: ArenaId) {
    if recording(zone, a) {
        stop_recording(zone, me, a);
    } else if let State::Playing(play) = take(zone, a) {
        finish_playback(zone, me, a, play);
    }
}

// ---------- the command ----------

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len()
        && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes()))
    .then(|| &s[prefix.len()..])
}

fn c_gamerecord(zone: &mut Zone, me: Owner, inv: &Invocation<'_>) {
    let Some(a) = inv.arena else { return };
    let p = inv.sender;
    let params = inv.params;
    if let Some(rest) = strip_prefix_ci(params, "record") {
        let file = rest.trim_start();
        if file.is_empty() {
            message(zone, p, "You must specify a filename to record to.");
        } else if bad_name(file) {
            message(
                zone,
                p,
                "Game file names can't start with / or contain .. or a backslash.",
            );
        } else {
            let name = zone
                .players
                .get(p)
                .map(|x| x.name.clone())
                .unwrap_or_default();
            if !start_recording(zone, me, a, file, &name) {
                message(
                    zone,
                    p,
                    "There was an error recording. Check the server log for details.",
                );
            }
        }
    } else if let Some(rest) = strip_prefix_ci(params, "play") {
        let file = rest.trim_start();
        if file.is_empty() {
            match state(zone, a) {
                Some(State::Playing(play)) if play.ispaused => {
                    play.controls.push_back(Control::Resume);
                }
                _ => message(zone, p, "You must specify a filename to play from."),
            }
        } else if bad_name(file) {
            message(
                zone,
                p,
                "Game file names can't start with / or contain .. or a backslash.",
            );
        } else if !start_playback(zone, me, a, file) {
            message(
                zone,
                p,
                "There was an error playing the recorded game. Check the server log for details.",
            );
        }
    } else if params.eq_ignore_ascii_case("stop") {
        match state(zone, a) {
            Some(State::Playing(_)) => {
                if stop_playback(zone, a) {
                    message(zone, p, "Stopped playback.");
                } else {
                    message(zone, p, "There was an error stopping playback.");
                }
            }
            Some(State::Recording(_)) => match stop_recording(zone, me, a) {
                Some(size) => message(
                    zone,
                    p,
                    &format!("Stopped recording. The game file is {size} bytes long."),
                ),
                None => message(zone, p, "There was an error stopping recording."),
            },
            _ => message(zone, p, "There's nothing being played or recorded here."),
        }
    } else if params.eq_ignore_ascii_case("pause") {
        match state(zone, a) {
            Some(State::Playing(play)) => {
                let c = if play.ispaused {
                    Control::Resume
                } else {
                    Control::Pause
                };
                play.controls.push_back(c);
            }
            _ => message(zone, p, "There is no game being played here."),
        }
    } else {
        let text = match state(zone, a) {
            Some(State::Recording(r)) => format!("A game is being recorded (to '{}').", r.fname),
            Some(State::Playing(play)) => format!(
                "A game is being played (from '{}'), current pos {:.1}%{}",
                play.fname,
                play.curpos,
                if play.ispaused { ", paused" } else { "" }
            ),
            _ => "No games are being played or recorded.".to_owned(),
        };
        message(zone, p, &text);
    }
}

/// The module.
pub struct Record;

impl Module for Record {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        for (needs, ok) in [
            ("fake", zone.iface::<dyn Fake>().is_some()),
            ("chat", zone.iface::<dyn Chat>().is_some()),
        ] {
            if !ok {
                return Err(ModuleError::Missing {
                    module: "record".into(),
                    needs: needs.into(),
                });
            }
        }
        for name in ["gamerecord", "rec"] {
            zone.add_command(
                me,
                name,
                None,
                Some(GAMERECORD_HELP),
                move |z: &mut Zone, inv: &Invocation<'_>| c_gamerecord(z, me, inv),
            );
        }
        zone.on_packet(me, C2SPosition::TYPE, move |z, pid, pkt| {
            on_position(z, me, pid, pkt);
        });
        zone.on::<ArenaAction>(me, Scope::Global, move |z, ev| {
            if ev.action == ArenaActionKind::Destroy {
                end_now(z, me, ev.arena);
            }
        });
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, me: Owner) {
        let arenas: Vec<ArenaId> = zone.arenas.iter().map(|a| a.id).collect();
        for a in arenas {
            end_now(zone, me, a);
        }
    }
}
