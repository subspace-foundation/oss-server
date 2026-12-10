//! The rating model against OpenSkill's published Plackett-Luce values, and
//! what is built on it: the displayed rating, placement, win chances, decay,
//! seasons and substitutes' weighting.
//!
//! The reference values are openskill.js's Plackett-Luce tests
//! (`src/models/__tests__/plackett-luce.test.ts`), which rate with the
//! library's defaults and no tau; the `c` and `sum_q` checks of
//! openskill.py's tests agree with them.

use oss_mm::rating::{
    DISPLAY_FLOOR, Model, PLACEMENT_MATCHES, RateError, Rating, Seasons, display, shown,
    team_display,
};

/// OpenSkill's defaults, with no tau, as the reference tests rate.
fn reference() -> Model {
    Model {
        tau: 0.0,
        ..Model::default()
    }
}

fn r(mu: f64, sigma: f64) -> Rating {
    Rating { mu, sigma }
}

fn close(got: Rating, want: (f64, f64)) {
    assert!(
        (got.mu - want.0).abs() < 1e-6 && (got.sigma - want.1).abs() < 1e-6,
        "got {got:?}, want {want:?}"
    );
}

/// `n` single-player teams of new players, finishing in order.
fn ffa(n: usize) -> Vec<Vec<Rating>> {
    let m = reference();
    let teams = vec![vec![m.rating()]; n];
    let ranks: Vec<f64> = (0..n).map(|i| i as f64).collect();
    m.rate(&teams, &ranks).expect("rate")
}

#[test]
fn two_players_match_openskill() {
    let out = ffa(2);
    close(out[0][0], (27.63523138347365, 8.065506316323548));
    close(out[1][0], (22.36476861652635, 8.065506316323548));
}

#[test]
fn three_teams_match_openskill() {
    let out = ffa(3);
    close(out[0][0], (27.868876552746237, 8.204837030780652));
    close(out[1][0], (25.717219138186557, 8.057829747583874));
    close(out[2][0], (21.413904309067206, 8.057829747583874));
}

#[test]
fn four_teams_match_openskill() {
    let out = ffa(4);
    close(out[0][0], (27.795084971874736, 8.263160757613477));
    close(out[1][0], (26.552824984374855, 8.179213704945203));
    close(out[2][0], (24.68943500312503, 8.083731307186588));
    close(out[3][0], (20.96265504062538, 8.083731307186588));
}

#[test]
fn teams_of_different_sizes_match_openskill() {
    let m = reference();
    let new = m.rating();
    let teams = vec![vec![new; 3], vec![new], vec![new; 2]];
    let out = m.rate(&teams, &[0.0, 1.0, 2.0]).expect("rate");
    for p in &out[0] {
        close(*p, (25.939870821784513, 8.247641552260456));
    }
    close(out[1][0], (27.21366020491262, 8.274321317985242));
    for p in &out[2] {
        close(*p, (21.84646897330287, 8.213058173195341));
    }
}

/// openskill.py's `tests/models/data/plackettluce.json`: its model is
/// `PlackettLuce(mu, sigma)` with these values and the library's other
/// defaults (tau 25/300 added before the update), every player a new one.
fn openskill_py() -> Model {
    Model {
        mu: 20.35125162611535,
        sigma: 8.33148112355601,
        ..Model::default()
    }
}

#[test]
fn one_against_two_matches_openskill_py() {
    let m = openskill_py();
    let new = m.rating();
    let out = m
        .rate(&[vec![new], vec![new; 2]], &[0.0, 1.0])
        .expect("rate");
    close(out[0][0], (23.855123082692877, 8.22447878583752));
    for p in &out[1] {
        close(*p, (16.84738016953782, 8.179571171464575));
    }
}

/// A tie: ranks [1, 2, 1], teams of 1, 2 and 3 players. Pins the share a
/// tied place splits (A_q).
#[test]
fn a_tie_matches_openskill_py() {
    let m = openskill_py();
    let new = m.rating();
    let out = m
        .rate(&[vec![new], vec![new; 2], vec![new; 3]], &[1.0, 2.0, 1.0])
        .expect("rate");
    close(out[0][0], (21.63766806988004, 8.310709773172306));
    for p in &out[1] {
        close(*p, (19.53956360838512, 8.268148437657915));
    }
    for p in &out[2] {
        close(*p, (19.87652320008089, 8.237522411103104));
    }
}

