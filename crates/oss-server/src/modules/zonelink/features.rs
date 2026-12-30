//! The feature operations of zone-link 0.2.1, the parts that need no
//! network and no game thread: the arguments, the sources a bundle may come
//! from, who may change features, and the JSON of entries and errors. The
//! work itself is the features store's ([`crate::modules::features::ops`]).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::ops::{ZoneView, arena_name};
use super::proto::ErrorObj;
use crate::modules::features::bundle::Migrated;
use crate::modules::features::ops::{self as fops, ArenaState, Change, OpError, Scope};
use crate::modules::features::store::Record;

/// The feature operations, in the spec's order, then the zone pack ops
/// (zone-link 0.23.0).
pub const OPS: [&str; 9] = [
    "list_features",
    "check_feature",
    "install_feature",
    "configure_feature",
    "update_feature",
    "remove_feature",
    "feature_log",
    "list_zone_packs",
    "configure_zone_pack",
];
/// The scope the feature operations are in.
pub const SCOPE: &str = "features";
/// `[Features] Sources` when the zone sets none: the Foundation site.
pub const DEFAULT_SOURCE: &str = "https://subspacefoundation.com";
/// Longest `url`.
pub const MAX_URL: usize = 2048;
/// Longest `signature`.
pub const MAX_SIGNATURE: usize = 512;
/// Most `settings` keys.
pub const MAX_SETTINGS: usize = 128;
/// Longest setting value.
pub const MAX_VALUE: usize = 1024;
/// Most arenas in `arenas`.
pub const MAX_ARENAS: usize = 64;

/// Whether `op` changes features: then it is refused while another such op
/// is in progress, and while the zone is blocked.
pub fn changes(op: &str, args: &Map<String, Value>) -> bool {
    match op {
        "install_feature"
        | "update_feature"
        | "remove_feature"
        | "install_arena_feature"
        | "set_arena_feature_settings"
        | "set_arena_feature_graphics"
        | "set_arena_zone_pack"
        | "remove_arena_feature" => true,
        "configure_feature" | "configure_zone_pack" => {
            args.get("preview") != Some(&Value::Bool(true))
        }
        _ => false,
    }
}

/// Whether the op's error objects have `stage`.
fn staged(op: &str, args: &Map<String, Value>) -> bool {
    op == "check_feature" || changes(op, args)
}

// ---- sources -----------------------------------------------------------------

/// A URL's origin, `https://<host>[:<port>]`, as zone-link's Sources says:
/// scheme `https`, no user name or password, a DNS name (never an IP address
/// in any form, never ending in `.`) after IDNA processing and in lower
/// case, port 443 left out. `None` for a URL without one.
///
/// Also `http://<loopback>[:<port>]`, for a Hub or site service on the
/// zone's own machine: the host exactly `localhost`, `127.0.0.1` or
/// `[::1]` (see `loopback_origin`), port 80 left out.
pub fn origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if scheme.eq_ignore_ascii_case("http") {
        return loopback_origin(authority);
    }
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    if authority.contains('@') || authority.starts_with('[') {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let n: u16 = (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                .then(|| p.parse().ok())
                .flatten()?;
            (h, (n != 0).then_some(n)?)
        }
        None => (authority, 443),
    };
    if host.is_empty() || host.ends_with('.') || host.contains(['\\', ' ', '%']) {
        return None;
    }
    let host = idna::domain_to_ascii(host).ok()?.to_ascii_lowercase();
    if host.is_empty() || host.ends_with('.') || is_ip(&host) {
        return None;
    }
    Some(if port == 443 {
        format!("https://{host}")
    } else {
        format!("https://{host}:{port}")
    })
}

/// The origin of an `http` URL's authority: only a loopback host, written
/// `localhost` (any case), `127.0.0.1` or `[::1]`, with an optional port
/// (1–65535). Any other host, other forms of those addresses (`127.1`,
/// `0x7f000001`, `[0:0:0:0:0:0:0:1]`) and user names are refused, so a
/// plain-text fetch never leaves the machine.
fn loopback_origin(authority: &str) -> Option<String> {
    if authority.contains('@') {
        return None;
    }
    // the host, then the rest: "" or ":<port>"
    let (host, port) = match authority.strip_prefix("[::1]") {
        Some(rest) => ("[::1]", rest),
        None => authority.split_at(authority.find(':').unwrap_or(authority.len())),
    };
    let host = if host.eq_ignore_ascii_case("localhost") {
        "localhost"
    } else if host == "127.0.0.1" || host == "[::1]" {
        host
    } else {
        return None;
    };
    let port = match port.strip_prefix(':') {
        None if port.is_empty() => 80,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            p.parse::<u16>().ok().filter(|&n| n != 0)?
        }
        _ => return None,
    };
    Some(if port == 80 {
        format!("http://{host}")
    } else {
        format!("http://{host}:{port}")
    })
}

