//! `rewards`: money and experience for playing, paid into the `items`
//! wallet, and staff commands to adjust wallets.
//!
//! Attach it to an arena (`Modules:AttachModules`) where `items` is attached
//! too; in other arenas it pays nothing. Every amount is read from the
//! arena's `[Rewards]` section when the event happens, so a settings change
//! applies at once. Each amount defaults to 0: attaching the module changes
//! nothing until the arena sets some. A negative amount takes away (a
//! penalty), never below 0.
//!
//! ```ini
//! [Rewards]
//! KillMoney = 0          ; to the killer
//! KillExp = 0
//! FlagPickupMoney = 0    ; to a player picking a flag up from the map
//! FlagPickupExp = 0
//! FlagWinMoney = 0       ; to each player in a ship on the team that won
//! FlagWinExp = 0         ; the flag game
//! GoalMoney = 0          ; to the player who scored a goal
//! GoalExp = 0
//! GoalTeamMoney = 0      ; to the scorer's teammates in ships
//! GoalTeamExp = 0
//! OnlineMoney = 0        ; every OnlineInterval seconds of play
//! OnlineExp = 0
//! OnlineInterval = 0     ; seconds; 0 = off
//! OnlineSpectators = 0   ; 1: time spent spectating counts too
//! MinPlayers = 2         ; every reward needs this many players in ships
//! ```
//!
//! Nothing is paid while fewer than `MinPlayers` players (fake players not
//! counted) are in ships in the arena; that holds for time online too, so a
//! lone ship can't earn by idling. A kill pays nothing when the victim is a
//! teammate, the killer themself or a fake player.
//!
//! **Time online** counts the seconds a player spends in the arena in a ship
//! (or spectating too, with `OnlineSpectators = 1`) while `MinPlayers` is
//! met. The count pauses, and is kept, while the player spectates or the
//! arena is below `MinPlayers`; it restarts from 0 when they leave the arena.
//! Each payment takes `OnlineInterval` counted seconds. A player's first
//! payment comes up to `OnlineInterval - 1` seconds later than that (by
//! player id), so players who arrive together are not all paid on the same
//! tick; after that they are paid every `OnlineInterval` counted seconds.
//!
//! Payments go through [`items::change_wallets`]: each payee gets one ledger
//! row holding both the money and the experience paid, a payment to many
//! players (a flag win, a goal's team, one second's online payments) is one
//! database transaction, and balances saturate at 0 and `u32::MAX`.
//!
//! **Notices.** A player holding the shop pack, in an arena where the shop
//! runs, is told why their wallet moved: a `REWARD` (shop 0.2.0) with the
//! change as made, then the `INVENTORY` with the new totals. Its reason is
//! `kill` (the text names the ship killed), `play_time` for time online,
//! `objective` for a flag pickup, a flag win, a goal and a goal's team (the
//! text says which), and `staff` for `?give`, `?giveexp` and `?setmoney` (the
//! text is the reason given, if any). A payment that changes nothing, such
//! as a fine to an empty wallet, sends nothing. Classic clients see no change.
//!
//! **Staff commands**, loaded zone-wide:
//!
//! - `?give <amount> [reason]` adds money (a negative amount takes it away);
//! - `?giveexp <amount> [reason]` does the same for experience;
//! - `?setmoney <amount> [reason]` sets money;
//! - `?showmoney [count]` shows money, experience and the last ledger rows
//!   (default 10, at most 50); without a target, the sender's own.
//!
//! The target is the player a command is sent to privately, or the `name:`
//! in front of the arguments (`?give Some Pilot:500 event prize`). Only
//! players who are online have a wallet to change.
//!
//! Wallets are zone-wide, so these commands need the capability twice:
//! `cmdman` checks the sender's current group as for any command
//! (`cmd_<name>`, `privcmd_<name>` or `rprivcmd_<name>`), and the module
//! checks that their **global** group (the `[(global)]` section of the staff
//! list) has `cmd_<name>` or, sent privately, `privcmd_<name>`. So staff
//! named only for one arena can change no wallet, their own included, and
//! can read no other player's; `?showmoney` with no target shows the
//! sender's own wallet and needs only `cmdman`'s check.
//!
//! The global check reads the staff list's `[(global)]` section and nothing
//! else. Staff whose group comes from anywhere else are refused these
//! commands even if that group has the capability: a group logged in to with
//! `?grplogin`, a temporary `?setgroup -t`, or a `?setgroup` without `-a`
//! (which sets the group for one arena). A `?setgroup -a`, or an entry in
//! `[(global)]`, lets them change wallets.
//!
//! The bundled groupdefs give `showmoney` to mod and everything to
//! smod; sysop and god include smod's lines. The ledger reason records which
//! staff member made each change.

