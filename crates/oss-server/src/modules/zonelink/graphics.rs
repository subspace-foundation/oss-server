//! `set_arena_feature_graphics`' pictures (zone-link 0.29.0): fetched and
//! checked before the op takes its turn, as for every owner feature op, so
//! no feature change ever waits on them.

use std::collections::BTreeMap;
use std::time::Duration;

use super::features::allowed;
use super::fetch::{Fetch, Limits};
use crate::modules::features::bundle::{GraphicsSlot, Problem};
use crate::modules::features::graphics::{self, PickRequest};
use crate::modules::pack_archive::{hex, sha256};

/// How long one picture's fetch may take.
pub const FETCH_TIME: Duration = Duration::from_secs(30);

/// One picture's fetch: 1 MiB, feature-bundle's limit for one file in
/// `graphics/`, within [`FETCH_TIME`].
pub const PICTURE: Limits = Limits {
    max_bytes: graphics::MAX_PICTURE as usize,
    timeout: FETCH_TIME,
};

/// Why a picture was refused, with the slot it is for, as the request
/// spelled it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickError {
    /// `source_denied`, `fetch_failed`, `hash_mismatch` or `invalid_file`.
    pub code: &'static str,
    /// `fetching` or `checking`.
    pub stage: &'static str,
    pub slot: String,
    pub message: String,
    /// For `invalid_file`: the feature-bundle problem.
    pub check: Option<Box<Problem>>,
}

impl PickError {
    fn fetching(code: &'static str, slot: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            stage: "fetching",
            slot: slot.to_owned(),
            message: message.into(),
            check: None,
        }
    }
}

/// The checks of one fetched picture's bytes against its pick: at most
/// 1 MiB (`fetch_failed`), then its size and SHA-256 (`hash_mismatch`).
fn matches(slot: &str, pick: &PickRequest, data: &[u8]) -> Result<(), PickError> {
    if data.len() as u64 > graphics::MAX_PICTURE {
        return Err(PickError::fetching(
            "fetch_failed",
            slot,
            "The picture is larger than 1 MiB.",
        ));
    }
    if data.len() as u64 != pick.size || hex(&sha256(data)) != pick.sha256 {
        return Err(PickError::fetching(
            "hash_mismatch",
            slot,
            "The picture is not the one the request names.",
        ));
    }
    Ok(())
}

/// Fetches each pick's picture, in byte order of the slot ids, one after
/// another (`fetching`), then checks each, in the same order, as
/// feature-bundle's step 16 checks a stock picture (`checking`,
/// `invalid_file`). A pick of `None` fetches nothing. `slots` are the
/// installed bundle's; every key names one of them, since the op's step 2
/// came first, and a key that does not is passed over. Gives the checked
/// bytes by slot id: exactly the bytes the zone keeps and builds from.
pub async fn fetch_picks(
    fetcher: &dyn Fetch,
    sources: &[String],
    slots: &[GraphicsSlot],
    picks: &BTreeMap<String, Option<PickRequest>>,
) -> Result<BTreeMap<String, Vec<u8>>, PickError> {
    let mut got = BTreeMap::new();
    for (slot, pick) in picks {
        let Some(pick) = pick else { continue };
        if !allowed(&pick.url, sources) {
            return Err(PickError::fetching(
                "source_denied",
                slot,
                format!(
                    "{} is not from a source this zone fetches from ([Arenas] Sources).",
                    pick.url
                ),
            ));
        }
        let data = fetcher
            .fetch_limited(pick.url.clone(), sources.to_vec(), PICTURE)
            .await
            .map_err(|e| PickError::fetching(e.code, slot, e.message))?;
        matches(slot, pick, &data)?;
        got.insert(slot.clone(), data);
    }
    check_picks(slots, picks, &got)?;
    Ok(got)
}

