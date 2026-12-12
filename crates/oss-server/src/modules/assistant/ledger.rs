//! The assistant's limits and its spending ledger.
//!
//! The ledger is an append-only file of JSON lines. A `reserve` row is
//! written, and synced, **before** each call, at the call's worst-case
//! cost; a `usage` row after it, with the tokens and the actual cost. The
//! caps are counted from the file, so a restart doesn't reset them, and a
//! call whose usage row is missing (a crash, a failed call) counts at its
//! worst case. A line that can't be read counts as one call at
//! [`TORN_LINE`] in every window. Before appending, a file whose last byte
//! isn't a newline gets one, so a torn row never merges with the next.
//!
//! Money is kept in whole nano-dollars (`u64`), never floating point.
//! Owner names are kept in lower case; the file stays on the server.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A billionth of a dollar.
pub type Nano = u64;
/// One dollar.
pub const DOLLAR: Nano = 1_000_000_000;
/// What a line that can't be read counts as: more than any one call costs
/// at the default limits.
pub const TORN_LINE: Nano = DOLLAR / 20;

/// Prices in dollars per million tokens (input, output) of the models the
/// zone knows, from the provider's published list. Another model needs both
/// `InputUsdPerMTok` and `OutputUsdPerMTok` set, or the assistant stays off.
pub const KNOWN_PRICES: &[(&str, Nano, Nano)] = &[
    ("gpt-4.1-mini", 400_000_000, 1_600_000_000),
    ("gpt-4.1-nano", 100_000_000, 400_000_000),
    ("gpt-4o-mini", 150_000_000, 600_000_000),
];

/// The ledger's file, in the zone's folder.
pub const FILE_NAME: &str = "assistant-ledger.jsonl";

/// The default model: small and cheap.
pub const DEFAULT_MODEL: &str = "gpt-4.1-mini";

/// The limits, from `[Assistant]`. A cap of 0 turns the assistant off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caps {
    pub daily: Nano,
    pub monthly: Nano,
    pub per_owner_per_hour: u32,
    pub per_owner_per_day: u32,
    pub in_flight_per_owner: u32,
    pub in_flight_zone: u32,
    /// Nano-dollars per million tokens.
    pub input_price: Nano,
    pub output_price: Nano,
    /// False for a model with no known or configured price: the ledger
    /// can't count, so the assistant is off.
    pub prices_known: bool,
    pub max_output_tokens: u32,
}

impl Default for Caps {
    fn default() -> Self {
        Caps {
            daily: 2 * DOLLAR,
            monthly: 20 * DOLLAR,
            per_owner_per_hour: 20,
            per_owner_per_day: 60,
            in_flight_per_owner: 1,
            in_flight_zone: 2,
            input_price: KNOWN_PRICES[0].1,
            output_price: KNOWN_PRICES[0].2,
            prices_known: true,
            max_output_tokens: 500,
        }
    }
}

impl Caps {
    /// Reads each limit from `get` (a key of `[Assistant]`), keeping the
    /// default when absent or unreadable. The prices are the configured
    /// pair when both are set, else `model`'s known price.
    pub fn from_settings(get: impl Fn(&str) -> Option<String>, model: &str) -> Caps {
        let d = Caps::default();
        let usd = |k: &str, dflt: Nano| get(k).and_then(|v| parse_usd(&v)).unwrap_or(dflt);
        let int = |k: &str, dflt: u32| get(k).and_then(|v| v.trim().parse().ok()).unwrap_or(dflt);
        let price = |k: &str| get(k).and_then(|v| parse_usd(&v)).filter(|&p| p > 0);
        let prices = match (price("InputUsdPerMTok"), price("OutputUsdPerMTok")) {
            (Some(i), Some(o)) => Some((i, o)),
            _ => KNOWN_PRICES
                .iter()
                .find(|(m, _, _)| m.eq_ignore_ascii_case(model.trim()))
                .map(|&(_, i, o)| (i, o)),
        };
        Caps {
            daily: usd("DailyCapUsd", d.daily),
            monthly: usd("MonthlyCapUsd", d.monthly),
            per_owner_per_hour: int("PerOwnerPerHour", d.per_owner_per_hour),
            per_owner_per_day: int("PerOwnerPerDay", d.per_owner_per_day),
            in_flight_per_owner: int("InFlightPerOwner", d.in_flight_per_owner),
            in_flight_zone: int("InFlightZone", d.in_flight_zone),
            input_price: prices.map_or(d.input_price, |p| p.0),
            output_price: prices.map_or(d.output_price, |p| p.1),
            prices_known: prices.is_some(),
            max_output_tokens: int("MaxOutputTokens", d.max_output_tokens).clamp(64, 2000),
        }
    }

