//! The arena controls of zone-link 0.16.0: an arena's privacy (open, invite
//! only with an invite list, or hidden), a restart now or at a set time,
//! and its messages (a greeting and timed arena messages), run from the
//! site by the arena's owner, its co-mods and staff.
//!
//! This is the zone's side without the game: [`answer`] authorizes a
//! control op in the spec's order, checks it and changes the arena's
//! [`Controls`] in the [`Book`]; what that means in the zone (players sent
//! out, a restart, messages) comes through [`ArenaWorld`], so the
//! conformance vectors drive the same code with a model zone.
//! `modules::arenaown` carries the controls out in the zone.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::arenas::{Answer, ArenaWorld, Book, SCOPE, State, arena_name};
use super::proto::{ErrorObj, Frame};

/// The control ops, in the order of the spec's headings.
pub const OPS: &[&str] = &[
    "arena_controls",
    "set_arena_privacy",
    "restart_arena",
    "cancel_restart",
    "set_arena_messages",
];

/// The kinds of control `OwnerControls` may allow, in the order `zone_info`
/// reports them. Since zone-link 0.40.0 `discard` lets an arena's owner
/// archive it ([`archive_arena`](super::arenas::answer)); it allows none of
/// the control ops.
pub const KINDS: &[&str] = &["privacy", "restart", "messages", "discard"];

/// The highest `InvitesMax`, and the most names `invited` may give.
pub const MAX_INVITES: u32 = 1000;
/// The highest `MessagesMax`, and the most timed messages `timed` may give.
pub const MAX_MESSAGES: u32 = 16;
/// The longest message text, in characters.
pub const MAX_TEXT: usize = 200;
/// The longest `every`, and the highest `MessageMinSecs`, in seconds.
pub const MAX_EVERY: u64 = 86_400;
/// The lowest `MessageMinSecs`.
pub const MIN_MESSAGE_SECS: u64 = 60;
/// The highest `RestartsPerHour`.
pub const MAX_RESTARTS_PER_HOUR: u32 = 60;
/// How far ahead a restart may be set, in seconds.
pub const MAX_AHEAD: u64 = 604_800;
/// The `RestartsPerHour` window, in seconds.
pub const RESTART_WINDOW: u64 = 3600;
/// The largest `at`: 2^53 − 1.
const MAX_AT: u64 = (1 << 53) - 1;

// ---- policy ------------------------------------------------------------------

/// The control keys of `[Arenas]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlPolicy {
    /// `OwnerControls`: the kinds allowed, in [`KINDS`] order.
    pub kinds: Vec<&'static str>,
    /// `InvitesMax`.
    pub invites_max: u32,
    /// `MessagesMax`.
    pub messages_max: u32,
    /// `MessageMinSecs`.
    pub message_min_secs: u64,
    /// `RestartsPerHour`.
    pub restarts_per_hour: u32,
}

impl Default for ControlPolicy {
    fn default() -> Self {
        Self {
            kinds: Vec::new(),
            invites_max: 50,
            messages_max: 5,
            message_min_secs: 300,
            restarts_per_hour: 4,
        }
    }
}

