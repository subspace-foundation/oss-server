//! Feature graphics (zone-link 0.29.0, with the graphics file check of
//! 0.45.0 and 0.46.0): the pictures a feature wears in an arena, and the
//! level file the zone builds from them there, the arena's **graphics
//! file**.
//!
//! A feature whose bundle declares graphics slots (feature-bundle 0.12.0)
//! wears, for each slot in each arena it runs in, the arena's pick, else the
//! slot's stock picture, else nothing. This module holds what that comes to
//! without touching the store: the file's name, which pictures a file holds
//! once clashes with the arena's other features are left out, the size
//! limits, the file itself, and which picks an update keeps. The config
//! transactions of the feature ops decide when a file is built, rebuilt or
//! removed, and write it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;

use oss_formats::lvz::{ImageDef, Lvz, ObjectData, ObjectSection, Section};
use oss_proto::objects::{layer, mode};
use serde::{Deserialize, Serialize};

use super::bundle::{GraphicsSlot, Problem, check_slot_picture};
use crate::modules::pack_archive::{hex, sha256};

/// What every graphics file's name begins with. Names beginning so are the
/// zone's: an owner may not add a level file with one.
pub const PREFIX: &str = "zlgfx-";

/// Largest picture a pick may name: 1 MiB, feature-bundle's limit for one
/// file in `graphics/`.
pub const MAX_PICTURE: u64 = 1_048_576;

/// Most picks one `set_arena_feature_graphics` may name.
pub const MAX_PICKS: usize = 16;

/// Most bytes of pictures one graphics file may hold: 7 MiB. A file whose
/// pictures add up to at most this always passes the graphics file check;
/// the rest of [`MAX_FILE`] is room for its headers, its map objects and its
/// zlib framing.
pub const MAX_PICTURES: u64 = 7 * 1024 * 1024;

/// Longest graphics file the zone builds, serves or sends: 8 MiB.
pub const MAX_FILE: usize = 8 * 1024 * 1024;

/// The time every section of a graphics file is stamped with. A section
/// with a time of 0 and no name holds object definitions, so pictures get a
/// time other than 0; it is fixed so that the same pictures always build
/// the same bytes.
const FILE_TIME: u32 = 1;

/// The name of `feature_id`'s graphics file in every arena: `zlgfx-`, the
/// first 16 hex digits of the SHA-256 of the id in lower case, and `.lvz`.
pub fn file_name(feature_id: &str) -> String {
    format!("{PREFIX}{}.lvz", stem(feature_id))
}

/// The 16 hex digits that name a feature's graphics file and prefix its
/// object pictures.
fn stem(feature_id: &str) -> String {
    let mut h = hex(&sha256(feature_id.to_ascii_lowercase().as_bytes()));
    h.truncate(16);
    h
}

/// Whether `name` is one of the zone's graphics file names, as level file
/// names are compared: without regard to case.
pub fn is_reserved(name: &str) -> bool {
    name.len() >= PREFIX.len()
        && name.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
}

/// A picture's file type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Png,
    Bmp,
}

impl Kind {
    /// `"png"` or `"bmp"`, as a pick and a file name spell it.
    pub fn ext(self) -> &'static str {
        match self {
            Kind::Png => "png",
            Kind::Bmp => "bmp",
        }
    }

    /// The type a pick's `type` names.
    pub fn of(t: &str) -> Option<Self> {
        match t {
            "png" => Some(Kind::Png),
            "bmp" => Some(Kind::Bmp),
            _ => None,
        }
    }

    /// The type of a bundle's stock picture, by its path's ending.
    pub fn of_path(path: &str) -> Option<Self> {
        Self::of(path.rsplit_once('.')?.1)
    }
}

/// An arena's pick for one slot, as the zone keeps it and an owner feature
/// entry shows it: `{"sha256", "size", "type"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    pub sha256: String,
    pub size: u64,
    #[serde(rename = "type")]
    pub kind: Kind,
}

/// A pick as `set_arena_feature_graphics` names it, before its picture is
/// fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickRequest {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub kind: Kind,
}

impl PickRequest {
    /// The pick this request makes once its picture is fetched and checked.
    pub fn pick(&self) -> Pick {
        Pick {
            sha256: self.sha256.clone(),
            size: self.size,
            kind: self.kind,
        }
    }
}

