//! The Assistant bot (oss-server#324): the zone side of the assistant.
//!
//! - **Off without a key.** The module does nothing, with one log line,
//!   unless `[Assistant] KeyFile` names a file holding a key.
//! - **One bot per occupied arena.** A fake player named [`NAME`] spectates
//!   in each arena with a player in it, on the arena's spectator frequency,
//!   and is put back there if anything changes its ship. It leaves when the
//!   last player does. Nobody may log in with its name.
//! - **Messages.** A private message to the bot (`/` or `:Assistant:`) or
//!   `?ai <words>` reaches it. `help`, `log` and `more` answer anyone; asking,
//!   `yes`, `no` and `undo` are for the arena's active owner, staff, and,
//!   when `[Assistant] CoModsMayAsk` is on, its active co-moderators, always
//!   logged in. Anyone else gets a short note at most every ten minutes.
//! - **Rights** are checked when a request arrives, and again right before
//!   each write, on `yes` and on `undo`.
//! - **Writes** go through `arenaown::set_settings`, the owner's own write
//!   path, so they show in the arena log. Undo writes back the owner values
//!   the change replaced, removing a value the owner didn't have.
//! - **An arena with no owner record** (a public arena, for one) has no owner
//!   to ask, so only staff may change it (oss-server#441), and its changes
//!   go to the arena's own settings file as `?seta` writes it (a public
//!   arena gets one first, [`own_conf`]), checked against
//!   the same `[Arenas] OwnerSettings`. Such an arena keeps no owner values,
//!   so an undo writes back what the arena read before and names a setting
//!   the arena had no value of: a settings file only gains a value.
//!
//! The provider is asked off the game thread ([`Asker`]); the answer comes
//! back to it through the zone handle.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use oss_proto::common::chat_type;

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::config::ConfigFile;
use crate::config::search::is_valid_path;
use crate::module::{Module, ModuleError};
use crate::modules::arenaown;
use crate::modules::capman::Capabilities;
use crate::modules::chat::{Chat, ChatMessage};
use crate::modules::core::{Action, PlayerAction};
use crate::modules::game::ShipFreqChange;
use crate::modules::zonelink::arenas::CAP_ARENAS;
use crate::player::{ClientKind, PlayerId, Ship};
use crate::registry::Owner;
use crate::zone::Zone;

use super::catalogue::Catalogue;
use super::ledger::{Caps, DEFAULT_MODEL, Ledger};
use super::prompt::Turn;
use super::provider::{DEFAULT_ENDPOINT, Hosted, Provider, load_key};
use super::service::{Ask, Outcome, Service};
use super::state::{Gate, MAX_PM_CHARS, State};
use super::text;
use super::undo::{self, Change, Kind, Set};
use super::words::{self, PmWord};

/// The bot's name, reserved: no player may log in with it.
pub const NAME: &str = "Assistant";

/// `help`.
pub const HELP: &[&str] = &[
    "I change this arena's owner settings for its owner.",
    "Private message me what you would like, for example: make the starting speed faster (or use ?ai <words>).",
    "I show each change first. Reply yes to apply it, no to cancel, undo to put the last change back, log for recent changes, more for the rest of a long reply.",
    "Please don't type players' names: your words are sent to an outside service.",
];

/// The note for someone who may not ask.
pub const NOT_ALLOWED: &str = "Only this arena's owner or staff can ask me to change its settings. Reply help to see what I do.";

/// Asks the provider off the game thread and hands the outcome back to it.
pub trait Asker: Send + Sync {
    fn ask(&self, zone: &mut Zone, job: Job);
}

/// What to do with an outcome, on the game thread.
pub type Done = Box<dyn FnOnce(&mut Zone, Outcome) + Send>;

/// One request to the provider and what to do with its outcome, on the game
/// thread.
pub struct Job {
    pub service: Arc<Service>,
    pub catalogue: Catalogue,
    pub caps: Caps,
    pub ask: Ask,
    pub done: Done,
}

/// The bot's state, a zone resource while the module is on.
pub struct Bot {
    bots: BTreeMap<ArenaId, PlayerId>,
    talk: State,
    service: Arc<Service>,
    caps: Caps,
    comods_may_ask: bool,
    asker: Arc<dyn Asker>,
}