impl ControlPolicy {
    /// The keys from the settings' text (`get(key)`), with a warning in
    /// `warn` for each value that isn't valid and is replaced by its
    /// default, and for each `OwnerControls` entry that is ignored.
    pub fn from_settings(get: &impl Fn(&str) -> Option<String>, warn: &mut Vec<String>) -> Self {
        let d = Self::default();
        let mut allowed = BTreeSet::new();
        for e in get("OwnerControls")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            match KINDS.iter().find(|k| k.eq_ignore_ascii_case(e)) {
                Some(k) => {
                    allowed.insert(*k);
                }
                None => warn.push(format!(
                    "Arenas:OwnerControls entry {e:?} is not privacy, restart, messages or discard: ignored"
                )),
            }
        }
        let kinds = KINDS
            .iter()
            .copied()
            .filter(|k| allowed.contains(k))
            .collect();
        let mut num = |key: &str, default: u64, lo: u64, hi: u64| match get(key) {
            None => default,
            Some(v) => match v.trim().parse::<u64>() {
                Ok(n) if (lo..=hi).contains(&n) => n,
                _ => {
                    warn.push(format!(
                        "Arenas:{key} {v:?} is not a whole number from {lo} to {hi}: using {default}"
                    ));
                    default
                }
            },
        };
        let invites_max = num("InvitesMax", d.invites_max.into(), 0, MAX_INVITES.into()) as u32;
        let messages_max = num("MessagesMax", d.messages_max.into(), 0, MAX_MESSAGES.into()) as u32;
        let message_min_secs = num(
            "MessageMinSecs",
            d.message_min_secs,
            MIN_MESSAGE_SECS,
            MAX_EVERY,
        );
        let restarts_per_hour = num(
            "RestartsPerHour",
            d.restarts_per_hour.into(),
            0,
            MAX_RESTARTS_PER_HOUR.into(),
        ) as u32;
        Self {
            kinds,
            invites_max,
            messages_max,
            message_min_secs,
            restarts_per_hour,
        }
    }

    /// Adds the control members to `zone_info`'s `arenas`.
    pub fn report(&self, into: &mut Value) {
        into["owner_controls"] = json!(self.kinds);
        into["invites_max"] = self.invites_max.into();
        into["messages_max"] = self.messages_max.into();
        into["message_min_secs"] = self.message_min_secs.into();
        into["restarts_per_hour"] = self.restarts_per_hour.into();
    }

    /// Whether `OwnerControls` allows `kind`, one of [`KINDS`].
    pub fn allows(&self, kind: &str) -> bool {
        self.kinds.contains(&kind)
    }
}

// ---- controls ----------------------------------------------------------------

/// Who may enter an arena and who sees it listed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Privacy {
    /// Anyone may enter; listed.
    #[default]
    Open,
    /// Only the owner, co-mods, invited players and staff may enter.
    Invite,
    /// Anyone may enter by name; not listed.
    Hidden,
}

impl Privacy {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "invite" => Some(Self::Invite),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }

    /// The word the spec uses.
    pub fn word(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Invite => "invite",
            Self::Hidden => "hidden",
        }
    }
}

/// A timed message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timed {
    /// What is sent.
    pub text: String,
    /// How often, in seconds.
    pub every: u64,
}

/// An arena's controls, kept with the records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Controls {
    /// Its privacy.
    #[serde(default)]
    pub privacy: Privacy,
    /// The invite list, lower case, in the order set.
    #[serde(default)]
    pub invited: Vec<String>,
    /// When the next restart is set for.
    #[serde(default)]
    pub restart_at: Option<u64>,
    /// The greeting.
    #[serde(default)]
    pub greeting: Option<String>,
    /// The timed messages.
    #[serde(default)]
    pub timed: Vec<Timed>,
    /// When `set_arena_messages` last set them: each timed message's times
    /// count from it.
    #[serde(default)]
    pub messages_since: u64,
}

impl Controls {
    /// What `arena_controls` answers for `arena`.
    pub fn shown(&self, arena: &str) -> Value {
        json!({
            "arena": arena,
            "privacy": self.privacy.word(),
            "invited": self.invited,
            "restart_at": self.restart_at,
            "greeting": self.greeting,
            "timed": self.timed,
        })
    }

    /// Whether `player` (lower case) is on the invite list.
    pub fn is_invited(&self, player: &str) -> bool {
        self.invited.iter().any(|n| n == player)
    }
}

impl Book {
    /// The controls of `arena`: those of a new arena when none are kept.
    pub fn controls(&self, arena: &str) -> Controls {
        self.controls.get(arena).cloned().unwrap_or_default()
    }

    /// A record that isn't active loses its pending restart.
    pub fn drop_stopped_restarts(&mut self) {
        let records = &self.records;
        for (name, c) in &mut self.controls {
            // a zone arena (0.25.0) keeps its restart
            if records
                .get(name)
                .is_some_and(|r| !matches!(r.state, State::Active | State::Declined))
            {
                c.restart_at = None;
            }
        }
    }
}

// ---- arguments ---------------------------------------------------------------