/// kappa bounds how far one update may shrink a variance: 20 equal players,
/// the last placed so uncertain that the update would take more than all of
/// its variance, keeps sqrt(kappa) of its sigma.
#[test]
fn kappa_bounds_the_shrinking() {
    let m = reference();
    let mut teams = vec![vec![r(25.0, 0.01)]; 19];
    teams.push(vec![r(25.0, 100.0)]);
    let ranks: Vec<f64> = (0..20).map(f64::from).collect();
    let out = m.rate(&teams, &ranks).expect("rate");
    let last = out[19][0];
    assert!(
        (last.sigma - 100.0 * m.kappa.sqrt()).abs() < 1e-9,
        "{last:?}"
    );
}

#[test]
fn extreme_ratings_stay_finite_or_are_refused() {
    let m = reference();
    // means far apart: no overflow in exp(mu / c)
    for mu in [1e6, -1e6] {
        let out = m
            .rate(&[vec![r(mu, 8.0)], vec![m.rating()]], &[0.0, 1.0])
            .expect("rate");
        for p in out.iter().flatten() {
            assert!(p.mu.is_finite() && p.sigma.is_finite(), "{mu}: {p:?}");
        }
    }
    let out = m
        .rate(&[vec![r(1e6, 8.0)], vec![r(-1e6, 8.0)]], &[1.0, 0.0])
        .expect("rate");
    assert!(
        out.iter()
            .flatten()
            .all(|p| p.mu.is_finite() && p.sigma.is_finite())
    );
    // a variance that isn't finite is refused, not turned into NaN
    for sigma in [1e200, f64::INFINITY] {
        assert_eq!(
            m.rate(&[vec![r(25.0, sigma)], vec![m.rating()]], &[0.0, 1.0]),
            Err(RateError::Value),
            "{sigma}"
        );
    }
    assert_eq!(
        m.win_chances(&[vec![r(25.0, 1e200)], vec![m.rating()]]),
        Err(RateError::Value)
    );
    // and a rating that isn't a number shows the floor
    assert_eq!(shown(r(f64::NAN, 1.0)), DISPLAY_FLOOR);
    assert_eq!(shown(r(f64::INFINITY, 1.0)), 0xFFFE);
}

/// predict_win against the formula, computed independently (Python's
/// math.erf): pins the n β² term for 2, 3 and 4 teams.
#[test]
fn win_chances_match_the_formula() {
    let m = Model::default();
    let near = |got: Vec<f64>, want: &[f64]| {
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-6, "got {got:?}, want {want:?}");
        }
    };
    near(
        m.win_chances(&[vec![r(30.0, 4.0)], vec![r(25.0, 5.0)]])
            .expect("chances"),
        &[0.7172158104792947, 0.2827841895207053],
    );
    near(
        m.win_chances(&[vec![r(30.0, 4.0)], vec![r(25.0, 5.0)], vec![r(20.0, 6.0)]])
            .expect("chances"),
        &[0.5114530762842575, 0.3276778143371607, 0.16086910937858184],
    );
    near(
        m.win_chances(&[
            vec![r(28.0, 3.0), r(22.0, 7.0)],
            vec![r(26.0, 4.0), r(24.0, 4.0)],
            vec![r(20.0, 6.0), r(31.0, 2.0)],
            vec![r(25.0, 8.333), r(25.0, 8.333)],
        ])
        .expect("chances"),
        &[
            0.24486676272911814,
            0.24441588476293874,
            0.26493392542145083,
            0.24578342708649226,
        ],
    );
}

#[test]
fn ranks_are_an_order_not_values() {
    let m = reference();
    let teams = vec![vec![m.rating()]; 3];
    let a = m.rate(&teams, &[0.0, 1.0, 2.0]).expect("rate");
    let b = m.rate(&teams, &[10.0, 20.0, 35.5]).expect("rate");
    assert_eq!(a, b);
    // the order of the list doesn't matter, only the ranks
    let c = m.rate(&teams, &[2.0, 0.0, 1.0]).expect("rate");
    assert_eq!(c[1], a[0]);
    assert_eq!(c[2], a[1]);
    assert_eq!(c[0], a[2]);
}