/// The settings the module reads from `[Assistant]`.
fn setting(zone: &Zone, key: &str) -> Option<String> {
    zone.cfg
        .global()
        .get("Assistant", key)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// Turns the bot on with `provider`: what loading does with the key's
/// provider, and what tests do with a fake one.
pub fn install(zone: &mut Zone, provider: Arc<dyn Provider>, asker: Arc<dyn Asker>) {
    let model = setting(zone, "Model").unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let caps = Caps::from_settings(|k| setting(zone, k), &model);
    let comods_may_ask = setting(zone, "CoModsMayAsk")
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "yes" | "true" | "on"));
    let ledger_path = zone.dir.as_ref().map_or_else(
        || std::path::PathBuf::from(super::ledger::FILE_NAME),
        |d| d.root().join(super::ledger::FILE_NAME),
    );
    let service = Arc::new(Service {
        provider: Some(provider),
        ledger: Arc::new(Mutex::new(Ledger::open(&ledger_path))),
        clock: Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        }),
    });
    if caps.is_off() {
        tracing::warn!(target: "assistant", "the [Assistant] limits turn the assistant off");
    }
    zone.res.insert(Bot {
        bots: BTreeMap::new(),
        talk: State::default(),
        service,
        caps,
        comods_may_ask,
        asker,
    });
    let occupied: Vec<ArenaId> = zone.arenas.iter().map(|a| a.id).collect();
    for a in occupied {
        ensure(zone, a);
    }
}

/// Replaces how the provider is asked (tests answer at once).
pub fn set_asker(zone: &mut Zone, asker: Arc<dyn Asker>) {
    if let Some(b) = zone.res.get_mut::<Bot>() {
        b.asker = asker;
    }
}

/// The bot's player in `arena`, when there is one.
pub fn bot_in(zone: &Zone, arena: ArenaId) -> Option<PlayerId> {
    zone.res.get::<Bot>()?.bots.get(&arena).copied()
}

fn is_bot(zone: &Zone, p: PlayerId) -> bool {
    zone.res
        .get::<Bot>()
        .is_some_and(|b| b.bots.values().any(|&x| x == p))
}

/// Players in `arena` who are people, leaving out `but`.
fn people_in(zone: &Zone, arena: ArenaId, but: Option<PlayerId>) -> usize {
    zone.players
        .in_arena(arena)
        .filter(|p| p.kind != ClientKind::Fake && Some(p.id) != but)
        .count()
}

/// Puts a bot in `arena` when a person is there and none is.
fn ensure(zone: &mut Zone, arena: ArenaId) {
    if bot_in(zone, arena).is_some() || people_in(zone, arena, None) == 0 {
        return;
    }
    // a player already using the name (logged in before the module loaded)
    // keeps it: no bot rather than two players of one name
    if zone
        .players
        .iter()
        .any(|p| p.kind != ClientKind::Fake && p.name.trim().eq_ignore_ascii_case(NAME))
    {
        tracing::warn!(target: "assistant", "a player is named {NAME}: no bot until they leave");
        return;
    }
    let Some(freq) = zone
        .arenas
        .get(arena)
        .map(super::super::arenaman::spec_freq)
    else {
        return;
    };
    let Some(p) = super::super::fake::create(zone, NAME, arena, Ship::SPEC, freq) else {
        return;
    };
    if let Some(b) = zone.res.get_mut::<Bot>() {
        b.bots.insert(arena, p);
    }
}

/// Takes the bot out of `arena`.
fn remove(zone: &mut Zone, arena: ArenaId) {
    let Some(p) = zone
        .res
        .get_mut::<Bot>()
        .and_then(|b| b.bots.remove(&arena))
    else {
        return;
    };
    super::super::fake::end(zone, p);
}

/// Sends `lines` from the bot to `to` as private messages.
fn say(zone: &mut Zone, to: PlayerId, lines: &[String]) {
    let Some(arena) = zone.players.get(to).and_then(|p| p.arena) else {
        return;
    };
    let from = bot_in(zone, arena).map_or(-1, |b| b.0 as i16);
    let Some(chat) = zone.iface::<dyn Chat>() else {
        return;
    };
    for l in lines {
        chat.send_any_message(zone, &[to], chat_type::PRIVATE, 0, from, l);
    }
}

fn say1(zone: &mut Zone, to: PlayerId, line: &str) {
    say(zone, to, &[line.to_owned()]);
}

/// Who is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Owner,
    Staff,
    CoMod,
}

/// Whether the arena of base name `base` has an owner record: an owned
/// arena's changes go through the owner's own write path, and one without a
/// record (a public arena, for one) has no owner to ask.
fn is_owned(zone: &Zone, base: &str) -> bool {
    arenaown::book(zone).is_some_and(|b| b.records.contains_key(&base.to_ascii_lowercase()))
}

