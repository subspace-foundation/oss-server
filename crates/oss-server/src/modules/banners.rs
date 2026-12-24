//! `banners`: player banners (ASSS `banners.c`).
//!
//! A spectator sets a banner with C2S `0x19`; the biller can also supply one
//! at login. A banner is held until the player is playing in an arena, then
//! checked against the optional [`BannerPolicy`] (everyone may have one when
//! no policy is registered, as in ASSS) and sent to the arena as S2C `0x1F`.
//! Players entering an arena receive the banners of everyone already there.
//!
//! Load `grants` before `banners` to enable sequences. Otherwise only classic
//! banners are available until `banners` is reloaded with `grants` present.
//!
//! The classic packet carries frame zero. Clients granted animated banners
//! also receive options and sequences. A cosmetic pack's `[[banner]]` id is
//! local to its current version. Grants and saved choices use a persistent
//! id for the pack/key pair, so renumbering the pack preserves ownership.

use std::collections::VecDeque;
use std::io::Read;

use oss_proto::Packet;
use oss_proto::c2s;
use oss_proto::ext::{
    self, Frame, Message, Via,
    banners::{self as wire, BannerSeq, BannerSeqSet, Options},
};
use oss_proto::s2c;
use oss_proto::wire::Raw;
use rusqlite::{OptionalExtension, params};

use crate::arena::ArenaId;
use crate::commands::Invocation;
use crate::module::{Module, ModuleError};
use crate::net::SendFlags;
use crate::player::{PlayerId, PlayerStatus};
use crate::registry::{Event, Owner, Scope};
use crate::time::Ticks;
use crate::zone::Zone;

use super::arenaman::{ArenaAction, ArenaActionKind};
use super::capman::{DEFAULT_GROUP, GroupChanged, Groups};
use super::chat::{message, wrapped_message};
use super::core::{Action, PlayerAction, SquadChanged};
use super::{extension, grants, pack_archive, packrewards, persist};

/// Bytes in a banner: 12x8 pixels of palette indices.
pub const BANNER_LEN: usize = 96;

/// A banner image.
pub type Banner = [u8; BANNER_LEN];

/// Decides who may show a banner (ASSS `CheckBanner`). Register one as a
/// global interface to restrict banners, e.g. by points or billing status.
pub trait BannerPolicy: Send + Sync {
    /// True to allow `p`'s banner.
    fn allowed(&self, zone: &Zone, p: PlayerId) -> bool;
}

/// The banners interface (ASSS `Ibanners`).
pub trait Banners: Send + Sync {
    /// Sets a player's banner. `from_biller` banners don't raise [`BannerSet`].
    fn set_banner(&self, zone: &mut Zone, p: PlayerId, banner: &Banner, from_biller: bool);
}

/// A player's banner went out to their arena (ASSS `CB_SET_BANNER`). Not
/// raised for banners from the biller or for re-sends on arena entry.
#[derive(Debug, Clone)]
pub struct BannerSet {
    /// The player.
    pub player: PlayerId,
    /// Their arena.
    pub arena: ArenaId,
    /// The banner.
    pub banner: Banner,
}

