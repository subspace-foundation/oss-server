//! Live swap of an arena's graphics files (zone-link 0.45.0 and 0.46.0,
//! "Live swap"), sent in `LEVEL_FILE` (extension-packet 0.19.0).
//!
//! A client granted `level_file_swap` wears a change to its arena's graphics
//! files at once: when a features op rebuilds or removes one, the zone sends
//! that client the rebuilt file, or its removal, without the client entering
//! the arena again. Every other client keeps the graphics files it got on
//! entry until it next enters, and is sent nothing mid-stay.
//!
//! - **Settled files.** An arena's graphics files change for live swaps, and
//!   for clients entering it, only once the op that changed them can no
//!   longer be rolled back: `mapnewsdl` serves the files as they stood when
//!   the last op's journal was deleted, or, at start, as journal recovery
//!   left them, and calls [`arena_files`] when an arena's files change.
//! - **What each client holds.** For each granted client in the arena the
//!   zone keeps each graphics file's state as the client holds it: as it got
//!   it at entry, or as it was last sent to it. A granted client that was
//!   not listed the arena's level files at entry (optional graphics off, and
//!   not Continuum) took none of its graphics files, and is sent none of
//!   them that stay, as it declined them.
//! - **At most one send a second.** In each arena a send starts at least
//!   1000 ms after the last one started there. A change within that second
//!   waits for it to end; then each granted client in the arena is sent, for
//!   each file whose settled state differs from what it holds, the settled
//!   file or its removal. A moment with nobody to send anything to is no
//!   send and starts no second.
//! - **Catch-up.** A change that settles after the zone took the files it
//!   serves an entering client, and before its entry completes, is sent to
//!   that client alone when the entry completes, at once, neither waiting
//!   for the arena's second nor starting one.
//! - **Fields.** `stay` is the number of core `0x02` (entering arena)
//!   packets sent to the client in the session; `seq` counts sends per arena
//!   and file name, from 1, kept while the server runs.
//! - **Transport.** `LEVEL_FILE` is always reliable: a removal, and a swap
//!   that fits the session's frame limit, in reliable datagrams; a larger
//!   swap in a sized transfer. A client is handed at most one swap in a sized
//!   transfer at a time; a newer send of a file it has not been handed yet,
//!   a removal included, replaces the waiting one, so only the latest goes.
//!
//! [`Swaps`] is the schedule on its own, driven by a millisecond clock, as
//! zone-link's `live_swaps` operation describes it; the rest wires it to the
//! zone.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use oss_proto::ext::{LevelFile, LevelFileAction, Message};

use crate::arena::ArenaId;
use crate::net::SizedSent;
use crate::player::PlayerId;
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

use super::core::{Action, PlayerAction};

/// Milliseconds between the starts of two sends in one arena.
pub const SEND_GAP_MS: u64 = 1000;

/// A graphics file's SHA-256.
pub type Sha = [u8; 32];

/// The graphics files of an arena, or those a client holds: name → SHA-256.
pub type Files = BTreeMap<String, Sha>;

/// One send: a file, or its removal (`sha256` `None`), to some clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Send {
    /// When, in milliseconds.
    pub at: u64,
    /// The arena's name.
    pub arena: String,
    /// The file's name.
    pub name: String,
    /// The file's swap number in the arena, from 1.
    pub seq: u32,
    /// The file sent, or `None` for its removal.
    pub sha256: Option<Sha>,
    /// The clients it goes to, ascending; never empty.
    pub to: Vec<u16>,
}

#[derive(Debug, Default)]
struct ArenaState {
    settled: Files,
    /// When the last send here started.
    last_start: Option<u64>,
    /// A change waits for the second to end.
    waiting: bool,
}

#[derive(Debug)]
struct Client {
    arena: String,
    held: Files,
}

/// The schedule of live swaps, on its own: what goes to whom, and when.
#[derive(Debug, Default)]
pub struct Swaps {
    arenas: BTreeMap<String, ArenaState>,
    /// Granted clients that have completed their entry, by pid.
    clients: BTreeMap<u16, Client>,
    /// Sends made, per arena and file name, while the server runs.
    seqs: BTreeMap<(String, String), u32>,
}

impl Swaps {
    /// An empty schedule.
    pub fn new() -> Self {
        Self::default()
    }

    /// The arena's settled graphics files.
    pub fn settled(&self, arena: &str) -> Files {
        self.arenas
            .get(arena)
            .map(|a| a.settled.clone())
            .unwrap_or_default()
    }

    /// Sets `arena`'s settled graphics files, without sending: [`Swaps::poke`]
    /// sends, so that changes at one moment count together.
    pub fn set_settled(&mut self, arena: &str, files: Files) {
        self.arenas.entry(arena.to_owned()).or_default().settled = files;
    }

