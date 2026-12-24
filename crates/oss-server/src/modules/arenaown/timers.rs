//! The zone's side of owner timers (zone-link 0.32.0): each live arena's
//! timers run from the triggers that happen in it, and their effects reach
//! the players. The timers' rules and how they run are
//! [`crate::modules::zonelink::timers`]; here are the triggers (the arena
//! loaded or its timers set, its first player in and last out, a win of its
//! own flag game, a goal) and `HUD_TIMER` (game-hud 0.4.0), sent to the
//! players whose pack reads it, at most 10 in any second each, held and
//! never dropped, clears first.
//!
//! An arena runs the timers kept for its own name, except that every public
//! arena (`0`, `1`, ...) runs those of the public arenas' folder,
//! `arenas/(public)/`, so they all run what is set on `0`. That is where a
//! public arena takes its configuration from, too: a folder of its own
//! (`arenas/1/`) is not read for either.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use crate::arena::ArenaId;
use crate::lua::hud::{self, NO_FREQ, Style, TimerView};
use crate::modules::extension;
use crate::modules::flagcore::{self, FlagGame};
use crate::modules::zonelink::timers::{BANNER_MS, Effect, Run, Timer, Trigger};
use crate::player::PlayerId;
use crate::zone::Zone;

/// How often timers are looked at, in ticks (100 ms).
pub const CHECK: u64 = 10;
/// The most `HUD_TIMER`s a player is sent in any one second (a sliding
/// window) for timers that start, stop or change.
pub const MAX_PER_SEC: usize = 10;
/// The rate's window, in ms.
const WINDOW_MS: u64 = 1000;

/// A `HUD_TIMER` waiting for a player's rate to allow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Set,
    Clear,
}

/// Where a player's timers go: their arena, their team, and the pack that
/// draws them ([`hud::timer_pack`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Synced {
    arena: ArenaId,
    freq: u16,
    pack: String,
}

/// `HUD_TIMER` payloads to send, each with the pack it goes to.
type Sends = Vec<(String, Vec<u8>)>;

/// What one player has been sent of their arena's timers.
#[derive(Debug, Default)]
struct Feed {
    /// What it was last brought up to date for: a change of any part
    /// (entering, a new team, another pack taking over) sends the whole set
    /// again, outside the rate.
    synced: Option<Synced>,
    /// The timer ids the synced pack shows.
    shown: BTreeSet<String>,
    /// Held messages, in order; one per id, the latest.
    held: Vec<(String, Held)>,
    /// When each message of the last second went, oldest first, in ms.
    recent: VecDeque<u64>,
}

/// One live arena's timers, and the players in it who count.
#[derive(Debug, Default)]
struct Arena {
    run: Run,
    /// The players in it, bots aside, for `occupied` and `empty`.
    players: BTreeSet<PlayerId>,
}

/// The timers of every live arena, and what each player was sent.
#[derive(Default)]
pub(super) struct Timers {
    arenas: HashMap<ArenaId, Arena>,
    feeds: HashMap<PlayerId, Feed>,
    /// How many times [`check`] has gathered an arena's players and their
    /// packs (it skips an arena with nothing to send), for the tests.
    gathered: u64,
}

/// The name of the folder an arena's timers are kept in: its own name, or
/// for a public arena the public arenas' folder, as its configuration is.
fn folder_of(name: &str) -> String {
    super::owner::base_of(&name.to_ascii_lowercase())
}

fn now_ms(zone: &Zone) -> u64 {
    zone.now().0 * (1000 / crate::time::TICKS_PER_SECOND)
}

/// The timers a live arena runs, those kept for its name (for a public
/// arena, the public arenas'); none when they can't be read (that is
/// logged).
fn kept(zone: &Zone, arena: ArenaId) -> Vec<Timer> {
    let Some(name) = zone.arenas.get(arena).map(|a| folder_of(&a.name)) else {
        return Vec::new();
    };
    super::owner::timers_of(zone, &name).unwrap_or_else(|e| {
        tracing::error!(target: "arenaown", arena = %name, "can't read the arena's owner timers: {e}");
        Vec::new()
    })
}