    /// Whether the limits turn the assistant off.
    pub fn is_off(&self) -> bool {
        self.daily == 0
            || self.monthly == 0
            || self.per_owner_per_hour == 0
            || self.per_owner_per_day == 0
            || self.in_flight_per_owner == 0
            || self.in_flight_zone == 0
            || !self.prices_known
    }

    /// What `input` and `output` tokens cost, rounded up.
    pub fn cost(&self, input: u64, output: u64) -> Nano {
        let n = u128::from(input) * u128::from(self.input_price)
            + u128::from(output) * u128::from(self.output_price);
        u64::try_from(n.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }

    /// The most a request of `chars` characters can cost: about 3
    /// characters a token, plus a full answer.
    pub fn worst_case(&self, chars: usize) -> Nano {
        self.cost(
            (chars as u64).div_ceil(3),
            u64::from(self.max_output_tokens),
        )
    }
}

/// `"2"`, `"0.40"` or `"1.5"` dollars in nano-dollars; at most 9 decimals,
/// no sign.
pub fn parse_usd(s: &str) -> Option<Nano> {
    let s = s.trim();
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    if whole.is_empty() && frac.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
        || frac.len() > 9
    {
        return None;
    }
    let w: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let f: u64 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<9}").parse().ok()?
    };
    w.checked_mul(DOLLAR)?.checked_add(f)
}

/// Why a request may not go to the provider now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    ZoneDaily,
    ZoneMonthly,
    OwnerHourly,
    OwnerDaily,
    OwnerBusy,
    ZoneBusy,
}

impl Refusal {
    /// Words for the owner. They never name amounts of money.
    pub fn text(self) -> &'static str {
        match self {
            Refusal::ZoneDaily => {
                "The assistant is resting until 00:00 UTC (the zone's daily limit)."
            }
            Refusal::ZoneMonthly => {
                "The assistant is resting until next month (the zone's monthly limit)."
            }
            Refusal::OwnerHourly => "You've asked a lot this hour. Try again a little later.",
            Refusal::OwnerDaily => "You've reached today's limit. Try again after 00:00 UTC.",
            Refusal::OwnerBusy => "Still thinking about your last message.",
            Refusal::ZoneBusy => "The assistant is busy. Try again in a few seconds.",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Row {
    t: u64,
    kind: String,
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arena: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    nano: Nano,
    #[serde(default, rename = "in", skip_serializing_if = "Option::is_none")]
    input: Option<u64>,
    #[serde(default, rename = "out", skip_serializing_if = "Option::is_none")]
    output: Option<u64>,
}

#[derive(Debug, Clone)]
struct Call {
    at: u64,
    owner: String,
    cost: Nano,
}

/// The ledger.
#[derive(Debug)]
pub struct Ledger {
    path: PathBuf,
    calls: BTreeMap<String, Call>,
    torn: u64,
    owner_in_flight: BTreeMap<String, u32>,
    zone_in_flight: u32,
    next: u64,
}

impl Ledger {
    /// Reads the ledger at `path` (none yet is an empty one).
    pub fn open(path: &Path) -> Ledger {
        let mut l = Ledger {
            path: path.to_owned(),
            calls: BTreeMap::new(),
            torn: 0,
            owner_in_flight: BTreeMap::new(),
            zone_in_flight: 0,
            next: 0,
        };
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                match serde_json::from_str::<Row>(line) {
                    Ok(r) if !r.id.is_empty() => l.apply(&r),
                    _ => l.torn += 1,
                }
            }
        }
        l
    }