/// Whether `p` may ask for, apply or undo changes in the arena of base name
/// `base`: logged in, then the owner-settings rights (the arena's active
/// owner, an active co-moderator, staff), then co-moderators only when
/// `CoModsMayAsk` is on. An arena with no owner record has no owner to ask,
/// so there only staff may (oss-server#441). The error is the words for the
/// player.
fn may_ask(zone: &mut Zone, p: PlayerId, base: &str) -> Result<String, String> {
    let Some(name) = zone
        .players
        .get(p)
        .filter(|p| p.authenticated)
        .map(|p| p.name.to_ascii_lowercase())
    else {
        return Err(NOT_ALLOWED.to_owned());
    };
    // without arenaown loaded there is no owner write path at all
    if arenaown::book(zone).is_none() {
        return Err(NOT_ALLOWED.to_owned());
    }
    let staff = zone
        .iface::<dyn Capabilities>()
        .is_some_and(|c| c.has_capability(zone, p, CAP_ARENAS));
    if !is_owned(zone, base) {
        return if staff {
            Ok(name)
        } else {
            Err(NOT_ALLOWED.to_owned())
        };
    }
    arenaown::may_set_settings(zone, base, &name).map_err(|_| NOT_ALLOWED.to_owned())?;
    let role = if arenaown::owns_active(zone, &name, base) {
        Role::Owner
    } else if staff {
        Role::Staff
    } else if arenaown::helps_active(zone, &name, base) {
        Role::CoMod
    } else {
        return Err(NOT_ALLOWED.to_owned());
    };
    let comods = zone.res.get::<Bot>().is_some_and(|b| b.comods_may_ask);
    if role == Role::CoMod && !comods {
        return Err(NOT_ALLOWED.to_owned());
    }
    Ok(name)
}