impl Event for BannerSet {
    fn arena(&self) -> Option<ArenaId> {
        Some(self.arena)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Status {
    #[default]
    None,
    Pending,
    Allowed,
}

#[derive(Debug, Clone, Copy)]
struct BannerData {
    banner: Banner,
    status: Status,
}

impl Default for BannerData {
    fn default() -> Self {
        Self {
            banner: [0; BANNER_LEN],
            status: Status::None,
        }
    }
}

/// A player's banner and how far it has got: 0 none, 1 held but not shown,
/// 2 shown. ASSS keeps these three apart rather than using a flag, because
/// a banner set before the player is playing waits at 1 until they enter an
/// arena; a port with a boolean either sends it too early or loses it.
pub fn banner_state(zone: &Zone, p: PlayerId) -> (u8, Banner) {
    zone.players
        .get(p)
        .and_then(|x| x.ext.get::<BannerData>())
        .map_or((0, [0; BANNER_LEN]), |d| {
            let n = match d.status {
                Status::None => 0,
                Status::Pending => 1,
                Status::Allowed => 2,
            };
            (n, d.banner)
        })
}

/// A player's banner, if it has been allowed and shown.
pub fn banner(zone: &Zone, p: PlayerId) -> Option<Banner> {
    zone.players
        .get(p)
        .and_then(|x| x.ext.get::<BannerData>())
        .filter(|d| d.status == Status::Allowed)
        .map(|d| d.banner)
}

fn encode(pid: PlayerId, banner: &Banner) -> Vec<u8> {
    let mut buf = Vec::with_capacity(BANNER_LEN + 3);
    s2c::Banner {
        pid: pid.0 as i16,
        banner: Raw(*banner),
    }
    .encode(&mut buf);
    buf
}

fn check_and_send(zone: &mut Zone, p: PlayerId, call_others: bool) {
    let Some(mut d) = zone
        .players
        .get(p)
        .and_then(|x| x.ext.get::<BannerData>())
        .copied()
    else {
        return;
    };
    if d.status == Status::Pending {
        let ok = zone
            .iface::<dyn BannerPolicy>()
            .is_none_or(|pol| pol.allowed(zone, p));
        if ok {
            d.status = Status::Allowed;
            if let Some(x) = zone.players.get_mut(p) {
                x.ext.insert(d);
            }
        } else {
            tracing::debug!(target: "banners", pid = p.0, "denied permission to use a banner");
        }
    }
    if d.status != Status::Allowed {
        return;
    }
    let Some(arena) = zone.players.get(p).and_then(|x| x.arena) else {
        return;
    };
    let pkt = encode(p, &d.banner);
    zone.send_to_arena(arena, None, &pkt, SendFlags::RELIABLE);
    if call_others {
        zone.fire(&BannerSet {
            player: p,
            arena,
            banner: d.banner,
        });
    }
}

/// Sets a player's banner (see [`Banners::set_banner`]).
pub fn set_banner(zone: &mut Zone, p: PlayerId, banner: &Banner, from_biller: bool) {
    let Some(x) = zone.players.get_mut(p) else {
        return;
    };
    x.ext.insert(BannerData {
        banner: *banner,
        status: Status::Pending,
    });
    // held until the player is playing; checked on arena entry otherwise
    if x.status == PlayerStatus::Playing {
        check_and_send(zone, p, !from_biller);
    }
}

fn on_banner(zone: &mut Zone, p: PlayerId, pkt: &[u8]) {
    if pkt.len() != BANNER_LEN + 1 {
        tracing::warn!(target: "banners", pid = p.0, len = pkt.len(), "bad size for banner packet");
        return;
    }
    let Ok(req) = c2s::SetBanner::decode(pkt) else {
        return;
    };
    let Some(pl) = zone.players.get(p) else {
        return;
    };
    if pl.arena.is_none() {
        tracing::warn!(target: "banners", pid = p.0, "tried to set a banner from outside an arena");
        return;
    }
    if !pl.ship.is_spec() {
        message(zone, p, "You must be in spectator mode to set a banner.");
        tracing::info!(target: "banners", pid = p.0, "tried to set a banner while in a ship");
        return;
    }
    if let Some(state) = zone
        .players
        .get_mut(p)
        .and_then(|x| x.ext.get_mut::<State>())
    {
        state.own = Some(Sequence {
            hold: 10,
            frames: vec![req.banner.0],
        });
        state.choice = Choice::Own;
        state.version = state.version.wrapping_add(1);
        state.pending = None;
        save(zone, p);
    }
    set_banner(zone, p, &req.banner.0, false);
    if state(zone, p).is_some() {
        broadcast(zone, p, false);
    }
    tracing::trace!(target: "banners", pid = p.0, "set banner");
}

fn on_enter(zone: &mut Zone, p: PlayerId, arena: ArenaId) {
    restore(zone, p);
    check_and_send(zone, p, false);
    if state(zone, p).is_some() {
        enter_sequences(zone, p, arena);
    }
    let others: Vec<(PlayerId, Banner)> = zone
        .players
        .in_arena(arena)
        .filter(|x| x.id != p && x.status == PlayerStatus::Playing)
        .filter_map(|x| {
            x.ext
                .get::<BannerData>()
                .filter(|d| d.status == Status::Allowed)
                .map(|d| (x.id, d.banner))
        })
        .collect();
    for (id, b) in others {
        let pkt = encode(id, &b);
        zone.send(p, &pkt, SendFlags::RELIABLE);
    }
}

struct BannersImpl;

impl Banners for BannersImpl {
    fn set_banner(&self, zone: &mut Zone, p: PlayerId, banner: &Banner, from_biller: bool) {
        set_banner(zone, p, banner, from_biller);
    }
}

const KIND: &str = "banner";
#[derive(Clone)]
struct Sequence {
    hold: u8,
    frames: Vec<Banner>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Choice {
    #[default]
    Own,
    Off,
    Pack(u32),
}

#[derive(Default)]
struct State {
    own: Option<Sequence>,
    choice: Choice,
    still: Option<Banner>,
    version: u8,
    last: Option<Ticks>,
    pending: Option<(Ticks, u8, wire::Assembler)>,
}

#[derive(Default)]
struct Viewer {
    queue: VecDeque<(PlayerId, Vec<u8>)>,
    sent: usize,
    start: Ticks,
}

#[derive(serde::Deserialize)]
struct Definition {
    id: u16,
    key: String,
    name: String,
    frames: String,
    hold: u8,
}

struct Item {
    id: u32,
    pack: String,
    reference: String,
    def: Definition,
    seq: Sequence,
    sha: [u8; 32],
}

#[derive(Default)]
struct Catalog(Vec<Item>);

// Decode only palette indices. Even a maximum width row is only 192 bytes.
fn png(data: &[u8]) -> Option<Vec<Banner>> {
    let mut data = data.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    let number = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
    let mut compressed = Vec::new();
    let mut header = None;
    loop {
        let n = number(data.get(..4)?);
        let chunk = data.get(4..8 + n)?;
        if crc32fast::hash(chunk) as usize != number(data.get(8 + n..12 + n)?) {
            return None;
        }
        match &chunk[..4] {
            b"IHDR" if header.is_none() && n == 13 => header = Some(&chunk[4..]),
            b"IDAT" => compressed.extend_from_slice(&chunk[4..]),
            b"IEND" => break,
            _ => {}
        }
        data = &data[12 + n..];
    }
    let h = header?;
    let width = number(h);
    let depth = h[8] as usize;
    frame_count(width, number(&h[4..]), h[9] == 3).ok()?;
    if !matches!(depth, 1 | 2 | 4 | 8) || h[9..12] != [3, 0, 0] {
        return None;
    }
    // Each Adam7 pass has its own scanline width and filter history.
    let passes: &[(usize, usize, usize, usize)] = match h[12] {
        0 => &[(0, 0, 1, 1)],
        1 => &[
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ],
        _ => return None,
    };
    let mut decoder = flate2::read::ZlibDecoder::new(&compressed[..]);
    let mut frames = vec![[0; BANNER_LEN]; width / 12];
    for &(left, top, dx, dy) in passes {
        let stride = ((width - left).div_ceil(dx) * depth).div_ceil(8);
        let mut prev = vec![0u8; stride];
        let mut row = vec![0u8; stride];
        for y in (top..8).step_by(dy) {
            let mut filter = [0];
            decoder.read_exact(&mut filter).ok()?;
            decoder.read_exact(&mut row).ok()?;
            for i in 0..stride {
                let a = if i == 0 { 0 } else { row[i - 1] };
                let b = prev[i];
                let c = if i == 0 { 0 } else { prev[i - 1] };
                let prediction = match filter[0] {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => a.midpoint(b),
                    4 => {
                        let p = i16::from(a) + i16::from(b) - i16::from(c);
                        [a, b, c]
                            .into_iter()
                            .min_by_key(|&v| p.abs_diff(i16::from(v)))?
                    }
                    _ => return None,
                };
                row[i] = row[i].wrapping_add(prediction);
            }
            for (column, x) in (left..width).step_by(dx).enumerate() {
                let bit = column * depth;
                frames[x / 12][y * 12 + x % 12] =
                    (row[bit / 8] >> (8 - depth - bit % 8)) & (255 >> (8 - depth));
            }
            std::mem::swap(&mut prev, &mut row);
        }
    }
    (decoder.read(&mut [0]).ok()? == 0).then_some(frames)
}

fn definition(value: &toml::Value) -> Option<Definition> {
    let d: Definition = value.clone().try_into().ok()?;
    (d.id > 0
        && d.hold >= 10
        && (1..=32).contains(&d.key.len())
        && d.key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        && (1..=32).contains(&d.name.chars().count())
        && d.frames.starts_with("assets/")
        && d.frames.ends_with(".png")
        && pack_archive::is_pack_path(&d.frames))
    .then_some(d)
}

/// Validate a strip before reading its palette indices.
pub fn frame_count(width: usize, height: usize, indexed: bool) -> Result<usize, &'static str> {
    if !indexed {
        return Err("not_indexed");
    }
    if height != 8 || !width.is_multiple_of(12) {
        return Err("frame_size");
    }
    if !(1..=16).contains(&(width / 12)) {
        return Err("frame_count");
    }
    Ok(width / 12)
}

/// Check manifest fields and uniqueness before looking up a banner image.
pub fn check_tables(tables: &[toml::Value], cosmetic: bool) -> Vec<Result<(), &'static str>> {
    let defs: Vec<_> = tables.iter().take(256).map(definition).collect();
    (0..tables.len())
        .map(|i| {
            if !cosmetic {
                return Err("not_cosmetic");
            }
            let d = defs.get(i).and_then(Option::as_ref).ok_or("bad_field")?;
            if defs.iter().flatten().filter(|x| x.id == d.id).count() > 1 {
                return Err("duplicate_id");
            }
            if defs.iter().flatten().filter(|x| x.key == d.key).count() > 1 {
                return Err("duplicate_key");
            }
            Ok(())
        })
        .collect()
}

/// Check a decoded strip with a supplied game palette for pack authors.
/// The zone serves indices directly and does not require this palette.
pub fn check_art(
    pixels: &[u8],
    count: usize,
    hold: u8,
    palette: &[[u8; 3]],
) -> Result<Option<&'static str>, &'static str> {
    if !(1..=16).contains(&count) || pixels.len() != count * 96 || hold < 10 {
        return Err("malformed");
    }
    let mut brightness = vec![0u32; count];
    let mut visible = vec![0u32; count];
    let mut yellow = 0;
    for (i, &pixel) in pixels.iter().enumerate() {
        if pixel == 0 {
            continue;
        }
        let frame = i / 12 % count;
        let [r, g, b] = palette
            .get(pixel as usize)
            .copied()
            .unwrap_or_default()
            .map(u32::from);
        brightness[frame] += (299 * r + 587 * g + 114 * b) / 1000;
        visible[frame] += 1;
        if r >= 200 && g >= 200 && b < 100 {
            yellow += 1;
        }
    }
    for (level, n) in brightness.iter_mut().zip(&visible) {
        *level /= (*n).max(1);
    }
    // Include the last-to-first transition in every rolling second.
    let steps = 100_usize.div_ceil(hold as usize);
    for start in 0..count {
        if (start..start + steps)
            .filter(|&i| brightness[i % count].abs_diff(brightness[(i + 1) % count]) >= 128)
            .count()
            > 3
        {
            return Err("flashing");
        }
    }
    Ok((yellow * 3 > visible.iter().sum::<u32>()).then_some("team_colour"))
}

fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
}

