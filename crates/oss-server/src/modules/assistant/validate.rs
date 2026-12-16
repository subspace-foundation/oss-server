//! The provider's proposed changes, checked against the catalogue before
//! the owner sees them: unknown settings, values that don't fit, repeats,
//! no-ops and changes past [`MAX_CHANGES`] are dropped with a reason. What
//! is accepted is written as the zone stores it (`on` → `1`, `0250` →
//! `250`, a choice in the operator's spelling); the write checks it again.

use super::catalogue::{Catalogue, Entry};
use crate::modules::zonelink::writes::{Ty, int_value};

/// Most changes in one proposal.
pub const MAX_CHANGES: usize = 32;
/// Longest reason the provider may give for one change.
pub const WHY_CHARS: usize = 60;

/// A change as the provider proposed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposed {
    pub section: String,
    pub key: String,
    pub value: String,
    pub why: String,
}

/// A change that passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    /// As the catalogue writes it.
    pub section: String,
    pub key: String,
    /// The arena's value now (`None` when it has none).
    pub before: Option<String>,
    pub after: String,
    pub why: String,
}

/// A change left out, and why, in words for the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub section: String,
    pub key: String,
    pub value: String,
    pub reason: String,
}

/// Checks `proposed` against `catalogue`; `current` reads the arena's value.
pub fn validate(
    catalogue: &Catalogue,
    current: &dyn Fn(&str, &str) -> Option<String>,
    proposed: &[Proposed],
) -> (Vec<Accepted>, Vec<Dropped>) {
    let mut accepted: Vec<Accepted> = Vec::new();
    let mut dropped = Vec::new();
    for p in proposed {
        let drop = |reason: String| Dropped {
            section: p.section.trim().to_owned(),
            key: p.key.trim().to_owned(),
            value: p.value.clone(),
            reason,
        };
        let Some(e) = catalogue.find(&p.section, &p.key) else {
            dropped.push(drop("not a setting you can change here".into()));
            continue;
        };
        let value = match normalize(e, &p.value) {
            Ok(v) => v,
            Err(why) => {
                dropped.push(drop(why));
                continue;
            }
        };
        if accepted
            .iter()
            .any(|a| a.section == e.section && a.key == e.key)
        {
            dropped.push(drop("proposed twice".into()));
            continue;
        }
        let before = current(&e.section, &e.key);
        if before.as_deref().is_some_and(|b| same(e, b, &value)) {
            dropped.push(drop("already set to that".into()));
            continue;
        }
        if accepted.len() >= MAX_CHANGES {
            dropped.push(drop(format!("more than {MAX_CHANGES} changes at once")));
            continue;
        }
        accepted.push(Accepted {
            section: e.section.clone(),
            key: e.key.clone(),
            before,
            after: value,
            why: p.why.trim().chars().take(WHY_CHARS).collect(),
        });
    }
    (accepted, dropped)
}

/// The value as the zone stores it, or why it can't be.
pub fn normalize(e: &Entry, raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let v = match &e.ty {
        Ty::Int { min, max } => {
            let n = int_of(raw).ok_or_else(|| "not a whole number".to_owned())?;
            if !(*min..=*max).contains(&n) {
                return Err(format!("outside {min} to {max}"));
            }
            n.to_string()
        }
        Ty::Bool => match raw.to_ascii_lowercase().as_str() {
            "1" | "on" | "yes" | "true" => "1".into(),
            "0" | "off" | "no" | "false" => "0".into(),
            _ => return Err("not on or off".into()),
        },
        Ty::Choice(options) => options
            .iter()
            .find(|o| o.eq_ignore_ascii_case(raw))
            .cloned()
            .ok_or_else(|| format!("not one of {}", options.join(", ")))?,
        Ty::Text { max } => {
            if raw.chars().count() > *max {
                return Err(format!("longer than {max} characters"));
            }
            if raw.chars().any(char::is_control) {
                return Err("has control characters".into());
            }
            raw.to_owned()
        }
    };
    // the zone's own rule decides last
    if !e.ty.fits(&v) {
        return Err("doesn't fit the setting".into());
    }
    Ok(v)
}

/// A whole number, allowing a `+` and leading zeros the zone's form
/// doesn't.
fn int_of(s: &str) -> Option<i64> {
    let (neg, digits) = match s.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let digits = digits.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let n = int_value(digits)?;
    Some(if neg { -n } else { n })
}