fn text(v: &Value) -> Option<String> {
    let s = v.as_str()?;
    ((1..=MAX_TEXT).contains(&s.chars().count()) && !s.chars().any(char::is_control))
        .then(|| s.to_owned())
}

fn whole(v: &Value, lo: u64, hi: u64) -> Option<u64> {
    v.as_u64().filter(|n| (lo..=hi).contains(n))
}

/// What a control op's arguments say: `None` members were left out.
struct Args {
    name: String,
    privacy: Option<Privacy>,
    invited: Option<Vec<String>>,
    at: Option<u64>,
    greeting: Option<Option<String>>,
    timed: Option<Vec<Timed>>,
}

fn parse_args(op: &str, args: &Map<String, Value>) -> Option<Args> {
    let takes: &[&str] = match op {
        "set_arena_privacy" => &["name", "privacy", "invited"],
        "restart_arena" => &["name", "at"],
        "set_arena_messages" => &["name", "greeting", "timed"],
        _ => &["name"],
    };
    if args.keys().any(|k| !takes.contains(&k.as_str())) {
        return None;
    }
    let name = arena_name(args.get("name")?.as_str()?)?;
    let mut a = Args {
        name,
        privacy: None,
        invited: None,
        at: None,
        greeting: None,
        timed: None,
    };
    match op {
        "set_arena_privacy" => {
            a.privacy = Some(Privacy::parse(args.get("privacy")?.as_str()?)?);
            if let Some(v) = args.get("invited") {
                let list = v.as_array()?;
                if list.len() > MAX_INVITES as usize {
                    return None;
                }
                let mut names: Vec<String> = Vec::with_capacity(list.len());
                for n in list {
                    let n = n.as_str().filter(|n| super::proto::is_name(n))?;
                    let n = n.to_ascii_lowercase();
                    if names.contains(&n) {
                        return None;
                    }
                    names.push(n);
                }
                a.invited = Some(names);
            }
        }
        "restart_arena" => {
            if let Some(v) = args.get("at") {
                a.at = Some(whole(v, 0, MAX_AT)?);
            }
        }
        "set_arena_messages" => {
            if !args.contains_key("greeting") && !args.contains_key("timed") {
                return None;
            }
            if let Some(v) = args.get("greeting") {
                a.greeting = Some(if v.is_null() { None } else { Some(text(v)?) });
            }
            if let Some(v) = args.get("timed") {
                let list = v.as_array()?;
                if list.len() > MAX_MESSAGES as usize {
                    return None;
                }
                let mut timed = Vec::with_capacity(list.len());
                for m in list {
                    let m = m.as_object()?;
                    if m.len() != 2 {
                        return None;
                    }
                    timed.push(Timed {
                        text: text(m.get("text")?)?,
                        every: whole(m.get("every")?, 1, MAX_EVERY)?,
                    });
                }
                a.timed = Some(timed);
            }
        }
        _ => {}
    }
    Some(a)
}

// ---- answering ---------------------------------------------------------------

fn err(code: &str, msg: &str) -> ErrorObj {
    ErrorObj::new(code, msg)
}

fn limit(msg: &str, which: &str, index: Option<usize>) -> ErrorObj {
    let mut e = err("limit_reached", msg);
    e.extra.insert("limit".into(), which.into());
    if let Some(i) = index {
        e.extra.insert("index".into(), i.into());
    }
    e
}

/// The kind of control a change op is.
fn kind(op: &str) -> Option<&'static str> {
    match op {
        "set_arena_privacy" => Some("privacy"),
        "restart_arena" | "cancel_restart" => Some("restart"),
        "set_arena_messages" => Some("messages"),
        _ => None,
    }
}