    /// Sets one file's settled state (`None`: removed), without sending.
    pub fn set_file(&mut self, arena: &str, name: &str, sha: Option<Sha>) {
        let settled = &mut self.arenas.entry(arena.to_owned()).or_default().settled;
        match sha {
            Some(s) => settled.insert(name.to_owned(), s),
            None => settled.remove(name),
        };
    }

    /// The arena's files changed at `now`: sends at once if the arena's second
    /// is over, else waits for it to end ([`Swaps::due`]).
    pub fn poke(&mut self, now: u64, arena: &str) -> Vec<Send> {
        let a = self.arenas.entry(arena.to_owned()).or_default();
        if a.last_start.is_some_and(|l| now < l + SEND_GAP_MS) {
            a.waiting = true;
            return Vec::new();
        }
        self.send(now, arena)
    }

    /// The sends that were waiting for their arena's second to end, at `now`.
    pub fn due(&mut self, now: u64) -> Vec<Send> {
        let ready: Vec<String> = self
            .arenas
            .iter()
            .filter(|(_, a)| a.waiting && a.last_start.is_none_or(|l| now >= l + SEND_GAP_MS))
            .map(|(n, _)| n.clone())
            .collect();
        ready.iter().flat_map(|n| self.send(now, n)).collect()
    }

    /// When the next waiting send is due, if one waits.
    pub fn next_due(&self) -> Option<u64> {
        self.arenas
            .values()
            .filter(|a| a.waiting)
            .map(|a| a.last_start.map_or(0, |l| l + SEND_GAP_MS))
            .min()
    }

    fn next_seq(&mut self, arena: &str, name: &str) -> u32 {
        let n = self
            .seqs
            .entry((arena.to_owned(), name.to_owned()))
            .or_insert(0);
        *n = n.saturating_add(1);
        *n
    }

    /// Sends, to `pids` in `arena`, each file whose settled state differs
    /// from what they hold, and updates what they hold.
    fn send_to(&mut self, now: u64, arena: &str, pids: &[u16]) -> Vec<Send> {
        let settled = self.settled(arena);
        // per file name, then per state sent, the clients it goes to
        let mut out: BTreeMap<String, BTreeMap<Option<Sha>, Vec<u16>>> = BTreeMap::new();
        for &pid in pids {
            let Some(c) = self.clients.get_mut(&pid) else {
                continue;
            };
            let names: BTreeSet<String> = settled.keys().chain(c.held.keys()).cloned().collect();
            for name in names {
                let want = settled.get(&name).copied();
                if c.held.get(&name).copied() == want {
                    continue;
                }
                match want {
                    Some(s) => c.held.insert(name.clone(), s),
                    None => c.held.remove(&name),
                };
                out.entry(name)
                    .or_default()
                    .entry(want)
                    .or_default()
                    .push(pid);
            }
        }
        let mut sends = Vec::new();
        for (name, by_state) in out {
            // every client sent this file at this moment is sent the settled
            // state, so there is one state per name
            for (sha256, mut to) in by_state {
                to.sort_unstable();
                let seq = self.next_seq(arena, &name);
                sends.push(Send {
                    at: now,
                    arena: arena.to_owned(),
                    name: name.clone(),
                    seq,
                    sha256,
                    to,
                });
            }
        }
        sends
    }

    fn send(&mut self, now: u64, arena: &str) -> Vec<Send> {
        let pids: Vec<u16> = self
            .clients
            .iter()
            .filter(|(_, c)| c.arena == arena)
            .map(|(&p, _)| p)
            .collect();
        let sends = self.send_to(now, arena, &pids);
        let a = self.arenas.entry(arena.to_owned()).or_default();
        a.waiting = false;
        if !sends.is_empty() {
            a.last_start = Some(now);
        }
        sends
    }

    /// A granted client completed its entry into `arena` at `now`, holding
    /// `held`, the files the zone took to serve it. Returns its catch-up send:
    /// each file whose settled state differs from what it got, to it alone,
    /// neither waiting for the arena's second nor starting one.
    pub fn enter(&mut self, now: u64, pid: u16, arena: &str, held: Files) -> Vec<Send> {
        self.clients.insert(
            pid,
            Client {
                arena: arena.to_owned(),
                held,
            },
        );
        self.send_to(now, arena, &[pid])
    }

    /// The client left its arena, or the zone.
    pub fn leave(&mut self, pid: u16) {
        self.clients.remove(&pid);
    }

    /// Whether the client is tracked: granted and in an arena.
    pub fn tracks(&self, pid: u16) -> bool {
        self.clients.contains_key(&pid)
    }
}

// ---- the zone ---------------------------------------------------------------

