//! OpenSkill's Plackett-Luce rating model, and how a rating is shown.
//!
//! A [`Rating`] is a belief about a player's skill: a mean `mu` and an
//! uncertainty `sigma`. [`Model::rate`] updates the ratings of the players
//! of 2 or more teams from the teams' finishing order, as the Plackett-Luce
//! model of Weng and Lin (2011) does, and as OpenSkill implements it: a team
//! is the sum of its players, ties share a place, and each player's change is
//! their share of the team's by their variance. The reference values in
//! `tests/rating.rs` are OpenSkill's own.
//!
//! On top of the model:
//! - [`display`]: the whole number players see, 500 for a new player and never
//!   under 100; none during the first [`PLACEMENT_MATCHES`] matches.
//! - [`Model::win_chances`]: each team's chance to win.
//! - [`Model::decay`]: uncertainty grows with time since the last match; the
//!   mean doesn't move.
//! - [`Model::new_season`]: a new season keeps the mean and raises the
//!   uncertainty.
//! - [`Model::rate_weighted`]: a substitute's change scaled by their share of
//!   the time played.

/// Matches before a player is shown a rating.
pub const PLACEMENT_MATCHES: u32 = 5;
/// The displayed rating of a new player (`mu - 3 sigma` = 0).
pub const DISPLAY_BASE: f64 = 500.0;
/// Display points per unit of `mu - 3 sigma`.
pub const DISPLAY_SCALE: f64 = 20.0;
/// The lowest displayed rating.
pub const DISPLAY_FLOOR: u16 = 100;
/// The highest displayed rating: the wire's `0xFFFF` means none.
pub const DISPLAY_CEILING: u16 = 0xFFFE;

/// A belief about a player's skill.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rating {
    /// The mean.
    pub mu: f64,
    /// The uncertainty (one standard deviation).
    pub sigma: f64,
}

/// How seasons work for a rating group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Seasons {
    /// One season, until staff start a new one (the default).
    #[default]
    None,
    /// A new season each calendar month (UTC).
    Monthly,
}

impl Seasons {
    /// Parses `none` or `monthly` (any case).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "monthly" => Some(Self::Monthly),
            _ => None,
        }
    }

    /// The name of the season at `now` (seconds since the Unix epoch), given
    /// how many seasons staff have started by hand (`manual`): `s<manual>`,
    /// or, monthly, `YYYY-MM` followed by `.<manual>` once staff have started
    /// one by hand.
    pub fn season_at(self, now: u64, manual: u32) -> String {
        match self {
            Self::None => format!("s{manual}"),
            Self::Monthly => {
                let (y, m) = year_month(now);
                if manual == 0 {
                    format!("{y:04}-{m:02}")
                } else {
                    format!("{y:04}-{m:02}.{manual}")
                }
            }
        }
    }
}

/// The UTC year and month of a Unix time.
fn year_month(secs: u64) -> (i64, u32) {
    // days since 1970-01-01 to a civil date (Howard Hinnant's algorithm)
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m)
}

/// The model's constants. [`Model::default`] is OpenSkill's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Model {
    /// A new player's mean.
    pub mu: f64,
    /// A new player's uncertainty.
    pub sigma: f64,
    /// The spread of one game's performance around skill.
    pub beta: f64,
    /// The smallest factor an update may shrink a variance by.
    pub kappa: f64,
    /// Uncertainty added to every player before each update, so ratings
    /// keep moving; 0 for none.
    pub tau: f64,
    /// Uncertainty added per day without a match ([`Model::decay`]).
    pub decay_per_day: f64,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            mu: 25.0,
            sigma: 25.0 / 3.0,
            beta: 25.0 / 6.0,
            kappa: 0.0001,
            tau: 25.0 / 300.0,
            decay_per_day: 0.25,
        }
    }
}

