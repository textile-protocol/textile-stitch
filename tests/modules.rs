// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
use alloy_primitives::{address, U256};
use stitch_bot::{
    config::RfqCapacity,
    modules::{config::DealerConfig, dealer, *},
    pricing::quote::Spread,
    rfq::responder::CorridorBook,
};

const FEED: &str = "http://localhost/price";

fn u(v: u64) -> U256 {
    U256::from(v)
}
fn config() -> ModulesConfig {
    let mut c = ModulesConfig::default();
    c.spreads.enabled = false;
    c
}
fn context() -> Context {
    Context {
        now: 100,
        price: 1.0,
        price_at: 100,
        price_degraded: false,
        price_clamped: false,
        price_off_hours: false,
        balances_at: 100,
        staleness_secs: 10,
        settlement: u(40_000_000),
        corridor: u(60_000_000),
        available_settlement: u(40_000_000),
        available_corridor: u(60_000_000),
        reserved_settlement: U256::ZERO,
        reserved_corridor: U256::ZERO,
        settlement_decimals: 6,
        corridor_decimals: 6,
        max_sell: u(10_000_000),
        base_buy_bps: Some(20),
        base_sell_bps: Some(20),
    }
}
fn book() -> CorridorBook {
    CorridorBook {
        slug: "test".into(),
        collateral: address!("0000000000000000000000000000000000000001"),
        debt: address!("0000000000000000000000000000000000000002"),
        collateral_decimals: 6,
        debt_decimals: 6,
        buy_spread: Some(Spread::Bps(20.0)),
        sell_spread: Some(Spread::Bps(20.0)),
        buy_capacity_debt: Some(RfqCapacity::Wallet),
        sell_capacity_collateral: Some(RfqCapacity::Wallet),
        feed_url: "http://localhost/price".into(),
        staleness_secs: 10,
        curve: None,
        feed_sides: false,
        off_hours: None,
        issuer_spread: None,
        clamped_extra_bps: 10,
    }
}
#[test]
fn inventory_disables_accumulation_at_cap_and_cheapens_unloading() {
    let d = evaluate(&config(), &context(), &[]);
    assert_eq!(d.inventory_bps, Some(6000));
    assert_eq!(d.buy_bps, None);
    assert_eq!(d.sell_bps, Some(5));
    let mut ctx = context();
    ctx.corridor = u(40_000_000);
    ctx.settlement = u(60_000_000);
    let d = evaluate(&config(), &ctx, &[]);
    assert!(d.buy_bps.unwrap() > 20);
    assert!(d.sell_bps.unwrap() < 20);
}
#[test]
fn reservations_do_not_disappear_from_exposure_and_block_new_risk() {
    let mut ctx = context();
    ctx.corridor = u(40_000_000);
    ctx.settlement = u(60_000_000);
    ctx.reserved_settlement = u(1);
    let mut cfg = config();
    cfg.rebalance.enabled = true;
    let d = evaluate(&cfg, &ctx, &[]);
    assert_eq!(d.inventory_bps, Some(4000));
    assert!(d.buy_bps.is_none());
    ctx.corridor = u(80_000_000);
    ctx.reserved_corridor = u(10_000_000);
    let d = evaluate(&cfg, &ctx, &[]);
    assert!(d.rebalance_sell.is_zero());
    assert!(d.inventory_bps.unwrap() > 5000);
}
#[test]
fn stale_future_and_missing_value_fail_closed() {
    for ctx in [
        Context {
            price_at: 89,
            ..context()
        },
        Context {
            price_at: 101,
            ..context()
        },
        Context {
            price_at: 0,
            staleness_secs: u64::MAX,
            ..context()
        },
        Context {
            price_at: 100_000,
            ..context()
        },
        Context {
            price_at: u64::MAX,
            ..context()
        },
        Context {
            balances_at: 96,
            ..context()
        },
        Context {
            price: f64::NAN,
            ..context()
        },
        Context {
            settlement: U256::ZERO,
            corridor: U256::ZERO,
            ..context()
        },
    ] {
        let d = evaluate(&config(), &ctx, &[]);
        assert!(d.blocked);
        assert!(d.buy_bps.is_none());
        assert!(d.sell_bps.is_none());
        assert!(d.rebalance_sell.is_zero());
    }
}
#[test]
fn a_degraded_price_blocks_quotes_and_rebalancing() {
    // A config that would otherwise quote a side and sell down the overweight
    // corridor (60% held against the default target).
    let mut cfg = config();
    cfg.rebalance.enabled = true;
    let live = evaluate(&cfg, &context(), &[]);
    assert!(!live.blocked);
    assert!(live.sell_bps.is_some());
    assert!(!live.rebalance_sell.is_zero());

    let held = Context {
        price_degraded: true,
        ..context()
    };
    let d = evaluate(&cfg, &held, &[]);
    assert!(d.blocked);
    assert!(d.buy_bps.is_none());
    assert!(d.sell_bps.is_none());
    assert!(d.rebalance_sell.is_zero());
    assert!(d.reasons.iter().any(|r| r.contains("degraded")));

    // Stale and degraded at once reads as stale, like the feed gate.
    let d = evaluate(
        &cfg,
        &Context {
            price_at: 89,
            ..held
        },
        &[],
    );
    assert_eq!(d.reasons, vec!["Fresh prices and vault balances required"]);
}