fn catalog(z: &Zone) -> Catalog {
    let cfg = z.cfg.global();
    let mut cat = Catalog::default();
    let Ok(list) = extension::parse_packs_setting(
        cfg.get("Packs", "Required").unwrap_or(""),
        cfg.get("Packs", "Optional").unwrap_or(""),
    ) else {
        return cat;
    };
    let dir = std::path::Path::new(
        cfg.get("Packs", "Directory")
            .unwrap_or(extension::DEFAULT_PACK_DIR),
    );
    for r in list.optional {
        let pack = r.pack_id;
        if !words(cfg.get("Banners", "Packs").unwrap_or("")).any(|s| s == pack) {
            continue;
        }
        let Some(zip) = z
            .cfg
            .source()
            .read(&dir.join(format!("{pack}-{}.zip", r.version)))
        else {
            continue;
        };
        let Ok(checked) = pack_archive::check_listed(&zip, &pack, &r.version) else {
            continue;
        };
        if !checked.manifest.cosmetic {
            continue;
        }
        let Some(entries) = pack_archive::central_directory(&zip) else {
            continue;
        };
        let read = |name: &str| {
            pack_archive::read_entry(&zip, entries.iter().find(|e| e.name == name)?).ok()
        };
        let Some(manifest) =
            read("manifest.toml").and_then(|b| toml::from_slice::<toml::Value>(&b).ok())
        else {
            continue;
        };
        let Some(tables) = manifest.get("banner").and_then(|v| v.as_array()) else {
            continue;
        };
        let checks = check_tables(tables, checked.manifest.cosmetic);
        for (index, table) in tables.iter().enumerate() {
            let valid = checks[index].ok().and_then(|()| definition(table));
            let Some((def, frames)) = valid.and_then(|d| {
                let frames = png(&read(&d.frames)?)?;
                Some((d, frames))
            }) else {
                tracing::warn!(target: "banners", pack, index, "invalid banner skipped");
                continue;
            };
            let reference = format!("{pack}/{}", def.key);
            let seq = Sequence {
                hold: def.hold,
                frames,
            };
            cat.0.push(Item {
                id: 0,
                pack: pack.clone(),
                reference,
                def,
                seq,
                sha: checked.archive_sha256,
            });
        }
    }
    cat
}

