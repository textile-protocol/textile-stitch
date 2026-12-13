// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! Pricing. The operator runs a two-sided book around the feed mid: a bid (buy
//! collateral below mid — "buy low") and an ask (sell collateral above mid —
//! "sell high"). The spread on each side is the operator's own strategy,
//! expressed however they prefer, and each side its own way: relative basis
//! points, or an absolute amount in collateral per debt (cNGN per USDT on a
//! forward pool). See [`Spread`].
//!
//! Atomic math is integer/U256; only the price (a small-magnitude float) is
//! scaled to an integer, so amounts stay exact for any token decimals.

use alloy_primitives::U256;

/// Fixed-point scale applied to the feed price before integer math.
const PRICE_SCALE: u128 = 1_000_000_000; // 1e9

fn ten_pow(n: u8) -> U256 {
    let mut v = U256::from(1u8);
    for _ in 0..n {
        v *= U256::from(10u8);
    }
    v
}

/// How an operator expresses the spread on one side of the book. Each side
/// (bid/ask) carries its own, so strategies can be asymmetric.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Spread {
    /// Relative, in basis points off the mid. Orientation-independent:
    /// `Bps(50.0)` is 0.5% either way. Fractions are allowed (`Bps(1.5)`).
    /// Config validation only lets a finite, non-negative value in, and a bid
    /// below 10,000 ([`crate::config::Config`]); the price functions below
    /// still treat anything else as unusable rather than trusting that.
    Bps(f64),
    /// Absolute, in collateral per debt: cNGN per USDT on a forward pool, the
    /// readable "local currency per dollar"; USDT per cNGN on a reversed one
    /// (USDT collateral). Applied so the bid always buys cheaper and the ask
    /// always sells dearer, regardless of how the feed is quoted.
    Abs(f64),
    /// [`Spread::Abs`] with a floor in bps. A fixed absolute offset is fewer
    /// bps the further the collateral weakens (1 cNGN per USDT is 6.5 bps at
    /// 1530, 3.3 bps at 3000), so the side prices at whichever of the two is
    /// further from the mid. `min_bps` is the pool's `min_spread_bps`.
    AbsMin { abs: f64, min_bps: u32 },
}

impl Spread {
    /// `abs` as configured, floored at `min_bps` when the pool sets one.
    pub fn absolute(abs: f64, min_bps: Option<u32>) -> Self {
        match min_bps {
            Some(min_bps) => Self::AbsMin { abs, min_bps },
            None => Self::Abs(abs),
        }
    }
}

/// Bid price (USDT per cNGN) for buying collateral *below* the mid — buy low.
pub fn bid_price(mid: f64, spread: Spread) -> f64 {
    match spread {
        // `f64::min` returns the other operand for a NaN, so a NaN spread
        // prices the bid at zero (unusable), never at the mid.
        Spread::Bps(b) => mid * (1.0 - b.min(10_000.0) / 10_000.0),
        // delta is collateral per debt; cheaper collateral ⇒ more per debt ⇒ +delta.
        Spread::Abs(d) => {
            let coll_per_debt = 1.0 / mid + d;
            if coll_per_debt > 0.0 {
                1.0 / coll_per_debt
            } else {
                0.0
            }
        }
        // The lower bid is the wider one. `min` would pass a NaN through on
        // either argument; both are finite for a positive finite mid.
        Spread::AbsMin { abs, min_bps } => {
            bid_price(mid, Spread::Abs(abs)).min(bid_price(mid, Spread::Bps(f64::from(min_bps))))
        }
    }
}

/// Ask price (USDT per cNGN) for selling collateral *above* the mid — sell high.
pub fn ask_price(mid: f64, spread: Spread) -> f64 {
    match spread {
        Spread::Bps(b) => mid * (1.0 + b / 10_000.0),
        Spread::Abs(d) => {
            let coll_per_debt = 1.0 / mid - d;
            if coll_per_debt > 0.0 {
                1.0 / coll_per_debt
            } else {
                0.0
            }
        }
        // The higher ask is the wider one, except that an absolute offset at
        // or past the mid's own collateral-per-debt prices to 0 (unusable),
        // which the floor must not turn into a usable price.
        Spread::AbsMin { abs, min_bps } => match ask_price(mid, Spread::Abs(abs)) {
            a if a > 0.0 => a.max(ask_price(mid, Spread::Bps(f64::from(min_bps)))),
            unusable => unusable,
        },
    }
}