#[test]
fn a_tie_between_equals_changes_no_mean() {
    let m = reference();
    let teams = vec![vec![m.rating()]; 2];
    let out = m.rate(&teams, &[1.0, 1.0]).expect("rate");
    assert!((out[0][0].mu - 25.0).abs() < 1e-9 && (out[1][0].mu - 25.0).abs() < 1e-9);
    assert!(out[0][0].sigma < m.sigma, "a game still teaches something");
    // a tie between unequals pulls them together
    let out = m
        .rate(&[vec![r(35.0, 8.0)], vec![r(15.0, 8.0)]], &[1.0, 1.0])
        .expect("rate");
    assert!(out[0][0].mu < 35.0 && out[1][0].mu > 15.0);
}

#[test]
fn teammates_share_the_change_by_their_uncertainty() {
    let m = reference();
    let sure = r(25.0, 2.0);
    let unsure = r(25.0, 8.0);
    let out = m
        .rate(
            &[vec![sure, unsure], vec![m.rating(), m.rating()]],
            &[0.0, 1.0],
        )
        .expect("rate");
    let (ds, du) = (out[0][0].mu - 25.0, out[0][1].mu - 25.0);
    assert!(ds > 0.0 && du > 0.0);
    assert!(
        (du / ds - 16.0).abs() < 1e-9,
        "the change goes by variance: {ds} {du}"
    );
}

#[test]
fn tau_is_added_before_the_update() {
    let with = Model::default();
    let without = reference();
    let teams = vec![vec![with.rating()]; 2];
    let a = with.rate(&teams, &[0.0, 1.0]).expect("rate");
    let b = without.rate(&teams, &[0.0, 1.0]).expect("rate");
    assert!(a[0][0].sigma > b[0][0].sigma);
    // the same as rating players whose sigma already has tau in it
    let grown = Rating {
        mu: 25.0,
        sigma: (with.sigma * with.sigma + with.tau * with.tau).sqrt(),
    };
    let c = without
        .rate(&[vec![grown], vec![grown]], &[0.0, 1.0])
        .expect("rate");
    close(a[0][0], (c[0][0].mu, c[0][0].sigma));
}

#[test]
fn bad_input_is_refused() {
    let m = Model::default();
    let p = m.rating();
    assert_eq!(m.rate(&[vec![p]], &[0.0]), Err(RateError::Teams));
    assert_eq!(
        m.rate(&[vec![p], vec![]], &[0.0, 1.0]),
        Err(RateError::Teams)
    );
    assert_eq!(m.rate(&[vec![p], vec![p]], &[0.0]), Err(RateError::Shape));
    assert_eq!(
        m.rate(&[vec![p], vec![r(f64::NAN, 1.0)]], &[0.0, 1.0]),
        Err(RateError::Value)
    );
    assert_eq!(
        m.rate(&[vec![p], vec![r(25.0, 0.0)]], &[0.0, 1.0]),
        Err(RateError::Value)
    );
    assert_eq!(
        m.rate_weighted(&[vec![p], vec![p]], &[0.0, 1.0], &[vec![1.0], vec![1.5]]),
        Err(RateError::Value)
    );
    assert_eq!(
        m.rate_weighted(&[vec![p], vec![p]], &[0.0, 1.0], &[vec![1.0]]),
        Err(RateError::Shape)
    );
}

#[test]
fn the_displayed_rating_starts_at_500_and_never_goes_under_100() {
    let m = Model::default();
    assert_eq!(shown(m.rating()), 500);
    assert_eq!(shown(r(30.0, 5.0)), 500 + 20 * 15);
    assert_eq!(shown(r(0.0, 8.0)), DISPLAY_FLOOR);
    assert_eq!(shown(r(-100.0, 8.0)), DISPLAY_FLOOR);
    assert_eq!(shown(r(1e9, 1.0)), 0xFFFE, "never the wire's none");
}

#[test]
fn placement_shows_no_rating_for_five_matches() {
    let p = r(30.0, 5.0);
    for games in 0..PLACEMENT_MATCHES {
        assert_eq!(display(p, games), None, "{games} games");
    }
    assert_eq!(display(p, PLACEMENT_MATCHES), Some(800));
}

#[test]
fn a_teams_rating_is_its_average() {
    assert_eq!(
        team_display(&[r(30.0, 5.0), r(25.0, 25.0 / 3.0)]),
        Some(650)
    );
    assert_eq!(team_display(&[]), None);
}