fn items(z: &Zone) -> &[Item] {
    z.res.get::<Catalog>().map_or(&[], |c| &c.0)
}

fn find(z: &Zone, key: &str) -> Option<u32> {
    let mut matches = items(z)
        .iter()
        .filter(|i| i.reference.eq_ignore_ascii_case(key) || i.def.key.eq_ignore_ascii_case(key));
    let id = matches.next()?.id;
    matches.next().is_none().then_some(id)
}

fn item(z: &Zone, id: u32) -> Option<&Item> {
    items(z).iter().find(|i| i.id == id)
}

/// The `banner` grant kind's id for `text`: a banner of a banner pack (its
/// reference, or a key only one has), else a banner a pack's
/// `rewards.toml` registered. Whichever of this module and `titles`
/// registered the kind last asks this, so both kinds of banner are found
/// whatever the load order.
pub(super) fn kind_find(z: &Zone, text: &str) -> Option<u32> {
    find(z, text).or_else(|| packrewards::find(z, KIND, text))
}

/// The `banner` grant kind's name for `id`, as [`kind_find`] finds it.
pub(super) fn kind_describe(z: &Zone, id: u32) -> Option<String> {
    item(z, id)
        .map(|i| i.reference.clone())
        .or_else(|| packrewards::describe(z, KIND, id))
}

/// The `banner` grant kind's items: each banner pack banner by its ref
/// (which its bare key may stand for), then the banners packs'
/// `rewards.toml` registered, as `<pack>/<local id>`.
pub(super) fn kind_list(z: &Zone) -> Vec<grants::Listed> {
    let mut out: Vec<grants::Listed> = items(z)
        .iter()
        .map(|i| grants::Listed {
            id: i.id,
            name: i.reference.clone(),
            by_key: true,
        })
        .collect();
    out.extend(packrewards::list(z, KIND));
    out
}

/// The `banner` grant kind's change hook, as [`kind_find`]: only banner
/// pack banners are worn, so a pack reward's banner leaves the choice alone.
pub(super) fn kind_changed(z: &mut Zone, p: PlayerId, id: u32, given: bool) {
    changed(z, p, id, given);
}

/// The reference (`<pack>/<key>`) of banner pack banner `id`, while this
/// module has it.
pub(crate) fn reference(z: &Zone, id: u32) -> Option<&str> {
    item(z, id).map(|i| i.reference.as_str())
}

fn allowed(z: &Zone, p: PlayerId, id: u32) -> bool {
    let Some(pl) = z.players.get(p) else {
        return false;
    };
    let cfg = z.cfg.global();
    let has = |s: Option<&str>| words(s.unwrap_or("")).any(|key| find(z, key) == Some(id));
    grants::held(z, p, KIND).contains(&id)
        || has(cfg.get("Banners", "Free"))
        || (has(cfg.get("Banners", "Staff"))
            && z.iface::<dyn Groups>()
                .is_some_and(|g| g.group(z, p) != DEFAULT_GROUP))
        || (!pl.squad.is_empty()
            && has(cfg
                .get("Banners", &format!("Squad:{}", pl.squad))
                .or_else(|| cfg.get("Squad", &pl.squad))))
}

fn state(z: &Zone, p: PlayerId) -> Option<&State> {
    z.players.get(p)?.ext.get::<State>()
}