use std::collections::{HashMap, HashSet};

use crate::arena::ArenaId;
use crate::commands::{Invocation, Target};
use crate::module::{Module, ModuleError};
use crate::player::{ClientKind, PlayerId, PlayerStatus};
use crate::registry::{Owner, Scope};
use crate::timers::TimerId;
use crate::zone::Zone;

use super::balls::Goal;
use super::capman::Capabilities;
use super::chat::message;
use super::flagcore::{FlagGain, FlagReset, GainHow};
use super::game::KillAnnounced;
use super::items::{self, Notice};
use oss_proto::ext::shop::reason;

/// Default `Rewards:MinPlayers`.
pub const DEFAULT_MIN_PLAYERS: i32 = 2;
/// Ledger rows `?showmoney` lists by default.
pub const SHOW_DEFAULT: usize = 10;
/// Most ledger rows `?showmoney` lists.
pub const SHOW_MAX: usize = 50;
/// Ticks per second.
const SECOND: u64 = 100;

/// A reward's money and experience, read from `[Rewards] <name>Money` and
/// `<name>Exp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Amount {
    /// Money.
    pub money: i64,
    /// Experience.
    pub exp: i64,
}

impl Amount {
    fn is_zero(self) -> bool {
        self.money == 0 && self.exp == 0
    }
}

/// The `[Rewards]` amount called `name` in `arena`.
pub fn amount(zone: &Zone, arena: ArenaId, name: &str) -> Amount {
    zone.arenas
        .get(arena)
        .map_or_else(Amount::default, |a| Amount {
            money: i64::from(a.cfg.get_int("Rewards", &format!("{name}Money"), 0)),
            exp: i64::from(a.cfg.get_int("Rewards", &format!("{name}Exp"), 0)),
        })
}

fn setting(zone: &Zone, arena: ArenaId, key: &str, default: i32) -> i32 {
    zone.arenas
        .get(arena)
        .map_or(default, |a| a.cfg.get_int("Rewards", key, default))
}

fn is_fake(zone: &Zone, p: PlayerId) -> bool {
    zone.players
        .get(p)
        .is_none_or(|p| p.kind == ClientKind::Fake)
}

/// Players in `arena` who are in a ship (not spectating, not fake).
fn in_ships(zone: &Zone, arena: ArenaId) -> Vec<(PlayerId, u16)> {
    zone.players
        .iter()
        .filter(|p| {
            p.status == PlayerStatus::Playing
                && p.arena == Some(arena)
                && !p.ship.is_spec()
                && p.kind != ClientKind::Fake
        })
        .map(|p| (p.id, p.freq))
        .collect()
}

/// Whether rewards are paid in `arena` now: `items` runs there and at least
/// `MinPlayers` are in ships.
fn pays(zone: &Zone, arena: ArenaId) -> bool {
    let min = setting(zone, arena, "MinPlayers", DEFAULT_MIN_PLAYERS);
    items::runs_in(zone, arena)
        && i64::try_from(in_ships(zone, arena).len()).unwrap_or(i64::MAX) >= i64::from(min)
}

/// Pays `a` to every player in `to`, in one transaction, with `notice` for
/// pack holders.
fn pay(zone: &mut Zone, to: &[PlayerId], a: Amount, why: &str, notice: &Notice) {
    if a.is_zero() || to.is_empty() {
        return;
    }
    let changes: Vec<(PlayerId, i64, i64)> = to.iter().map(|&p| (p, a.money, a.exp)).collect();
    items::reward_wallets(zone, &changes, why, notice);
}

fn freq_of(zone: &Zone, player: PlayerId) -> Option<u16> {
    zone.players.get(player).map(|p| p.freq)
}

fn on_kill(zone: &mut Zone, ev: &KillAnnounced) {
    if ev.killer == ev.killed || is_fake(zone, ev.killed) || !pays(zone, ev.arena) {
        return;
    }
    let (Some(kf), Some(df)) = (freq_of(zone, ev.killer), freq_of(zone, ev.killed)) else {
        return;
    };
    if kf == df {
        return;
    }
    let a = amount(zone, ev.arena, "Kill");
    let victim = name_of(zone, ev.killed);
    pay(
        zone,
        &[ev.killer],
        a,
        "kill",
        &Notice::new(reason::KILL, victim),
    );
}