/// Answers one control op, in the spec's order of checks, changing the
/// arena's controls in `book` and appending its `changed` event. The caller
/// sends the `res`, then an [`arena_event`](Book::frame) for each event.
#[allow(clippy::too_many_arguments)]
pub fn answer(
    book: &mut Book,
    world: &mut dyn ArenaWorld,
    policy: &ControlPolicy,
    writes_per_minute: u32,
    scopes: &[String],
    in_flight: usize,
    id: &str,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> Answer {
    let done = |r: Result<Value, ErrorObj>| Answer {
        res: match r {
            Ok(ok) => Frame::Res {
                id: id.to_owned(),
                ok: ok.as_object().cloned(),
                error: None,
            },
            Err(e) => Frame::Res {
                id: id.to_owned(),
                ok: None,
                error: Some(e),
            },
        },
        events: Vec::new(),
    };
    let fail = |code: &str, msg: &str| done(Err(err(code, msg)));
    if !OPS.contains(&op) {
        return fail("unknown_op", "This zone does not offer that operation.");
    }
    if !scopes.iter().any(|s| s == SCOPE) {
        return fail("scope_denied", "This zone does not allow arena requests.");
    }
    let Some(player) = world.binding(binding) else {
        return fail("unknown_binding", "This zone has no such binding.");
    };
    let player = player.to_ascii_lowercase();
    let Some(a) = parse_args(op, args) else {
        return fail(
            "bad_request",
            "Those arguments aren't right for this operation.",
        );
    };
    let name = a.name.clone();
    // since 0.25.0 a zone arena too, which only staff run
    let r = match super::arenas::target(book, world, &name) {
        None => {
            return fail("not_found", "No arena of that name has a record or exists.");
        }
        Some(super::arenas::Target::Record(r)) => Some(r),
        Some(super::arenas::Target::Zone) => None,
    };
    // a zone arena has no record whose state to check
    let active = r.is_none_or(|r| r.state == State::Active);
    let zone_arena = r.is_none();
    // where the zone keeps them: public arenas share theirs
    let key = key(&name);
    // since 0.28.0 `arena_controls` (`arena_privacy` for
    // `set_arena_privacy`) in the arena's scope, with the record grants,
    // or zone-wide `zonelink_arenas`; then the operator's switch
    let may = super::rights::allows(world, book, op, &name, &player)
        && kind(op).is_none_or(|k| policy.allows(k));
    if !may {
        return fail(
            "forbidden",
            "Only the arena's owner, its co-moderators or staff may do that, when the zone allows it.",
        );
    }
    if in_flight >= super::ops::MAX_IN_FLIGHT {
        return fail("busy", "Too many requests at once; try again.");
    }
    let old = book.controls(&key);
    if op == "arena_controls" {
        return done(Ok(old.shown(&name)));
    }
    // carrying out a control op: 1. the record is active
    if !active {
        return fail(
            "wrong_state",
            "Only an active arena's controls can be changed.",
        );
    }
    // 2. the per-minute limit, shared with the owner writes; begun once it
    // passes, from staff too
    let now = world.now();
    let recent = world
        .begun(&name)
        .into_iter()
        .filter(|&t| t + 60 > now)
        .count();
    if recent >= writes_per_minute as usize {
        return done(Err(limit(
            "Too many changes to this arena in a minute; try again soon.",
            "per_minute",
            None,
        )));
    }
    world.begin(&name, now);
    // 3. the op's own checks
    let mut new = old.clone();
    let change = match op {
        "set_arena_privacy" => {
            if let Some(list) = &a.invited {
                for (i, n) in list.iter().enumerate() {
                    if !world.knows(n) {
                        let mut e =
                            err("unknown_player", "This zone knows no player of that name.");
                        e.extra.insert("index".into(), i.into());
                        return done(Err(e));
                    }
                }
                new.invited = list.clone();
            }
            if new.invited.len() > policy.invites_max as usize {
                return done(Err(limit(
                    "The invite list may not hold that many players.",
                    "invites",
                    None,
                )));
            }
            new.privacy = a.privacy.unwrap_or_default();
            json!({"what": "privacy", "privacy": new.privacy.word(), "invited": new.invited.len()})
        }
        "restart_arena" => {
            let recent = world
                .restarts(&key)
                .into_iter()
                .filter(|&t| t + RESTART_WINDOW > now)
                .count();
            if recent >= policy.restarts_per_hour as usize {
                return done(Err(limit(
                    "This arena has restarted as often as it may this hour.",
                    "restarts",
                    None,
                )));
            }
            world.begin_restart(&key, now);
            match a.at {
                Some(at) => {
                    if at <= now || at > now + MAX_AHEAD {
                        return fail(
                            "bad_time",
                            "A restart may be set from now to seven days ahead.",
                        );
                    }
                    new.restart_at = Some(at);
                    json!({"what": "restart", "at": at})
                }
                None => {
                    if !world.arena_live(&key) {
                        return fail("not_running", "The arena isn't running.");
                    }
                    if let Err(e) = world.restart(&key) {
                        return done(Err(e));
                    }
                    new.restart_at = None;
                    json!({"what": "restarted"})
                }
            }
        }
        "cancel_restart" => {
            if new.restart_at.is_none() {
                return fail("no_restart", "No restart is set for this arena.");
            }
            new.restart_at = None;
            json!({"what": "restart", "at": null})
        }
        _ => {
            // set_arena_messages
            if let Some(timed) = &a.timed {
                if timed.len() > policy.messages_max as usize {
                    return done(Err(limit(
                        "This arena may not have that many timed messages.",
                        "messages",
                        None,
                    )));
                }
                if let Some(i) = timed.iter().position(|m| m.every < policy.message_min_secs) {
                    return done(Err(limit(
                        "A timed message may not be sent that often.",
                        "message_secs",
                        Some(i),
                    )));
                }
                new.timed = timed.clone();
            }
            if let Some(g) = &a.greeting {
                new.greeting = g.clone();
            }
            new.messages_since = now;
            json!({"what": "messages", "greeting": new.greeting.is_some(), "timed": new.timed.len()})
        }
    };
    book.controls.insert(key.clone(), new.clone());
    world.controls_changed(&key, &old, &new);
    let mut a = done(Ok(new.shown(&name)));
    // a zone arena has no record, so no event (0.25.0)
    if !zone_arena {
        let start = book.log.len();
        book.append_change(now, &name, &player, change);
        a.events = book.log[start..].to_vec();
    }
    a
}

/// Where the zone keeps the controls of the arena `name`: under its name,
/// or for a public arena (a name of digits only, such as `0`) under the
/// base name the public arenas share, as they share their configuration.
pub fn key(name: &str) -> String {
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
        crate::arena::PUBLIC_BASENAME.to_owned()
    } else {
        name.to_owned()
    }
}