fn save(z: &Zone, p: PlayerId) {
    let Some(pl) = z.players.get(p).filter(|x| !x.name.is_empty()) else {
        return;
    };
    let Some(s) = state(z, p) else { return };
    let choice = match s.choice {
        Choice::Off => -1,
        Choice::Own => 0,
        Choice::Pack(id) => i64::from(id),
    };
    let (hold, frames) = s
        .own
        .as_ref()
        .map_or((0, &[][..]), |o| (o.hold, o.frames.as_flattened()));
    if let Some(Err(e)) = persist::with_db(z, |db| {
        db.execute(
            "INSERT OR REPLACE INTO banner_choices(name,choice,hold,frames) VALUES(?,?,?,?)",
            params![pl.name, choice, hold, frames],
        )
    }) {
        tracing::warn!(target: "banners", "saving banner: {e}");
    }
}

fn connect(z: &mut Zone, p: PlayerId) {
    let Some(pl) = z.players.get(p) else { return };
    let mut s = State::default();
    if let Some(Ok(Some((choice, hold, bytes)))) = persist::with_db(z, |db| {
        db.query_row(
            "SELECT choice,hold,frames FROM banner_choices WHERE name=?",
            [&pl.name],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, u8>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()
    }) {
        s.choice = match choice {
            -1 => Choice::Off,
            0 => Choice::Own,
            id => Choice::Pack(id as u32),
        };
        if hold >= 10 && bytes.len().is_multiple_of(96) && (96..=1536).contains(&bytes.len()) {
            s.own = Some(Sequence {
                hold,
                frames: bytes.as_chunks::<96>().0.to_vec(),
            });
        }
    }
    if let Some(pl) = z.players.get_mut(p) {
        pl.ext.insert(s);
    }
}

fn options(z: &Zone, a: ArenaId) -> Options {
    let cfg = z.cfg.global();
    let flag = |key: &str| {
        let setting = z
            .arenas
            .get(a)
            .filter(|ar| key != "Animated" && ar.cfg.get("Banners", key).is_some())
            .map_or(cfg, |ar| &ar.cfg);
        setting
            .get("Banners", key)
            .is_some_and(|v| v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"))
            || setting.get_int("Banners", key, 1) != 0
    };
    Options {
        animated: flag("Animated"),
        chat: flag("Chat"),
        over_ship: flag("OverShip"),
        max_frames: cfg.get_int("Banners", "MaxFrames", 8).clamp(1, 16) as u8,
    }
}

fn selected(z: &Zone, p: PlayerId) -> Option<(&Sequence, Option<&Item>)> {
    let s = state(z, p)?;
    match s.choice {
        Choice::Own => Some((s.own.as_ref().filter(|o| o.frames.len() > 1)?, None)),
        Choice::Pack(id) => {
            let i = item(z, id)?;
            Some((&i.seq, Some(i)))
        }
        Choice::Off => None,
    }
}

fn restore(z: &mut Zone, p: PlayerId) {
    if let Some(Choice::Pack(id)) = state(z, p).map(|s| s.choice)
        && (item(z, id).is_none() || !allowed(z, p, id))
        && let Some(pl) = z.players.get_mut(p)
    {
        pl.ext.get_or_default::<State>().choice = Choice::Own;
        save(z, p);
    }
    let Some(s) = state(z, p) else { return };
    let first = selected(z, p)
        .map(|(seq, _)| seq.frames[0])
        .or_else(|| s.own.as_ref().map(|o| o.frames[0]))
        .or(s.still);
    if let Some(pl) = z.players.get_mut(p)
        && let Some(banner) = first
    {
        let old = pl.ext.get::<BannerData>().map(|d| d.banner);
        let s = pl.ext.get_or_default::<State>();
        if matches!(s.choice, Choice::Pack(_)) && s.still.is_none() {
            s.still = Some(old.unwrap_or([0; 96]));
        }
        pl.ext.insert(BannerData {
            banner,
            status: Status::Pending,
        });
    }
}

fn change(z: &mut Zone, p: PlayerId, choice: Choice) {
    if let Some(pl) = z.players.get_mut(p) {
        let s = pl.ext.get_or_default::<State>();
        s.choice = choice;
        s.version = s.version.wrapping_add(1);
        s.pending = None;
    }
    save(z, p);
    restore(z, p);
    if z.players
        .get(p)
        .is_some_and(|x| x.status == PlayerStatus::Playing)
    {
        check_and_send(z, p, true);
        broadcast(z, p, false);
    }
}

fn changed(z: &mut Zone, p: PlayerId, id: u32, given: bool) {
    // a pack reward's banner is kept, not worn: never the choice
    if item(z, id).is_none() {
        return;
    }
    if given && selected(z, p).is_none() {
        change(z, p, Choice::Pack(id));
    } else if !given && state(z, p).is_some_and(|s| s.choice == Choice::Pack(id)) {
        change(z, p, Choice::Own);
    }
}

fn recheck(z: &mut Zone, p: PlayerId) {
    if let Some(Choice::Pack(id)) = state(z, p).map(|s| s.choice)
        && !allowed(z, p, id)
    {
        change(z, p, Choice::Own);
    }
}

fn can_change(z: &mut Zone, p: PlayerId) -> bool {
    let now = z.now();
    let delay = z
        .cfg
        .global()
        .get_int("Banners", "MinChangeSeconds", 30)
        .max(0) as u64
        * 100;
    let Some(pl) = z.players.get_mut(p) else {
        return false;
    };
    let s = pl.ext.get_or_default::<State>();
    if let Some(last) = s.last
        && now.since(last) < delay
    {
        let n = (delay - now.since(last)).div_ceil(100);
        message(z, p, &format!("You can change your banner again in {n} s."));
        return false;
    }
    s.last = Some(now);
    true
}

fn command(z: &mut Zone, inv: &Invocation<'_>) {
    let p = inv.sender;
    if z.res.get::<Catalog>().is_none() {
        message(
            z,
            p,
            "Banner sequences require grants to load before banners.",
        );
        return;
    }
    let key = inv.params.trim();
    let own = state(z, p).is_some_and(|s| s.own.is_some());
    let choice = if key.is_empty() {
        let mut list = vec!["off".to_string()];
        if own {
            list.push("own".into());
        }
        list.extend(
            items(z)
                .iter()
                .filter(|i| allowed(z, p, i.id))
                .map(|i| i.reference.clone()),
        );
        let worn = match state(z, p).map(|s| s.choice) {
            Some(Choice::Pack(id)) => item(z, id).map_or("off", |i| &i.reference),
            Some(Choice::Own) if own => "own",
            _ => "off",
        };
        wrapped_message(
            z,
            p,
            &format!("Wearing {worn}. Banners: {}", list.join(", ")),
        );
        return;
    } else if key.eq_ignore_ascii_case("off") {
        Choice::Off
    } else if key.eq_ignore_ascii_case("own") && own {
        Choice::Own
    } else if let Some(id) = find(z, key).or_else(|| {
        items(z)
            .iter()
            .find(|i| i.def.name.eq_ignore_ascii_case(key))
            .map(|i| i.id)
    }) && allowed(z, p, id)
    {
        Choice::Pack(id)
    } else {
        message(z, p, "That banner is not available to you.");
        return;
    };
    if can_change(z, p) {
        change(z, p, choice);
    }
}

fn upload(z: &mut Zone, p: PlayerId, body: &[u8]) {
    let now = z.now();
    let Some(pl) = z.players.get_mut(p) else {
        return;
    };
    let Some(a) = pl.arena else { return };
    if pl.ext.get::<Viewer>().is_none() || pl.status != PlayerStatus::Playing {
        return;
    }
    let s = pl.ext.get_or_default::<State>();
    let mut own = match BannerSeqSet::decode(body) {
        Ok(BannerSeqSet::None { .. }) => None,
        Ok(BannerSeqSet::Part(part)) => {
            if s.pending
                .as_ref()
                .is_some_and(|(start, _, _)| now.since(*start) >= 1000)
            {
                s.pending = None;
            }
            if let Some((_, version, _)) = &s.pending
                && *version != part.version
            {
                // Compare in wrapping order so a late part cannot displace
                // the newer assembly, including across the 255 -> 0 wrap.
                if part.version.wrapping_sub(*version) >= 128 {
                    return;
                }
                s.pending = None;
            }
            let (_, _, assembly) = s
                .pending
                .get_or_insert_with(|| (now, part.version, wire::Assembler::default()));
            if assembly.push(&BannerSeq::Part(part)).is_err() || assembly.pending(0) {
                return;
            }
            let Some(wire::Shown::Frames { hold, frames }) = assembly.shown(0) else {
                return;
            };
            Some(Sequence {
                hold: *hold,
                frames: frames.clone(),
            })
        }
        Err(_) => return,
    };
    s.pending = None;
    if !can_change(z, p) {
        return;
    }
    let max = options(z, a).max_frames as usize;
    if let Some(o) = &mut own
        && o.frames.len() > max
    {
        o.frames.truncate(max);
        message(z, p, &format!("Your banner was cut to {max} frames."));
    }
    if let Some(pl) = z.players.get_mut(p) {
        let old = pl.ext.get::<BannerData>().map(|d| d.banner);
        let state = pl.ext.get_or_default::<State>();
        if own.is_none() && !matches!(state.choice, Choice::Pack(_)) {
            state.still = old;
        }
        state.own = own;
    }
    change(z, p, Choice::Own);
}

fn sequences(z: &Zone, p: PlayerId, to: PlayerId, clear: bool) -> Vec<BannerSeq> {
    let pid = p.0;
    let version = state(z, p).map_or(0, |s| s.version);
    if !clear
        && banner(z, p).is_some()
        && let Some((seq, pack)) = selected(z, p)
    {
        if let Some(i) = pack
            && extension::held_pack_sha256(z, to, &i.pack) == Some(i.sha)
            && let Some(pack_idx) =
                extension::held_pack_idx(z, to, &i.pack).and_then(|v| u8::try_from(v).ok())
        {
            return vec![BannerSeq::Pack {
                pid,
                version,
                pack_idx,
                banner_id: i.def.id,
            }];
        }
        return wire::split(pid, version, seq.hold, &seq.frames)
            .unwrap_or_default()
            .into_iter()
            .map(BannerSeq::Part)
            .collect();
    }
    vec![BannerSeq::None { pid, version }]
}

fn send(z: &mut Zone, p: PlayerId, seq: BannerSeq) {
    if let Ok(body) = seq.encode() {
        extension::send_control_datagram(z, p, Message::BannerSeq(body));
    }
}

fn viewers(z: &Zone, a: ArenaId) -> Vec<PlayerId> {
    z.players
        .in_arena(a)
        .filter(|x| x.ext.get::<Viewer>().is_some())
        .map(|x| x.id)
        .collect()
}

fn broadcast(z: &mut Zone, p: PlayerId, leave: bool) {
    let Some(a) = z.players.get(p).and_then(|x| x.arena) else {
        return;
    };
    if !options(z, a).animated {
        return;
    }
    for to in viewers(z, a) {
        if leave && to == p {
            continue;
        }
        if let Some(v) = z
            .players
            .get_mut(to)
            .and_then(|x| x.ext.get_mut::<Viewer>())
        {
            v.queue.retain(|(id, _)| *id != p);
        }
        for seq in sequences(z, p, to, leave) {
            send(z, to, seq);
        }
    }
}

fn drain(z: &mut Zone, p: PlayerId) {
    let now = z.now();
    let Some(v) = z.players.get_mut(p).and_then(|x| x.ext.get_mut::<Viewer>()) else {
        return;
    };
    if v.sent == 0 || now.since(v.start) >= 100 {
        v.start = now;
        v.sent = ext::HEADER_LEN + 6; // reserve the options frame
    }
    let mut packets = Vec::new();
    while let Some((_, bytes)) = v.queue.front() {
        if v.sent + bytes.len() > 8192 {
            break;
        }
        v.sent += bytes.len();
        packets.extend(v.queue.pop_front());
    }
    for (_, bytes) in packets {
        z.send(p, &bytes, SendFlags::RELIABLE);
    }
}

fn enter_sequences(z: &mut Zone, p: PlayerId, a: ArenaId) {
    let opts = options(z, a);
    let Some(pl) = z.players.get(p) else { return };
    let pos = pl.pos;
    let viewer = pl.ext.get::<Viewer>().is_some();
    if viewer {
        send(z, p, BannerSeq::Options(opts));
    }
    if !opts.animated {
        return;
    }
    if selected(z, p).is_some() && banner(z, p).is_some() {
        for to in viewers(z, a).into_iter().filter(|&to| to != p) {
            for seq in sequences(z, p, to, false) {
                send(z, to, seq);
            }
        }
    }
    if !viewer {
        return;
    }
    let mut near: Vec<_> = z
        .players
        .in_arena(a)
        .filter(|x| selected(z, x.id).is_some() && banner(z, x.id).is_some())
        .map(|x| {
            let dx = i64::from(x.pos.x) - i64::from(pos.x);
            let dy = i64::from(x.pos.y) - i64::from(pos.y);
            (dx * dx + dy * dy, x.id)
        })
        .collect();
    near.sort_by_key(|x| x.0);
    let mut queue = VecDeque::new();
    for (_, id) in near {
        for seq in sequences(z, id, p, false) {
            if let Ok(body) = seq.encode()
                && let Ok(bytes) = Frame::control(Message::BannerSeq(body)).encode(Via::DATAGRAM)
            {
                queue.push_back((id, bytes));
            }
        }
    }
    if let Some(v) = z.players.get_mut(p).and_then(|x| x.ext.get_mut::<Viewer>()) {
        v.queue = queue;
    }
    drain(z, p);
}

// The extension module owns the handshake. Run after it and add the flag
// only to a successful, still queued ACK that fits the original datagram.
fn negotiate(z: &mut Zone, p: PlayerId) {
    let out = z.take_outbox();

    let mut granted = false;
    for packet in out.items() {
        let bytes = out.bytes(packet);
        if packet.to == p
            && let Ok(Frame {
                message: Message::CapsAck(mut ack),
                ..
            }) = Frame::decode(bytes, Via::DATAGRAM)
        {
            ack.caps.animated_banners = true;
            if let Ok(buf) = Frame::control(Message::CapsAck(ack)).encode(Via::DATAGRAM) {
                z.send(p, &buf, packet.flags);
                granted = true;
                continue;
            }
        }
        z.send(packet.to, bytes, packet.flags);
    }
    for d in out.disconnects() {
        z.disconnect(d.player, d.reason.clone());
    }
    for (id, data) in out.sized() {
        z.send_sized(*id, data.clone());
    }
    for &(id, n) in out.limits() {
        z.use_limits(id, n);
    }
    z.return_outbox(out);
    if granted && let Some(pl) = z.players.get_mut(p) {
        pl.ext.insert(Viewer::default());
    }
}

struct CapsSeen;
fn on_ext(z: &mut Zone, p: PlayerId, pkt: &[u8]) {
    // The extension handler already decoded other messages.
    if !matches!(
        pkt.get(2).copied(),
        Some(ext::msg::CAPS | ext::msg::BANNER_SEQ_SET)
    ) {
        return;
    }
    let via = Via::Datagram {
        max_frame: extension::frame_limit(z, p),
    };
    let Ok(frame) = Frame::decode(pkt, via) else {
        return;
    };
    match frame.message {
        Message::Caps(c) => {
            if let Some(pl) = z.players.get_mut(p)
                && pl.ext.get::<CapsSeen>().is_none()
            {
                pl.ext.insert(CapsSeen);
                if c.caps.animated_banners {
                    negotiate(z, p);
                }
            }
        }
        Message::BannerSeqSet(body) => upload(z, p, &body),
        _ => {}
    }
}

fn load_sequences(z: &mut Zone, me: Owner) -> Result<(), ModuleError> {
    let failed = |reason: &str| ModuleError::Failed {
        module: "banners".into(),
        reason: reason.into(),
    };
    let mut cat = catalog(z);
    persist::with_db(z, |db| -> rusqlite::Result<()> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS banner_refs(
                    id INTEGER PRIMARY KEY, ref TEXT UNIQUE NOT NULL);
                 CREATE TABLE IF NOT EXISTS banner_choices(
                    name TEXT PRIMARY KEY COLLATE NOCASE, choice INTEGER NOT NULL,
                    hold INTEGER NOT NULL, frames BLOB NOT NULL);",
        )?;
        for i in &mut cat.0 {
            db.execute(
                "INSERT OR IGNORE INTO banner_refs(ref) VALUES(?)",
                [&i.reference],
            )?;
            i.id = db.query_row(
                "SELECT id FROM banner_refs WHERE ref=?",
                [&i.reference],
                |r| r.get(0),
            )?;
        }
        Ok(())
    })
    .ok_or_else(|| failed("load persist first"))?
    .map_err(|e| failed(&e.to_string()))?;
    grants::register_kind(
        z,
        KIND,
        grants::Kind {
            owner: me,
            find: kind_find,
            describe: kind_describe,
            list: kind_list,
            changed,
        },
    )
    .map_err(|_| failed("could not register banner grant kind"))?;
    z.res.insert(cat);
    z.on::<PlayerAction>(me, Scope::Global, |z, ev| {
        let p = ev.player;
        match ev.action {
            Action::Connect => connect(z, p),
            Action::LeaveArena => {
                if selected(z, p).is_some() {
                    broadcast(z, p, true);
                }
                if let Some(pl) = z.players.get_mut(p) {
                    if let Some(v) = pl.ext.get_mut::<Viewer>() {
                        v.queue.clear();
                    }
                    pl.ext.get_or_default::<State>().pending = None;
                }
            }
            _ => {}
        }
    });
    z.on::<GroupChanged>(me, Scope::Global, |z, ev| recheck(z, ev.player));
    z.on::<SquadChanged>(me, Scope::Global, |z, ev| recheck(z, ev.player));
    z.on::<ArenaAction>(me, Scope::Global, |z, ev| {
        if ev.action == ArenaActionKind::ConfChanged {
            let opts = options(z, ev.arena);
            for p in viewers(z, ev.arena) {
                send(z, p, BannerSeq::Options(opts));
            }
        }
    });
    z.set_timer(me, 10, 10, |z| {
        let now = z.now();
        let mut todo = Vec::new();
        for pl in z.players.iter_mut() {
            if let Some(s) = pl.ext.get_mut::<State>()
                && s.pending
                    .as_ref()
                    .is_some_and(|(start, _, _)| now.since(*start) >= 1000)
            {
                s.pending = None;
            }
            if pl.ext.get::<Viewer>().is_some_and(|v| !v.queue.is_empty()) {
                todo.push(pl.id);
            }
        }
        for p in todo {
            drain(z, p);
        }
        true
    });
    for p in z.players.ids() {
        connect(z, p);
    }
    Ok(())
}