fn on_flag_gain(zone: &mut Zone, ev: &FlagGain) {
    if !matches!(ev.how, GainHow::Pickup) || !pays(zone, ev.arena) {
        return;
    }
    let a = amount(zone, ev.arena, "FlagPickup");
    let n = Notice::new(reason::OBJECTIVE, "flag pickup");
    pay(zone, &[ev.player], a, "flag pickup", &n);
}

fn on_flag_reset(zone: &mut Zone, ev: &FlagReset) {
    if ev.freq < 0 || !pays(zone, ev.arena) {
        return;
    }
    let a = amount(zone, ev.arena, "FlagWin");
    let winners: Vec<PlayerId> = in_ships(zone, ev.arena)
        .into_iter()
        .filter(|&(_, f)| i32::from(f) == i32::from(ev.freq))
        .map(|(p, _)| p)
        .collect();
    let n = Notice::new(reason::OBJECTIVE, "flag win");
    pay(zone, &winners, a, "flag win", &n);
}

fn on_goal(zone: &mut Zone, ev: &Goal) {
    if !pays(zone, ev.arena) {
        return;
    }
    let Some(freq) = freq_of(zone, ev.player) else {
        return;
    };
    let scorer = amount(zone, ev.arena, "Goal");
    let n = Notice::new(reason::OBJECTIVE, "goal");
    pay(zone, &[ev.player], scorer, "goal", &n);
    let team = amount(zone, ev.arena, "GoalTeam");
    let mates: Vec<PlayerId> = in_ships(zone, ev.arena)
        .into_iter()
        .filter(|&(p, f)| f == freq && p != ev.player)
        .map(|(p, _)| p)
        .collect();
    let n = Notice::new(reason::OBJECTIVE, "team goal");
    pay(zone, &mates, team, "goal team", &n);
}

/// Per arena: the online timer and each player's counted seconds towards
/// the next online payment (negative at first: the stagger).
#[derive(Default)]
struct Online {
    timer: Option<TimerId>,
    seconds: HashMap<PlayerId, i64>,
}

/// Runs once a second for an attached arena.
fn online_tick(zone: &mut Zone, arena: ArenaId) -> bool {
    if zone.arenas.get(arena).is_none() {
        return false;
    }
    let interval = i64::from(setting(zone, arena, "OnlineInterval", 0));
    let a = amount(zone, arena, "Online");
    if interval <= 0 || a.is_zero() || !items::runs_in(zone, arena) {
        if let Some(o) = zone
            .arenas
            .get_mut(arena)
            .and_then(|x| x.ext.get_mut::<Online>())
        {
            o.seconds.clear();
        }
        return true;
    }
    let spectators = setting(zone, arena, "OnlineSpectators", 0) != 0;
    let paying = pays(zone, arena);
    // Everyone in the arena keeps their count; the eligible add a second.
    let mut present: HashSet<PlayerId> = HashSet::new();
    let mut counting: Vec<PlayerId> = Vec::new();
    for p in zone.players.iter() {
        if p.status != PlayerStatus::Playing || p.arena != Some(arena) || p.kind == ClientKind::Fake
        {
            continue;
        }
        present.insert(p.id);
        if paying && (spectators || !p.ship.is_spec()) {
            counting.push(p.id);
        }
    }
    let Some(o) = zone
        .arenas
        .get_mut(arena)
        .and_then(|x| x.ext.get_mut::<Online>())
    else {
        return true;
    };
    o.seconds.retain(|p, _| present.contains(p));
    let mut due = Vec::new();
    for p in counting {
        let s = o
            .seconds
            .entry(p)
            .or_insert_with(|| -(i64::from(p.0) % interval));
        *s += 1;
        if *s >= interval {
            *s = 0;
            due.push(p);
        }
    }
    pay(zone, &due, a, "online", &Notice::new(reason::PLAY_TIME, ""));
    true
}

// ---- staff commands ---------------------------------------------------------