/// Whether a host would be read as an IP address: IPv4 in any of its forms
/// (a last label of decimal digits, or `0x` hex), as URL parsers read them.
fn is_ip(host: &str) -> bool {
    let last = host.rsplit('.').next().unwrap_or(host);
    let hexish = last
        .strip_prefix("0x")
        .is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
    hexish || (!last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
}

/// `[Features] Sources`: the origins the zone fetches from, and the entries
/// it ignored (for its operator). Absent means the Foundation site.
pub fn sources(setting: Option<&str>) -> (Vec<String>, Vec<String>) {
    let Some(list) = setting else {
        return (vec![DEFAULT_SOURCE.into()], Vec::new());
    };
    let mut good = Vec::new();
    let mut bad = Vec::new();
    for e in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let bare = e.strip_suffix('/').unwrap_or(e);
        let rest = bare.split_once("://").map_or("", |(_, r)| r);
        match origin(bare) {
            Some(o) if !rest.contains(['/', '?', '#']) => good.push(o),
            _ => bad.push(e.to_owned()),
        }
    }
    (good, bad)
}

/// Whether `url` may be fetched from `sources`.
pub fn allowed(url: &str, sources: &[String]) -> bool {
    origin(url).is_some_and(|o| sources.contains(&o))
}

// ---- arguments ---------------------------------------------------------------

/// Where a bundle is, as the request names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetching {
    pub url: String,
    pub sha256: String,
    pub signature: String,
}

/// `install_feature` and `check_feature`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallArgs {
    pub id: String,
    pub version: String,
    pub fetch: Fetching,
    pub scope: Scope,
    pub settings: BTreeMap<String, String>,
    pub pack_required: bool,
}

/// A feature op's arguments, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    List,
    Check(InstallArgs),
    Install(InstallArgs),
    Configure {
        id: String,
        target: String,
        settings: BTreeMap<String, Option<String>>,
        preview: bool,
    },
    Update {
        id: String,
        version: String,
        fetch: Fetching,
        settings: BTreeMap<String, Option<String>>,
    },
    Remove {
        id: String,
        delete_data: bool,
        confirm: Option<String>,
    },
    Log {
        id: String,
        arena: Option<String>,
    },
    /// `list_zone_packs` (zone-link 0.23.0).
    ZoneList,
    /// `configure_zone_pack` (zone-link 0.23.0).
    ZoneConfigure {
        pack_id: String,
        target: String,
        settings: BTreeMap<String, Option<String>>,
        preview: bool,
    },
}

impl Request {
    /// The arenas it names, which must exist.
    fn arenas(&self) -> Vec<&str> {
        match self {
            Request::Check(a) | Request::Install(a) => match &a.scope {
                Scope::Arenas(l) => l.iter().map(String::as_str).collect(),
                Scope::Zone => Vec::new(),
            },
            Request::Configure { target, .. } | Request::ZoneConfigure { target, .. }
                if target != "zone" =>
            {
                vec![target.as_str()]
            }
            Request::Log { arena: Some(a), .. } => vec![a.as_str()],
            _ => Vec::new(),
        }
    }
}

type Bad = String;

fn string<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, Bad> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key} must be a string."))
}

fn flag(args: &Map<String, Value>, key: &str) -> Result<bool, Bad> {
    match args.get(key) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{key} must be true or false.")),
    }
}

fn feature_id(args: &Map<String, Value>) -> Result<String, Bad> {
    let id = string(args, "id")?;
    fops::check_id(id).map_err(|e| e.message)?;
    Ok(id.to_owned())
}

fn version(args: &Map<String, Value>) -> Result<String, Bad> {
    let v = string(args, "version")?;
    fops::check_version(v).map_err(|e| e.message)?;
    Ok(v.to_owned())
}

