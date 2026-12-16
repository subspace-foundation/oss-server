//! The last [`KEEP`] change sets of each arena, in `arenas/<name>/`
//! [`FILE_NAME`], each change with the owner value it replaced (`None`
//! when the owner had none: undo then removes the owner's value, so the
//! arena takes its template's again). Written whole to a temporary file,
//! then renamed.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "assistant.json";
pub const KEEP: usize = 10;

/// A write: (section, key, owner value or `None` to remove).
pub type Write = (String, String, Option<String>);

/// One setting a set changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub section: String,
    pub key: String,
    /// The owner value before (`None`: the owner had none).
    pub before: Option<String>,
    /// The owner value after (`None`: removed).
    pub after: Option<String>,
}

/// What a set was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Apply,
    Undo,
}

/// One change set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Set {
    pub id: String,
    pub at: u64,
    /// Who asked, in lower case.
    pub by: String,
    pub kind: Kind,
    pub changes: Vec<Change>,
    /// The id of the set that undid this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_by: Option<String>,
}

impl Set {
    /// The writes that undo it, and the settings left alone because they
    /// changed since: `now` reads the owner value of section:key now.
    pub fn undo_writes(
        &self,
        now: &dyn Fn(&str, &str) -> Option<String>,
    ) -> (Vec<Write>, Vec<String>) {
        let mut writes = Vec::new();
        let mut skipped = Vec::new();
        for c in &self.changes {
            // never overwrite a newer change
            if now(&c.section, &c.key) == c.after {
                writes.push((c.section.clone(), c.key.clone(), c.before.clone()));
            } else {
                skipped.push(format!("{}:{}", c.section, c.key));
            }
        }
        (writes, skipped)
    }
}

/// An arena's undo store.
#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(arena_dir: &Path) -> Store {
        Store {
            path: arena_dir.join(FILE_NAME),
        }
    }

    /// Every set kept, oldest first; a damaged file is none.
    pub fn all(&self) -> Vec<Set> {
        std::fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Adds `set`, keeping the newest [`KEEP`].
    pub fn add(&self, set: Set) -> std::io::Result<()> {
        let mut all = self.all();
        all.push(set);
        let drop = all.len().saturating_sub(KEEP);
        all.drain(..drop);
        self.save(&all)
    }

    /// The newest applied set not yet undone.
    pub fn newest_undoable(&self) -> Option<Set> {
        self.all()
            .into_iter()
            .rev()
            .find(|s| s.kind == Kind::Apply && s.undone_by.is_none())
    }

    /// Records that `undo` undid the set `id`, and keeps `undo`.
    pub fn mark_undone(&self, id: &str, undo: Set) -> std::io::Result<()> {
        let mut all = self.all();
        for s in all.iter_mut().filter(|s| s.id == id) {
            s.undone_by = Some(undo.id.clone());
        }
        all.push(undo);
        let drop = all.len().saturating_sub(KEEP);
        all.drain(..drop);
        self.save(&all)
    }

    fn save(&self, all: &[Set]) -> std::io::Result<()> {
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(all).map_err(std::io::Error::other)?;
        {
            let mut f = std::fs::File::create(&tmp)?;
            std::io::Write::write_all(&mut f, &bytes)?;
            f.sync_data()?;
        }
        std::fs::rename(&tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(id: &str, changes: Vec<Change>) -> Set {
        Set {
            id: id.into(),
            at: 0,
            by: "nova".into(),
            kind: Kind::Apply,
            changes,
            undone_by: None,
        }
    }

    fn ch(before: Option<&str>, after: Option<&str>) -> Change {
        Change {
            section: "Ship1".into(),
            key: "InitialSpeed".into(),
            before: before.map(str::to_owned),
            after: after.map(str::to_owned),
        }
    }

    #[test]
    fn undo_puts_back_the_owner_value_or_removes_it() {
        let s = set("a", vec![ch(None, Some("2500"))]);
        let (w, skipped) = s.undo_writes(&|_, _| Some("2500".into()));
        assert_eq!(
            w,
            [("Ship1".to_owned(), "InitialSpeed".to_owned(), None)],
            "no value before: removed"
        );
        assert!(skipped.is_empty());
        let s = set("b", vec![ch(Some("2000"), Some("2500"))]);
        assert_eq!(
            s.undo_writes(&|_, _| Some("2500".into())).0[0].2.as_deref(),
            Some("2000")
        );
    }

    #[test]
    fn undo_never_overwrites_a_newer_change() {
        let s = set("a", vec![ch(None, Some("2500"))]);
        let (w, skipped) = s.undo_writes(&|_, _| Some("3000".into()));
        assert!(w.is_empty());
        assert_eq!(skipped, ["Ship1:InitialSpeed"]);
        let (w, _) = s.undo_writes(&|_, _| None);
        assert!(w.is_empty(), "removed by hand since: left alone");
    }

    #[test]
    fn keeps_ten_and_marks_undone() {
        let dir = std::env::temp_dir().join(format!("assistant-undo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::new(&dir);
        for i in 0..12 {
            st.add(set(&i.to_string(), vec![ch(None, Some("1"))]))
                .expect("add");
        }
        assert_eq!(st.all().len(), KEEP);
        assert_eq!(st.all()[0].id, "2");
        let newest = st.newest_undoable().expect("newest");
        assert_eq!(newest.id, "11");
        let mut u = set("u", vec![ch(Some("1"), None)]);
        u.kind = Kind::Undo;
        st.mark_undone("11", u).expect("undone");
        assert_eq!(
            st.newest_undoable().map(|s| s.id),
            Some("10".into()),
            "an undo is never undone"
        );
        std::fs::write(dir.join(FILE_NAME), b"{torn").expect("write");
        assert!(st.all().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