/// Whether the arena's value `old` already is `new`.
fn same(e: &Entry, old: &str, new: &str) -> bool {
    match e.ty {
        Ty::Int { .. } => int_of(old.trim()) == int_of(new),
        Ty::Bool => normalize(e, old).is_ok_and(|o| o == new),
        _ => old.trim() == new,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::zonelink::writes::OwnerPolicy;

    fn cat() -> Catalogue {
        let p = OwnerPolicy::from_settings(|k| match k {
            "OwnerWrites" => Some("settings".into()),
            "OwnerSettings" => Some(
                "Misc:GreetMessage text 10, Ship1:InitialSpeed int 0 5000, Flag:FlaggerOnRadar bool, Soccer:Mode choice All|LeftRight".into(),
            ),
            _ => None,
        })
        .0;
        Catalogue::from_policy(&p)
    }

    fn p(s: &str, k: &str, v: &str) -> Proposed {
        Proposed {
            section: s.into(),
            key: k.into(),
            value: v.into(),
            why: String::new(),
        }
    }

    fn none(_: &str, _: &str) -> Option<String> {
        None
    }

    fn reasons(d: &[Dropped]) -> Vec<&str> {
        d.iter().map(|d| d.reason.as_str()).collect()
    }

    #[test]
    fn unknown_settings_and_values_that_dont_fit_are_dropped() {
        let (a, d) = validate(
            &cat(),
            &none,
            &[
                p("General", "Map", "x.lvl"),
                p("Ship1", "InitialSpeed", "9000"),
                p("Ship1", "InitialSpeed", "2.5"),
                p("Flag", "FlaggerOnRadar", "maybe"),
                p("Soccer", "Mode", "1"),
                p("Misc", "GreetMessage", "far too long a greeting"),
            ],
        );
        assert!(a.is_empty());
        assert_eq!(
            reasons(&d),
            [
                "not a setting you can change here",
                "outside 0 to 5000",
                "not a whole number",
                "not on or off",
                "not one of All, LeftRight",
                "longer than 10 characters"
            ]
        );
    }

    #[test]
    fn values_are_written_as_the_zone_stores_them() {
        let (a, _) = validate(
            &cat(),
            &none,
            &[
                p("ship1", "initialspeed", " +0250 "),
                p("Flag", "FlaggerOnRadar", "ON"),
                p("Soccer", "Mode", "leftright"),
            ],
        );
        let got: Vec<_> = a
            .iter()
            .map(|a| (a.section.as_str(), a.key.as_str(), a.after.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("Ship1", "InitialSpeed", "250"),
                ("Flag", "FlaggerOnRadar", "1"),
                ("Soccer", "Mode", "LeftRight")
            ]
        );
        assert_eq!(
            a[0].before, None,
            "no value yet is fine: the owner layer can be removed again"
        );
    }

    #[test]
    fn repeats_and_no_ops_are_dropped() {
        let current = |_: &str, k: &str| (k == "InitialSpeed").then(|| "0250".to_owned());
        let (a, d) = validate(
            &cat(),
            &current,
            &[
                p("Ship1", "InitialSpeed", "250"),
                p("Flag", "FlaggerOnRadar", "1"),
                p("FLAG", "flaggeronradar", "0"),
            ],
        );
        assert_eq!(a.len(), 1);
        assert_eq!(reasons(&d), ["already set to that", "proposed twice"]);
    }

    #[test]
    fn at_most_32_and_why_is_cut() {
        let p40: Vec<Proposed> = (0..40)
            .map(|i| Proposed {
                section: format!("S{i}"),
                key: "K".into(),
                value: "1".into(),
                why: "w".repeat(90),
            })
            .collect();
        let settings: Vec<String> = (0..40).map(|i| format!("S{i}:K int 0 9")).collect();
        let joined = settings.join(", ");
        let pol = OwnerPolicy::from_settings(move |k| match k {
            "OwnerWrites" => Some("settings".into()),
            "OwnerSettings" => Some(joined.clone()),
            _ => None,
        })
        .0;
        let (a, d) = validate(&Catalogue::from_policy(&pol), &none, &p40);
        assert_eq!(a.len(), MAX_CHANGES);
        assert_eq!(d.len(), 8);
        assert!(d.iter().all(|d| d.reason == "more than 32 changes at once"));
        assert_eq!(a[0].why.chars().count(), WHY_CHARS);
    }
}