/// The arena was loaded or restarted: its timers start from `set`.
pub(super) fn loaded(zone: &mut Zone, arena: ArenaId) {
    let run = Run::new(kept(zone, arena));
    zone.res.get_or_default::<Timers>().arenas.insert(
        arena,
        Arena {
            run,
            players: BTreeSet::new(),
        },
    );
    trigger(zone, arena, &Trigger::Set);
}

/// The arena stopped: every timer becomes idle, with nobody left to tell.
pub(super) fn stopped(zone: &mut Zone, arena: ArenaId) {
    if let Some(t) = zone.res.get_mut::<Timers>() {
        t.arenas.remove(&arena);
        for f in t.feeds.values_mut() {
            if f.synced.as_ref().is_some_and(|s| s.arena == arena) {
                *f = Feed::default();
            }
        }
    }
}

/// `set_arena_timers` replaced the timers of the arena named `name`: in
/// each arena that runs them (the arena of that name, or for `0` every
/// public arena), every running timer becomes idle (its `clear` sent), the
/// new list goes in, and then `set` happens. An arena still loading gets the
/// new list too: the timers' table holds every arena from its creation on.
pub(super) fn replaced(zone: &mut Zone, name: &str) {
    let folder = folder_of(name);
    let ids: Vec<ArenaId> = zone
        .arenas
        .iter()
        .filter(|a| folder_of(&a.name) == folder)
        .map(|a| a.id)
        .collect();
    for arena in ids {
        sync_present(zone, arena);
        let fresh = kept(zone, arena);
        let cleared = {
            let Some(a) = zone.res.get_or_default::<Timers>().arenas.get_mut(&arena) else {
                continue;
            };
            let effects = a.run.stop_all();
            let ids: Vec<(String, Option<u16>)> = effects
                .iter()
                .filter_map(|e| match e {
                    Effect::Clear(i) => a.run.timers().get(*i).map(|t| (t.id.clone(), t.team)),
                    _ => None,
                })
                .collect();
            a.run = Run::new(fresh);
            ids
        };
        for (id, team) in cleared {
            hold(zone, arena, &id, team, Held::Clear);
        }
        trigger(zone, arena, &Trigger::Set);
    }
}

/// Whether `p` counts for `occupied` and `empty`: a player, in a ship or
/// spectating, and no bot (zone-link 0.32.0), neither one the bots module
/// runs nor a fake player the zone makes itself (an NPC, the assistant).
fn counts(zone: &Zone, p: PlayerId) -> bool {
    zone.players
        .get(p)
        .is_some_and(|x| x.kind != crate::player::ClientKind::Fake)
        && !crate::modules::bots::is_bot(zone, p)
}

/// A player entered the arena: `occupied` when it had none.
pub(super) fn entered(zone: &mut Zone, player: PlayerId, arena: ArenaId) {
    if !counts(zone, player) {
        return;
    }
    let first = zone
        .res
        .get_mut::<Timers>()
        .and_then(|t| t.arenas.get_mut(&arena))
        .is_some_and(|a| a.players.insert(player) && a.players.len() == 1);
    if first {
        trigger(zone, arena, &Trigger::Occupied);
    }
}

/// A player left the arena: `empty` when they were the last.
pub(super) fn left(zone: &mut Zone, player: PlayerId, arena: Option<ArenaId>) {
    let Some(t) = zone.res.get_mut::<Timers>() else {
        return;
    };
    t.feeds.remove(&player);
    let Some(arena) = arena else { return };
    let last = t
        .arenas
        .get_mut(&arena)
        .is_some_and(|a| a.players.remove(&player) && a.players.is_empty());
    if last {
        trigger(zone, arena, &Trigger::Empty);
    }
}

/// Whether the game in charge of the arena's flags is the one its
/// configuration gives, not one a module took them for.
fn own_flag_game(zone: &Zone, arena: ArenaId) -> bool {
    let configured: Option<Arc<dyn FlagGame>> = zone.iface_in::<dyn FlagGame>(arena);
    configured.is_some_and(|g| flagcore::is_game(zone, arena, &g))
}

