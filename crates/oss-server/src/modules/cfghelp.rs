//! `cfghelp`: ASSS's descriptions of its config settings (ASSS
//! `core/cfghelp.c`, interface `cfghelp-2`).
//!
//! The data, `cfghelp/settings.tsv`, is what ASSS's
//! `scripts/extract-cfg-docs.py` takes from the `cfghelp:` comments in ASSS's
//! sources, made by this repository's port of it,
//! `tools/extract-cfg-docs.py`. It is ASSS's text (GPL-2.0-or-later), so
//! settings of modules oss-server doesn't have are described too, with the
//! module they need. One line per key: section, key, location, type, range,
//! module, default, help text, tab-separated, sorted as ASSS sorts them.
//!
//! The `Npc` and `Banners` rows are this repository's own, kept in
//! the same form; regenerating the file from ASSS must keep them. So must
//! the `Soccer:Mode` row's help, amended to say the setting is written as
//! a number (oss-server#572): ASSS's text names `$GOAL_*` macros, which
//! neither ASSS 1.4.4's config nor this one expands, so a client reads such
//! a value as 0. A unit test fails if a regeneration drops it.
//!
//! `?help section:key` (in playercmd) reads it through [`CfgHelp`].

use std::sync::{Arc, OnceLock};

use crate::module::{Module, ModuleError};
use crate::registry::{Owner, Scope};
use crate::zone::Zone;

const DATA: &str = include_str!("cfghelp/settings.tsv");

/// One documented setting (ASSS `struct key_help`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyHelp {
    /// The key's name.
    pub name: &'static str,
    /// `Arena`, `Global` or `File: <name>`.
    pub loc: &'static str,
    /// `Integer`, `Boolean`, `String`, `Enumerated` or `Other`.
    pub ty: &'static str,
    /// The allowed range, if given.
    pub range: Option<&'static str>,
    /// The module the setting needs, if given.
    pub module: Option<&'static str>,
    /// The default, if given.
    pub default: Option<&'static str>,
    /// What it does.
    pub help: &'static str,
}

/// One section's settings (ASSS `struct section_help`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionHelp {
    /// The section's name.
    pub name: &'static str,
    /// Its keys, sorted without regard to case.
    pub keys: Vec<KeyHelp>,
    /// The key names joined with ", " (ASSS `all_key_names`).
    pub all_key_names: String,
}

/// ASSS's config setting descriptions (ASSS `Icfghelp`).
pub trait CfgHelp: Send + Sync {
    /// Every section, sorted without regard to case.
    fn sections(&self) -> &'static [SectionHelp];
    /// The section names joined with ", " (ASSS `all_section_names`).
    fn all_section_names(&self) -> &'static str;
    /// ASSS `find_sec`: the section, ignoring case.
    fn find_section(&self, name: &str) -> Option<&'static SectionHelp> {
        self.sections()
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
    }
    /// ASSS `find_key`: the key in `section`, ignoring case.
    fn find_key(&self, section: &'static SectionHelp, key: &str) -> Option<&'static KeyHelp> {
        section
            .keys
            .iter()
            .find(|k| k.name.eq_ignore_ascii_case(key))
    }
}

struct Data {
    sections: Vec<SectionHelp>,
    all_section_names: String,
}

fn opt(s: &'static str) -> Option<&'static str> {
    (!s.is_empty()).then_some(s)
}

fn data() -> &'static Data {
    static DATA_CELL: OnceLock<Data> = OnceLock::new();
    DATA_CELL.get_or_init(|| {
        let mut sections: Vec<SectionHelp> = Vec::new();
        for line in DATA.lines().filter(|l| !l.is_empty()) {
            let f: Vec<&'static str> = line.split('\t').collect();
            assert_eq!(f.len(), 8, "cfghelp data line: {line}");
            let key = KeyHelp {
                name: f[1],
                loc: f[2],
                ty: f[3],
                range: opt(f[4]),
                module: opt(f[5]),
                default: opt(f[6]),
                help: f[7],
            };
            match sections.last_mut() {
                Some(s) if s.name == f[0] => s.keys.push(key),
                _ => sections.push(SectionHelp {
                    name: f[0],
                    keys: vec![key],
                    all_key_names: String::new(),
                }),
            }
        }
        for s in &mut sections {
            s.all_key_names = s.keys.iter().map(|k| k.name).collect::<Vec<_>>().join(", ");
        }
        let all_section_names = sections
            .iter()
            .map(|s| s.name)
            .collect::<Vec<_>>()
            .join(", ");
        Data {
            sections,
            all_section_names,
        }
    })
}

struct CfgHelpImpl;

impl CfgHelp for CfgHelpImpl {
    fn sections(&self) -> &'static [SectionHelp] {
        &data().sections
    }
    fn all_section_names(&self) -> &'static str {
        &data().all_section_names
    }
}

/// The `cfghelp` module.
pub struct CfgHelpModule;

impl Module for CfgHelpModule {
    fn load(&self, zone: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        zone.reg
            .provide::<dyn CfgHelp>(me, Scope::Global, Arc::new(CfgHelpImpl));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_data_parses() {
        let d = data();
        // ASSS's 500 keys in 47 sections, the npc module's 12 in `Npc`, pack rewards'
        // PackStatItems in a new `Items` section (#302), 9 `Banners` settings (#308),
        // the RPG layer's 3 in a new `Rpg` section (#301), `Npc:QuestQueue`
        // and `Rpg:EntryFlag` (#457), and `Grants:ScriptKinds` in a new
        // `Grants` section (#309).
        assert_eq!(d.sections.iter().map(|s| s.keys.len()).sum::<usize>(), 527);
        assert_eq!(d.sections.len(), 52);
        let npc = CfgHelpImpl.find_section("npc").expect("Npc");
        let k = CfgHelpImpl.find_key(npc, "maxperarena").expect("key");
        assert_eq!(
            (k.loc, k.range, k.module, k.default),
            ("Arena", Some("1-64"), Some("npc"), Some("24"))
        );
        assert!(d.all_section_names.starts_with("All, Arenas, Billing, "));
        let s = CfgHelpImpl.find_section("bullet").expect("Bullet");
        assert_eq!(s.name, "Bullet");
        let k = CfgHelpImpl.find_key(s, "bulletdamagelevel").expect("key");
        assert_eq!(
            *k,
            KeyHelp {
                name: "BulletDamageLevel",
                loc: "Arena",
                ty: "Integer",
                range: None,
                module: None,
                default: None,
                help: "Maximum amount of damage that a L1 bullet will cause",
            }
        );
    }

    #[test]
    fn soccer_mode_says_to_write_a_number() {
        // oss-server#572: the amended row, which a regeneration from ASSS's
        // text would drop
        let s = CfgHelpImpl.find_section("soccer").expect("Soccer");
        let k = CfgHelpImpl.find_key(s, "mode").expect("Mode");
        assert!(
            k.help
                .starts_with("Goal configuration, written as a number: 0 all goals"),
            "{}",
            k.help
        );
        assert!(k.help.contains("Clients read a name as 0"), "{}", k.help);
    }
}
