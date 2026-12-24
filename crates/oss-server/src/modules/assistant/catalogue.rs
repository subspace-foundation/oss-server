//! What the assistant may change: exactly the zone's owner settings
//! (`[Arenas] OwnerSettings`, with `[OwnerSettingText]`'s words), and
//! nothing when the zone doesn't allow settings writes.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::clientset::names::SHIP_NAMES;
use crate::modules::zonelink::writes::{OwnerPolicy, Ty};

// cfghelp's parser is private. Index its arena rows once across requests.
static ARENA_HELP: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let mut help = HashMap::new();
    for line in include_str!("../cfghelp/settings.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        if let [section, key, "Arena", ty, range, _, _, description] = fields.as_slice() {
            let name = format!("{section}:{key}").to_ascii_lowercase();
            let kind = format!("{ty} {range}");
            help.insert(name, format!("{} | {description}", kind.trim_end()));
        }
    }
    help
});

fn cfg_help(section: &str, key: &str) -> Option<&'static str> {
    // Ship settings share the All section.
    let section = if SHIP_NAMES
        .iter()
        .any(|ship| ship.eq_ignore_ascii_case(section))
    {
        "All"
    } else {
        section
    };
    ARENA_HELP
        .get(&format!("{section}:{key}").to_ascii_lowercase())
        .map(String::as_str)
}

/// One setting the assistant may propose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// As `OwnerSettings` writes it.
    pub section: String,
    pub key: String,
    pub ty: Ty,
    pub cfg_help: Option<&'static str>,
    pub group: Option<String>,
    /// The operator's label and help, when set.
    pub label: Option<String>,
    pub help: Option<String>,
}

/// The settings the assistant may propose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalogue {
    pub entries: Vec<Entry>,
}

impl Catalogue {
    /// From the zone's owner policy: empty unless `OwnerWrites` includes
    /// `settings`.
    pub fn from_policy(policy: &OwnerPolicy) -> Self {
        if !policy.writes.contains(&"settings") {
            return Self::default();
        }
        Self {
            entries: policy
                .settings
                .iter()
                .map(|s| Entry {
                    section: s.section.clone(),
                    key: s.key.clone(),
                    ty: s.ty.clone(),
                    cfg_help: cfg_help(&s.section, &s.key),
                    group: s.group.clone(),
                    label: s.label.clone(),
                    help: s.help.clone(),
                })
                .collect(),
        }
    }

    /// The entry for section:key, case ignored.
    pub fn find(&self, section: &str, key: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| {
            e.section.eq_ignore_ascii_case(section.trim()) && e.key.eq_ignore_ascii_case(key.trim())
        })
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(writes: &str) -> OwnerPolicy {
        let writes = writes.to_owned();
        OwnerPolicy::from_settings(move |k| match k {
            "OwnerWrites" => Some(writes.clone()),
            "OwnerSettings" => {
                Some("Misc:GreetMessage text 40, Ship1:InitialSpeed int 0 5000".into())
            }
            _ => None,
        })
        .0
    }

    #[test]
    fn only_the_owner_settings_and_only_when_settings_writes_are_on() {
        let c = Catalogue::from_policy(&policy("settings"));
        assert_eq!(c.entries.len(), 2);
        assert_eq!(
            c.find("ship1", " initialspeed ").map(|e| e.key.as_str()),
            Some("InitialSpeed")
        );
        assert!(c.find("General", "Map").is_none());
        assert!(Catalogue::from_policy(&policy("map")).is_empty());
    }
}
