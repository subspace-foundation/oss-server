//! The link's lasting state: zone id, secret and bindings, in a file only the
//! server's user can read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What a linked zone remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    /// The site's URL this link belongs to.
    pub site: String,
    /// The zone's id at the site.
    pub zone_id: String,
    /// The zone secret, 64 hex digits.
    pub secret: String,
    /// Binding id → player name.
    #[serde(default)]
    pub bindings: BTreeMap<String, String>,
}

/// Where [`Stored`] lives; `None` keeps it in memory only (tests).
#[derive(Debug, Clone)]
pub struct StateFile(pub Option<PathBuf>);

impl StateFile {
    /// Reads the state; a missing or unreadable file is "not linked".
    pub fn load(&self) -> Option<Stored> {
        let p = self.0.as_ref()?;
        let text = std::fs::read_to_string(p).ok()?;
        match serde_json::from_str::<Stored>(&text) {
            Ok(s)
                if super::proto::is_identifier(&s.zone_id)
                    && super::proto::unhex32(&s.secret).is_some() =>
            {
                Some(s)
            }
            _ => {
                tracing::error!(target: "zonelink", file = %p.display(), "the link's state file is damaged; the zone is not linked");
                None
            }
        }
    }

    /// Writes the state atomically, readable only by this user.
    pub fn save(&self, s: &Stored) -> std::io::Result<()> {
        let Some(p) = &self.0 else { return Ok(()) };
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = p.with_extension("tmp");
        write_private(&tmp, serde_json::to_string_pretty(s)?.as_bytes())?;
        std::fs::rename(&tmp, p)
    }

    /// Forgets the link.
    pub fn delete(&self) {
        if let Some(p) = &self.0
            && let Err(e) = std::fs::remove_file(p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::error!(target: "zonelink", file = %p.display(), "can't delete the link's state file: {e}");
        }
    }
}

fn write_private(p: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_private() {
        let dir = std::env::temp_dir().join(format!("zonelink-store-{}", std::process::id()));
        let f = StateFile(Some(dir.join("data/zonelink.json")));
        assert_eq!(f.load(), None);
        let s = Stored {
            site: "wss://site.example/link/v1".into(),
            zone_id: "z_1".into(),
            secret: "ab".repeat(32),
            bindings: [("b_1".to_owned(), "Pilot One".to_owned())].into(),
        };
        f.save(&s).expect("save");
        assert_eq!(f.load(), Some(s));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("data/zonelink.json"))
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        f.delete();
        assert_eq!(f.load(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_file_is_not_linked() {
        let dir = std::env::temp_dir().join(format!("zonelink-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let p = dir.join("zonelink.json");
        std::fs::write(&p, r#"{"site":"x","zone_id":"z/1","secret":"00"}"#).expect("write");
        assert_eq!(StateFile(Some(p)).load(), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