    fn apply(&mut self, r: &Row) {
        match r.kind.as_str() {
            "reserve" => {
                self.calls.insert(
                    r.id.clone(),
                    Call {
                        at: r.t,
                        owner: r.owner.clone().unwrap_or_default(),
                        cost: r.nano,
                    },
                );
            }
            "usage" => {
                if let Some(c) = self.calls.get_mut(&r.id) {
                    c.cost = r.nano;
                }
            }
            _ => self.torn += 1,
        }
    }

    /// Spent today and this month (UTC) at `now`, every call at its actual
    /// or worst-case cost.
    pub fn spent(&self, now: u64) -> (Nano, Nano) {
        let torn = self.torn.saturating_mul(TORN_LINE);
        let (mut day, mut month) = (torn, torn);
        let (ny, nm, _) = utc_date(now);
        for c in self.calls.values() {
            let (y, m, _) = utc_date(c.at);
            if (y, m) != (ny, nm) {
                continue;
            }
            month = month.saturating_add(c.cost);
            if c.at / 86_400 == now / 86_400 {
                day = day.saturating_add(c.cost);
            }
        }
        (day, month)
    }

    /// Calls by `owner` in the last hour and since 00:00 UTC.
    pub fn requests(&self, owner: &str, now: u64) -> (u32, u32) {
        let key = owner.to_lowercase();
        let (mut hour, mut day) = (0, 0);
        for c in self.calls.values().filter(|c| c.owner == key) {
            if c.at <= now && now - c.at < 3600 {
                hour += 1;
            }
            if c.at / 86_400 == now / 86_400 {
                day += 1;
            }
        }
        (hour, day)
    }

    /// Checks every limit for a call costing at most `worst`; when none
    /// refuses, writes its reserve row (synced) and counts it in flight.
    /// The call's id, or the refusal. A ledger that can't be written refuses
    /// as busy: nothing is sent unless it is counted first.
    pub fn reserve(
        &mut self,
        owner: &str,
        arena: &str,
        model: &str,
        worst: Nano,
        caps: &Caps,
        now: u64,
    ) -> Result<String, Refusal> {
        let key = owner.to_lowercase();
        if self.owner_in_flight.get(&key).copied().unwrap_or(0) >= caps.in_flight_per_owner {
            return Err(Refusal::OwnerBusy);
        }
        if self.zone_in_flight >= caps.in_flight_zone {
            return Err(Refusal::ZoneBusy);
        }
        let (hour, day) = self.requests(&key, now);
        if hour >= caps.per_owner_per_hour {
            return Err(Refusal::OwnerHourly);
        }
        if day >= caps.per_owner_per_day {
            return Err(Refusal::OwnerDaily);
        }
        let (spent_day, spent_month) = self.spent(now);
        if spent_month.saturating_add(worst) > caps.monthly {
            return Err(Refusal::ZoneMonthly);
        }
        if spent_day.saturating_add(worst) > caps.daily {
            return Err(Refusal::ZoneDaily);
        }
        self.next += 1;
        let row = Row {
            t: now,
            kind: "reserve".into(),
            id: format!("{now:x}-{:x}-{:x}", std::process::id(), self.next),
            owner: Some(key.clone()),
            arena: Some(arena.to_lowercase()),
            model: Some(model.to_owned()),
            nano: worst,
            input: None,
            output: None,
        };
        if let Err(e) = self.append(&row) {
            tracing::warn!(target: "assistant", "can't write the ledger: {e}");
            return Err(Refusal::ZoneBusy);
        }
        self.apply(&row);
        *self.owner_in_flight.entry(key).or_default() += 1;
        self.zone_in_flight += 1;
        Ok(row.id)
    }