#[tokio::test]
async fn a_degraded_print_never_enters_the_spread_window() {
    let mut cfg = config();
    cfg.spreads.enabled = true;
    cfg.spreads.warmup_secs = 60;
    let now = stitch_bot::time::unix_now();
    let at = |t: u64, price: f64, price_degraded: bool| Context {
        now: t,
        price_at: t,
        balances_at: t,
        price,
        price_degraded,
        ..context()
    };
    // Same three prints twice: a live 1.0, a 1.5 print, a live 1.0. Only the
    // flag on the middle one differs.
    let run = |middle_degraded: bool| {
        let dir =
            std::env::temp_dir().join(format!("stitch-module-degraded-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime::Runtime::new(cfg.clone(), &dir, FEED).unwrap();
        rt.decide(&at(now - 120, 1.0, false));
        let middle = rt.decide(&at(now - 60, 1.5, middle_degraded));
        let last = rt.decide(&at(now, 1.0, false));
        (middle, last, dir)
    };

    let (_, last, dir) = run(false);
    assert!(
        last.volatility_bps > 0,
        "a live 1.5 print widens the window"
    );
    let _ = std::fs::remove_dir_all(dir);

    let (middle, last, dir) = run(true);
    assert!(middle.blocked);
    assert_eq!(last.volatility_bps, 0, "the degraded print was sampled");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn warmup_then_bounded_volatility_never_uses_a_future_point() {
    let mut cfg = config();
    cfg.spreads.enabled = true;
    let cold = evaluate(&cfg, &context(), &[]);
    assert!(!cold.blocked);
    assert_eq!(cold.volatility_bps, cfg.spreads.max_extra_bps);
    let history = [
        PricePoint {
            timestamp: 50,
            price: 1.0,
        },
        PricePoint {
            timestamp: 100,
            price: 0.99,
        },
    ];
    let d = evaluate(&cfg, &context(), &history);
    assert!(!d.blocked);
    assert_eq!(d.volatility_bps, 100);
    let extended = [
        history[0],
        history[1],
        PricePoint {
            timestamp: 101,
            price: 100.0,
        },
    ];
    assert_eq!(d, evaluate(&cfg, &context(), &extended));
}
#[test]
fn a_cold_window_quotes_both_sides_at_the_cap_instead_of_pulling_the_book() {
    // A restart empties the window. The maker must stay on the venue, at the
    // widest buffer the module can add, until the window spans the warmup.
    let mut cfg = config();
    cfg.spreads.enabled = true;
    cfg.spreads.warmup_secs = 120;
    cfg.spreads.max_extra_bps = 5;
    // Spreads in isolation: no inventory skew on either side.
    cfg.inventory.enabled = false;
    let ctx = context();
    let one_sample = [PricePoint {
        timestamp: 100,
        price: 1.0,
    }];
    let warming = |history: &[PricePoint]| {
        let d = evaluate(&cfg, &ctx, history);
        assert!(!d.blocked);
        assert_eq!(d.buy_bps, Some(25));
        assert_eq!(d.sell_bps, Some(25));
        assert!(d.reasons.iter().any(|r| r.starts_with(WARMUP_REASON)));
        d
    };
    warming(&[]);
    warming(&one_sample);
    let short = [
        PricePoint {
            timestamp: 0,
            price: 1.0,
        },
        PricePoint {
            timestamp: 100,
            price: 1.0,
        },
    ];
    warming(&short[1..]);
    // Spanning the warmup with an unchanged price measures zero extra.
    let mut warm_ctx = ctx;
    warm_ctx.now = 130;
    warm_ctx.price_at = 130;
    warm_ctx.balances_at = 130;
    let warm = [
        PricePoint {
            timestamp: 10,
            price: 1.0,
        },
        PricePoint {
            timestamp: 130,
            price: 1.0,
        },
    ];
    let d = evaluate(&cfg, &warm_ctx, &warm);
    assert_eq!(d.buy_bps, Some(20));
    assert_eq!(d.sell_bps, Some(20));
    assert!(!d.reasons.iter().any(|r| r.starts_with(WARMUP_REASON)));
}

fn inventory_aware_config() -> ModulesConfig {
    let mut cfg = ModulesConfig::default();
    cfg.inventory.target_bps = 4000;
    cfg.inventory.max_bps = 8000;
    cfg.inventory.max_skew_bps = 40;
    cfg.spreads.inventory_aware = true;
    cfg.spreads.multiplier = 0.008;
    cfg
}
fn spread_history() -> [PricePoint; 2] {
    // An exact binary range avoids floating-point rounding at an integer bps
    // boundary: 1250 bps * .008 = a 10 bps common volatility buffer.
    [
        PricePoint {
            timestamp: 50,
            price: 1.125,
        },
        PricePoint {
            timestamp: 100,
            price: 1.0,
        },
    ]
}
fn inventory_context(share: u32) -> Context {
    Context {
        corridor: u(u64::from(share) * 10_000),
        settlement: u(u64::from(10_000 - share) * 10_000),
        ..context()
    }
}

#[test]
fn volatility_weighting_tracks_both_sides_of_target_and_preserves_the_inventory_ceiling() {
    let cfg = inventory_aware_config();
    for (share, buy, sell) in [
        (0, Some(5), Some(70)),
        (2000, Some(10), Some(50)),
        (4000, Some(30), Some(30)),
        (6000, Some(50), Some(10)),
        (8000, None, Some(5)),
        (9945, None, Some(5)),
        (10000, None, Some(5)),
    ] {
        let d = evaluate(&cfg, &inventory_context(share), &spread_history());
        assert!(!d.blocked);
        assert_eq!(d.inventory_bps, Some(share));
        assert_eq!(d.volatility_bps, 10);
        assert_eq!((d.buy_bps, d.sell_bps), (buy, sell), "share {share}");
        if share >= cfg.inventory.max_bps {
            assert!(d.buy_limit.is_zero());
        }
    }
}

#[test]
fn weighting_is_opt_in_and_requires_inventory_balancing() {
    let old: ModulesConfig = toml::from_str("[spreads]\nenabled = true").unwrap();
    assert!(!old.spreads.inventory_aware);
    let mut cfg = inventory_aware_config();
    cfg.spreads.inventory_aware = false;
    let ctx = inventory_context(6000);
    let symmetric = evaluate(&cfg, &ctx, &spread_history());
    assert_eq!(
        (symmetric.buy_bps, symmetric.sell_bps),
        (Some(50), Some(15))
    );
    cfg.spreads.inventory_aware = true;
    cfg.inventory.enabled = false;
    let no_inventory = evaluate(&cfg, &ctx, &spread_history());
    assert_eq!(
        (no_inventory.buy_bps, no_inventory.sell_bps),
        (Some(30), Some(30))
    );
    cfg.inventory.enabled = true;
    cfg.spreads.enabled = false;
    let no_spreads = evaluate(&cfg, &ctx, &[]);
    assert_eq!(
        (no_spreads.buy_bps, no_spreads.sell_bps),
        (Some(40), Some(5))
    );
    let restored: ModulesConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(cfg, restored);
}

#[test]
fn weighted_buffers_stay_within_caps_and_keep_paused_sides_closed() {
    let mut cfg = inventory_aware_config();
    cfg.spreads.max_extra_bps = 6;
    let mut ctx = inventory_context(6000);
    let d = evaluate(&cfg, &ctx, &spread_history());
    assert_eq!((d.buy_bps, d.sell_bps), (Some(46), Some(8)));
    ctx.reserved_settlement = u(1);
    assert!(evaluate(&cfg, &ctx, &spread_history()).buy_bps.is_none());
    ctx.reserved_settlement = U256::ZERO;
    ctx.base_buy_bps = None;
    ctx.base_sell_bps = None;
    let d = evaluate(&cfg, &ctx, &spread_history());
    assert_eq!((d.buy_bps, d.sell_bps), (None, None));
    assert!(apply(&book(), &d).buy_capacity_debt.is_none());
    cfg.spreads.max_extra_bps = 0;
    let d = evaluate(&cfg, &inventory_context(6000), &spread_history());
    assert_eq!((d.buy_bps, d.sell_bps), (Some(40), Some(5)));
}

#[test]
fn higher_volatility_increases_the_inventory_bias_without_breaching_floors_or_caps() {
    let mut cfg = inventory_aware_config();
    let ctx = inventory_context(6000);
    let mut prior_bias = 0;
    for multiplier in [0.0, 0.004, 0.008, 0.016, 0.032, 1.0, 10.0] {
        cfg.spreads.multiplier = multiplier;
        let d = evaluate(&cfg, &ctx, &spread_history());
        let buy_extra = d.buy_bps.unwrap() - 40;
        let sell_extra = d.sell_bps.unwrap() - 5;
        assert!(buy_extra <= cfg.spreads.max_extra_bps);
        assert!(sell_extra <= cfg.spreads.max_extra_bps);
        let bias = buy_extra - sell_extra;
        assert!(bias >= prior_bias);
        prior_bias = bias;
        assert!(d.sell_bps.unwrap() >= cfg.inventory.spread_floor_bps);
    }
    // A cold window holds the capped buffer rather than pulling the book.
    let cold = evaluate(&cfg, &ctx, &[]);
    assert!(!cold.blocked);
    assert_eq!(cold.volatility_bps, cfg.spreads.max_extra_bps);
    assert!(
        evaluate(
            &cfg,
            &Context {
                price_at: 89,
                ..ctx
            },
            &spread_history()
        )
        .blocked
    );
    let mut future = spread_history().to_vec();
    future.push(PricePoint {
        timestamp: 101,
        price: 100.0,
    });
    assert_eq!(
        evaluate(&cfg, &ctx, &future),
        evaluate(&cfg, &ctx, &spread_history())
    );
}
#[test]
fn an_off_hours_price_quotes_but_never_rebalances() {
    let mut cfg = config();
    cfg.rebalance.enabled = true;
    cfg.inventory.enabled = true;
    let off = Context {
        price_off_hours: true,
        ..context()
    };
    let live = evaluate(&cfg, &context(), &[]);
    let d = evaluate(&cfg, &off, &[]);
    assert!(!live.rebalance_sell.is_zero());
    assert!(d.rebalance_sell.is_zero());
    assert!(!d.blocked, "quotes still go out, widened by the RFQ path");
    assert_eq!((d.buy_bps, d.sell_bps), (live.buy_bps, live.sell_bps));
    assert!(d.reasons.iter().any(|r| r.contains("Off-hours")));
}

#[tokio::test]
async fn an_off_hours_print_never_enters_the_spread_window() {
    let mut cfg = config();
    cfg.spreads.enabled = true;
    cfg.spreads.warmup_secs = 60;
    let now = stitch_bot::time::unix_now();
    let at = |t: u64, price: f64, off_hours: bool| Context {
        now: t,
        price_at: t,
        balances_at: t,
        price,
        price_off_hours: off_hours,
        ..context()
    };
    let dir =
        std::env::temp_dir().join(format!("stitch-module-off-hours-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let rt = runtime::Runtime::new(cfg.clone(), &dir, FEED).unwrap();
    rt.decide(&at(now - 120, 1.0, false));
    rt.decide(&at(now - 60, 1.5, true));
    let last = rt.decide(&at(now, 1.0, false));
    assert_eq!(last.volatility_bps, 0, "the off-hours print was sampled");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_clamped_price_quotes_but_never_rebalances() {
    let mut cfg = config();
    cfg.rebalance.enabled = true;
    cfg.inventory.enabled = true;
    let clamped = Context {
        price_clamped: true,
        ..context()
    };
    let live = evaluate(&cfg, &context(), &[]);
    let d = evaluate(&cfg, &clamped, &[]);
    assert!(!live.rebalance_sell.is_zero());
    assert!(d.rebalance_sell.is_zero());
    assert!(!d.blocked, "quotes still go out, widened by the RFQ path");
    assert_eq!((d.buy_bps, d.sell_bps), (live.buy_bps, live.sell_bps));
    assert!(d.reasons.iter().any(|r| r.contains("Clamped")));
}

#[tokio::test]
async fn a_clamped_print_never_enters_the_spread_window() {
    let mut cfg = config();
    cfg.spreads.enabled = true;
    cfg.spreads.warmup_secs = 60;
    let now = stitch_bot::time::unix_now();
    let at = |t: u64, price: f64, clamped: bool| Context {
        now: t,
        price_at: t,
        balances_at: t,
        price,
        price_clamped: clamped,
        ..context()
    };
    let dir = std::env::temp_dir().join(format!("stitch-module-clamped-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let rt = runtime::Runtime::new(cfg.clone(), &dir, FEED).unwrap();
    rt.decide(&at(now - 120, 1.0, false));
    let middle = rt.decide(&at(now - 60, 1.5, true));
    let last = rt.decide(&at(now, 1.0, false));
    assert!(!middle.blocked, "a clamped print still quotes");
    assert_eq!(last.volatility_bps, 0, "the clamped print was sampled");
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rebalance_limits_trade_to_nav_fraction_and_quotable_inventory() {
    let mut cfg = config();
    cfg.rebalance.enabled = true;
    assert_eq!(evaluate(&cfg, &context(), &[]).rebalance_sell, u(2_000_000));
    let ctx = Context {
        available_corridor: u(100),
        ..context()
    };
    assert_eq!(evaluate(&cfg, &ctx, &[]).rebalance_sell, u(100));
    let ctx = Context {
        max_sell: u(50),
        ..ctx
    };
    assert_eq!(evaluate(&cfg, &ctx, &[]).rebalance_sell, u(50));
}
#[test]
fn exact_post_trade_check_rejects_even_sub_basis_point_limit_breaches() {
    let cfg = config();
    assert!(!post_buy_allowed(&cfg, &context(), u(1), u(1)));
    assert!(post_buy_allowed(&cfg, &context(), U256::ZERO, U256::ZERO));
    let ctx = Context {
        settlement: u(70_000_000),
        corridor: u(30_000_000),
        ..context()
    };
    assert!(post_buy_allowed(&cfg, &ctx, u(1_000_000), u(1_000_000)));
}
#[test]
fn offsets_are_exact_and_operator_disabled_sides_stay_disabled() {
    let mut b = book();
    assert_eq!(base_spreads(&b, 1.0), (Some(20), Some(20)));
    b.buy_spread = None;
    b.buy_capacity_debt = None;
    let ctx = Context {
        base_buy_bps: None,
        ..context()
    };
    let d = evaluate(&config(), &ctx, &[]);
    assert!(apply(&b, &d).buy_capacity_debt.is_none());
}
#[test]
fn absolute_offsets_read_as_bps_rounded_up() {
    // The panel's corridorSpreadBps mirrors this conversion.
    let mut b = book();
    b.buy_spread = Some(Spread::Abs(10.0));
    b.sell_spread = Some(Spread::Abs(10.0));
    assert_eq!(base_spreads(&b, 0.001), (Some(100), Some(102)));
}
#[test]
fn a_fractional_bps_offset_reads_as_whole_bps_rounded_up() {
    // The policy works in whole bps. 1.5 starts from 2, never from 1; a whole
    // spread passes through as written. The panel's corridorSpreadBps mirrors
    // this.
    let mut b = book();
    b.buy_spread = Some(Spread::Bps(1.5));
    b.sell_spread = Some(Spread::Bps(2.0));
    assert_eq!(base_spreads(&b, 1.0), (Some(2), Some(2)));
    b.buy_spread = Some(Spread::Bps(0.01));
    b.sell_spread = Some(Spread::Bps(0.0));
    assert_eq!(base_spreads(&b, 1.0), (Some(1), Some(0)));
    // A spread that isn't a number never loads; if one got here it would
    // price out of reach, not at the mid.
    b.buy_spread = Some(Spread::Bps(f64::NAN));
    b.sell_spread = Some(Spread::Bps(f64::INFINITY));
    assert_eq!(base_spreads(&b, 1.0), (Some(u32::MAX), Some(u32::MAX)));
}
#[test]
fn quotes_stack_inventory_and_dynamic_spreads_on_the_corridor_spread() {
    // The panel's Simulate table composes the same case: a 10/60 bps corridor,
    // 60% held, a 20 bps price range.
    let mut cfg = config();
    cfg.inventory.enabled = true;
    cfg.inventory.target_bps = 4000;
    cfg.inventory.max_bps = 8000;
    cfg.inventory.max_skew_bps = 40;
    cfg.inventory.spread_floor_bps = 5;
    cfg.spreads.enabled = true;
    cfg.spreads.inventory_aware = true;
    cfg.spreads.multiplier = 1.0;
    cfg.spreads.max_extra_bps = 100;
    cfg.spreads.window_secs = 300;
    cfg.spreads.warmup_secs = 30;
    let ctx = Context {
        base_buy_bps: Some(10),
        base_sell_bps: Some(60),
        ..context()
    };
    // 1 + 2^-9 is exact in f64: a 19.53 bps range, rounded up to 20.
    let history = [
        PricePoint {
            timestamp: 40,
            price: 1.0,
        },
        PricePoint {
            timestamp: 100,
            price: 1.001953125,
        },
    ];
    let d = evaluate(&cfg, &ctx, &history);
    assert_eq!(d.inventory_bps, Some(6000));
    assert_eq!(d.volatility_bps, 20);
    assert_eq!((d.buy_bps, d.sell_bps), (Some(50), Some(50)));
}
#[test]
fn strict_configs_reject_bad_limits_and_unknown_keys() {
    let mut c = config();
    c.inventory.target_bps = c.inventory.max_bps;
    assert!(c.validate().is_err());
    let mut c = config();
    c.rebalance.cooldown_secs = 1;
    assert!(c.validate().is_err());
    assert!(toml::from_str::<ModulesConfig>("modde = 'live'").is_err());
    let mut c = config();
    c.spreads.multiplier = f64::INFINITY;
    assert!(c.validate().is_err());
}
fn dealer_terms() -> (DealerConfig, dealer::QuoteRequest, dealer::Quote) {
    let cfg = DealerConfig {
        url: "http://localhost:3333".into(),
        taker: "0x0000000000000000000000000000000000000003".into(),
        api_key_env: None,
    };
    let request = dealer::QuoteRequest {
        request_id: "id".into(),
        chain_id: 1,
        vault: "vault".into(),
        sell_token: "sell".into(),
        buy_token: "buy".into(),
        sell_amount: u(100),
        min_buy_amount: u(99),
        deadline: 150,
    };
    let quote = dealer::Quote {
        request_id: "id".into(),
        taker: cfg.taker.clone(),
        sell_amount: u(100),
        buy_amount: u(99),
        expires_at: 145,
    };
    (cfg, request, quote)
}
#[test]
fn dealer_cannot_change_counterparty_size_price_or_deadline() {
    let (cfg, req, q) = dealer_terms();
    assert!(dealer::validate_quote(&cfg, &req, &q, 100).is_ok());
    for changed in [
        dealer::Quote {
            buy_amount: u(98),
            ..q.clone()
        },
        dealer::Quote {
            sell_amount: u(101),
            ..q.clone()
        },
        dealer::Quote {
            expires_at: 151,
            ..q.clone()
        },
        dealer::Quote {
            expires_at: 105,
            ..q.clone()
        },
        dealer::Quote {
            request_id: "another".into(),
            ..q.clone()
        },
        dealer::Quote {
            taker: "0x0000000000000000000000000000000000000004".into(),
            ..q
        },
    ] {
        assert!(dealer::validate_quote(&cfg, &req, &changed, 100).is_err());
    }
}
#[tokio::test]
async fn dealer_pacing_survives_restart_and_corrupt_pacing_blocks_start() {
    let dir = std::env::temp_dir().join(format!("stitch-module-test-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let (mut dealer, mut request, _) = dealer_terms();
    dealer.url = "http://127.0.0.1:1".into();
    let mut cfg = config();
    cfg.rebalance.dealer = Some(dealer);
    request.deadline = stitch_bot::time::unix_now() + 60;
    let rt = runtime::Runtime::new(cfg.clone(), &dir, FEED).unwrap();
    rt.begin_quote(request).unwrap();
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("modules-attempt.json")).unwrap())
            .unwrap();
    assert!(stored["next_attempt_at"].as_u64().unwrap() > stitch_bot::time::unix_now());
    assert!(runtime::Runtime::new(cfg.clone(), &dir, FEED).is_ok());
    std::fs::write(dir.join("modules-attempt.json"), "broken").unwrap();
    assert!(runtime::Runtime::new(cfg, &dir, FEED).is_err());
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn recorded_spread_inputs_explain_the_decision_and_read_legacy_status() {
    let dir =
        std::env::temp_dir().join(format!("stitch-spread-telemetry-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = ModulesConfig::default();
    let rt = runtime::Runtime::new(cfg, &dir, FEED).unwrap();
    let path = dir.join(runtime::STATUS_FILE);
    async fn read_at(path: &std::path::Path, at: u64) -> serde_json::Value {
        for _ in 0..100 {
            let value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            if value["decisions"]
                .as_array()
                .and_then(|v| v.last())
                .is_some_and(|v| v["decision"]["at"] == at)
            {
                return value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("telemetry snapshot was not written");
    }
    let mut ctx = Context {
        settlement: u(70_000_000),
        corridor: u(30_000_000),
        ..context()
    };
    let cold = rt.decide(&ctx);
    assert!(!cold.blocked);
    assert!(cold.reasons.iter().any(|r| r.starts_with(WARMUP_REASON)));
    let first = read_at(&path, 100).await;
    assert_eq!(
        first["decisions"][0]["inputs"]["spread_window"]["extra_bps"],
        serde_json::Value::Null
    );
    ctx.now = 140;
    ctx.price_at = 140;
    ctx.balances_at = 140;
    ctx.price = 1.01;
    let d = rt.decide(&ctx);
    assert!(!d.blocked);
    let mut value = read_at(&path, 140).await;
    let inputs = &value["decisions"][1]["inputs"];
    assert_eq!(inputs["spread_window"]["samples"], 2);
    assert_eq!(inputs["spread_window"]["history_secs"], 40);
    assert_eq!(inputs["spread_window"]["low"], 1.0);
    assert_eq!(inputs["spread_window"]["high"], 1.01);
    assert_eq!(inputs["spread_window"]["extra_bps"], d.volatility_bps);
    assert_eq!(inputs["base_buy_bps"], 20);
    assert_eq!(
        d.buy_bps.unwrap(),
        inputs["inventory_buy_bps"].as_u64().unwrap() as u32 + d.volatility_bps
    );
    // A burst before the writer can run must retain the final diagnostic.
    for at in 141..150 {
        rt.quote_status(runtime::QuoteState::WaitingForSession, "Disconnected", at);
    }
    for _ in 0..100 {
        let snapshot: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if snapshot["quote_status"]["at"] == 149 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let snapshot: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(snapshot["quote_status"]["at"], 149);
    assert_eq!(snapshot["quote_status"]["state"], "waiting_for_session");
    value.as_object_mut().unwrap().remove("quote_status");
    value["config"]["spreads"]
        .as_object_mut()
        .unwrap()
        .remove("inventory_aware");
    for observation in value["decisions"].as_array_mut().unwrap() {
        observation.as_object_mut().unwrap().remove("inputs");
    }
    let legacy: runtime::Status = serde_json::from_value(value).unwrap();
    assert!(!legacy.config.spreads.inventory_aware);
    assert!(legacy.quote_status.is_none());
    assert!(legacy.decisions.iter().all(|o| o.inputs.is_none()));
    drop(rt);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn economic_inventory_includes_settlement_that_is_not_currently_quotable() {
    let ctx = Context {
        settlement: u(90_000_000),
        corridor: u(10_000_000),
        available_settlement: u(1_000_000),
        ..context()
    };
    let d = evaluate(&config(), &ctx, &[]);
    assert_eq!(d.inventory_bps, Some(1000));
    assert!(d.buy_limit <= ctx.available_settlement);
}

#[test]
fn different_token_precisions_produce_the_same_exposure_and_sale_size() {
    let mut cfg = config();
    cfg.rebalance.enabled = true;
    let ctx = Context {
        settlement_decimals: 18,
        settlement: U256::from(40u64) * U256::from(10u64).pow(U256::from(18u64)),
        ..context()
    };
    let d = evaluate(&cfg, &ctx, &[]);
    assert_eq!(d.inventory_bps, Some(6000));
    assert_eq!(d.rebalance_sell, u(2_000_000));
}

#[test]
fn restorable_history_keeps_only_valid_in_window_increasing_samples() {
    let p = |timestamp, price| PricePoint { timestamp, price };
    let saved = [
        p(100, 1.0), // outside a 300s window at now = 1000
        p(800, 1.0),
        p(800, 2.0), // same timestamp: not a new sample
        p(850, f64::NAN),
        p(900, -1.0),
        p(950, 1.1),
        p(940, 1.2),  // out of order
        p(1001, 1.3), // future
    ];
    let kept = runtime::restorable_history(&saved, 1000, 300);
    let stamps: Vec<_> = kept.iter().map(|p| (p.timestamp, p.price)).collect();
    assert_eq!(stamps, vec![(800, 1.0), (950, 1.1)]);
}

#[tokio::test]
async fn a_restart_resumes_the_saved_window_from_the_same_feed_only() {
    let dir = std::env::temp_dir().join(format!("stitch-module-history-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = config();
    cfg.spreads.enabled = true;
    cfg.spreads.warmup_secs = 120;
    let now = stitch_bot::time::unix_now();
    let at = |t: u64| Context {
        now: t,
        price_at: t,
        balances_at: t,
        ..context()
    };
    let warming = |d: &Decision| d.reasons.iter().any(|r| r.starts_with(WARMUP_REASON));

    let first = runtime::Runtime::new(cfg.clone(), &dir, FEED).unwrap();
    assert!(warming(&first.decide(&at(now - 150))));
    assert!(!warming(&first.decide(&at(now))));
    let path = dir.join(runtime::HISTORY_FILE);
    for _ in 0..100 {
        let saved = std::fs::read_to_string(&path).unwrap_or_default();
        if saved.matches("timestamp").count() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    drop(first);

    // Same feed: the first decision after the restart is already warm.
    let resumed = runtime::Runtime::new(cfg.clone(), &dir, FEED).unwrap();
    assert!(!warming(&resumed.decide(&at(now))));
    // A different feed never inherits those samples.
    let other = runtime::Runtime::new(cfg.clone(), &dir, "http://localhost/other").unwrap();
    assert!(warming(&other.decide(&at(now))));
    // A corrupt file is a cold start, not a failed one.
    std::fs::write(&path, "broken").unwrap();
    let cold = runtime::Runtime::new(cfg, &dir, FEED).unwrap();
    assert!(warming(&cold.decide(&at(now))));
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let _ = std::fs::remove_dir_all(dir);
}

/// Inventory balancing Live beside dynamic spreads in Preview: quotes carry
/// only the inventory skew, while the recorded decision still shows what
/// dynamic spreads would add, and the status says what was quoted.
#[tokio::test]
async fn a_preview_pricing_module_beside_a_live_one_never_reaches_a_quote() {
    let dir = std::env::temp_dir().join(format!("stitch-mixed-modes-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = ModulesConfig::default();
    cfg.inventory.mode = Some(Mode::Live);
    cfg.spreads.mode = Some(Mode::Shadow);
    let cfg = cfg.normalized();
    assert_eq!(cfg.mode, Mode::Shadow);
    assert_eq!(cfg.mode_of(Module::Inventory), Mode::Live);
    let rt = runtime::Runtime::new(cfg.clone(), &dir, FEED).unwrap();
    let ctx = Context {
        settlement: u(70_000_000),
        corridor: u(30_000_000),
        ..context()
    };
    // A cold window holds dynamic spreads at its cap, so its addition is known.
    let quoted = rt.quote_decision(&ctx);
    let inventory_only = evaluate(&cfg.live_quotes(), &ctx, &[]);
    assert_eq!(quoted, inventory_only);
    let both = evaluate(&cfg, &ctx, &[]);
    assert_eq!(both.volatility_bps, cfg.spreads.max_extra_bps);
    assert_ne!(quoted.buy_bps, both.buy_bps);
    // The panel reads what every running module proposed, and what went out.
    let path = dir.join(runtime::STATUS_FILE);
    let mut status = serde_json::Value::Null;
    for _ in 0..100 {
        status = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if status["decisions"]
            .as_array()
            .is_some_and(|d| !d.is_empty())
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let observation = &status["decisions"][0];
    assert_eq!(observation["decision"]["buy_bps"], both.buy_bps.unwrap());
    assert_eq!(observation["quoted"]["buy_bps"], quoted.buy_bps.unwrap());
    assert_eq!(observation["quoted"]["sell_bps"], quoted.sell_bps.unwrap());
    drop(rt);
    let _ = std::fs::remove_dir_all(&dir);

    // One mode for both: the decision is what quotes, and nothing extra is written.
    let dir = std::env::temp_dir().join(format!("stitch-one-mode-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let rt = runtime::Runtime::new(ModulesConfig::default(), &dir, FEED).unwrap();
    assert_eq!(rt.quote_decision(&ctx), rt.decide(&ctx));
    let path = dir.join(runtime::STATUS_FILE);
    for _ in 0..100 {
        let status: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if let Some(first) = status["decisions"].as_array().and_then(|d| d.first()) {
            assert!(first.get("quoted").is_none(), "{first}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    drop(rt);
    let _ = std::fs::remove_dir_all(dir);
}