/// The player a staff command is aimed at, and the arguments left after the
/// `name:` prefix if one named them.
fn target<'a>(zone: &Zone, inv: &Invocation<'a>) -> Result<(PlayerId, &'a str), String> {
    if let Target::Player(p) = inv.target {
        return Ok((p, inv.params.trim()));
    }
    let Some((name, rest)) = inv.params.split_once(':') else {
        return Err(format!(
            "Send ?{} to a player privately, or start with their name and a colon.",
            inv.name
        ));
    };
    let name = name.trim();
    match zone.players.find_by_name(name) {
        Some(p) => Ok((p.id, rest.trim())),
        None => Err(format!("{name} is not online.")),
    }
}

fn name_of(zone: &Zone, p: PlayerId) -> String {
    zone.players
        .get(p)
        .map_or_else(|| "?".to_string(), |p| p.name.clone())
}

/// Whether the sender's global group has the command's capability: wallets
/// are zone-wide, so a group given only for one arena is not enough.
fn global_staff(zone: &mut Zone, inv: &Invocation<'_>) -> bool {
    let prefix = match inv.target {
        Target::Player(_) => "privcmd",
        _ => "cmd",
    };
    let cap = format!("{prefix}_{}", inv.name);
    let name = name_of(zone, inv.sender);
    match zone.iface::<dyn Capabilities>() {
        Some(cm) => cm.has_capability_by_name(zone, &name, &cap),
        None => true,
    }
}

const NOT_GLOBAL: &str = "Wallets are zone-wide: this needs zone-wide staff rights.";

/// `<amount> [reason]`.
fn amount_and_reason(params: &str) -> Option<(&str, &str)> {
    let params = params.trim();
    let (n, reason) = params
        .split_once(char::is_whitespace)
        .unwrap_or((params, ""));
    (!n.is_empty()).then(|| (n, reason.trim()))
}

fn staff_reason(zone: &Zone, inv: &Invocation<'_>, what: &str, reason: &str) -> String {
    let by = name_of(zone, inv.sender);
    if reason.is_empty() {
        format!("{what} by {by}")
    } else {
        format!("{what} by {by}: {reason}")
    }
}

#[derive(Clone, Copy)]
enum Adjust {
    Money,
    Exp,
    SetMoney,
}

fn c_adjust(zone: &mut Zone, inv: &Invocation<'_>, kind: Adjust) {
    let me = inv.sender;
    if !global_staff(zone, inv) {
        return message(zone, me, NOT_GLOBAL);
    }
    let (who, rest) = match target(zone, inv) {
        Ok(t) => t,
        Err(e) => return message(zone, me, &e),
    };
    let usage = match kind {
        Adjust::Money => "Usage: ?give <amount> [reason]",
        Adjust::Exp => "Usage: ?giveexp <amount> [reason]",
        Adjust::SetMoney => "Usage: ?setmoney <amount> [reason]",
    };
    let Some((n, reason)) = amount_and_reason(rest) else {
        return message(zone, me, usage);
    };
    let (Some(now_money), Some(now_exp)) = (items::money(zone, who), items::exp(zone, who)) else {
        let name = name_of(zone, who);
        return message(zone, me, &format!("{name} has no wallet right now."));
    };
    let (money, exp, what) = match kind {
        Adjust::Money | Adjust::Exp => {
            let Ok(n) = n.parse::<i64>() else {
                return message(zone, me, usage);
            };
            if n == 0 {
                return message(zone, me, "Nothing to change.");
            }
            match kind {
                Adjust::Money => (n, 0, "give"),
                _ => (0, n, "giveexp"),
            }
        }
        Adjust::SetMoney => {
            let Ok(n) = n.parse::<u32>() else {
                return message(zone, me, "The amount must be 0 to 4294967295.");
            };
            (i64::from(n) - i64::from(now_money), 0, "setmoney")
        }
    };
    let name = name_of(zone, who);
    if money == 0 && exp == 0 {
        return message(
            zone,
            me,
            &format!("{name} already has {now_money}. Experience: {now_exp}."),
        );
    }
    let why = staff_reason(zone, inv, what, reason);
    let notice = Notice::new(reason::STAFF, reason);
    match items::reward_wallets(zone, &[(who, money, exp)], &why, &notice)
        .into_iter()
        .next()
        .flatten()
    {
        Some(items::Applied {
            money: m,
            exp: e,
            money_delta: dm,
            exp_delta: de,
        }) => {
            tracing::info!(target: "rewards", by = %name_of(zone, me), to = %name, money = dm, exp = de, "wallet changed by staff");
            message(zone, me, &format!("{name} now has {m}. Experience: {e}."));
        }
        None => message(
            zone,
            me,
            &format!("The change to {name}'s wallet could not be stored."),
        ),
    }
}