/// `checking`: each fetched picture, in byte order of the slot ids, against
/// the slot it is for in `slots`. Asked again at `installing`, against the
/// bundle installed then, so a slot narrowed or changed in kind meanwhile
/// never takes a picture that no longer fits it.
pub fn check_picks(
    slots: &[GraphicsSlot],
    picks: &BTreeMap<String, Option<PickRequest>>,
    got: &BTreeMap<String, Vec<u8>>,
) -> Result<(), PickError> {
    for (id, pick) in picks {
        let (Some(pick), Some(data)) = (pick, got.get(id)) else {
            continue;
        };
        let Some(slot) = slots.iter().find(|s| &s.id == id) else {
            continue;
        };
        graphics::check_pick(slot, pick.kind, data).map_err(|p| PickError {
            code: "invalid_file",
            stage: "checking",
            slot: id.clone(),
            message: format!("The picture for {id} fails its checks: {}", p.message),
            check: Some(Box::new(p)),
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::features::graphics::Kind;
    use crate::modules::zonelink::fetch::{FetchError, Fetching};
    use std::sync::Mutex;

    /// Serves fixed bytes by url, and remembers what it was asked for.
    struct Net {
        files: BTreeMap<String, Vec<u8>>,
        asked: Mutex<Vec<String>>,
    }

    impl Fetch for Net {
        fn fetch(&self, url: String, _sources: Vec<String>) -> Fetching {
            if let Ok(mut a) = self.asked.lock() {
                a.push(url.clone());
            }
            let r = self.files.get(&url).cloned().ok_or(FetchError {
                code: "fetch_failed",
                message: "no answer".into(),
            });
            Box::pin(async move { r })
        }
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        v.extend_from_slice(b"IHDR");
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v
    }

    fn slot(id: &str) -> GraphicsSlot {
        GraphicsSlot {
            id: id.into(),
            label: id.into(),
            hint: None,
            sheet: None,
            object: Some(7000),
            max_width: Some(96),
            max_height: Some(96),
            stock: None,
        }
    }

    const SOURCE: &str = "https://pictures.example";

    fn req(name: &str, data: &[u8]) -> PickRequest {
        PickRequest {
            url: format!("{SOURCE}/{name}"),
            sha256: hex(&sha256(data)),
            size: data.len() as u64,
            kind: Kind::Png,
        }
    }

    fn net(files: &[(&str, Vec<u8>)]) -> Net {
        Net {
            files: files
                .iter()
                .map(|(n, d)| (format!("{SOURCE}/{n}"), d.clone()))
                .collect(),
            asked: Mutex::new(Vec::new()),
        }
    }

    fn run<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(f)
    }

    #[test]
    fn pictures_are_fetched_in_key_order_then_checked() {
        let (a, b) = (png(64, 48), png(10, 10));
        let n = net(&[("a.png", a.clone()), ("b.png", b.clone())]);
        let slots = [slot("alpha"), slot("beta"), slot("gamma")];
        let picks: BTreeMap<String, Option<PickRequest>> = [
            ("beta".to_string(), Some(req("b.png", &b))),
            ("alpha".to_string(), Some(req("a.png", &a))),
            ("gamma".to_string(), None),
        ]
        .into();
        let got = run(fetch_picks(&n, &[SOURCE.into()], &slots, &picks)).expect("fetched");
        assert_eq!(got["alpha"], a);
        assert_eq!(got["beta"], b);
        assert!(!got.contains_key("gamma"));
        let asked = n.asked.lock().map(|a| a.clone()).unwrap_or_default();
        assert_eq!(
            asked,
            [format!("{SOURCE}/a.png"), format!("{SOURCE}/b.png")]
        );
    }

    #[test]
    fn fetch_errors_name_the_slot_and_stop_there() {
        let a = png(64, 48);
        let slots = [slot("alpha"), slot("beta")];
        let sources = [SOURCE.to_string()];
        // not on the sources: nothing fetched
        let mut far = req("a.png", &a);
        far.url = "https://elsewhere.example/a.png".into();
        let n = net(&[("a.png", a.clone())]);
        let picks = [("beta".to_string(), Some(far))].into();
        let e = run(fetch_picks(&n, &sources, &slots, &picks)).expect_err("denied");
        assert_eq!(
            (e.code, e.stage, e.slot.as_str()),
            ("source_denied", "fetching", "beta")
        );
        assert!(n.asked.lock().map(|a| a.is_empty()).unwrap_or(false));
        // no answer
        let picks = [("alpha".to_string(), Some(req("gone.png", &a)))].into();
        let e = run(fetch_picks(&n, &sources, &slots, &picks)).expect_err("failed");
        assert_eq!((e.code, e.slot.as_str()), ("fetch_failed", "alpha"));
        // other bytes, and a size that is not the request's
        let mut wrong = req("a.png", &a);
        wrong.sha256 = "00".repeat(32);
        let picks = [("alpha".to_string(), Some(wrong))].into();
        let e = run(fetch_picks(&n, &sources, &slots, &picks)).expect_err("hash");
        assert_eq!(e.code, "hash_mismatch");
        let mut wrong = req("a.png", &a);
        wrong.size += 1;
        let picks = [("alpha".to_string(), Some(wrong))].into();
        let e = run(fetch_picks(&n, &sources, &slots, &picks)).expect_err("size");
        assert_eq!(e.code, "hash_mismatch");
    }

    #[test]
    fn a_picture_that_does_not_fit_is_invalid_at_checking() {
        let (good, wide) = (png(64, 48), png(97, 10));
        let n = net(&[("good.png", good.clone()), ("wide.png", wide.clone())]);
        let slots = [slot("alpha"), slot("beta")];
        let picks = [
            ("alpha".to_string(), Some(req("good.png", &good))),
            ("beta".to_string(), Some(req("wide.png", &wide))),
        ]
        .into();
        let e = run(fetch_picks(&n, &[SOURCE.into()], &slots, &picks)).expect_err("too wide");
        assert_eq!(
            (e.code, e.stage, e.slot.as_str()),
            ("invalid_file", "checking", "beta")
        );
        let check = e.check.expect("check");
        assert_eq!(check.code, "graphics_size");
        assert_eq!(check.at.as_deref(), Some("graphics/beta.png"));
        // every picture is fetched before any is checked
        assert_eq!(n.asked.lock().map(|a| a.len()).unwrap_or(0), 2);
    }

    #[test]
    fn a_slot_narrowed_since_checking_refuses_the_picture_again() {
        let p = png(80, 80);
        let picks: BTreeMap<String, Option<PickRequest>> =
            [("alpha".to_string(), Some(req("p.png", &p)))].into();
        let got: BTreeMap<String, Vec<u8>> = [("alpha".to_string(), p)].into();
        assert!(check_picks(&[slot("alpha")], &picks, &got).is_ok());
        let mut narrow = slot("alpha");
        narrow.max_width = Some(64);
        narrow.max_height = Some(64);
        let e = check_picks(&[narrow], &picks, &got).expect_err("narrowed");
        assert_eq!(e.code, "invalid_file");
    }
}