/// The names never sent to the provider: every player in the zone and
/// their squad, the owners and co-moderators of every record, the names in
/// the staff list, the bot, and the sender.
fn names(zone: &mut Zone, sender: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![NAME.to_owned(), sender.to_owned()];
    for p in zone.players.iter() {
        out.push(p.name.clone());
        if !p.squad.is_empty() {
            out.push(p.squad.clone());
        }
    }
    if let Some(book) = arenaown::book(zone) {
        for r in book.records.values() {
            out.push(r.owner.clone());
            out.extend(r.comods.iter().flatten().cloned());
        }
    }
    if let Ok(staff) = zone.cfg.open(None, "staff.conf") {
        for (key, _) in staff.iter() {
            let (section, name) = key.split_once(':').unwrap_or(("", key));
            if !section.eq_ignore_ascii_case("GroupPasswords") && !name.trim().is_empty() {
                out.push(name.trim().to_owned());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The arena's values of the catalogue's settings.
fn values(zone: &mut Zone, base: &str, catalogue: &Catalogue) -> Vec<(String, String, String)> {
    let Ok(cfg) = zone.cfg.open_arena(base) else {
        return Vec::new();
    };
    catalogue
        .entries
        .iter()
        .filter_map(|e| {
            cfg.get(&e.section, &e.key)
                .map(|v| (e.section.clone(), e.key.clone(), v.to_owned()))
        })
        .collect()
}

/// The owner's own values in the arena of base name `base`.
fn owner_values(zone: &Zone, base: &str) -> Vec<(String, String, String)> {
    arenaown::owner::arena_dir(zone, &base.to_ascii_lowercase())
        .map(|d| arenaown::owner::load(&d).settings)
        .unwrap_or_default()
}

/// The arena's undo store, `arenas/<name>/assistant.json`. An arena with no
/// owner record may have no folder of its own, so the store is kept where
/// the arena's folder would be, and `undo::Store` makes it.
fn store(zone: &Zone, base: &str) -> Option<undo::Store> {
    let name = base.to_ascii_lowercase();
    arenaown::owner::arena_dir(zone, &name)
        .or_else(|| {
            let root = zone.dir.as_ref()?.root();
            is_valid_path(&name).then(|| root.join("arenas").join(&name))
        })
        .map(|d| undo::Store::new(&d))
}

/// Writes `writes` to the settings of the arena `arena` reads, as `?seta`
/// does: an arena with no owner record has no owner write path, so a staff
/// change goes to the arena's own settings file ([`own_conf`]), checked against the
/// same `[Arenas] OwnerSettings`. Returns each setting's value before, in
/// the order of the writes, as the undo store keeps it.
fn set_conf(
    zone: &mut Zone,
    arena: ArenaId,
    by: &str,
    writes: &[undo::Write],
    now: u64,
) -> Result<Vec<undo::Write>, String> {
    let Some(old) = zone.arenas.get(arena).map(|a| a.cfg.clone()) else {
        return Err("That arena is gone.".into());
    };
    let (policy, _) = arenaown::owner_policy(zone);
    let mut before = Vec::with_capacity(writes.len());
    for (section, key, value) in writes {
        let Some(value) = value else {
            return Err(format!("{section}:{key} has no value to write back."));
        };
        let Some(s) = policy
            .settings
            .iter()
            .find(|s| s.section.eq_ignore_ascii_case(section) && s.key.eq_ignore_ascii_case(key))
        else {
            return Err("That setting is not one this zone lets owners change.".into());
        };
        if !s.ty.fits(value) {
            return Err("That value doesn't fit the setting.".into());
        }
        before.push((
            section.clone(),
            key.clone(),
            old.get(section, key).map(str::to_owned),
        ));
    }
    let old = own_conf(zone, arena, old)?;
    let info = format!("set by the assistant for {by} at {now}");
    let mut new = old.clone();
    for (section, key, value) in writes {
        if let Some(value) = value {
            new = zone.cfg.set(&new, section, key, value, Some(&info), true);
        }
    }
    super::super::arenaman::config_updated(zone, &old, &new);
    Ok(before)
}

fn talk(zone: &mut Zone) -> Option<&mut State> {
    zone.res.get_mut::<Bot>().map(|b| &mut b.talk)
}

/// Tells `sender` why not, at most every ten minutes.
fn refuse(zone: &mut Zone, from: PlayerId, sender: &str, why: &str) {
    let now = arenaown::now_secs(zone);
    if talk(zone).is_some_and(|t| t.not_allowed_reply_due(sender, now)) {
        say1(zone, from, why);
    }
}

/// A message to the bot from `from` in `arena`.
pub fn handle(zone: &mut Zone, from: PlayerId, arena: ArenaId, text: &str) {
    let Some(p) = zone.players.get(from) else {
        return;
    };
    if p.kind == ClientKind::Fake || zone.res.get::<Bot>().is_none() {
        return;
    }
    let sender = p.name.clone();
    let Some(base) = zone.arenas.get(arena).map(|a| a.basename.clone()) else {
        return;
    };
    let now = arenaown::now_secs(zone);
    match talk(zone).map(|t| t.take_pm(&sender, now)) {
        Some(Gate::Ok) => {}
        Some(Gate::SlowDown) => {
            say1(zone, from, "Please slow down a little.");
            return;
        }
        _ => return,
    }
    if text.chars().count() > MAX_PM_CHARS {
        say1(zone, from, "Please keep it under 240 characters.");
        return;
    }
    match words::parse(text) {
        PmWord::Help => say(
            zone,
            from,
            &HELP.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        ),
        PmWord::Log => log(zone, from, &base),
        PmWord::More => {
            let more = talk(zone)
                .map(|t| t.take_more(&sender, &base))
                .unwrap_or_default();
            if more.is_empty() {
                say1(zone, from, "There is no more.");
            } else {
                send_paged(zone, from, &sender, &base, more);
            }
        }
        PmWord::No => {
            let had = talk(zone).is_some_and(|t| t.pending(&sender, &base, now).is_ok());
            if let Some(t) = talk(zone) {
                t.clear_pending(&sender, &base);
            }
            say1(
                zone,
                from,
                if had {
                    "Cancelled: nothing changed."
                } else {
                    "Nothing is waiting for an answer."
                },
            );
        }
        PmWord::Yes => apply(zone, from, &sender, arena, &base, now),
        PmWord::Undo => undo_last(zone, from, &sender, arena, &base),
        PmWord::Request => request(zone, from, &sender, &base, text, now),
    }
}

/// Sends a page of `lines` and keeps the rest for `more`.
fn send_paged(zone: &mut Zone, to: PlayerId, sender: &str, base: &str, lines: Vec<String>) {
    let (now, later) = text::page(lines);
    say(zone, to, &now);
    if let Some(t) = talk(zone) {
        t.set_more(sender, base, later);
    }
}

fn request(zone: &mut Zone, from: PlayerId, sender: &str, base: &str, words: &str, now: u64) {
    // the rights, when the request arrives
    let name = match may_ask(zone, from, base) {
        Ok(n) => n,
        Err(why) => {
            refuse(zone, from, sender, &why);
            return;
        }
    };
    let (policy, _) = arenaown::owner_policy(zone);
    let catalogue = Catalogue::from_policy(&policy);
    if catalogue.is_empty() {
        say1(zone, from, "This zone doesn't let owners change settings.");
        return;
    }
    if !talk(zone).is_some_and(|t| t.try_begin(sender)) {
        say1(zone, from, "Still thinking about your last message.");
        return;
    }
    if !talk(zone).is_some_and(|t| t.try_arena_request(base, now)) {
        if let Some(t) = talk(zone) {
            t.end(sender);
        }
        say1(
            zone,
            from,
            "This arena has asked a lot this hour. Try again later.",
        );
        return;
    }
    let history = talk(zone)
        .map(|t| t.history(sender, base, now))
        .unwrap_or_default();
    let ask = Ask {
        owner: name,
        arena: base.to_owned(),
        words: words.to_owned(),
        values: values(zone, base, &catalogue),
        history,
        names: names(zone, sender),
    };
    let Some(b) = zone.res.get::<Bot>() else {
        return;
    };
    let (service, caps, asker) = (b.service.clone(), b.caps.clone(), b.asker.clone());
    let (sender, base) = (sender.to_owned(), base.to_owned());
    let job = Job {
        service,
        catalogue,
        caps,
        ask,
        done: Box::new(move |z: &mut Zone, outcome: Outcome| {
            answered(z, from, &sender, &base, outcome)
        }),
    };
    asker.ask(zone, job);
}

/// The provider's outcome for `sender`'s request in `base`.
fn answered(zone: &mut Zone, from: PlayerId, sender: &str, base: &str, outcome: Outcome) {
    if let Some(t) = talk(zone) {
        t.end(sender);
    }
    // the player may have left, and the slot gone to someone else
    if !zone
        .players
        .get(from)
        .is_some_and(|p| p.name.eq_ignore_ascii_case(sender))
    {
        return;
    }
    let now = arenaown::now_secs(zone);
    let lines: Vec<String> = match outcome {
        Outcome::Ok {
            say,
            accepted,
            dropped,
            words,
        } => {
            if let Some(t) = talk(zone) {
                t.add_turn(
                    sender,
                    base,
                    Turn {
                        request: words.clone(),
                        answer: say.clone(),
                    },
                    now,
                );
            }
            let mut lines = Vec::new();
            if !say.trim().is_empty() {
                lines.push(say);
            }
            for d in &dropped {
                lines.push(format!(
                    "  (left out {}:{} = {}: {})",
                    d.section, d.key, d.value, d.reason
                ));
            }
            if accepted.is_empty() {
                if lines.is_empty() {
                    lines.push("I have no change to suggest for that.".into());
                }
            } else {
                lines.push("I would change:".into());
                lines.extend(text::lines(&accepted));
                lines.push("Reply yes to apply, or no to cancel.".into());
                if let Some(t) = talk(zone) {
                    t.set_pending(sender, base, words, accepted, now);
                }
            }
            lines
        }
        Outcome::Off => vec!["The assistant is off right now.".into()],
        Outcome::BadRequest(why) => vec![why.into()],
        Outcome::Refused(r) => vec![r.text().into()],
        Outcome::Failed => vec!["Sorry, that didn't work. Please try again.".into()],
    };
    send_paged(zone, from, sender, base, lines);
}

/// The change, however the arena takes it: an owned arena's through the
/// owner's own write path, one with no owner record's through the settings
/// file its arena reads. Each returns the value it replaced.
/// The configuration a staff change to `arena` is written to: its own. A
/// public arena with no `arena.conf` of its own reads one other arenas read
/// too (the default arena's, usually), so it first gets one of its own that
/// includes that one, as an owner write gives it ([`arenaown::owner::write_dir`]),
/// and the arenas of its base name move to it. Others keep what they read.
fn own_conf(
    zone: &mut Zone,
    arena: ArenaId,
    cfg: Arc<ConfigFile>,
) -> Result<Arc<ConfigFile>, String> {
    let Some(base) = zone.arenas.get(arena).map(|a| a.basename.clone()) else {
        return Err("That arena is gone.".into());
    };
    let name = base.to_ascii_lowercase();
    if arenaown::owner::arena_dir(zone, &name).is_some() {
        return Ok(cfg);
    }
    if arenaown::owner::write_dir(zone, &name).is_none() {
        return Err("This arena has no settings of its own to change.".into());
    }
    let own = zone
        .cfg
        .open_arena(&base)
        .map_err(|_| "This arena's settings could not be read.".to_owned())?;
    // they reload when the change is written (config_updated)
    let same: Vec<ArenaId> = zone
        .arenas
        .iter()
        .filter(|a| a.basename.eq_ignore_ascii_case(&base))
        .map(|a| a.id)
        .collect();
    for id in same {
        if let Some(a) = zone.arenas.get_mut(id) {
            a.cfg = own.clone();
        }
    }
    Ok(own)
}

fn write_changes(
    zone: &mut Zone,
    arena: ArenaId,
    owned: bool,
    base: &str,
    by: &str,
    writes: &[undo::Write],
    now: u64,
) -> Result<Vec<undo::Write>, String> {
    if owned {
        arenaown::set_settings(zone, base, by, writes)
            .map(|w| w.before)
            .map_err(|e| e.message)
    } else {
        set_conf(zone, arena, by, writes, now)
    }
}

/// `yes`: applies the waiting proposal.
fn apply(zone: &mut Zone, from: PlayerId, sender: &str, arena: ArenaId, base: &str, now: u64) {
    let pending = match talk(zone).map(|t| t.pending(sender, base, now)) {
        Some(Ok(p)) => p,
        Some(Err(true)) => {
            say1(zone, from, "That proposal expired. Ask again.");
            return;
        }
        _ => {
            say1(zone, from, "Nothing is waiting for yes.");
            return;
        }
    };
    // the rights again, right before the write
    let name = match may_ask(zone, from, base) {
        Ok(n) => n,
        Err(why) => {
            refuse(zone, from, sender, &why);
            return;
        }
    };
    let owned = is_owned(zone, base);
    if let Some(t) = talk(zone) {
        t.clear_pending(sender, base);
    }
    let writes: Vec<undo::Write> = pending
        .changes
        .iter()
        .map(|a| (a.section.clone(), a.key.clone(), Some(a.after.clone())))
        .collect();
    match write_changes(zone, arena, owned, base, &name, &writes, now) {
        Ok(before) => {
            let changes = changes_of(&before, &writes);
            let summary = summary_of(&changes);
            if let Some(s) = store(zone, base) {
                let set = Set {
                    id: set_id(now, &name),
                    at: now,
                    by: name,
                    kind: Kind::Apply,
                    changes,
                    undone_by: None,
                };
                if let Err(e) = s.add(set) {
                    tracing::error!(target: "assistant", "can't keep the change for undo: {e}");
                }
            }
            let line = if owned {
                format!("Applied: {summary}")
            } else {
                format!("Applied in {base}: {summary}")
            };
            say(zone, from, &[line, "Reply undo to put it back.".into()]);
        }
        Err(e) => say1(zone, from, &e),
    }
}

/// `undo`: puts the arena's newest applied change back.
fn undo_last(zone: &mut Zone, from: PlayerId, sender: &str, arena: ArenaId, base: &str) {
    let Some(s) = store(zone, base) else {
        say1(zone, from, "Nothing to undo.");
        return;
    };
    let Some(set) = s.newest_undoable() else {
        say1(zone, from, "Nothing to undo.");
        return;
    };
    // the rights, right before the write
    let name = match may_ask(zone, from, base) {
        Ok(n) => n,
        Err(why) => {
            refuse(zone, from, sender, &why);
            return;
        }
    };
    let owned = is_owned(zone, base);
    // the value an undo writes back is read from where the arena keeps its
    // own: the owner's file for an owned arena, its settings for one with no
    // owner record
    let mine: Vec<(String, String, String)> = if owned {
        owner_values(zone, base)
    } else {
        set.changes
            .iter()
            .filter_map(|c| {
                zone.arenas
                    .get(arena)
                    .and_then(|a| a.cfg.get(&c.section, &c.key))
                    .map(|v| (c.section.clone(), c.key.clone(), v.to_owned()))
            })
            .collect()
    };
    let now_value = |section: &str, key: &str| {
        mine.iter()
            .find(|(s, k, _)| s.eq_ignore_ascii_case(section) && k.eq_ignore_ascii_case(key))
            .map(|(_, _, v)| v.clone())
    };
    let (mut writes, skipped) = set.undo_writes(&now_value);
    // a settings file only gains a value, so one the arena had no value of
    // before can't be taken back (oss-server#441)
    let (writes, cannot) = if owned {
        (writes, Vec::new())
    } else {
        let mut cannot = Vec::new();
        writes.retain(|w| match &w.2 {
            Some(_) => true,
            None => {
                cannot.push(format!("{}:{}", w.0, w.1));
                false
            }
        });
        (writes, cannot)
    };
    if writes.is_empty() {
        say1(zone, from, &nothing_to_undo(&skipped, &cannot));
        return;
    }
    let now = arenaown::now_secs(zone);
    match write_changes(zone, arena, owned, base, &name, &writes, now) {
        Ok(before) => {
            let changes = changes_of(&before, &writes);
            let summary = summary_of(&changes);
            let undo_set = Set {
                id: set_id(now, &name),
                at: now,
                by: name,
                kind: Kind::Undo,
                changes,
                undone_by: None,
            };
            if let Err(e) = s.mark_undone(&set.id, undo_set) {
                tracing::error!(target: "assistant", "can't record the undo: {e}");
            }
            let mut lines = vec![if owned {
                format!("Undone: {summary}")
            } else {
                format!("Undone in {base}: {summary}")
            }];
            if !skipped.is_empty() {
                lines.push(format!(
                    "Left alone, changed since: {}.",
                    skipped.join(", ")
                ));
            }
            if !cannot.is_empty() {
                lines.push(format!(
                    "Left alone, no value here before: {}.",
                    cannot.join(", ")
                ));
            }
            say(zone, from, &lines);
        }
        Err(e) => say1(zone, from, &e),
    }
}

/// Why nothing could be put back.
fn nothing_to_undo(skipped: &[String], cannot: &[String]) -> String {
    let mut why: Vec<String> = Vec::new();
    if !skipped.is_empty() {
        why.push(format!("changed since: {}.", skipped.join(", ")));
    }
    if !cannot.is_empty() {
        why.push(format!(
            "{} had no value here before, so there is nothing to put back",
            cannot.join(", ")
        ));
    }
    format!("Nothing to undo: {}.", why.join("; "))
}

/// Each write with the owner value it replaced.
fn changes_of(before: &[undo::Write], writes: &[undo::Write]) -> Vec<Change> {
    writes
        .iter()
        .map(|(section, key, after)| Change {
            section: section.clone(),
            key: key.clone(),
            before: before
                .iter()
                .find(|(s, k, _)| s.eq_ignore_ascii_case(section) && k.eq_ignore_ascii_case(key))
                .and_then(|(_, _, v)| v.clone()),
            after: after.clone(),
        })
        .collect()
}

fn summary_of(changes: &[Change]) -> String {
    let rows: Vec<_> = changes
        .iter()
        .map(|c| {
            (
                c.section.clone(),
                c.key.clone(),
                c.before.clone(),
                c.after.clone(),
            )
        })
        .collect();
    text::summary(&rows, 160)
}

fn set_id(now: u64, by: &str) -> String {
    format!("{now}-{by}")
}

/// `log`: the arena's recent change sets, newest first.
fn log(zone: &mut Zone, to: PlayerId, base: &str) {
    let sets = store(zone, base).map(|s| s.all()).unwrap_or_default();
    if sets.is_empty() {
        say1(zone, to, "No changes yet.");
        return;
    }
    let now = arenaown::now_secs(zone);
    let lines: Vec<String> = sets
        .iter()
        .rev()
        .map(|s| {
            let what = match (s.kind, &s.undone_by) {
                (Kind::Undo, _) => "undo",
                (Kind::Apply, Some(_)) => "applied, undone",
                (Kind::Apply, None) => "applied",
            };
            let mins = now.saturating_sub(s.at) / 60;
            format!("{mins} min ago, {what}: {}", summary_of(&s.changes))
        })
        .collect();
    let sender = zone
        .players
        .get(to)
        .map(|p| p.name.clone())
        .unwrap_or_default();
    send_paged(zone, to, &sender, base, lines);
}

/// `?ai <words>`.
fn c_ai(zone: &mut Zone, inv: &Invocation<'_>) {
    let Some(arena) = inv.arena else {
        return;
    };
    let words = if inv.params.trim().is_empty() {
        "help"
    } else {
        inv.params
    };
    handle(zone, inv.sender, arena, words);
}

/// Asks on a thread of its own, started on first use, and hands the
/// outcome back through the zone handle.
pub struct Spawner {
    tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Job>>>,
}

impl Spawner {
    fn start(zone: &Zone) -> Option<tokio::sync::mpsc::UnboundedSender<Job>> {
        let handle = zone.res.get::<crate::runtime::ZoneHandle>()?.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
        std::thread::Builder::new()
            .name("assistant".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        tracing::error!(target: "assistant", "can't start: {e}");
                        return;
                    }
                };
                rt.block_on(async move {
                    while let Some(job) = rx.recv().await {
                        let handle = handle.clone();
                        tokio::spawn(async move {
                            let Job { service, catalogue, caps, ask, done } = job;
                            let outcome = service.ask(&catalogue, &caps, ask).await;
                            if !handle.run(move |z| done(z, outcome)) {
                                tracing::warn!(target: "assistant", "the zone didn't take an answer");
                            }
                        });
                    }
                });
            })
            .ok()?;
        Some(tx)
    }
}

impl Asker for Spawner {
    fn ask(&self, zone: &mut Zone, job: Job) {
        let mut tx = self
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tx.is_none() {
            *tx = Spawner::start(zone);
        }
        let job = match tx.as_ref() {
            Some(t) => match t.send(job) {
                Ok(()) => return,
                Err(e) => e.0,
            },
            None => {
                tracing::warn!(target: "assistant", "no zone handle: can't ask");
                job
            }
        };
        drop(tx);
        (job.done)(zone, Outcome::Failed);
    }
}

/// The `assistant` module.
pub struct AssistantModule;

impl Module for AssistantModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        let Some(file) = setting(zone, "KeyFile") else {
            tracing::info!(target: "assistant", "off: no [Assistant] KeyFile");
            return Ok(());
        };
        let path = zone
            .dir
            .as_ref()
            .map_or_else(|| std::path::PathBuf::from(&file), |d| d.root().join(&file));
        let key = match load_key(&path) {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!(target: "assistant", "off: {e}");
                return Ok(());
            }
        };
        let model = setting(zone, "Model").unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let endpoint = setting(zone, "Provider").unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned());
        let provider = match Hosted::new(key, &model, &endpoint) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(target: "assistant", "off: {e}");
                return Ok(());
            }
        };
        register(zone, me);
        install(
            zone,
            Arc::new(provider),
            Arc::new(Spawner {
                tx: Mutex::new(None),
            }),
        );
        tracing::info!(target: "assistant", model = %model, "on");
        Ok(())
    }

    fn unload(&self, zone: &mut Zone, _me: Owner) {
        let arenas: Vec<ArenaId> = zone
            .res
            .get::<Bot>()
            .map(|b| b.bots.keys().copied().collect())
            .unwrap_or_default();
        for a in arenas {
            remove(zone, a);
        }
        zone.res.remove::<Bot>();
        if let Some(r) = zone.res.get_mut::<super::super::core::ReservedNames>() {
            r.0.remove(&super::super::core::reserved_key(NAME));
        }
    }
}