    /// Ends a call: writes its usage row when there is a cost to record,
    /// and takes it out of flight.
    pub fn finish(
        &mut self,
        id: &str,
        owner: &str,
        usage: Option<(u64, u64)>,
        cost: Option<Nano>,
        now: u64,
    ) {
        let key = owner.to_lowercase();
        match self.owner_in_flight.get(&key).copied() {
            Some(n) if n > 1 => {
                self.owner_in_flight.insert(key, n - 1);
            }
            Some(_) => {
                self.owner_in_flight.remove(&key);
            }
            None => {}
        }
        self.zone_in_flight = self.zone_in_flight.saturating_sub(1);
        let Some(cost) = cost else { return };
        let row = Row {
            t: now,
            kind: "usage".into(),
            id: id.to_owned(),
            owner: None,
            arena: None,
            model: None,
            nano: cost,
            input: usage.map(|u| u.0),
            output: usage.map(|u| u.1),
        };
        // a usage row lost keeps the call at its worst case: safe
        if let Err(e) = self.append(&row) {
            tracing::warn!(target: "assistant", "can't write the ledger: {e}");
            return;
        }
        self.apply(&row);
    }

    fn append(&self, row: &Row) -> std::io::Result<()> {
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)?;
        let len = f.metadata()?.len();
        let mut line = serde_json::to_string(row).map_err(std::io::Error::other)?;
        line.push('\n');
        if len > 0 {
            let mut last = [0u8; 1];
            f.seek(SeekFrom::Start(len - 1))?;
            f.read_exact(&mut last)?;
            if last[0] != b'\n' {
                line.insert(0, '\n');
            }
        }
        f.write_all(line.as_bytes())?;
        f.sync_data()
    }
}