/// The banners module.
pub struct BannersModule;

impl Module for BannersModule {
    fn load(&self, z: &mut Zone, me: Owner) -> Result<(), ModuleError> {
        if z.modules.is_loaded("grants") {
            load_sequences(z, me)?;
        } else if words(z.cfg.global().get("Banners", "Packs").unwrap_or(""))
            .next()
            .is_some()
        {
            tracing::info!(target: "banners", "Banner sequences need grants. Load grants first.");
        }
        z.add_command(
            me,
            "banner",
            None,
            Some("Module: banners\nTargets: none\nArgs: [key | own | off]\nList or choose a banner.\n"),
            command,
        );
        z.on_packet(me, c2s::kind::BANNER, on_banner);
        z.on::<PlayerAction>(me, Scope::Global, |z, ev| {
            if ev.action == Action::EnterArena
                && let Some(a) = ev.arena
            {
                on_enter(z, ev.player, a);
            }
        });
        z.reg
            .provide::<dyn Banners>(me, Scope::Global, std::sync::Arc::new(BannersImpl));
        Ok(())
    }

    fn post_load(&self, z: &mut Zone, me: Owner) {
        if z.res.get::<Catalog>().is_some() {
            z.on_packet(me, ext::TYPE, on_ext);
        }
    }

    fn unload(&self, z: &mut Zone, me: Owner) {
        grants::unregister_kinds(z, me);
        z.res.remove::<Catalog>();
        for pl in z.players.iter_mut() {
            pl.ext.remove::<State>();
            pl.ext.remove::<Viewer>();
            pl.ext.remove::<CapsSeen>();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::png;
    use std::io::Write;

    fn image(filter: u8) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut chunk = |kind: &[u8], bytes: &[u8]| {
            data.extend((bytes.len() as u32).to_be_bytes());
            let start = data.len();
            data.extend(kind);
            data.extend(bytes);
            data.extend(crc32fast::hash(&data[start..]).to_be_bytes());
        };
        chunk(b"IHDR", &[0, 0, 0, 12, 0, 0, 0, 8, 8, 3, 0, 0, 0]);
        chunk(b"PLTE", &[0, 0, 0]);
        let mut rows = [0; 13 * 8];
        rows[0] = filter;
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
        encoder.write_all(&rows).expect("rows");
        chunk(b"IDAT", &encoder.finish().expect("compressed"));
        chunk(b"IEND", &[]);
        data
    }

    #[test]
    fn malformed_png() {
        let mut data = image(0);
        assert_eq!(png(&data), Some(vec![[0; 96]]));
        for end in 0..data.len() {
            assert!(png(&data[..end]).is_none());
        }
        data[29] ^= 1; // IHDR CRC
        assert!(png(&data).is_none());
        assert!(png(&image(5)).is_none());
    }
}