fn c_showmoney(zone: &mut Zone, inv: &Invocation<'_>) {
    let me = inv.sender;
    let (who, rest) = match inv.target {
        Target::Player(p) => (p, inv.params.trim()),
        _ if inv.params.contains(':') => match target(zone, inv) {
            Ok(t) => t,
            Err(e) => return message(zone, me, &e),
        },
        _ => (me, inv.params.trim()),
    };
    if who != me && !global_staff(zone, inv) {
        return message(zone, me, NOT_GLOBAL);
    }
    let count = if rest.is_empty() {
        SHOW_DEFAULT
    } else {
        match rest.parse::<usize>() {
            Ok(n) if n >= 1 => n.min(SHOW_MAX),
            _ => return message(zone, me, "Usage: ?showmoney [count]"),
        }
    };
    let name = name_of(zone, who);
    let (Some(m), Some(e)) = (items::money(zone, who), items::exp(zone, who)) else {
        return message(zone, me, &format!("{name} has no wallet right now."));
    };
    message(zone, me, &format!("{name} has {m}. Experience: {e}."));
    let rows = items::ledger(zone, &name, count);
    if rows.is_empty() {
        return message(zone, me, "No ledger rows.");
    }
    for r in rows {
        let mut line = format!("{:+} money ({})", r.delta, r.balance);
        if r.exp_delta != 0 {
            line.push_str(&format!(", {:+} exp ({})", r.exp_delta, r.exp));
        }
        line.push_str(&format!(" - {}", r.reason));
        if r.item_id != 0 {
            line.push_str(&format!(" item {} x{}", r.item_id, r.count));
        }
        line.push_str(&format!(" - {}", r.at));
        message(zone, me, &line);
    }
}

/// The `rewards` module.
pub struct RewardsModule;

impl Module for RewardsModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.add_command(
            me,
            "give",
            None,
            Some("Module: rewards\nTargets: player\nArgs: <amount> [reason]\nAdds money to a player's wallet (negative takes it away). Send it privately, or start with name:\n"),
            |z, inv| c_adjust(z, inv, Adjust::Money),
        );
        zone.add_command(
            me,
            "giveexp",
            None,
            Some("Module: rewards\nTargets: player\nArgs: <amount> [reason]\nAdds experience to a player (negative takes it away). Send it privately, or start with name:\n"),
            |z, inv| c_adjust(z, inv, Adjust::Exp),
        );
        zone.add_command(
            me,
            "setmoney",
            None,
            Some("Module: rewards\nTargets: player\nArgs: <amount> [reason]\nSets a player's money. Send it privately, or start with name:\n"),
            |z, inv| c_adjust(z, inv, Adjust::SetMoney),
        );
        zone.add_command(
            me,
            "showmoney",
            None,
            Some("Module: rewards\nTargets: player or none\nArgs: [count]\nShows a player's money, experience and latest ledger rows (yours without a target).\n"),
            c_showmoney,
        );
        Ok(())
    }

    fn attach(&self, zone: &mut Zone, me: Owner, arena: ArenaId) -> Result<(), ModuleError> {
        let scope = Scope::Arena(arena);
        zone.on::<KillAnnounced>(me, scope, on_kill);
        zone.on::<FlagGain>(me, scope, on_flag_gain);
        zone.on::<FlagReset>(me, scope, on_flag_reset);
        zone.on::<Goal>(me, scope, on_goal);
        let t = zone.set_timer(me, SECOND, SECOND, move |z| online_tick(z, arena));
        if let Some(a) = zone.arenas.get_mut(arena) {
            a.ext.insert(Online {
                timer: Some(t),
                seconds: HashMap::new(),
            });
        }
        Ok(())
    }

    fn detach(&self, zone: &mut Zone, _me: Owner, arena: ArenaId) {
        if let Some(t) = zone
            .arenas
            .get_mut(arena)
            .and_then(|a| a.ext.remove::<Online>())
            .and_then(|o| o.timer)
        {
            zone.timers.cancel(t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amount_and_reason_splits_the_first_word() {
        assert_eq!(
            amount_and_reason(" 500 event prize "),
            Some(("500", "event prize"))
        );
        assert_eq!(amount_and_reason("-20"), Some(("-20", "")));
        assert_eq!(amount_and_reason("   "), None);
    }
}