fn fetching(args: &Map<String, Value>) -> Result<Fetching, Bad> {
    let url = string(args, "url")?;
    if url.chars().count() > MAX_URL {
        return Err(format!("url is over {MAX_URL} characters."));
    }
    let sha256 = string(args, "sha256")?;
    if !(sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    {
        return Err("sha256 must be 64 lower-case hex digits.".into());
    }
    let signature = string(args, "signature")?;
    if signature.chars().count() > MAX_SIGNATURE {
        return Err(format!("signature is over {MAX_SIGNATURE} characters."));
    }
    Ok(Fetching {
        url: url.to_owned(),
        sha256: sha256.to_owned(),
        signature: signature.to_owned(),
    })
}

/// `settings`, absent meaning `{}`; `nulls` allows `null` (remove the key).
fn settings(
    args: &Map<String, Value>,
    nulls: bool,
) -> Result<BTreeMap<String, Option<String>>, Bad> {
    let Some(v) = args.get("settings") else {
        return Ok(BTreeMap::new());
    };
    let obj = v.as_object().ok_or("settings must be an object.")?;
    if obj.len() > MAX_SETTINGS {
        return Err(format!("settings has over {MAX_SETTINGS} keys."));
    }
    let mut seen = BTreeSet::new();
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        // any other key is the settings checks' `unknown` (zone-link
        // 0.9.0: `feature.layout`)
        if !seen.insert(k.to_ascii_lowercase()) {
            return Err(format!("settings names {k} twice, in different case."));
        }
        let value = match v {
            Value::String(s) if s.chars().count() <= MAX_VALUE => Some(s.clone()),
            Value::String(_) => return Err(format!("setting {k} is over {MAX_VALUE} characters.")),
            Value::Null if nulls => None,
            _ => return Err(format!("setting {k} must be text.")),
        };
        out.insert(k.clone(), value);
    }
    Ok(out)
}

fn arena(v: &Value) -> Option<String> {
    v.as_str().and_then(arena_name)
}

fn install_args(args: &Map<String, Value>) -> Result<InstallArgs, Bad> {
    let id = feature_id(args)?;
    let version = version(args)?;
    let fetch = fetching(args)?;
    let pack_required = flag(args, "pack_required")?;
    let scope = match string(args, "scope")? {
        "zone" => {
            if args.contains_key("arenas") {
                return Err("arenas is only for scope \"arena\".".into());
            }
            if pack_required {
                return Err("pack_required is only for scope \"arena\".".into());
            }
            Scope::Zone
        }
        "arena" => {
            let list = args
                .get("arenas")
                .and_then(Value::as_array)
                .ok_or("scope \"arena\" needs arenas.")?;
            let names: Option<Vec<String>> = list.iter().map(arena).collect();
            let names = names.ok_or("arenas must be arena names: letters and digits.")?;
            let unique: BTreeSet<&String> = names.iter().collect();
            if names.is_empty() || names.len() > MAX_ARENAS || unique.len() != names.len() {
                return Err(format!(
                    "arenas must be 1 to {MAX_ARENAS} arena names, none repeated."
                ));
            }
            Scope::Arenas(names)
        }
        _ => return Err("scope must be \"zone\" or \"arena\".".into()),
    };
    let settings = settings(args, false)?
        .into_iter()
        .map(|(k, v)| (k, v.unwrap_or_default()))
        .collect();
    Ok(InstallArgs {
        id,
        version,
        fetch,
        scope,
        settings,
        pack_required,
    })
}

/// `target`: `"zone"` or an arena name.
fn target(args: &Map<String, Value>) -> Result<String, Bad> {
    Ok(match string(args, "target")? {
        "zone" => "zone".to_owned(),
        t => arena_name(t).ok_or("target must be \"zone\" or an arena name.")?,
    })
}