/// Why a rating update can't be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RateError {
    /// Fewer than 2 teams, or a team with no players.
    Teams,
    /// `ranks` (or `weights`) doesn't have one entry per team (player).
    Shape,
    /// A rating, rank or weight that isn't a finite number in range.
    Value,
}

impl std::fmt::Display for RateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Teams => "a match needs 2 or more teams, each with a player",
            Self::Shape => "one rank per team and one weight per player",
            Self::Value => "a rating, rank or weight out of range",
        })
    }
}

impl std::error::Error for RateError {}

impl Model {
    /// A new player's rating.
    pub fn rating(&self) -> Rating {
        Rating {
            mu: self.mu,
            sigma: self.sigma,
        }
    }

    /// The ratings after a match. `teams[i]` are team `i`'s players and
    /// `ranks[i]` its place: lower is better, equal is a tie (any numbers,
    /// only their order counts). Adds [`Model::tau`] first.
    pub fn rate(
        &self,
        teams: &[Vec<Rating>],
        ranks: &[f64],
    ) -> Result<Vec<Vec<Rating>>, RateError> {
        check(teams, ranks)?;
        let tau2 = self.tau * self.tau;
        let teams: Vec<Vec<Rating>> = teams
            .iter()
            .map(|t| {
                t.iter()
                    .map(|r| Rating {
                        mu: r.mu,
                        sigma: (r.sigma * r.sigma + tau2).sqrt(),
                    })
                    .collect()
            })
            .collect();
        let out = self.plackett_luce(&teams, ranks);
        if out
            .iter()
            .flatten()
            .any(|r| !r.mu.is_finite() || !r.sigma.is_finite())
        {
            return Err(RateError::Value);
        }
        Ok(out)
    }

    /// [`Model::rate`], with each player's change scaled by `weights` (their
    /// share of the time played, 0 to 1): a full-time player gets the whole
    /// change, a substitute who played a third of the match a third of it.
    /// The team still counts in full: every player listed is in their team's
    /// totals, so a substitute and the player they replaced both count
    /// toward the team's strength. To rate a subbed slot as one player,
    /// pass one rating per slot.
    pub fn rate_weighted(
        &self,
        teams: &[Vec<Rating>],
        ranks: &[f64],
        weights: &[Vec<f64>],
    ) -> Result<Vec<Vec<Rating>>, RateError> {
        if weights.len() != teams.len()
            || weights.iter().zip(teams).any(|(w, t)| w.len() != t.len())
        {
            return Err(RateError::Shape);
        }
        if weights.iter().flatten().any(|w| !(0.0..=1.0).contains(w)) {
            return Err(RateError::Value);
        }
        let full = self.rate(teams, ranks)?;
        Ok(teams
            .iter()
            .zip(&full)
            .zip(weights)
            .map(|((before, after), w)| {
                before
                    .iter()
                    .zip(after)
                    .zip(w)
                    .map(|((b, a), w)| Rating {
                        mu: b.mu + w * (a.mu - b.mu),
                        sigma: b.sigma + w * (a.sigma - b.sigma),
                    })
                    .collect()
            })
            .collect())
    }