/// The file a pick's picture is checked as: `graphics/<slot id>.<type>`.
pub fn pick_path(slot_id: &str, kind: Kind) -> String {
    format!("graphics/{slot_id}.{}", kind.ext())
}

/// Checks a fetched picture for `slot` as feature-bundle's step 16 checks a
/// stock picture, read as [`pick_path`]: its header, then whether it fits.
pub fn check_pick(slot: &GraphicsSlot, kind: Kind, data: &[u8]) -> Result<(), Problem> {
    check_slot_picture(slot, &pick_path(&slot.id, kind), data)
}

/// Where the zone keeps the picture of a pick under `root`, by its SHA-256
/// and type, so that two arenas picking the same picture share one copy.
pub fn picture_path(root: &std::path::Path, pick: &Pick) -> std::path::PathBuf {
    root.join(format!("{}.{}", pick.sha256, pick.kind.ext()))
}

/// What two features' slots both declare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clashing {
    /// The same object number.
    Object(u16),
    /// A slot for the same stock sheet.
    Sheet(String),
}

/// A slot that clashes with another feature running in the arena.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clash {
    /// The slot's id.
    pub slot: String,
    /// What both declare.
    pub what: Clashing,
    /// The other feature's id.
    pub with: String,
}

/// Another feature running in the arena, with its graphics slots.
#[derive(Debug, Clone, Copy)]
pub struct Running<'a> {
    pub id: &'a str,
    pub slots: &'a [GraphicsSlot],
}

/// What `a` and `b` both declare, if anything.
fn clashing(a: &GraphicsSlot, b: &GraphicsSlot) -> Option<Clashing> {
    match (a.object, b.object, &a.sheet, &b.sheet) {
        (Some(x), Some(y), _, _) if x == y => Some(Clashing::Object(x)),
        (_, _, Some(x), Some(y)) if x == y => Some(Clashing::Sheet(x.clone())),
        _ => None,
    }
}

/// The clash of `slot` with the other features running in the arena: with
/// the first in byte order of their ids that declares its object number or
/// its sheet. `others` leaves out the slot's own feature.
pub fn slot_clash(slot: &GraphicsSlot, others: &[Running<'_>]) -> Option<Clash> {
    let mut by_id: Vec<&Running<'_>> = others.iter().collect();
    by_id.sort_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));
    by_id.iter().find_map(|o| {
        o.slots.iter().find_map(|s| {
            clashing(slot, s).map(|what| Clash {
                slot: slot.id.clone(),
                what,
                with: o.id.to_owned(),
            })
        })
    })
}

/// The first slot, in slot order, of a feature about to run in the arena
/// that clashes with the features already running there:
/// `install_arena_feature`'s `slot_clash`.
pub fn first_clash(slots: &[GraphicsSlot], others: &[Running<'_>]) -> Option<Clash> {
    slots.iter().find_map(|s| slot_clash(s, others))
}

/// The slots of a feature that the zone leaves out of its graphics file in
/// the arena: those that clash with another feature running there. A clash
/// only a sysop's ops can make leaves the object, or the sheet, out of both
/// features' files until one of them goes.
pub fn left_out(slots: &[GraphicsSlot], others: &[Running<'_>]) -> BTreeSet<String> {
    slots
        .iter()
        .filter(|s| slot_clash(s, others).is_some())
        .map(|s| s.id.clone())
        .collect()
}

/// How many bytes of a level file's name a client knows it by: the name
/// field of the arena's entry listing (core `0x29`). This zone writes all 16
/// bytes of a longer name there, with no NUL, so a graphics file is known by
/// `zlgfx-` and the first 10 hex digits of its name.
pub const ENTRY_NAME: usize = 16;

/// The other feature running in the arena, first in byte order of the ids,
/// that declares graphics slots and whose graphics file the arena's entry
/// listing could not tell from `feature_id`'s (zone-link 0.47.0): their
/// names share their first [`ENTRY_NAME`] bytes. An owner's install or pick
/// is then `name_taken`; a feature a sysop's op puts there gets no graphics
/// file in that arena.
pub fn entry_name_clash<'a>(feature_id: &str, others: &[Running<'a>]) -> Option<&'a str> {
    let mine = file_name(feature_id);
    let known = &mine.as_bytes()[..ENTRY_NAME];
    let mut by_id: Vec<&Running<'a>> = others
        .iter()
        .filter(|o| !o.slots.is_empty() && !o.id.eq_ignore_ascii_case(feature_id))
        .collect();
    by_id.sort_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));
    by_id
        .into_iter()
        .find(|o| &file_name(o.id).as_bytes()[..ENTRY_NAME] == known)
        .map(|o| o.id)
}