#[test]
fn win_chances_come_from_the_model() {
    let m = Model::default();
    let even = m
        .win_chances(&[vec![m.rating()], vec![m.rating()]])
        .expect("chances");
    assert!((even[0] - 0.5).abs() < 1e-9 && (even[1] - 0.5).abs() < 1e-9);
    for n in 2..=4 {
        let teams: Vec<Vec<Rating>> = (0..n)
            .map(|i| vec![r(20.0 + 4.0 * i as f64, 4.0); 2])
            .collect();
        let c = m.win_chances(&teams).expect("chances");
        assert!(
            (c.iter().sum::<f64>() - 1.0).abs() < 1e-9,
            "{n} teams: {c:?}"
        );
        assert!(
            c.windows(2).all(|w| w[0] < w[1]),
            "the stronger team is likelier: {c:?}"
        );
    }
    // a much stronger team is nearly sure to win
    let c = m
        .win_chances(&[vec![r(40.0, 1.0)], vec![r(10.0, 1.0)]])
        .expect("chances");
    assert!(c[0] > 0.99);
}

#[test]
fn decay_raises_the_uncertainty_and_keeps_the_mean() {
    let m = Model::default();
    let p = r(31.0, 2.0);
    assert_eq!(m.decay(p, 0), p);
    let month = m.decay(p, 30 * 86_400);
    assert_eq!(month.mu, 31.0);
    let want = (4.0 + 30.0 * m.decay_per_day * m.decay_per_day).sqrt();
    assert!((month.sigma - want).abs() < 1e-12);
    let years = m.decay(p, 10 * 365 * 86_400);
    assert_eq!(years.sigma, m.sigma, "never past a new player's");
}

#[test]
fn a_new_season_keeps_the_mean_and_raises_the_uncertainty() {
    let m = Model::default();
    let p = r(31.0, 2.0);
    let s = m.new_season(p);
    assert_eq!(s.mu, 31.0);
    assert!((s.sigma - (2.0 + m.sigma) / 2.0).abs() < 1e-12);
    // a still-uncertain player isn't made more certain
    let unsure = r(20.0, 9.0);
    assert_eq!(m.new_season(unsure), unsure);
}

#[test]
fn seasons_are_off_by_default_and_monthly_on_request() {
    assert_eq!(Seasons::default(), Seasons::None);
    assert_eq!(Seasons::parse(" Monthly "), Some(Seasons::Monthly));
    assert_eq!(Seasons::parse("none"), Some(Seasons::None));
    assert_eq!(Seasons::parse("weekly"), None);
    let dec = 1_796_083_200; // 2026-12-01 UTC
    let jan = 1_798_761_600; // 2027-01-01 UTC
    assert_eq!(Seasons::None.season_at(dec, 0), "s0");
    assert_eq!(
        Seasons::None.season_at(jan, 0),
        "s0",
        "no new season with time"
    );
    assert_eq!(Seasons::None.season_at(jan, 2), "s2", "staff started two");
    assert_eq!(Seasons::Monthly.season_at(dec, 0), "2026-12");
    assert_eq!(Seasons::Monthly.season_at(jan - 1, 0), "2026-12");
    assert_eq!(Seasons::Monthly.season_at(jan, 0), "2027-01");
    assert_eq!(Seasons::Monthly.season_at(jan, 1), "2027-01.1");
}

#[test]
fn a_substitutes_change_is_scaled_by_time_played() {
    let m = Model::default();
    let p = m.rating();
    let teams = vec![vec![p, p], vec![p, p]];
    let full = m.rate(&teams, &[0.0, 1.0]).expect("rate");
    let w = m
        .rate_weighted(&teams, &[0.0, 1.0], &[vec![1.0, 1.0 / 3.0], vec![0.0, 1.0]])
        .expect("rate");
    assert_eq!(w[0][0], full[0][0], "a full-time player gets it all");
    assert!((w[0][1].mu - (p.mu + (full[0][1].mu - p.mu) / 3.0)).abs() < 1e-12);
    assert!((w[0][1].sigma - (p.sigma + (full[0][1].sigma - p.sigma) / 3.0)).abs() < 1e-12);
    assert_eq!(w[1][0], p, "no time, no change");
    assert_eq!(w[1][1], full[1][1]);
}
