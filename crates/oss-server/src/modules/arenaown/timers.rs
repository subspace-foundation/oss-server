//! The zone's side of owner timers (zone-link 0.32.0): each live arena's
//! timers run from the triggers that happen in it, and their effects reach
//! the players. The timers' rules and how they run are
//! [`crate::modules::zonelink::timers`]; here are the triggers (the arena
//! loaded or its timers set, its first player in and last out, a win of its
//! own flag game, a goal) and `HUD_TIMER` (game-hud 0.4.0), sent to the
//! players whose pack reads it, at most 10 a second each, held and never
//! dropped, clears first.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use crate::arena::{ArenaId, ArenaStatus};
use crate::lua::hud::{self, NO_FREQ, Style, TimerView};
use crate::modules::extension;
use crate::modules::flagcore::{self, FlagGame};
use crate::modules::zonelink::timers::{BANNER_MS, Effect, Run, Timer, Trigger};
use crate::player::PlayerId;
use crate::zone::Zone;

/// How often timers are looked at, in ticks (100 ms).
pub const CHECK: u64 = 10;
/// The most `HUD_TIMER`s a player is sent in a second for timers that
/// start, stop or change.
pub const MAX_PER_SEC: u32 = 10;

/// A `HUD_TIMER` waiting for a player's rate to allow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Set,
    Clear,
}

/// What one player has been sent of their arena's timers.
#[derive(Debug, Default)]
struct Feed {
    /// The arena and team it was last brought up to date for: a change of
    /// either (entering, a new team) sends the whole set again, outside
    /// the rate.
    synced: Option<(ArenaId, u16)>,
    /// The timer ids the player's pack shows.
    shown: BTreeSet<String>,
    /// Held messages, in order; one per id, the latest.
    held: Vec<(String, Held)>,
    /// The second of the rate window, and how many were sent in it.
    second: u64,
    sent: u32,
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
}

fn now_ms(zone: &Zone) -> u64 {
    zone.now().0 * (1000 / crate::time::TICKS_PER_SECOND)
}

/// The arena's timers as the zone keeps them; none when they can't be
/// read (that is logged).
fn kept(zone: &Zone, arena: ArenaId) -> Vec<Timer> {
    let Some(name) = zone.arenas.get(arena).map(|a| a.name.to_ascii_lowercase()) else {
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
            if f.synced.is_some_and(|(a, _)| a == arena) {
                *f = Feed::default();
            }
        }
    }
}