/// A settled graphics file of an arena, as it is served at entry and sent in
/// a swap.
#[derive(Debug, Clone)]
pub struct ArenaFile {
    /// The file's SHA-256.
    pub sha256: Sha,
    /// The file.
    pub bytes: Arc<[u8]>,
}

/// An arena's settled graphics files, as its entry listing has them: set by
/// `mapnewsdl` each time it loads the arena's files.
#[derive(Debug, Clone, Default)]
pub struct ArenaGraphics(pub BTreeMap<String, ArenaFile>);

impl ArenaGraphics {
    fn files(&self) -> Files {
        self.0.iter().map(|(n, f)| (n.clone(), f.sha256)).collect()
    }
}

/// Marks a player whose `CAPS_ACK` granted `level_file_swap`.
#[derive(Debug, Clone, Copy)]
pub struct LevelFileSwapGranted;

/// The number of core `0x02` (entering arena) packets sent to the player in
/// the session.
#[derive(Debug, Clone, Copy, Default)]
struct Stays(u32);

/// The graphics files the zone took to serve the player at entry.
#[derive(Debug, Clone, Default)]
struct Taken(Files);

/// Swaps in sized transfers waiting for the player's last one to go: at most
/// one per file name, the latest.
#[derive(Debug, Default)]
struct Waiting {
    /// The sized transfer handed to the transport and not yet sent.
    out: Option<u64>,
    queue: VecDeque<(String, Message)>,
}

/// The module's state: the schedule, and the next sized transfer's tag.
struct State(Swaps, u64);

fn ms(zone: &Zone) -> u64 {
    zone.now()
        .0
        .saturating_mul(1000 / crate::time::TICKS_PER_SECOND)
}

fn arena_name(zone: &Zone, arena: ArenaId) -> Option<String> {
    zone.arenas.get(arena).map(|a| a.name.clone())
}

/// Whether the module is loaded, so `level_file_swap` may be granted.
pub fn enabled(zone: &Zone) -> bool {
    zone.res.get::<State>().is_some()
}

/// `mapnewsdl` loaded `arena`'s level files, its settled graphics files among
/// them: granted clients there are sent what changed, at most once a second.
pub fn arena_files(zone: &mut Zone, arena: ArenaId) {
    let Some(name) = arena_name(zone, arena) else {
        return;
    };
    let files = zone
        .arenas
        .get(arena)
        .and_then(|a| a.ext.get::<ArenaGraphics>())
        .map(ArenaGraphics::files)
        .unwrap_or_default();
    let now = ms(zone);
    let Some(s) = zone.res.get_mut::<State>() else {
        return;
    };
    if s.0.settled(&name) == files {
        return;
    }
    s.0.set_settled(&name, files);
    let sends = s.0.poke(now, &name);
    deliver(zone, sends);
}

/// `mapnewsdl` took the files it serves `player` at entry.
pub fn taken(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let files = zone
        .arenas
        .get(arena)
        .and_then(|a| a.ext.get::<ArenaGraphics>())
        .map(ArenaGraphics::files)
        .unwrap_or_default();
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.insert(Taken(files));
    }
}

/// The zone sent `player` the core `0x02` (entering arena) packet that
/// completes its entry into `arena`: its stay is counted, and a granted
/// client is caught up on a change that settled since its files were taken.
pub fn entered(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    let Some(name) = arena_name(zone, arena) else {
        return;
    };
    let Some(p) = zone.players.get_mut(player) else {
        return;
    };
    let stays = p.ext.get::<Stays>().copied().unwrap_or_default().0;
    p.ext.insert(Stays(stays.saturating_add(1)));
    let taken = p.ext.remove::<Taken>();
    // a queue for the arena it left is of no use: a frame for another stay
    // is dropped
    p.ext.remove::<Waiting>();
    let granted = p.ext.get::<LevelFileSwapGranted>().is_some();
    let now = ms(zone);
    let Some(s) = zone.res.get_mut::<State>() else {
        return;
    };
    // a client that was not listed the arena's level files at entry (one
    // with optional graphics off, not Continuum) takes no graphics files
    // this stay: none are swapped either
    let Some(Taken(held)) = taken.filter(|_| granted) else {
        s.0.leave(player.0);
        return;
    };
    let sends = s.0.enter(now, player.0, &name, held);
    deliver(zone, sends);
}

fn left(zone: &mut Zone, player: PlayerId) {
    if let Some(s) = zone.res.get_mut::<State>() {
        s.0.leave(player.0);
    }
    if let Some(p) = zone.players.get_mut(player) {
        p.ext.remove::<Waiting>();
        p.ext.remove::<Taken>();
    }
}