/// Where a picture a graphics file holds comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source<'a> {
    /// The arena's pick.
    Pick(&'a Pick),
    /// The slot's stock picture, a path in the bundle.
    Stock(&'a str),
}

impl Source<'_> {
    /// The picture's type.
    pub fn kind(&self) -> Option<Kind> {
        match self {
            Source::Pick(p) => Some(p.kind),
            Source::Stock(path) => Kind::of_path(path),
        }
    }
}

/// The pictures a feature's graphics file in an arena holds, in slot order:
/// for each slot not left out, its pick there, else its stock picture. A
/// slot with neither adds nothing. Empty means the feature has no file there.
pub fn wearing<'a>(
    slots: &'a [GraphicsSlot],
    picks: &'a BTreeMap<String, Pick>,
    left_out: &BTreeSet<String>,
) -> Vec<(&'a GraphicsSlot, Source<'a>)> {
    slots
        .iter()
        .filter(|s| !left_out.contains(&s.id))
        .filter_map(|s| {
            let source = match picks.get(&s.id) {
                Some(p) => Source::Pick(p),
                None => Source::Stock(s.stock.as_deref()?),
            };
            Some((s, source))
        })
        .collect()
}

/// What the pictures of a file add up to: a pick by its size, a stock
/// picture by what `stock_size` gives for its path.
pub fn total(wearing: &[(&GraphicsSlot, Source<'_>)], stock_size: impl Fn(&str) -> u64) -> u64 {
    wearing
        .iter()
        .map(|(_, s)| match s {
            Source::Pick(p) => p.size,
            Source::Stock(path) => stock_size(path),
        })
        .fold(0u64, u64::saturating_add)
}

/// Whether a file whose pictures add up to `total` bytes may be built.
pub fn within_limit(total: u64) -> bool {
    total <= MAX_PICTURES
}

/// The graphics file check: the level file check, and at most 8 MiB.
pub fn check_file(file: &[u8]) -> bool {
    file.len() <= MAX_FILE && crate::modules::zonelink::writes::check_lvz(file)
}

/// One picture to build into a file: its slot, type and bytes.
#[derive(Debug, Clone, Copy)]
pub struct Picture<'a> {
    pub slot: &'a GraphicsSlot,
    pub kind: Kind,
    pub data: &'a [u8],
}

/// A section holding `data` as one zlib stream, as the level file check
/// requires of every section. A stream exactly as long as `data` would read
/// as stored bytes, so a lower level is tried until the lengths differ (at
/// level 0 the stream is always longer).
fn zlib_section(name: &[u8], data: &[u8]) -> Section {
    let stored = (0..=9u32)
        .rev()
        .map(|level| {
            let mut e =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(level));
            // writing to a Vec cannot fail
            let _ = e.write_all(data);
            e.finish().unwrap_or_default()
        })
        .find(|z| !z.is_empty() && z.len() != data.len())
        .unwrap_or_default();
    Section {
        name: name.to_vec(),
        file_time: FILE_TIME,
        decompressed_size: data.len() as u32,
        stored,
    }
}