/// The flag game ended: `flag_win` when a team won the arena's own game.
pub(super) fn flag_game_ended(zone: &mut Zone, arena: ArenaId, freq: i16) {
    if freq >= 0 && own_flag_game(zone, arena) {
        trigger(zone, arena, &Trigger::FlagWin);
    }
}

/// A goal was scored with any ball.
pub(super) fn goal(zone: &mut Zone, arena: ArenaId) {
    trigger(zone, arena, &Trigger::BallGoal);
}

fn trigger(zone: &mut Zone, arena: ArenaId, t: &Trigger) {
    let at = now_ms(zone);
    let Some(a) = zone
        .res
        .get_mut::<Timers>()
        .and_then(|x| x.arenas.get_mut(&arena))
    else {
        return;
    };
    let effects = a.run.trigger(t, at);
    let timers = a.run.timers().to_vec();
    carry_out(zone, arena, &timers, effects);
}

/// Each player in the arena who sees a timer of `team`: everyone, or that
/// team's players.
fn audience(zone: &Zone, arena: ArenaId, team: Option<u16>) -> Vec<PlayerId> {
    zone.players
        .in_arena(arena)
        .filter(|p| p.is_playing_in(arena))
        .filter(|p| team.is_none_or(|t| p.freq == t))
        .map(|p| p.id)
        .collect()
}

fn carry_out(zone: &mut Zone, arena: ArenaId, timers: &[Timer], effects: Vec<Effect>) {
    for e in effects {
        match e {
            Effect::Show(i) | Effect::Clear(i) => {
                let Some(t) = timers.get(i) else { continue };
                let kind = if matches!(e, Effect::Show(_)) {
                    Held::Set
                } else {
                    Held::Clear
                };
                hold(zone, arena, &t.id, t.team, kind);
            }
            Effect::RanOut(i) => {
                let Some(t) = timers.get(i) else { continue };
                let plain: Vec<PlayerId> = audience(zone, arena, t.team)
                    .into_iter()
                    .filter(|&p| hud::timer_pack(zone, p).is_none())
                    .collect();
                say(zone, &plain, &format!("{}: time is up.", t.label));
            }
            Effect::Message { team, text } => {
                let to = audience(zone, arena, team);
                say(zone, &to, &text);
            }
            Effect::Banner { team, style, text } => {
                let style = Style::parse(style.as_bytes()).unwrap_or(Style::Info);
                let mut plain = Vec::new();
                for p in audience(zone, arena, team) {
                    if !hud::banner_one(zone, p, style, team, BANNER_MS, text.as_bytes()) {
                        plain.push(p);
                    }
                }
                say(zone, &plain, &text);
            }
            Effect::ResetFlags => {
                // the arena's own flag game, with no winner; nothing when a
                // module runs the flags or there is no flag game
                if own_flag_game(zone, arena) {
                    flagcore::flag_reset(zone, arena, -1, 0);
                }
            }
        }
    }
}

fn say(zone: &mut Zone, to: &[PlayerId], text: &str) {
    if to.is_empty() {
        return;
    }
    if let Some(chat) = zone.iface::<dyn crate::modules::chat::Chat>() {
        chat.send_set_message(zone, to, text);
    }
}

/// Holds a `set` or `clear` of timer `id` for each player who sees it; a
/// later one for the same id replaces one not yet sent.
fn hold(zone: &mut Zone, arena: ArenaId, id: &str, team: Option<u16>, kind: Held) {
    let to = audience(zone, arena, team);
    let Some(t) = zone.res.get_mut::<Timers>() else {
        return;
    };
    for p in to {
        let f = t.feeds.entry(p).or_default();
        // one not yet brought up to date gets the whole set when it is
        if f.synced.is_none() {
            continue;
        }
        f.held.retain(|(h, _)| h != id);
        f.held.push((id.to_owned(), kind));
    }
}

/// The `HUD_TIMER` set for the running timer `t`, `end` its end in ms.
fn set_payload(t: &Timer, end: u64, now: u64) -> Vec<u8> {
    let total = t.total_ms() as u32;
    hud::timer(
        &t.id,
        Some(&TimerView {
            id: &t.id,
            ms: end.saturating_sub(now).min(u64::from(total)) as u32,
            total_ms: total,
            running: true,
            anchor: t.anchor(),
            dx: t.place.dx,
            dy: t.place.dy,
            look: t.look_code(),
            colour: t.rgb(),
            freq: t.team.unwrap_or(NO_FREQ),
            label: &t.label,
        }),
    )
}