/// Whether `arena` has a record that is not declined.
fn standing<'b>(book: &'b Book, arena: &str) -> Option<&'b super::arenas::Record> {
    book.records
        .get(arena)
        .filter(|r| r.state != State::Declined)
}

/// Whether `player` (lower case) may enter `arena` as its privacy says,
/// leaving staff to the caller: always unless it is invite only.
pub fn may_enter(book: &Book, arena: &str, player: &str) -> bool {
    let Some(c) = book.controls.get(arena) else {
        return true;
    };
    if c.privacy != Privacy::Invite {
        return true;
    }
    // a zone arena (0.25.0): its invited players
    let Some(r) = standing(book, arena) else {
        return c.is_invited(player);
    };
    r.owner == player || r.comod_active(player) || c.is_invited(player)
}

/// Whether `player` (lower case) sees `arena` listed, as its privacy says,
/// leaving those who may edit it and staff to the caller.
pub fn listed_for(book: &Book, arena: &str, player: &str) -> bool {
    let Some(c) = book.controls.get(arena) else {
        return true;
    };
    match c.privacy {
        Privacy::Open => true,
        // a zone arena (0.25.0): its invited players, when invite only
        p => standing(book, arena).map_or(p == Privacy::Invite && c.is_invited(player), |r| {
            r.owner == player
                || r.is_comod(player)
                || (p == Privacy::Invite && c.is_invited(player))
        }),
    }
}