/// Per-tick guard on TWAP-centered quotes: never post a side more than the
/// configured deviation *through* the instantaneous feed. A smoothed center
/// deliberately lags spot — that is the whole point (sell into spikes above
/// the reverting mean) — but on a move that persists, an unguarded ask keeps
/// selling further and further below the market, every tick, until the
/// average catches up. The guard bounds that: the ask never posts more than
/// the deviation below spot, the bid never more than it above, so a trend's
/// worst case is a known, tuned cost instead of the full move.
///
/// The clamp is one-sided per side and can only move a quote AWAY from being
/// picked off (ask up, bid down). A glitched feed print therefore can't drag
/// a quote toward it: a bad high print lifts the ask (unfillable, harmless)
/// and leaves the bid on the smoothed center; a bad low print mirrors that.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpotDeviationGuard {
    /// Lowest allowed ask: `spot × (1 − deviation)`.
    pub ask_floor: f64,
    /// Highest allowed bid: `spot × (1 + deviation)`.
    pub bid_cap: f64,
}

impl SpotDeviationGuard {
    pub fn new(spot: f64, max_deviation_bps: u32) -> Self {
        let dev = f64::from(max_deviation_bps) / 10_000.0;
        Self {
            ask_floor: spot * (1.0 - dev),
            bid_cap: spot * (1.0 + dev),
        }
    }

    /// The bid, clamped down to at most `deviation` above spot.
    pub fn clamp_bid(&self, bid: f64) -> f64 {
        bid.min(self.bid_cap)
    }

    /// The ask, clamped up to at least `deviation` below spot.
    pub fn clamp_ask(&self, ask: f64) -> f64 {
        ask.max(self.ask_floor)
    }
}

/// `(input_debt_atomic, output_collateral_atomic)` for a BUY order at `bid`
/// (USDT per cNGN): the operator pays `size_debt_atomic` of debt (USDT) and
/// buys `size / bid` of collateral (cNGN).
pub fn buy_amounts_at(
    bid: f64,
    size_debt_atomic: u128,
    debt_decimals: u8,
    collateral_decimals: u8,
) -> (U256, U256) {
    let bid_scaled = (bid * PRICE_SCALE as f64).round() as u128;
    let input = U256::from(size_debt_atomic);
    if bid_scaled == 0 {
        return (input, U256::ZERO);
    }
    // output = input × 10^coll × PRICE_SCALE / (bid_scaled × 10^debt)
    let numerator = input * ten_pow(collateral_decimals) * U256::from(PRICE_SCALE);
    let denominator = U256::from(bid_scaled) * ten_pow(debt_decimals);
    (input, numerator / denominator)
}

/// Smallest collateral input whose ask output is at least `target_debt_atomic`.
///
/// Ask ladders are configured in debt units but funded in collateral. This
/// conversion rounds collateral up so the final integer-priced ask cannot land
/// one atomic debt unit below the configured ladder floor.
pub fn collateral_for_debt_ceil_at(
    ask: f64,
    target_debt_atomic: u128,
    debt_decimals: u8,
    collateral_decimals: u8,
) -> U256 {
    let ask_scaled = (ask * PRICE_SCALE as f64).round() as u128;
    if ask_scaled == 0 {
        return U256::ZERO;
    }
    // input = ceil(target × PRICE_SCALE × 10^coll / (ask × 10^debt))
    let numerator =
        U256::from(target_debt_atomic) * U256::from(PRICE_SCALE) * ten_pow(collateral_decimals);
    let denominator = U256::from(ask_scaled) * ten_pow(debt_decimals);
    let quotient = numerator / denominator;
    quotient + U256::from((numerator % denominator != U256::ZERO) as u8)
}

/// `(input_collateral_atomic, output_debt_atomic)` for an ASK order at `ask`
/// (USDT per cNGN): the operator sells `size_collateral_atomic` of collateral
/// (cNGN) for `size × ask` of debt (USDT). The mirror of [`buy_amounts_at`].
pub fn sell_amounts_at(
    ask: f64,
    size_collateral_atomic: u128,
    debt_decimals: u8,
    collateral_decimals: u8,
) -> (U256, U256) {
    let ask_scaled = (ask * PRICE_SCALE as f64).round() as u128;
    let input = U256::from(size_collateral_atomic);
    // output = input × ask × 10^debt / (PRICE_SCALE × 10^coll)
    let numerator = input * U256::from(ask_scaled) * ten_pow(debt_decimals);
    let denominator = U256::from(PRICE_SCALE) * ten_pow(collateral_decimals);
    (input, numerator / denominator)
}