/// A feature op's arguments, or why they are `bad_request`.
pub fn parse(op: &str, args: &Map<String, Value>) -> Result<Request, Bad> {
    Ok(match op {
        "list_features" => Request::List,
        "check_feature" => Request::Check(install_args(args)?),
        "install_feature" => Request::Install(install_args(args)?),
        "configure_feature" => {
            let id = feature_id(args)?;
            Request::Configure {
                id,
                target: target(args)?,
                settings: settings(args, true)?,
                preview: flag(args, "preview")?,
            }
        }
        "update_feature" => Request::Update {
            id: feature_id(args)?,
            version: version(args)?,
            fetch: fetching(args)?,
            settings: settings(args, true)?,
        },
        "remove_feature" => {
            let id = feature_id(args)?;
            let delete_data = flag(args, "delete_data")?;
            let confirm = match args.get("confirm") {
                None => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err("confirm must be a string.".into()),
            };
            if delete_data && confirm.as_deref() != Some(id.as_str()) {
                return Err("delete_data needs confirm equal to the feature id.".into());
            }
            Request::Remove {
                id,
                delete_data,
                confirm,
            }
        }
        "list_zone_packs" => Request::ZoneList,
        "configure_zone_pack" => {
            let pack_id = string(args, "pack_id")?;
            if !crate::modules::extension::valid_pack_id(pack_id) {
                return Err("pack_id must be a pack id.".into());
            }
            Request::ZoneConfigure {
                pack_id: pack_id.to_owned(),
                target: target(args)?,
                settings: settings(args, true)?,
                preview: flag(args, "preview")?,
            }
        }
        "feature_log" => Request::Log {
            id: feature_id(args)?,
            arena: match args.get("arena") {
                None => None,
                Some(v) => Some(arena(v).ok_or("arena must be an arena name.")?),
            },
        },
        _ => return Err("not a feature op".into()),
    })
}

// ---- authorizing -------------------------------------------------------------

/// Where a feature op stands when it arrives.
pub struct Arrival<'a> {
    /// The scopes the zone allows.
    pub scopes: &'a [String],
    /// Requests already in progress on this connection.
    pub in_flight: usize,
    /// Whether an op that changes features is in progress in the zone.
    pub changing: bool,
}

/// An error object for a feature op refused before its stages.
pub fn refusal(op: &str, args: &Map<String, Value>, code: &str, message: &str) -> ErrorObj {
    let mut e = ErrorObj::new(code, message);
    if staged(op, args) {
        e.extra.insert("stage".into(), Value::Null);
    }
    if changes(op, args) {
        e.extra.insert("rolled_back".into(), false.into());
    }
    e
}

/// Checks a feature op in the spec's order (Authorizing a request, steps 2
/// to 8): the scope, the binding, the arguments, the arenas it names, a
/// required pack in a public arena, the player's rights, and busy. The
/// store checks the rest (blocked, and the state each op needs). Gives the
/// binding's player and the checked request.
pub fn authorize(
    view: &mut dyn ZoneView,
    at: &Arrival<'_>,
    op: &str,
    binding: &str,
    args: &Map<String, Value>,
) -> Result<(String, Request), ErrorObj> {
    let no = |code: &str, msg: &str| refusal(op, args, code, msg);
    if !at.scopes.iter().any(|s| s == SCOPE) {
        return Err(no(
            "scope_denied",
            "This zone does not allow changing features through the link.",
        ));
    }
    let Some(player) = view.binding(binding) else {
        return Err(no("unknown_binding", "This zone has no such binding."));
    };
    let req = parse(op, args).map_err(|m| no("bad_request", &m))?;
    if let Some(a) = req.arenas().into_iter().find(|a| !view.arena_exists(a)) {
        return Err(no("not_found", &format!("There is no arena {a}.")));
    }
    if let Request::Check(a) | Request::Install(a) = &req
        && a.pack_required
        && let Scope::Arenas(l) = &a.scope
        && l.iter().any(|n| fops::is_public(n))
    {
        return Err(no("bad_request", "A public arena never requires a pack."));
    }
    let reads = matches!(req, Request::List | Request::Log { .. } | Request::ZoneList);
    let may = view.has_cap(&player, None, crate::modules::features::CAP_FEATURES)
        || (reads && view.has_cap(&player, None, super::ops::CAP_ZONE));
    // no owner route exists for zone packs (zone-link 0.23.0)
    let zone_pack = matches!(req, Request::ZoneList | Request::ZoneConfigure { .. });
    if !may && !zone_pack && view.owner_may().0 && view.owns_any_active(&player) {
        // since 0.5.0 owners use the owner feature ops only
        return Err(no(
            "owner_route_removed",
            "Arena owners manage features with the owner feature ops now; update the site.",
        ));
    }
    if !may {
        return Err(no(
            "forbidden",
            "Changing features needs zonelink_features in your global group.",
        ));
    }
    if at.in_flight >= super::ops::MAX_IN_FLIGHT || (changes(op, args) && at.changing) {
        return Err(no("busy", "Another feature op is in progress; try again."));
    }
    Ok((player, req))
}