/// The handlers and the command, and the reserved name.
pub fn register(zone: &mut Zone, me: Owner) {
    zone.res
        .get_or_default::<super::super::core::ReservedNames>()
        .0
        .insert(super::super::core::reserved_key(NAME));
    zone.on::<PlayerAction>(me, crate::registry::Scope::Global, |z, ev| {
        let (Some(arena), false) = (ev.arena, is_bot(z, ev.player)) else {
            return;
        };
        match ev.action {
            Action::EnterArena => ensure(z, arena),
            Action::LeaveArena if people_in(z, arena, Some(ev.player)) == 0 => remove(z, arena),
            _ => {}
        }
    });
    zone.on::<ShipFreqChange>(me, crate::registry::Scope::Global, |z, ev| {
        // the bot never plays
        if ev.ship != Ship::SPEC && is_bot(z, ev.player) {
            let freq = z
                .arenas
                .get(ev.arena)
                .map_or(ev.old_freq, super::super::arenaman::spec_freq);
            super::super::game::set_ship_and_freq(z, ev.player, Ship::SPEC, freq);
        }
    });
    zone.on::<ChatMessage>(me, crate::registry::Scope::Global, |z, ev| {
        let private = matches!(ev.kind, chat_type::PRIVATE | chat_type::REMOTE_PRIVATE);
        let (Some(to), Some(arena)) = (ev.to, ev.arena) else {
            return;
        };
        if private && is_bot(z, to) {
            let text = ev.text.clone();
            handle(z, ev.from, arena, &text);
        }
    });
    zone.add_command(
        me,
        "ai",
        None,
        Some("?ai <words>: ask the arena settings assistant (?ai help for more)"),
        c_ai,
    );
}