/// Oracle rate the blue-leg strategy values debt in: collateral-atomic per
/// debt-atomic, RAY-scaled. Derived from the same feed (`feed_price` is debt
/// per collateral, human), inverted and decimal-adjusted:
/// `RAY × 10^coll / (feed_price × 10^debt)`.
pub fn oracle_rate_ray(feed_price: f64, debt_decimals: u8, collateral_decimals: u8) -> U256 {
    let price_scaled = (feed_price * PRICE_SCALE as f64).round() as u128;
    if price_scaled == 0 {
        return U256::ZERO;
    }
    let ray = ten_pow(27);
    let numerator = ray * ten_pow(collateral_decimals) * U256::from(PRICE_SCALE);
    let denominator = U256::from(price_scaled) * ten_pow(debt_decimals);
    numerator / denominator
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buy_one_to_one_is_exact() {
        // bid 1.0, equal 6dp decimals: 1000 USDT buys 1000 cNGN.
        let (input, output) = buy_amounts_at(1.0, 1_000_000_000, 6, 6);
        assert_eq!(input, U256::from(1_000_000_000u64));
        assert_eq!(output, U256::from(1_000_000_000u64));
    }

    #[test]
    fn buy_below_mid_gets_more_collateral() {
        // bid 0.98 → 1000 USDT buys 1000/0.98 = 1020.408… cNGN.
        let (input, output) = buy_amounts_at(0.98, 1_000_000_000, 6, 6);
        assert_eq!(input, U256::from(1_000_000_000u64));
        assert_eq!(output, U256::from(1_020_408_163u64));
        assert!(output > input);
    }

    #[test]
    fn buy_normalizes_across_decimals() {
        // cNGN 18dp, USDT 6dp, bid 1.0: 1 USDT (1e6) buys 1 cNGN (1e18).
        let (input, output) = buy_amounts_at(1.0, 1_000_000, 6, 18);
        assert_eq!(input, U256::from(1_000_000u64));
        assert_eq!(output, U256::from(1_000_000_000_000_000_000u128));
    }

    #[test]
    fn sell_one_to_one_is_exact() {
        let (input, output) = sell_amounts_at(1.0, 1_000_000_000, 6, 6);
        assert_eq!(input, U256::from(1_000_000_000u64));
        assert_eq!(output, U256::from(1_000_000_000u64));
    }

    #[test]
    fn sell_above_mid_demands_more_debt() {
        // ask 1.02 → 1000 cNGN sells for 1020 USDT.
        let (_input, output) = sell_amounts_at(1.02, 1_000_000_000, 6, 6);
        assert_eq!(output, U256::from(1_020_000_000u64));
    }

    #[test]
    fn sell_normalizes_across_decimals() {
        // cNGN 18dp, USDT 6dp, ask 1.0: sell 1 cNGN (1e18) → 1 USDT (1e6).
        let (input, output) = sell_amounts_at(1.0, 1_000_000_000_000_000_000, 6, 18);
        assert_eq!(input, U256::from(1_000_000_000_000_000_000u128));
        assert_eq!(output, U256::from(1_000_000u64));
    }

    #[test]
    fn ask_collateral_rounds_up_to_preserve_debt_floor() {
        let target = 500_000_000u128;
        let (_, rounded_down) = buy_amounts_at(3_000.123_456, target, 6, 18);
        let rounded_down = rounded_down.to_string().parse::<u128>().unwrap();
        let (_, old_output) = sell_amounts_at(3_000.123_456, rounded_down, 6, 18);
        let collateral = collateral_for_debt_ceil_at(3_000.123_456, target, 6, 18);
        let collateral = collateral.to_string().parse::<u128>().unwrap();
        let (_, output) = sell_amounts_at(3_000.123_456, collateral, 6, 18);

        assert_eq!(old_output, U256::from(target - 1));
        assert!(output >= U256::from(target));
    }

    #[test]
    fn bps_spread_is_symmetric_off_mid() {
        let bid = bid_price(1.0, Spread::Bps(200.0));
        let ask = ask_price(1.0, Spread::Bps(200.0));
        assert!((bid - 0.98).abs() < 1e-12);
        assert!((ask - 1.02).abs() < 1e-12);
    }

    #[test]
    fn abs_spread_buys_low_and_sells_high() {
        // mid = 0.000723… USDT per cNGN (≈ 1382 soft per stable). A 2-unit
        // spread tightens to 1384/1380 → bid < mid < ask in USDT terms.
        let mid = 1.0 / 1382.0;
        let bid = bid_price(mid, Spread::Abs(2.0));
        let ask = ask_price(mid, Spread::Abs(2.0));
        assert!(bid < mid && mid < ask);
        assert!((bid - 1.0 / 1384.0).abs() < 1e-15);
        assert!((ask - 1.0 / 1380.0).abs() < 1e-15);
    }

    #[test]
    fn an_absolute_spread_prices_at_its_floor_once_the_collateral_weakens() {
        // 1 cNGN per USDT: about 6.5 bps at 1530, about 3.3 bps at 3000.
        let floored = Spread::absolute(1.0, Some(5));
        let strong = 1.0 / 1530.0;
        assert_eq!(
            bid_price(strong, floored),
            bid_price(strong, Spread::Abs(1.0))
        );
        assert_eq!(
            ask_price(strong, floored),
            ask_price(strong, Spread::Abs(1.0))
        );
        let weak = 1.0 / 3000.0;
        assert_eq!(bid_price(weak, floored), bid_price(weak, Spread::Bps(5.0)));
        assert_eq!(ask_price(weak, floored), ask_price(weak, Spread::Bps(5.0)));
        assert!(bid_price(weak, floored) < bid_price(weak, Spread::Abs(1.0)));
        assert!(ask_price(weak, floored) > ask_price(weak, Spread::Abs(1.0)));
    }

    #[test]
    fn a_floor_never_revives_an_ask_past_the_mid() {
        // 2 USDT per cNGN off a 1.5 mid is no ask at all; the floor keeps it so.
        let floored = Spread::absolute(2.0, Some(5));
        assert_eq!(ask_price(1.0 / 1.5, floored), 0.0);
    }

    #[test]
    fn no_floor_is_the_plain_absolute_spread() {
        assert_eq!(Spread::absolute(1.0, None), Spread::Abs(1.0));
    }

    #[test]
    fn guard_is_inactive_while_the_twap_center_tracks_spot() {
        // Spot 3000, center 3001 (well within a 50 bps deviation): both sides
        // quote off the smoothed center untouched.
        let g = SpotDeviationGuard::new(3_000.0, 50);
        let bid = bid_price(3_001.0, Spread::Bps(5.0));
        let ask = ask_price(3_001.0, Spread::Bps(5.0));
        assert_eq!(g.clamp_bid(bid), bid);
        assert_eq!(g.clamp_ask(ask), ask);
    }

    #[test]
    fn guard_lifts_a_lagging_ask_on_a_persistent_up_move() {
        // Spot ran to 3060 (+200 bps) while the center still says 3000: the
        // raw ask (3001.5) would sell ~190 bps below the market every tick.
        // The guard trails it at 50 bps below spot instead.
        let g = SpotDeviationGuard::new(3_060.0, 50);
        let ask = ask_price(3_000.0, Spread::Bps(5.0));
        let clamped = g.clamp_ask(ask);
        assert!((clamped - 3_060.0 * 0.995).abs() < 1e-9);
        assert!(clamped > ask);
        // The bid keeps the smoothed center — deep below spot, it only fills
        // if the move fully reverts, which is the reversion win.
        let bid = bid_price(3_000.0, Spread::Bps(5.0));
        assert_eq!(g.clamp_bid(bid), bid);
    }

    #[test]
    fn guard_drops_a_lagging_bid_on_a_persistent_down_move() {
        let g = SpotDeviationGuard::new(2_940.0, 50);
        let bid = bid_price(3_000.0, Spread::Bps(5.0));
        let clamped = g.clamp_bid(bid);
        assert!((clamped - 2_940.0 * 1.005).abs() < 1e-9);
        assert!(clamped < bid);
        let ask = ask_price(3_000.0, Spread::Bps(5.0));
        assert_eq!(g.clamp_ask(ask), ask);
    }

    #[test]
    fn guard_still_sells_into_a_spike_inside_the_deviation() {
        // The strategy's win: spot spikes +40 bps, the center holds. The ask
        // (center + 5 bps) is ~35 bps below spot — inside the 50 bps budget,
        // so it stays and sells into the spike above the reverting mean.
        let g = SpotDeviationGuard::new(3_000.0 * 1.004, 50);
        let ask = ask_price(3_000.0, Spread::Bps(5.0));
        assert_eq!(g.clamp_ask(ask), ask);
    }

    #[test]
    fn oracle_rate_is_ray_when_balanced() {
        // 1.0 price, equal decimals → exactly RAY (1 collateral per 1 debt).
        let ray: U256 = "1000000000000000000000000000".parse().unwrap();
        assert_eq!(oracle_rate_ray(1.0, 6, 6), ray);
    }

    #[test]
    fn oracle_rate_inverts_and_decimal_adjusts() {
        // debt USDT 6dp, collateral cNGN 18dp. 1 USDT-atomic values
        // debt_in × rate / RAY collateral-atomic. At price 1.0:
        // 1 USDT (1e6) → 1 cNGN (1e18), so rate × 1e6 / RAY == 1e18.
        let rate = oracle_rate_ray(1.0, 6, 18);
        let ray: U256 = "1000000000000000000000000000".parse().unwrap();
        let valued = U256::from(1_000_000u64) * rate / ray;
        assert_eq!(valued, U256::from(1_000_000_000_000_000_000u128));
    }
}