// ---- results -----------------------------------------------------------------

/// A feature as `list_features` shows it.
pub fn entry(r: &Record, status: &[ArenaState]) -> Value {
    with_look(
        r,
        json!({
            "id": r.id,
            "version": r.version,
            "sha256": r.sha256,
            "name": r.name,
            "module": r.module,
            "pack": r.pack.as_ref().map(|p| json!({
                "id": p.id, "version": p.version, "sha256": p.sha256, "required": p.required,
            })),
            "scope": r.scope,
            "arenas": r.arenas,
            "uses": {
                "ledger": r.uses.ledger.as_ref().map(|l| json!({
                    "earn_per_player_hour": l.earn_per_player_hour,
                    "spend_per_player_hour": l.spend_per_player_hour,
                    "items": l.items,
                    "items_per_player_hour": l.items_per_player_hour,
                })),
                "store": r.uses.store,
                "scope": r.uses.scope,
            },
            "settings": r.settings,
            "status": status.iter().map(|s| json!({
                "arena": s.arena, "state": s.state, "error": s.error,
            })).collect::<Vec<_>>(),
        }),
    )
}

/// An entry with its pack's look (zone-link 0.18.0), `{"settings",
/// "variants"}` as `load_look` gives them, when the pack declares one: a
/// site draws the controls without the pack. Every other entry is
/// unchanged.
fn with_look(r: &Record, mut entry: Value) -> Value {
    if let (Some(look), Some(e)) = (&r.look, entry.as_object_mut()) {
        e.insert("look".into(), look.clone());
    }
    entry
}

/// An owner feature entry (zone-link 0.5.0): what an owner sees of one of
/// their arena's owner features, its pack listed there always Optional.
pub fn owner_entry(r: &Record, arena: &str, status: &ArenaState) -> Value {
    with_look(
        r,
        json!({
            "id": r.id,
            "version": r.version,
            "sha256": r.sha256,
            "name": r.name,
            "module": r.module,
            "pack": r.pack.as_ref().map(|p| json!({
                "id": p.id, "version": p.version, "sha256": p.sha256, "required": false,
            })),
            "settings": r.settings.get(arena).cloned().unwrap_or_default(),
            "state": status.state,
            "error": status.error,
            // zone-link 0.29.0: each slot's pick there, and the file built
            "graphics": crate::modules::features::graphics::entry(
                r.graphics_slots.as_deref().unwrap_or_default(),
                r.graphics.get(arena).unwrap_or(&BTreeMap::new()),
            ),
            "graphics_name": status.graphics_name,
        }),
    )
}

/// A store error as the op's error object.
pub fn error(op: &str, args: &Map<String, Value>, e: &OpError) -> ErrorObj {
    let mut o = ErrorObj::new(e.code, e.message.clone());
    if staged(op, args) {
        o.extra.insert("stage".into(), e.stage.into());
    }
    if changes(op, args) {
        o.extra.insert("rolled_back".into(), e.rolled_back.into());
    }
    let d = &e.detail;
    if let Some(a) = &d.arena {
        o.extra.insert("arena".into(), a.clone().into());
    } else if op == "configure_zone_pack" && e.code == "rollback_failed" {
        // not tied to an arena (zone-link 0.23.0)
        o.extra.insert("arena".into(), Value::Null);
    }
    if let Some(c) = &d.check {
        o.extra.insert(
            "check".into(),
            json!({"code": c.code, "where": c.at, "message": c.message}),
        );
    }
    if !d.unmet.is_empty() {
        let list: Vec<Value> = d
            .unmet
            .iter()
            .map(|u| json!({"kind": u.kind, "name": u.name, "need": u.need, "have": u.have}))
            .collect();
        o.extra.insert("unmet".into(), list.into());
    }
    if !d.settings.is_empty() {
        let list: Vec<Value> = d
            .settings
            .iter()
            .map(|s| json!({"arena": s.arena, "key": s.key, "problem": s.problem}))
            .collect();
        o.extra.insert("settings".into(), list.into());
    }
    if !d.by.is_empty() {
        o.extra.insert("by".into(), d.by.clone().into());
    }
    if let Some(l) = d.limit {
        o.extra.insert("limit".into(), l.into());
    }
    // feature graphics (zone-link 0.29.0)
    if let Some(s) = &d.slot {
        o.extra.insert("slot".into(), s.clone().into());
    }
    if let Some(n) = d.object {
        o.extra.insert("object".into(), n.into());
    }
    if let Some(s) = &d.sheet {
        o.extra.insert("sheet".into(), s.clone().into());
    }
    if let Some(w) = &d.with {
        o.extra.insert("with".into(), w.clone().into());
    }
    o
}