fn on_tick(zone: &mut Zone) -> bool {
    let now = ms(zone);
    let Some(s) = zone.res.get_mut::<State>() else {
        return false;
    };
    if s.0.next_due().is_some_and(|d| d <= now) {
        let sends = s.0.due(now);
        deliver(zone, sends);
    }
    true
}

/// Turns sends into `LEVEL_FILE` frames to each client they go to.
fn deliver(zone: &mut Zone, sends: Vec<Send>) {
    for send in sends {
        let Some(arena) = zone
            .arenas
            .iter()
            .find(|a| a.name == send.arena)
            .map(|a| a.id)
        else {
            continue;
        };
        let action = match send.sha256 {
            None => LevelFileAction::Remove,
            Some(sha) => {
                let Some(f) = zone
                    .arenas
                    .get(arena)
                    .and_then(|a| a.ext.get::<ArenaGraphics>())
                    .and_then(|g| g.0.get(&send.name))
                    .filter(|f| f.sha256 == sha)
                else {
                    tracing::warn!(target: "level_swap", arena = %send.arena, file = %send.name, "settled file not loaded: not sent");
                    continue;
                };
                LevelFileAction::Swap {
                    sha256: sha,
                    file: f.bytes.to_vec(),
                }
            }
        };
        for pid in &send.to {
            let player = PlayerId(*pid);
            let Some(stay) = zone
                .players
                .get(player)
                .and_then(|p| p.ext.get::<Stays>())
                .map(|s| s.0)
                .filter(|&s| s > 0)
            else {
                continue;
            };
            let message = Message::LevelFile(LevelFile {
                version: 0,
                stay,
                seq: send.seq,
                name: send.name.clone(),
                action: action.clone(),
            });
            send_one(zone, player, &send.name, message);
        }
    }
}

/// Sends one `LEVEL_FILE`: in reliable datagrams when it fits, else in a
/// sized transfer, one at a time, a newer one of the same file replacing one
/// that waits.
fn send_one(zone: &mut Zone, player: PlayerId, name: &str, message: Message) {
    // a newer send of the file replaces one still waiting, whichever way it
    // goes: a removal in a datagram too
    if let Some(w) = zone
        .players
        .get_mut(player)
        .and_then(|p| p.ext.get_mut::<Waiting>())
    {
        w.queue.retain(|(n, _)| n != name);
    }
    if super::extension::send_control_datagram_if_fits(zone, player, &message) {
        return;
    }
    let Some(p) = zone.players.get_mut(player) else {
        return;
    };
    let w = p.ext.get_or_default::<Waiting>();
    w.queue.push_back((name.to_owned(), message));
    pump(zone, player);
}

/// Hands the player's next waiting swap to the transport, if none of its
/// swaps is on its way.
fn pump(zone: &mut Zone, player: PlayerId) {
    let Some(w) = zone
        .players
        .get_mut(player)
        .and_then(|p| p.ext.get_mut::<Waiting>())
    else {
        return;
    };
    if w.out.is_some() {
        return;
    }
    let Some((_, message)) = w.queue.pop_front() else {
        return;
    };
    let Some(s) = zone.res.get_mut::<State>() else {
        return;
    };
    let token = s.1;
    s.1 = s.1.wrapping_add(1);
    if super::extension::send_control_sized(zone, player, message, token)
        && let Some(w) = zone
            .players
            .get_mut(player)
            .and_then(|p| p.ext.get_mut::<Waiting>())
    {
        w.out = Some(token);
    }
}

/// The transport sent, or dropped, sized transfer `id` to `player`: its next
/// waiting swap goes.
fn sized_done(zone: &mut Zone, player: PlayerId, id: u64) {
    let Some(w) = zone
        .players
        .get_mut(player)
        .and_then(|p| p.ext.get_mut::<Waiting>())
    else {
        return;
    };
    if w.out == Some(id) {
        w.out = None;
        pump(zone, player);
    }
}

/// Starts live swaps: called by the `extension` module's load.
pub fn load(zone: &mut Zone, me: Owner) {
    zone.res.insert(State(Swaps::new(), 0));
    zone.on::<PlayerAction>(me, Scope::Global, |z, ev| {
        if matches!(ev.action, Action::LeaveArena | Action::Disconnect) {
            left(z, ev.player);
        }
    });
    zone.on::<SizedSent>(me, Scope::Global, |z, ev| {
        sized_done(z, ev.player, ev.token)
    });
    zone.set_timer(me, 1, 1, on_tick);
}

/// Stops: called by the `extension` module's unload.
pub fn unload(zone: &mut Zone) {
    zone.res.remove::<State>();
    for id in zone.players.ids() {
        if let Some(p) = zone.players.get_mut(id) {
            p.ext.remove::<Waiting>();
            p.ext.remove::<Taken>();
        }
    }
}