/// The `set` of the running timer `id`, when a player on `freq` sees it.
fn set_of(run: &Run, id: &str, freq: u16, now: u64) -> Option<Vec<u8>> {
    let i = run
        .running()
        .find(|&i| run.timers().get(i).is_some_and(|t| t.id == id))?;
    let t = &run.timers()[i];
    if t.team.is_some_and(|team| team != freq) {
        return None;
    }
    Some(set_payload(t, run.end(i)?, now))
}

/// The running timers player `p` on `freq` sees, by id, with their `set`.
fn visible(run: &Run, freq: u16, now: u64) -> Vec<(String, Vec<u8>)> {
    run.running()
        .filter_map(|i| {
            let t = run.timers().get(i)?;
            if t.team.is_some_and(|team| team != freq) {
                return None;
            }
            Some((t.id.clone(), set_payload(t, run.end(i)?, now)))
        })
        .collect()
}

/// What to send one player now, each with the pack it goes to: when their
/// arena, team or pack changed, a whole new set (outside the rate) after
/// clears for what no longer shows, every row to a pack that no longer
/// draws their timers; or else their held messages, clears first, as the
/// rate allows. Nothing is built when nothing is due.
fn due(f: &mut Feed, to: &Synced, run: &Run, now: u64) -> Sends {
    let mut out = Vec::new();
    if f.synced.as_ref() != Some(to) {
        f.held.clear();
        let want = visible(run, to.freq, now);
        let keep: BTreeSet<String> = want.iter().map(|(id, _)| id.clone()).collect();
        match f.synced.take() {
            // another pack draws them now: the old one keeps no stale row
            Some(old) if old.pack != to.pack => {
                for id in &f.shown {
                    out.push((old.pack.clone(), hud::timer(id, None)));
                }
            }
            _ => {
                for id in f.shown.difference(&keep) {
                    out.push((to.pack.clone(), hud::timer(id, None)));
                }
            }
        }
        out.extend(want.into_iter().map(|(_, b)| (to.pack.clone(), b)));
        f.shown = keep;
        f.synced = Some(to.clone());
        return out;
    }
    if f.held.is_empty() {
        return out;
    }
    while f
        .recent
        .front()
        .is_some_and(|&t| now.saturating_sub(t) >= WINDOW_MS)
    {
        f.recent.pop_front();
    }
    // clears first, so a pack never holds a seventeenth timer
    f.held.sort_by_key(|(_, k)| *k != Held::Clear);
    while f.recent.len() < MAX_PER_SEC && !f.held.is_empty() {
        let (id, kind) = f.held.remove(0);
        let payload = match kind {
            Held::Clear if f.shown.remove(&id) => hud::timer(&id, None),
            Held::Clear => continue,
            Held::Set => match set_of(run, &id, to.freq, now) {
                Some(b) => {
                    f.shown.insert(id);
                    b
                }
                // stopped since, and its clear is held or sent
                None => continue,
            },
        };
        f.recent.push_back(now);
        out.push((to.pack.clone(), payload));
    }
    out
}

/// Brings the feed of each player in `arena` whose pack shows nothing up to
/// date: their arena, team and pack as they are now. [`check`] skips an idle
/// arena, so a player who entered it while it had no timers was never
/// synced, and one synced before its timers were cleared may since have
/// changed team or pack; without this, the timers set now would reach them
/// all at once instead of at the rate.
fn sync_present(zone: &mut Zone, arena: ArenaId) {
    let present: Vec<(PlayerId, Synced)> = zone
        .players
        .in_arena(arena)
        .filter(|p| p.is_playing_in(arena))
        .filter_map(|p| {
            let pack = hud::timer_pack(zone, p.id)?;
            Some((
                p.id,
                Synced {
                    arena,
                    freq: p.freq,
                    pack,
                },
            ))
        })
        .collect();
    let t = zone.res.get_or_default::<Timers>();
    for (p, to) in present {
        let f = t.feeds.entry(p).or_default();
        if f.shown.is_empty() {
            f.held.clear();
            f.synced = Some(to);
        }
    }
}