/// `configure_feature`'s `changes`.
pub fn changes_json(changes: &[Change]) -> Value {
    changes
        .iter()
        .map(|c| json!({"key": c.key, "old": c.old, "new": c.new}))
        .collect::<Vec<_>>()
        .into()
}

/// `update_feature`'s `migrated`.
pub fn migrated_json(m: &BTreeMap<String, Migrated>) -> Value {
    m.iter()
        .map(|(target, m)| {
            let renamed: Vec<Value> = m
                .renamed
                .iter()
                .map(|(from, to)| json!({"from": from, "to": to}))
                .collect();
            (
                target.clone(),
                json!({"renamed": renamed, "dropped": m.dropped, "conflicts": m.conflicts}),
            )
        })
        .collect::<Map<_, _>>()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        let o = |u: &str| origin(u);
        assert_eq!(
            o("https://Example.COM/a").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            o("https://example.com:443/a").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            o("https://example.com:8443").as_deref(),
            Some("https://example.com:8443")
        );
        assert_eq!(
            o("https://bücher.example/x").as_deref(),
            Some("https://xn--bcher-kva.example")
        );
        assert_eq!(
            o("http://localhost:8080/a").as_deref(),
            Some("http://localhost:8080")
        );
        assert_eq!(o("HTTP://LocalHost/a").as_deref(), Some("http://localhost"));
        assert_eq!(
            o("http://127.0.0.1:80/a").as_deref(),
            Some("http://127.0.0.1")
        );
        assert_eq!(
            o("http://[::1]:3000?x").as_deref(),
            Some("http://[::1]:3000")
        );
        for bad in [
            "http://example.com/a",
            "http://localhost.example.com/a",
            "http://127.0.0.2/a",
            "http://127.1/a",
            "http://0x7f000001/a",
            "http://[0:0:0:0:0:0:0:1]/a",
            "http://[::1]x/a",
            "http://user@localhost/a",
            "http://localhost:/a",
            "http://localhost:0/a",
            "http://localhost:99999/a",
            "http://localhost:80:80/a",
            "http://192.168.1.1/a",
            "ftp://localhost/a",
            "https://user:pw@example.com/a",
            "https://192.168.1.1/a",
            "https://127.1/a",
            "https://0x7f000001/a",
            "https://[::1]/a",
            "https://example.com./a",
            "https://example.com:/a",
            "https://example.com:99999/a",
            "example.com/a",
        ] {
            assert_eq!(o(bad), None, "{bad}");
        }
    }

    #[test]
    fn source_lists() {
        assert_eq!(sources(None).0, [DEFAULT_SOURCE]);
        let (good, bad) = sources(Some(
            "https://a.example, https://B.example:443/, http://c.example, https://d.example/path",
        ));
        assert_eq!(good, ["https://a.example", "https://b.example"]);
        assert_eq!(bad, ["http://c.example", "https://d.example/path"]);
        let (good, bad) = sources(Some(
            "http://localhost:8080/, http://127.0.0.1:9000, http://[::1], http://10.0.0.5:8080, http://localhost:8080/hub",
        ));
        assert_eq!(
            good,
            [
                "http://localhost:8080",
                "http://127.0.0.1:9000",
                "http://[::1]"
            ]
        );
        assert_eq!(bad, ["http://10.0.0.5:8080", "http://localhost:8080/hub"]);
        assert!(allowed("http://localhost:8080/f/a.zip", &good));
        assert!(!allowed("https://localhost:8080/f/a.zip", &good));
        assert!(!allowed("http://localhost:8081/f/a.zip", &good));
    }
}