/// `set_arena_timers` replaced the timers of the arena named `name`: in
/// each of its live arenas every running timer becomes idle (its `clear`
/// sent), the new list goes in, and then `set` happens.
pub(super) fn replaced(zone: &mut Zone, name: &str) {
    let ids: Vec<ArenaId> = zone
        .arenas
        .iter()
        .filter(|a| a.name.eq_ignore_ascii_case(name) && a.status == ArenaStatus::Running)
        .map(|a| a.id)
        .collect();
    for arena in ids {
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

/// What to send one player now: a whole new set when their arena or team
/// changed or they just got the pack (clears first, outside the rate), or
/// else their held messages, clears first, as the rate allows.
fn due(f: &mut Feed, arena: ArenaId, freq: u16, run: &Run, now: u64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let want = visible(run, freq, now);
    if f.synced != Some((arena, freq)) {
        f.held.clear();
        let keep: BTreeSet<String> = want.iter().map(|(id, _)| id.clone()).collect();
        for id in f.shown.difference(&keep) {
            out.push(hud::timer(id, None));
        }
        out.extend(want.into_iter().map(|(_, b)| b));
        f.shown = keep;
        f.synced = Some((arena, freq));
        return out;
    }
    let second = now / 1000;
    if second != f.second {
        f.second = second;
        f.sent = 0;
    }
    // clears first, so a pack never holds a seventeenth timer
    f.held.sort_by_key(|(_, k)| *k != Held::Clear);
    while f.sent < MAX_PER_SEC && !f.held.is_empty() {
        let (id, kind) = f.held.remove(0);
        let payload = match kind {
            Held::Clear if f.shown.remove(&id) => hud::timer(&id, None),
            Held::Clear => continue,
            Held::Set => match want.iter().find(|(w, _)| *w == id) {
                Some((_, b)) => {
                    f.shown.insert(id);
                    b.clone()
                }
                // stopped since, and its clear is held or sent
                None => continue,
            },
        };
        f.sent += 1;
        out.push(payload);
    }
    out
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
        let holders: Vec<(PlayerId, u16, String)> = zone
            .players
            .in_arena(arena)
            .filter(|p| p.is_playing_in(arena))
            .filter_map(|p| Some((p.id, p.freq, hud::timer_pack(zone, p.id)?)))
            .collect();
        for (p, freq, pack) in holders {
            let sends = {
                let Some(t) = zone.res.get_mut::<Timers>() else {
                    return;
                };
                let Some(a) = t.arenas.get(&arena) else { break };
                let run = a.run.clone();
                due(t.feeds.entry(p).or_default(), arena, freq, &run, now)
            };
            for b in sends {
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

    fn run(v: serde_json::Value) -> Run {
        Run::new(check_timers(&parse(&v).expect("shape")).expect("values"))
    }

    fn sixteen() -> Run {
        let list: Vec<_> = (0..16)
            .map(|i| json!({"id": format!("t{i:02}"), "label": "T", "seconds": 60}))
            .collect();
        run(serde_json::Value::Array(list))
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
        let a = ArenaId(1);
        let out = due(&mut f, a, 0, &r, 500);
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
        let a = ArenaId(1);
        let mut f = Feed::default();
        assert!(due(&mut f, a, 0, &r, 0).is_empty(), "nothing runs yet");
        r.trigger(&Trigger::Set, 0);
        for i in 0..16 {
            f.held.push((format!("t{i:02}"), Held::Set));
        }
        let first = due(&mut f, a, 0, &r, 100);
        assert_eq!(first.len(), 10);
        assert!(
            due(&mut f, a, 0, &r, 900).is_empty(),
            "the second is used up"
        );
        // a clear for a shown timer goes before the held sets
        f.held.push(("t00".into(), Held::Clear));
        r.trigger(&Trigger::Set, 1000);
        let next = due(&mut f, a, 0, &r, 1000);
        assert_eq!(next.len(), 7);
        assert_eq!(op(&next[0]), (0, "t00".into()));
        assert!(next[1..].iter().all(|b| b[1] == 1));
        assert_eq!(f.shown.len(), 15);
        assert!(f.held.is_empty());
    }

    #[test]
    fn a_later_message_replaces_a_held_one_and_a_stopped_set_is_not_sent() {
        let mut r = run(json!([{"id": "a", "label": "A", "seconds": 5, "stop": ["empty"]}]));
        let a = ArenaId(1);
        let mut f = Feed::default();
        due(&mut f, a, 0, &r, 0);
        r.trigger(&Trigger::Set, 0);
        f.held.push(("a".into(), Held::Set));
        r.trigger(&Trigger::Empty, 10);
        f.held.retain(|(h, _)| h != "a");
        f.held.push(("a".into(), Held::Clear));
        // never shown, so its clear is not needed either
        assert!(due(&mut f, a, 0, &r, 20).is_empty());
    }

    #[test]
    fn a_new_team_gets_clears_for_the_old_team_then_sets() {
        let mut r = run(json!([
            {"id": "red", "label": "Red", "seconds": 60, "team": 0},
            {"id": "blue", "label": "Blue", "seconds": 60, "team": 1},
            {"id": "all", "label": "All", "seconds": 60},
        ]));
        r.trigger(&Trigger::Set, 0);
        let a = ArenaId(1);
        let mut f = Feed::default();
        let first: Vec<_> = due(&mut f, a, 0, &r, 0).iter().map(|b| op(b)).collect();
        assert_eq!(first, vec![(1, "red".into()), (1, "all".into())]);
        let moved: Vec<_> = due(&mut f, a, 1, &r, 10).iter().map(|b| op(b)).collect();
        assert_eq!(
            moved,
            vec![(0, "red".into()), (1, "blue".into()), (1, "all".into())]
        );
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