    /// The update itself, without tau: OpenSkill's `PlackettLuce.rate`.
    fn plackett_luce(&self, teams: &[Vec<Rating>], ranks: &[f64]) -> Vec<Vec<Rating>> {
        let beta2 = self.beta * self.beta;
        // each team: summed mean and variance
        let team: Vec<(f64, f64)> = teams
            .iter()
            .map(|t| {
                (
                    t.iter().map(|r| r.mu).sum(),
                    t.iter().map(|r| r.sigma * r.sigma).sum(),
                )
            })
            .collect();
        let c = team.iter().map(|(_, s2)| s2 + beta2).sum::<f64>().sqrt();
        let n = team.len();
        // ln(sum_q[q]), where sum_q[q] sums exp(mu_i / c) over the teams
        // placed at or below q; kept as logs (log-sum-exp) so that no
        // exp overflows and no quotient becomes 0/0
        let x: Vec<f64> = team.iter().map(|(mu, _)| mu / c).collect();
        let ln_sum_q: Vec<f64> = (0..n)
            .map(|q| {
                let below = || (0..n).filter(move |&i| ranks[i] >= ranks[q]);
                let top = below().map(|i| x[i]).fold(f64::NEG_INFINITY, f64::max);
                top + below().map(|i| (x[i] - top).exp()).sum::<f64>().ln()
            })
            .collect();
        // a[q]: how many teams share q's place
        let a: Vec<f64> = (0..n)
            .map(|q| (0..n).filter(|&i| ranks[i] == ranks[q]).count() as f64)
            .collect();
        teams
            .iter()
            .enumerate()
            .map(|(i, players)| {
                let (_, s2_i) = team[i];
                let (mut omega, mut delta) = (0.0, 0.0);
                for q in (0..n).filter(|&q| ranks[q] <= ranks[i]) {
                    let quotient = (x[i] - ln_sum_q[q]).exp();
                    if q == i {
                        omega += (1.0 - quotient) / a[q];
                    } else {
                        omega -= quotient / a[q];
                    }
                    delta += quotient * (1.0 - quotient) / a[q];
                }
                let gamma = s2_i.sqrt() / c;
                let omega = omega * s2_i / c;
                let delta = delta * gamma * s2_i / (c * c);
                players
                    .iter()
                    .map(|r| {
                        let share = r.sigma * r.sigma / s2_i;
                        Rating {
                            mu: r.mu + share * omega,
                            sigma: r.sigma * (1.0 - share * delta).max(self.kappa).sqrt(),
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// Each team's chance to win, summing to 1: OpenSkill's `predict_win`.
    /// Team `i`'s is the sum, over every other team `j`, of `Φ((μᵢ − μⱼ) /
    /// √(n β² + σᵢ² + σⱼ²))` (team sums, `n` teams), divided by the number
    /// of pairs, `n(n − 1)/2`.
    pub fn win_chances(&self, teams: &[Vec<Rating>]) -> Result<Vec<f64>, RateError> {
        check(teams, &vec![0.0; teams.len()])?;
        let n = teams.len();
        let beta2 = self.beta * self.beta;
        let team: Vec<(f64, f64)> = teams
            .iter()
            .map(|t| {
                (
                    t.iter().map(|r| r.mu).sum(),
                    t.iter().map(|r| r.sigma * r.sigma).sum(),
                )
            })
            .collect();
        let pairs = (n * (n - 1)) as f64 / 2.0;
        let chances: Vec<f64> = (0..n)
            .map(|i| {
                (0..n)
                    .filter(|&j| j != i)
                    .map(|j| {
                        let d = team[i].0 - team[j].0;
                        let s = (n as f64 * beta2 + team[i].1 + team[j].1).sqrt();
                        normal_cdf(d / s)
                    })
                    .sum::<f64>()
                    / pairs
            })
            .collect();
        // they sum to 1 in the model; dividing by the sum removes the
        // normal approximation's last 1e-7, so equal teams are exactly even
        let total: f64 = chances.iter().sum();
        Ok(chances.into_iter().map(|c| c / total).collect())
    }

    /// The rating after `idle_secs` without a match: the uncertainty grows
    /// by [`Model::decay_per_day`] in variance terms (`sigma² + days ×
    /// decay²`), never past a new player's; the mean is unchanged.
    pub fn decay(&self, r: Rating, idle_secs: u64) -> Rating {
        let days = idle_secs as f64 / 86_400.0;
        let grown = (r.sigma * r.sigma + days * self.decay_per_day * self.decay_per_day).sqrt();
        Rating {
            mu: r.mu,
            sigma: grown.min(self.sigma.max(r.sigma)),
        }
    }

    /// The rating a player starts a new season with: the same mean, the
    /// uncertainty raised halfway back to a new player's.
    pub fn new_season(&self, r: Rating) -> Rating {
        Rating {
            mu: r.mu,
            sigma: r.sigma.max((r.sigma + self.sigma) / 2.0),
        }
    }
}

fn check(teams: &[Vec<Rating>], ranks: &[f64]) -> Result<(), RateError> {
    if teams.len() < 2 || teams.iter().any(Vec::is_empty) {
        return Err(RateError::Teams);
    }
    if ranks.len() != teams.len() {
        return Err(RateError::Shape);
    }
    let bad = |r: &Rating| !r.mu.is_finite() || !(r.sigma * r.sigma).is_finite() || r.sigma <= 0.0;
    if teams.iter().flatten().any(bad) || ranks.iter().any(|r| !r.is_finite()) {
        return Err(RateError::Value);
    }
    // team sums that stay finite
    let sums_ok = teams.iter().all(|t| {
        t.iter().map(|r| r.mu).sum::<f64>().is_finite()
            && t.iter().map(|r| r.sigma * r.sigma).sum::<f64>().is_finite()
    });
    if !sums_ok {
        return Err(RateError::Value);
    }
    Ok(())
}

/// The rating a player is shown, or `None` while they are still placing
/// (fewer than [`PLACEMENT_MATCHES`] matches): `500 + 20 × (mu − 3 sigma)`,
/// rounded, at least [`DISPLAY_FLOOR`].
pub fn display(r: Rating, games: u32) -> Option<u16> {
    (games >= PLACEMENT_MATCHES).then(|| shown(r))
}

/// The displayed number for a rating, placement aside. A rating that isn't
/// a finite number shows the floor.
pub fn shown(r: Rating) -> u16 {
    let v = (DISPLAY_BASE + DISPLAY_SCALE * (r.mu - 3.0 * r.sigma)).round();
    if v.is_nan() {
        return DISPLAY_FLOOR;
    }
    v.clamp(f64::from(DISPLAY_FLOOR), f64::from(DISPLAY_CEILING)) as u16
}

/// A team's displayed rating: the average of its players' (placing players
/// counted at what they would show).
pub fn team_display(team: &[Rating]) -> Option<u16> {
    if team.is_empty() {
        return None;
    }
    let sum: f64 = team.iter().map(|r| f64::from(shown(*r))).sum();
    Some((sum / team.len() as f64).round() as u16)
}

/// The standard normal cumulative distribution.
pub fn normal_cdf(x: f64) -> f64 {
    0.5 * erfc(-x / std::f64::consts::SQRT_2)
}

/// The complementary error function, to a relative error under 1.2e-7:
/// the Chebyshev fit `erfcc` of Press, Teukolsky, Vetterling and Flannery,
/// *Numerical Recipes in C*, 2nd ed. (1992), section 6.2, whose constants
/// these are.
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let poly = -z * z - 1.265_512_23
        + t * (1.000_023_68
            + t * (0.374_091_96
                + t * (0.096_784_18
                    + t * (-0.186_288_06
                        + t * (0.278_868_07
                            + t * (-1.135_203_98
                                + t * (1.488_515_87 + t * (-0.822_152_23 + t * 0.170_872_77))))))));
    let r = t * poly.exp();
    if x >= 0.0 { r } else { 2.0 - r }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn year_month_of_known_days() {
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(951_782_400), (2000, 2)); // 2000-02-29
        assert_eq!(year_month(1_798_761_599), (2026, 12)); // 2026-12-31 23:59:59
        assert_eq!(year_month(1_798_761_600), (2027, 1));
    }

    #[test]
    fn the_normal_cdf_is_close() {
        assert!((normal_cdf(0.0) - 0.5).abs() < 1e-7);
        assert!((normal_cdf(1.0) - 0.841_344_746).abs() < 1e-7);
        assert!((normal_cdf(-1.96) - 0.024_997_895).abs() < 1e-7);
    }
}