/// (year, month, day) in UTC of a Unix time in seconds.
pub fn utc_date(t: u64) -> (i64, u32, u32) {
    // days to civil (H. Hinnant's algorithm)
    let z = (t / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn tmp() -> PathBuf {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("assistant-ledger-{}-{n}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    // 2026-12-12 12:00:00 UTC
    const NOON: u64 = 1_797_076_800;

    #[test]
    fn dates_and_dollars() {
        assert_eq!(utc_date(NOON), (2026, 12, 12));
        assert_eq!(utc_date(0), (1970, 1, 1));
        assert_eq!(utc_date(951_782_400), (2000, 2, 29));
        assert_eq!(parse_usd("2"), Some(2 * DOLLAR));
        assert_eq!(parse_usd("0.40"), Some(400_000_000));
        assert_eq!(parse_usd(".5"), Some(DOLLAR / 2));
        for bad in ["", ".", "-1", "1e3", "0.0000000001", "x"] {
            assert_eq!(parse_usd(bad), None, "{bad}");
        }
    }

    #[test]
    fn prices_come_from_the_model_or_both_settings() {
        let none = |_: &str| None::<String>;
        assert!(Caps::from_settings(none, "gpt-4.1-nano").prices_known);
        assert_eq!(
            Caps::from_settings(none, "GPT-4.1-NANO").input_price,
            100_000_000
        );
        let unknown = Caps::from_settings(none, "some-new-model");
        assert!(
            !unknown.prices_known && unknown.is_off(),
            "an unknown price turns it off"
        );
        let one = |k: &str| (k == "InputUsdPerMTok").then(|| "1".to_owned());
        assert!(
            !Caps::from_settings(one, "some-new-model").prices_known,
            "both are needed"
        );
        let both =
            |k: &str| matches!(k, "InputUsdPerMTok" | "OutputUsdPerMTok").then(|| "1".to_owned());
        assert!(Caps::from_settings(both, "some-new-model").prices_known);
        let zero = |k: &str| (k == "DailyCapUsd").then(|| "0".to_owned());
        assert!(Caps::from_settings(zero, DEFAULT_MODEL).is_off());
        // 1M input + 1M output tokens at 0.40/1.60 is 2 dollars
        assert_eq!(Caps::default().cost(1_000_000, 1_000_000), 2 * DOLLAR);
        assert_eq!(Caps::default().cost(1, 0), 400);
        let tiny = Caps {
            input_price: 1,
            ..Caps::default()
        };
        assert_eq!(tiny.cost(1, 0), 1, "a part of a nano-dollar is rounded up");
    }

    #[test]
    fn the_caps_survive_a_restart_and_unfinished_calls_count_at_worst() {
        let p = tmp();
        let caps = Caps {
            daily: 10,
            monthly: 1000,
            per_owner_per_day: 100,
            per_owner_per_hour: 100,
            ..Caps::default()
        };
        let mut l = Ledger::open(&p);
        let id = l
            .reserve("Nova", "duel", "m", 4, &caps, NOON)
            .expect("first");
        l.finish(&id, "Nova", Some((10, 10)), Some(1), NOON);
        l.reserve("Vega", "duel", "m", 4, &caps, NOON)
            .expect("second, never finished");
        drop(l);
        let mut l = Ledger::open(&p);
        assert_eq!(l.spent(NOON), (5, 5), "1 actual + 4 at worst case");
        assert_eq!(
            l.reserve("Rho", "duel", "m", 6, &caps, NOON),
            Err(Refusal::ZoneDaily)
        );
        // the next UTC day starts afresh; the month doesn't
        assert_eq!(l.spent(NOON + 86_400), (0, 5));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn the_month_cap_holds_across_days() {
        let p = tmp();
        let caps = Caps {
            daily: 100,
            monthly: 150,
            ..Caps::default()
        };
        let mut l = Ledger::open(&p);
        let a = l
            .reserve("nova", "duel", "m", 90, &caps, NOON)
            .expect("day one");
        l.finish(&a, "nova", None, None, NOON);
        let b = l
            .reserve("nova", "duel", "m", 50, &caps, NOON + 86_400)
            .expect("day two");
        l.finish(&b, "nova", None, None, NOON + 86_400);
        assert_eq!(
            l.reserve("nova", "duel", "m", 20, &caps, NOON + 2 * 86_400),
            Err(Refusal::ZoneMonthly)
        );
        // 2027-01-01: a new month
        assert!(
            l.reserve("nova", "duel", "m", 20, &caps, 1_798_761_600)
                .is_ok()
        );
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_torn_line_counts_and_never_merges_with_the_next() {
        let p = tmp();
        std::fs::write(&p, b"{\"t\":1,\"kind\":\"res").expect("write");
        let mut l = Ledger::open(&p);
        assert_eq!(l.spent(NOON).0, TORN_LINE);
        l.reserve("nova", "duel", "m", 1, &Caps::default(), NOON)
            .expect("reserve");
        let text = std::fs::read_to_string(&p).expect("read");
        assert_eq!(text.lines().count(), 2, "the new row starts its own line");
        assert_eq!(Ledger::open(&p).spent(NOON).0, TORN_LINE + 1);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn owner_and_zone_limits() {
        let p = tmp();
        let caps = Caps {
            per_owner_per_hour: 2,
            per_owner_per_day: 3,
            in_flight_zone: 2,
            ..Caps::default()
        };
        let mut l = Ledger::open(&p);
        let a = l.reserve("Nova", "duel", "m", 1, &caps, NOON).expect("a");
        assert_eq!(
            l.reserve("NOVA", "duel", "m", 1, &caps, NOON),
            Err(Refusal::OwnerBusy)
        );
        let b = l.reserve("Vega", "duel", "m", 1, &caps, NOON).expect("b");
        assert_eq!(
            l.reserve("Rho", "duel", "m", 1, &caps, NOON),
            Err(Refusal::ZoneBusy)
        );
        l.finish(&a, "Nova", None, None, NOON);
        l.finish(&b, "Vega", None, None, NOON);
        let c = l.reserve("Nova", "duel", "m", 1, &caps, NOON).expect("c");
        l.finish(&c, "Nova", None, None, NOON);
        assert_eq!(
            l.reserve("Nova", "duel", "m", 1, &caps, NOON),
            Err(Refusal::OwnerHourly)
        );
        let d = l
            .reserve("Nova", "duel", "m", 1, &caps, NOON + 3600)
            .expect("an hour later");
        l.finish(&d, "Nova", None, None, NOON + 3600);
        assert_eq!(
            l.reserve("Nova", "duel", "m", 1, &caps, NOON + 7200),
            Err(Refusal::OwnerDaily)
        );
        let _ = std::fs::remove_file(p);
    }
}