/// The `changed` event of a restart set for later that took place, by the
/// zone: drops it from the controls and appends the event.
pub fn restarted_by_zone(book: &mut Book, arena: &str, at: u64) -> Option<super::arenas::Event> {
    let c = book.controls.get_mut(arena)?;
    c.restart_at = None;
    // a zone arena (0.25.0) has no record, so no event
    standing(book, arena)?;
    book.append_by_zone(at, arena, json!({"what": "restarted"}));
    book.log.last().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(text: &[(&str, &str)]) -> (ControlPolicy, Vec<String>) {
        let mut warn = Vec::new();
        let get = |k: &str| {
            text.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        };
        (ControlPolicy::from_settings(&get, &mut warn), warn)
    }

    #[test]
    fn the_policy_is_bounded_and_kinds_keep_their_order() {
        let (p, w) = policy(&[("OwnerControls", "Messages, privacy, colour")]);
        assert_eq!(p.kinds, vec!["privacy", "messages"]);
        assert_eq!(w.len(), 1);
        assert_eq!(policy(&[]).0, ControlPolicy::default());
        for (k, v) in [
            ("InvitesMax", "1001"),
            ("MessagesMax", "17"),
            ("MessageMinSecs", "59"),
            ("MessageMinSecs", "86401"),
            ("RestartsPerHour", "61"),
            ("RestartsPerHour", "-1"),
        ] {
            let (p, w) = policy(&[(k, v)]);
            assert_eq!((p, w.len()), (ControlPolicy::default(), 1), "{k} {v}");
        }
        let (p, w) = policy(&[
            ("InvitesMax", "1000"),
            ("MessagesMax", "0"),
            ("MessageMinSecs", "60"),
            ("RestartsPerHour", "0"),
        ]);
        assert!(w.is_empty());
        assert_eq!(
            (
                p.invites_max,
                p.messages_max,
                p.message_min_secs,
                p.restarts_per_hour
            ),
            (1000, 0, 60, 0)
        );
    }

    #[test]
    fn arguments_are_bounded() {
        let ok = |op: &str, v: Value| parse_args(op, v.as_object().unwrap()).is_some();
        assert!(ok(
            "set_arena_privacy",
            json!({"name": "a", "privacy": "invite", "invited": ["X"]})
        ));
        assert!(!ok(
            "set_arena_privacy",
            json!({"name": "a", "privacy": "Invite"})
        ));
        assert!(!ok(
            "set_arena_privacy",
            json!({"name": "a", "privacy": "open", "invited": ["x", "X"]})
        ));
        assert!(!ok(
            "set_arena_privacy",
            json!({"name": "a", "privacy": "open", "invited": [""]})
        ));
        assert!(!ok(
            "set_arena_privacy",
            json!({"name": "a", "privacy": "open", "invited": "x"})
        ));
        assert!(ok(
            "restart_arena",
            json!({"name": "a", "at": 9007199254740991u64})
        ));
        assert!(!ok(
            "restart_arena",
            json!({"name": "a", "at": 9007199254740992u64})
        ));
        assert!(!ok("restart_arena", json!({"name": "a", "at": 1.5})));
        assert!(!ok("restart_arena", json!({"name": "a", "at": -1})));
        assert!(!ok("set_arena_messages", json!({"name": "a"})));
        assert!(ok(
            "set_arena_messages",
            json!({"name": "a", "greeting": null})
        ));
        assert!(ok("set_arena_messages", json!({"name": "a", "timed": []})));
        assert!(!ok(
            "set_arena_messages",
            json!({"name": "a", "greeting": "\u{85}"})
        ));
        assert!(!ok(
            "set_arena_messages",
            json!({"name": "a", "timed": [{"text": "x", "every": 0}]})
        ));
        assert!(!ok(
            "set_arena_messages",
            json!({"name": "a", "timed": [{"text": "x"}]})
        ));
        let many: Vec<Value> = (0..17).map(|_| json!({"text": "x", "every": 60})).collect();
        assert!(!ok(
            "set_arena_messages",
            json!({"name": "a", "timed": many})
        ));
        assert!(!ok("cancel_restart", json!({"name": "a", "at": 5})));
        assert!(!ok("arena_controls", json!({})));
    }

    #[test]
    fn controls_without_the_new_members_load() {
        let c: Controls = serde_json::from_value(json!({"privacy": "hidden"})).unwrap();
        assert_eq!(c.privacy, Privacy::Hidden);
        assert_eq!(c.restart_at, None);
        let shown = Controls::default().shown("skyhall");
        assert_eq!(
            shown,
            json!({"arena": "skyhall", "privacy": "open", "invited": [], "restart_at": null, "greeting": null, "timed": []})
        );
    }
}