/// Whether an arena has nothing to send anyone: it has no timers, and no
/// player's feed there holds a message or shows a row. [`check`] then
/// skips gathering its players and their packs.
fn idle(zone: &Zone, arena: ArenaId) -> bool {
    let Some(t) = zone.res.get::<Timers>() else {
        return true;
    };
    t.arenas
        .get(&arena)
        .is_none_or(|a| a.run.timers().is_empty())
        && !t.feeds.values().any(|f| {
            f.synced.as_ref().is_some_and(|s| s.arena == arena)
                && (!f.held.is_empty() || !f.shown.is_empty())
        })
}

/// Every 100 ms: timers that reached 0 run out, then each player whose
/// pack reads `HUD_TIMER` is sent what is due.
pub(super) fn check(zone: &mut Zone) {
    let now = now_ms(zone);
    let ids: Vec<ArenaId> = match zone.res.get::<Timers>() {
        Some(t) => t.arenas.keys().copied().collect(),
        None => return,
    };
    for arena in ids {
        let Some(a) = zone
            .res
            .get_mut::<Timers>()
            .and_then(|t| t.arenas.get_mut(&arena))
        else {
            continue;
        };
        let effects = a.run.tick(now);
        if !effects.is_empty() {
            let timers = a.run.timers().to_vec();
            carry_out(zone, arena, &timers, effects);
        }
        if idle(zone, arena) {
            continue;
        }
        if let Some(t) = zone.res.get_mut::<Timers>() {
            t.gathered += 1;
        }
        let holders: Vec<(PlayerId, Synced)> = zone
            .players
            .in_arena(arena)
            .filter(|p| p.is_playing_in(arena))
            .filter_map(|p| {
                let pack = hud::timer_pack(zone, p.id)?;
                Some((
                    p.id,
                    Synced {
                        arena,
                        freq: p.freq,
                        pack,
                    },
                ))
            })
            .collect();
        let sends: Vec<(PlayerId, Sends)> = {
            let Some(Timers { arenas, feeds, .. }) = zone.res.get_mut::<Timers>() else {
                return;
            };
            let Some(a) = arenas.get(&arena) else {
                continue;
            };
            holders
                .into_iter()
                .map(|(p, to)| (p, due(feeds.entry(p).or_default(), &to, &a.run, now)))
                .filter(|(_, out)| !out.is_empty())
                .collect()
        };
        for (p, out) in sends {
            for (pack, b) in out {
                extension::send_data(zone, p, &pack, &b);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::zonelink::timers::{check as check_timers, parse};
    use serde_json::json;

    fn zone() -> Zone {
        let cfg = crate::config::ConfigManager::new(crate::config::MemSource::new([(
            "conf/global.conf",
            "",
        )]))
        .expect("cfg");
        Zone::new(cfg, crate::module::ModuleCatalog::default())
    }

    #[test]
    fn an_arena_with_no_timers_and_nothing_to_send_is_skipped() {
        let mut z = zone();
        let (quiet, busy) = (ArenaId(1), ArenaId(2));
        let mut t = Timers::default();
        for (a, r) in [(quiet, run(json!([]))), (busy, sixteen())] {
            t.arenas.insert(
                a,
                Arena {
                    run: r,
                    players: BTreeSet::new(),
                },
            );
        }
        z.res.insert(t);
        check(&mut z);
        let gathered = |z: &Zone| z.res.get::<Timers>().expect("timers").gathered;
        assert_eq!(gathered(&z), 1, "only the arena with timers");
        // a feed there still showing a row (its timers just replaced by
        // none): the arena is gathered until the clear is sent
        let t = z.res.get_mut::<Timers>().expect("timers");
        let mut f = Feed {
            synced: Some(Synced {
                arena: quiet,
                freq: 0,
                pack: "p".into(),
            }),
            ..Feed::default()
        };
        f.shown.insert("a".into());
        t.feeds.insert(PlayerId(0), f);
        check(&mut z);
        assert_eq!(gathered(&z), 3);
        assert!(!idle(&z, quiet));
        z.res.get_mut::<Timers>().expect("timers").feeds.clear();
        assert!(idle(&z, quiet));
        assert!(!idle(&z, busy));
    }

    #[test]
    fn public_arenas_keep_their_timers_in_the_public_folder() {
        assert_eq!(folder_of("0"), crate::arena::PUBLIC_BASENAME);
        assert_eq!(folder_of("12"), crate::arena::PUBLIC_BASENAME);
        assert_eq!(folder_of("Rift"), "rift");
        assert_eq!(
            folder_of("field1"),
            "field1",
            "an owner arena keeps its name"
        );
    }

    fn run(v: serde_json::Value) -> Run {
        Run::new(check_timers(&parse(&v).expect("shape")).expect("values"))
    }

    fn sixteen() -> Run {
        let list: Vec<_> = (0..16)
            .map(|i| json!({"id": format!("t{i:02}"), "label": "T", "seconds": 60}))
            .collect();
        run(serde_json::Value::Array(list))
    }

    fn to(arena: u32, freq: u16, pack: &str) -> Synced {
        Synced {
            arena: ArenaId(arena),
            freq,
            pack: pack.into(),
        }
    }

    /// The payloads of what `due` sends, all to pack `p`.
    fn on_p(out: Vec<(String, Vec<u8>)>) -> Vec<Vec<u8>> {
        out.into_iter()
            .map(|(pack, b)| {
                assert_eq!(pack, "p");
                b
            })
            .collect()
    }

    fn op(b: &[u8]) -> (u8, String) {
        (
            b[1],
            String::from_utf8_lossy(&b[3..3 + b[2] as usize]).into_owned(),
        )
    }

    #[test]
    fn entering_sends_every_visible_timer_at_once() {
        let mut r = sixteen();
        r.trigger(&Trigger::Set, 0);
        let mut f = Feed::default();
        let out = on_p(due(&mut f, &to(1, 0, "p"), &r, 500));
        assert_eq!(out.len(), 16, "outside the rate");
        assert!(out.iter().all(|b| b[0] == hud::HUD_TIMER && b[1] == 1));
        // the time left when it was sent
        assert_eq!(
            u32::from_le_bytes(out[0][6..10].try_into().expect("ms")),
            59_500
        );
    }

    #[test]
    fn changes_are_held_at_ten_a_second_clears_first_never_dropped() {
        let mut r = sixteen();
        let a = to(1, 0, "p");
        let mut f = Feed::default();
        assert!(due(&mut f, &a, &r, 0).is_empty(), "nothing runs yet");
        r.trigger(&Trigger::Set, 0);
        for i in 0..16 {
            f.held.push((format!("t{i:02}"), Held::Set));
        }
        let first = on_p(due(&mut f, &a, &r, 100));
        assert_eq!(first.len(), 10);
        assert!(
            due(&mut f, &a, &r, 1050).is_empty(),
            "a second has not passed since they went"
        );
        // a clear for a shown timer goes before the held sets
        f.held.push(("t00".into(), Held::Clear));
        r.trigger(&Trigger::Set, 1000);
        let next = on_p(due(&mut f, &a, &r, 1100));
        assert_eq!(next.len(), 7);
        assert_eq!(op(&next[0]), (0, "t00".into()));
        assert!(next[1..].iter().all(|b| b[1] == 1));
        assert_eq!(f.shown.len(), 15);
        assert!(f.held.is_empty());
    }

    #[test]
    fn a_later_message_replaces_a_held_one_and_a_stopped_set_is_not_sent() {
        let mut r = run(json!([{"id": "a", "label": "A", "seconds": 5, "stop": ["empty"]}]));
        let a = to(1, 0, "p");
        let mut f = Feed::default();
        due(&mut f, &a, &r, 0);
        r.trigger(&Trigger::Set, 0);
        f.held.push(("a".into(), Held::Set));
        r.trigger(&Trigger::Empty, 10);
        f.held.retain(|(h, _)| h != "a");
        f.held.push(("a".into(), Held::Clear));
        // never shown, so its clear is not needed either
        assert!(due(&mut f, &a, &r, 20).is_empty());
    }

    #[test]
    fn a_new_team_gets_clears_for_the_old_team_then_sets() {
        let mut r = run(json!([
            {"id": "red", "label": "Red", "seconds": 60, "team": 0},
            {"id": "blue", "label": "Blue", "seconds": 60, "team": 1},
            {"id": "all", "label": "All", "seconds": 60},
        ]));
        r.trigger(&Trigger::Set, 0);
        let mut f = Feed::default();
        let first: Vec<_> = on_p(due(&mut f, &to(1, 0, "p"), &r, 0))
            .iter()
            .map(|b| op(b))
            .collect();
        assert_eq!(first, vec![(1, "red".into()), (1, "all".into())]);
        let moved: Vec<_> = on_p(due(&mut f, &to(1, 1, "p"), &r, 10))
            .iter()
            .map(|b| op(b))
            .collect();
        assert_eq!(
            moved,
            vec![(0, "red".into()), (1, "blue".into()), (1, "all".into())]
        );
    }

    #[test]
    fn the_window_slides_rather_than_resetting_each_calendar_second() {
        let mut r = sixteen();
        let a = to(1, 0, "p");
        let mut f = Feed::default();
        due(&mut f, &a, &r, 0);
        r.trigger(&Trigger::Set, 0);
        for i in 0..16 {
            f.held.push((format!("t{i:02}"), Held::Set));
        }
        assert_eq!(due(&mut f, &a, &r, 900).len(), 10);
        // a new calendar second, but not a second since they went
        assert!(due(&mut f, &a, &r, 1000).is_empty());
        assert!(due(&mut f, &a, &r, 1899).is_empty());
        assert_eq!(due(&mut f, &a, &r, 1900).len(), 6);
    }

    #[test]
    fn another_pack_taking_over_clears_the_old_one_and_gets_the_whole_set() {
        let mut r = run(json!([
            {"id": "a", "label": "A", "seconds": 60},
            {"id": "b", "label": "B", "seconds": 60},
        ]));
        r.trigger(&Trigger::Set, 0);
        let mut f = Feed::default();
        assert_eq!(due(&mut f, &to(1, 0, "first"), &r, 0).len(), 2);
        // nothing changed: nothing is sent
        assert!(due(&mut f, &to(1, 0, "first"), &r, 100).is_empty());
        let out: Vec<(String, (u8, String))> = due(&mut f, &to(1, 0, "second"), &r, 200)
            .into_iter()
            .map(|(p, b)| (p, op(&b)))
            .collect();
        assert_eq!(
            out,
            vec![
                ("first".into(), (0, "a".into())),
                ("first".into(), (0, "b".into())),
                ("second".into(), (1, "a".into())),
                ("second".into(), (1, "b".into())),
            ]
        );
        // a clear now reaches the pack that shows it
        f.held.push(("a".into(), Held::Clear));
        let out = due(&mut f, &to(1, 0, "second"), &r, 300);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "second");
    }

    #[test]
    fn the_set_matches_game_huds_example() {
        let t = &check_timers(
            &parse(&json!([{"id": "wave", "label": "Next wave", "seconds": 300,
                "place": {"anchor": "tc", "dx": 0, "dy": 48}, "colour": "#ffc83c"}]))
            .expect("shape"),
        )
        .expect("values")[0];
        let b = set_payload(t, 300_000, 0);
        let want: Vec<u8> = [
            &[0x0e, 0x01, 0x04][..],
            b"wave",
            &[
                0xe0, 0x93, 0x04, 0x00, 0xe0, 0x93, 0x04, 0x00, 0x01, 0x01, 0x00, 0x00, 0x30, 0x00,
                0x00,
            ],
            &[0xff, 0xc8, 0x3c, 0xff, 0xff, 0x09],
            b"Next wave",
        ]
        .concat();
        assert_eq!(b, want);
        assert_eq!(
            hud::timer("wave", None),
            vec![0x0e, 0x00, 0x04, b'w', b'a', b'v', b'e']
        );
    }
}