/// Builds the graphics file of `feature_id` from `pictures`, in slot order.
///
/// A `sheet` slot's picture is a section named `<sheet>.<type>`, which
/// clients read as that stock sheet's replacement. An `object` slot's
/// picture is a section named `zlgfx-<16 hex digits>-<slot id>.<type>`, a
/// name no stock sheet has and no other feature's file uses, and one map
/// object with the slot's number showing it, server-controlled so that it
/// stays hidden until the module shows it. `None` when there are no
/// pictures, or the result fails [`check_file`]; a file whose pictures add
/// up to at most [`MAX_PICTURES`] never does.
pub fn build(feature_id: &str, pictures: &[Picture<'_>]) -> Option<Vec<u8>> {
    if pictures.is_empty() {
        return None;
    }
    let stem = stem(feature_id);
    let mut sections = Vec::new();
    let mut objects = ObjectSection {
        version: oss_formats::lvz::CLV2,
        objects: Vec::new(),
        images: Vec::new(),
    };
    for p in pictures {
        let ext = p.kind.ext();
        match (&p.slot.sheet, p.slot.object) {
            (Some(sheet), _) => {
                sections.push(zlib_section(format!("{sheet}.{ext}").as_bytes(), p.data));
            }
            (None, Some(number)) => {
                let name = format!("{PREFIX}{stem}-{}.{ext}", p.slot.id);
                let image = u8::try_from(objects.images.len()).ok()?;
                objects.images.push(ImageDef {
                    x_count: 1,
                    y_count: 1,
                    animation_time: 0,
                    name: name.clone().into_bytes(),
                });
                let mut o = ObjectData::map(number, 0, 0);
                o.image = image;
                o.layer = layer::AFTER_TILES;
                o.time_mode = u16::from(mode::SERVER_CONTROLLED) << 12;
                objects.objects.push(o);
                sections.push(zlib_section(name.as_bytes(), p.data));
            }
            (None, None) => {}
        }
    }
    if !objects.objects.is_empty() {
        let mut s = zlib_section(&[], &objects.to_bytes());
        s.file_time = 0;
        sections.push(s);
    }
    let file = Lvz { sections }.to_bytes();
    check_file(&file).then_some(file)
}

/// The picks an update keeps: each for a slot of the new version with the
/// same id and kind (a sheet slot for a sheet slot, an object slot for an
/// object slot) that its picture still fits, as `fits` says. The others are
/// dropped.
pub fn kept(
    new_slots: &[GraphicsSlot],
    picks: &BTreeMap<String, Pick>,
    old_slots: &[GraphicsSlot],
    fits: impl Fn(&GraphicsSlot, &Pick) -> bool,
) -> BTreeMap<String, Pick> {
    picks
        .iter()
        .filter(|(id, pick)| {
            let old = old_slots.iter().find(|s| &&s.id == id);
            let new = new_slots.iter().find(|s| &&s.id == id);
            match (old, new) {
                (Some(o), Some(n)) => o.sheet.is_some() == n.sheet.is_some() && fits(n, pick),
                _ => false,
            }
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// An owner feature entry's `graphics`: for each slot, in slot order, the
/// arena's pick, or `null` where the slot wears its stock picture or none.
pub fn entry(slots: &[GraphicsSlot], picks: &BTreeMap<String, Pick>) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for s in slots {
        let v = picks
            .get(&s.id)
            .and_then(|p| serde_json::to_value(p).ok())
            .unwrap_or(serde_json::Value::Null);
        m.insert(s.id.clone(), v);
    }
    serde_json::Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(id: &str, number: u16) -> GraphicsSlot {
        GraphicsSlot {
            id: id.into(),
            label: id.into(),
            hint: None,
            sheet: None,
            object: Some(number),
            max_width: Some(96),
            max_height: Some(96),
            stock: None,
        }
    }

    fn sheet(id: &str, sheet: &str) -> GraphicsSlot {
        GraphicsSlot {
            id: id.into(),
            label: id.into(),
            hint: None,
            sheet: Some(sheet.into()),
            object: None,
            max_width: None,
            max_height: None,
            stock: Some(format!("graphics/{id}.png")),
        }
    }

    fn pick(size: u64) -> Pick {
        Pick {
            sha256: "ab".repeat(32),
            size,
            kind: Kind::Png,
        }
    }

    /// A PNG header saying `w` by `h`, followed by `extra` bytes.
    fn png(w: u32, h: u32, extra: usize) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        v.extend_from_slice(b"IHDR");
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.extend(std::iter::repeat_n(7u8, extra));
        v
    }

    #[test]
    fn the_file_name_is_the_ids_hash() {
        // the hash of the id in lower case, so the name ignores its case
        let n = file_name("example.beacon-hunt");
        assert_eq!(n, file_name("Example.Beacon-Hunt"));
        assert!(n.starts_with("zlgfx-") && n.ends_with(".lvz"));
        assert_eq!(n.len(), "zlgfx-".len() + 16 + ".lvz".len());
        // the graphics.json vectors' name for this id
        assert_eq!(n, "zlgfx-072afd8ae1dc0cbb.lvz");
    }

    #[test]
    fn graphics_files_the_entry_listing_cannot_tell_apart_clash() {
        // two invented ids whose names share zlgfx- and 10 hex digits
        let (a, b) = ("example.mode-73600", "example.mode-655072");
        assert_eq!(file_name(a)[..ENTRY_NAME], file_name(b)[..ENTRY_NAME]);
        assert_ne!(file_name(a), file_name(b));
        let slots = [object("x", 1)];
        let others = [
            Running {
                id: "example.other",
                slots: &slots,
            },
            Running {
                id: b,
                slots: &slots,
            },
        ];
        assert_eq!(entry_name_clash(a, &others), Some(b));
        // a feature without slots has no graphics file to clash with
        let bare = [Running { id: b, slots: &[] }];
        assert_eq!(entry_name_clash(a, &bare), None);
        // nor does the feature itself, nor one whose name differs early
        let me = [Running {
            id: a,
            slots: &slots,
        }];
        assert_eq!(entry_name_clash(a, &me), None);
        assert_eq!(entry_name_clash("example.beacon-hunt", &others), None);
    }

    #[test]
    fn reserved_names_ignore_case() {
        assert!(is_reserved("zlgfx-anything.lvz"));
        assert!(is_reserved("ZLGFX-x.lvz"));
        assert!(!is_reserved("zlgf.lvz"));
        assert!(!is_reserved("duel.lvz"));
    }

    #[test]
    fn a_clash_names_the_first_other_feature_by_id() {
        let mine = [object("beacon", 7000), sheet("flag", "flag")];
        let b = [object("baton", 7000)];
        let a = [sheet("banner", "flag"), object("lamp", 7000)];
        let others = [
            Running {
                id: "example.zeta",
                slots: &b,
            },
            Running {
                id: "example.alpha",
                slots: &a,
            },
        ];
        let c = slot_clash(&mine[0], &others).expect("clash");
        assert_eq!(c.with, "example.alpha");
        assert_eq!(c.what, Clashing::Object(7000));
        let c = slot_clash(&mine[1], &others).expect("clash");
        assert_eq!(c.what, Clashing::Sheet("flag".into()));
        assert_eq!(
            first_clash(&mine, &others).map(|c| c.slot),
            Some("beacon".into())
        );
        assert_eq!(
            left_out(&mine, &others),
            ["beacon".to_string(), "flag".to_string()].into()
        );
        assert!(slot_clash(&object("other", 7001), &others).is_none());
    }

    #[test]
    fn a_file_wears_picks_then_stock_without_what_is_left_out() {
        let slots = [sheet("flag", "flag"), object("beacon", 7000), {
            let mut s = sheet("goal", "goal");
            s.stock = None;
            s
        }];
        let mut picks = BTreeMap::new();
        picks.insert("beacon".to_string(), pick(3188));
        let w = wearing(&slots, &picks, &BTreeSet::new());
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].1, Source::Stock("graphics/flag.png"));
        assert_eq!(w[1].1, Source::Pick(&picks["beacon"]));
        assert_eq!(total(&w, |_| 100), 3288);
        let w = wearing(&slots, &picks, &["beacon".to_string()].into());
        assert_eq!(w.len(), 1);
        // no picture at all: no file
        assert!(wearing(&slots[2..], &BTreeMap::new(), &BTreeSet::new()).is_empty());
    }

    #[test]
    fn the_limit_is_seven_mib_inclusive() {
        assert!(within_limit(7 * 1_048_576));
        assert!(!within_limit(7 * 1_048_576 + 1));
        let slots: Vec<GraphicsSlot> = (0..8).map(|i| object(&format!("l{i}"), i)).collect();
        let picks: BTreeMap<String, Pick> = (0..8)
            .map(|i| (format!("l{i}"), pick(MAX_PICTURE)))
            .collect();
        let w = wearing(&slots, &picks, &BTreeSet::new());
        assert!(!within_limit(total(&w, |_| 0)));
        assert!(within_limit(total(&w[..7], |_| 0)));
    }

    #[test]
    fn a_built_file_passes_the_check_and_reads_back() {
        let slots = [sheet("flag", "flag"), object("beacon", 7000)];
        let flag = png(160, 32, 4000);
        let beacon = png(64, 48, 10);
        let file = build(
            "example.beacon-hunt",
            &[
                Picture {
                    slot: &slots[0],
                    kind: Kind::Png,
                    data: &flag,
                },
                Picture {
                    slot: &slots[1],
                    kind: Kind::Png,
                    data: &beacon,
                },
            ],
        )
        .expect("built");
        assert!(check_file(&file));
        // the same pictures build the same bytes
        let again = build(
            "example.beacon-hunt",
            &[
                Picture {
                    slot: &slots[0],
                    kind: Kind::Png,
                    data: &flag,
                },
                Picture {
                    slot: &slots[1],
                    kind: Kind::Png,
                    data: &beacon,
                },
            ],
        );
        assert_eq!(again.as_deref(), Some(file.as_slice()));
        let lvz = Lvz::parse(&file).expect("parses");
        let names: Vec<String> = lvz
            .sections
            .iter()
            .map(|s| String::from_utf8_lossy(&s.name).into_owned())
            .collect();
        assert_eq!(names, ["flag.png", "zlgfx-072afd8ae1dc0cbb-beacon.png", ""]);
        assert_eq!(lvz.sections[0].data().expect("inflates"), flag);
        assert_eq!(lvz.sections[1].data().expect("inflates"), beacon);
        let objs = lvz.object_sections().expect("objects");
        assert_eq!(objs.len(), 1);
        let o = objs[0].objects[0];
        assert!(o.is_map_object());
        assert_eq!(o.id(), 7000);
        assert_eq!(o.time_mode >> 12, u16::from(mode::SERVER_CONTROLLED));
        assert_eq!(objs[0].images[0].name, b"zlgfx-072afd8ae1dc0cbb-beacon.png");
    }

    #[test]
    fn a_sheet_only_file_has_no_object_section_and_nothing_builds_nothing() {
        let slots = [sheet("flag", "flag")];
        let flag = png(160, 32, 0);
        let file = build(
            "example.x",
            &[Picture {
                slot: &slots[0],
                kind: Kind::Png,
                data: &flag,
            }],
        )
        .expect("built");
        assert_eq!(Lvz::parse(&file).expect("parses").sections.len(), 1);
        assert_eq!(build("example.x", &[]), None);
    }

    #[test]
    fn every_section_is_a_zlib_stream_even_when_it_does_not_shrink() {
        // random-looking bytes do not compress; a stored section would fail
        // the level file check
        let mut x = 0x1234_5678u32;
        let noise: Vec<u8> = (0..5000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let s = zlib_section(b"flag.png", &noise);
        assert_ne!(s.stored.len(), noise.len());
        assert_eq!(s.data().expect("inflates"), noise);
    }

    #[test]
    fn a_file_over_eight_mib_fails_the_check() {
        let slots = [sheet("flag", "flag")];
        let mut x = 99u32;
        let big: Vec<u8> = (0..MAX_FILE + 1)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let pic = [Picture {
            slot: &slots[0],
            kind: Kind::Png,
            data: &big,
        }];
        assert_eq!(build("example.x", &pic), None);
    }

    #[test]
    fn an_update_keeps_picks_of_the_same_id_and_kind_that_still_fit() {
        let old = [
            sheet("flag", "flag"),
            object("beacon", 7000),
            object("gone", 1),
        ];
        let new = [sheet("flag", "flag"), sheet("beacon", "goal")];
        let picks: BTreeMap<String, Pick> = ["flag", "beacon", "gone"]
            .iter()
            .map(|k| (k.to_string(), pick(10)))
            .collect();
        let k = kept(&new, &picks, &old, |_, _| true);
        assert_eq!(k.keys().collect::<Vec<_>>(), ["flag"]);
        let k = kept(&new, &picks, &old, |_, _| false);
        assert!(k.is_empty());
    }

    #[test]
    fn a_pick_is_checked_as_its_slot_file() {
        let s = object("beacon", 7000);
        assert!(check_pick(&s, Kind::Png, &png(64, 48, 0)).is_ok());
        let e = check_pick(&s, Kind::Png, &png(97, 48, 0)).expect_err("too wide");
        assert_eq!(e.code, "graphics_size");
        assert_eq!(e.at.as_deref(), Some("graphics/beacon.png"));
        let e = check_pick(&s, Kind::Bmp, &png(64, 48, 0)).expect_err("not a bmp");
        assert_eq!(e.code, "graphics_image");
        assert_eq!(e.at.as_deref(), Some("graphics/beacon.bmp"));
    }

    #[test]
    fn an_entry_lists_every_slot_in_order() {
        let slots = [sheet("flag", "flag"), object("beacon", 7000)];
        let mut picks = BTreeMap::new();
        picks.insert("beacon".to_string(), pick(3188));
        let v = entry(&slots, &picks);
        assert_eq!(v["flag"], serde_json::Value::Null);
        assert_eq!(v["beacon"]["size"], 3188);
        assert_eq!(v["beacon"]["type"], "png");
        assert_eq!(entry(&[], &picks), serde_json::json!({}));
    }
}
