// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! Stitch entry point: read the feed, sign short-TTL limit orders, and post
//! them to the indexer — re-quoting as the market moves (the green leg). Each
//! tick also runs the blue leg: discover a pool's OPEN positions and close the
//! in-the-money front of the FIFO queue with `pool.fill()`, paying gas and
//! approving the debt asset as needed. The blue leg is active for any pool with
//! `closer_pool` configured and a `subgraph_url` set.
//!
//! Usage:
//!   STITCH_PRIVATE_KEY_FILE=stitch.key stitch --config stitch.toml
//!   STITCH_PRIVATE_KEY_FILE=stitch.key stitch --config stitch.toml --dry-run

use std::collections::HashMap;
use std::time::Duration;

use alloy_primitives::{Address, Bytes, U256};
use anyhow::{anyhow, Context};
use tracing::{debug, info, warn};

use stitch_bot::app::banner::print_startup_banner;
use stitch_bot::app::cli::{parse, Command};
use stitch_bot::app::update::{run_update, warn_if_outdated};
use stitch_bot::book::funding::{count_max_sides, u256_to_u128, TickBudgets};
use stitch_bot::book::maker::{quote_side, QuoteState, Side, SideOutcome, TickCtx};
use stitch_bot::book::poster::Poster;
use stitch_bot::book::slots::{load_slot_nonce_state, slot_nonce_state_path};
use stitch_bot::book::taker::{resolve_fee_bps, take_pool_once, TakeOutcome, TakerCtx};
use stitch_bot::chain::approve::{
    ensure_maker_is_plain_eoa, run_approvals, unapproved_tokens, ApprovalMode,
};
use stitch_bot::chain::gas_reserve::GasReserve;
use stitch_bot::chain::multicall::Batcher;
use stitch_bot::chain::rpc::Wallet;
use stitch_bot::closer::discover::Discoverer;
use stitch_bot::closer::executor::encode_balance_of;
use stitch_bot::closer::runner::{close_pool_once, CloseOutcome, CloserPool};
use stitch_bot::closer::strategy::{PoolParams, StrategyConfig};
use stitch_bot::config::{Config, PoolConfig};
use stitch_bot::pricing::cache::{FeedPolicy, PriceCache};
use stitch_bot::pricing::clamped;
use stitch_bot::pricing::feed::{
    is_otc_url, otc_poll_delay, HttpFeed, OtcRefusal, PriceFeed, Quote,
};
use stitch_bot::pricing::lean::{LeanDecision, LeanMode, LeanParams, LeanState};
use stitch_bot::pricing::off_hours::{self, OffHours, Session};
use stitch_bot::pricing::quote::oracle_rate_ray;
use stitch_bot::pricing::quote::{ask_price, bid_price, SpotDeviationGuard};
use stitch_bot::pricing::tick::{quotable, usable, Unusable};
use stitch_bot::pricing::twap::Twap;
use stitch_bot::setup;
use stitch_bot::signer::{address_from_signing_key, build_signer};
use stitch_bot::time::unix_now;
use stitch_bot::venue::indexer::Indexer;

/// Build the blue-leg close target from a pool's config (assumes `closer_enabled`).
fn build_closer_pool(pool: &PoolConfig) -> anyhow::Result<CloserPool> {
    Ok(CloserPool {
        pool_address: pool
            .closer_pool
            .as_ref()
            .ok_or_else(|| anyhow!("closer_pool missing"))?
            .parse()
            .context("invalid closer_pool address")?,
        debt_token: pool.debt.parse().context("invalid debt address")?,
        params: PoolParams {
            floor_ray: pool
                .floor_ray
                .as_ref()
                .ok_or_else(|| anyhow!("floor_ray missing"))?
                .parse()
                .context("invalid floor_ray")?,
            buffer_ray: pool
                .buffer_ray
                .as_ref()
                .ok_or_else(|| anyhow!("buffer_ray missing"))?
                .parse()
                .context("invalid buffer_ray")?,
            window_secs: pool
                .window_secs
                .ok_or_else(|| anyhow!("window_secs missing"))?,
        },
        max_positions: pool.max_positions_per_fill.unwrap_or(10) as usize,
        discover_first: pool.discover_first.unwrap_or(200),
    })
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The maker's on-chain inventory for a pair: `(collateral, debt)` wallet
/// balances, atomic. Signed orders don't move tokens until they fill (Permit2),
/// so the wallet balance IS the inventory, less the gas reserve when one side
/// is the chain's gas coin.
async fn read_inventory(
    wallet: &stitch_bot::chain::rpc::Wallet,
    maker: Address,
    collateral: Address,
    debt: Address,
    gas_reserve: &GasReserve,
) -> anyhow::Result<(u128, u128)> {
    let calldata = Bytes::from(encode_balance_of(maker));
    let coll = wallet
        .read_uint(collateral, &calldata)
        .await
        .context("reading collateral balance")?;
    let debt_bal = wallet
        .read_uint(debt, &calldata)
        .await
        .context("reading debt balance")?;
    Ok((
        u256_to_u128(
            gas_reserve.spendable(collateral, coll),
            "collateral balance",
        )?,
        u256_to_u128(gas_reserve.spendable(debt, debt_bal), "debt balance")?,
    ))
}

/// One log line per tick for a lean pool. Shadow mode prints the lean quotes
/// next to the live (configured-spread) ones — the rollout's verification
/// dataset; live mode prints what the book is actually quoting. Either way,
/// warn loudly if a lean quote ever lands on the wrong side of the fair floor
/// (impossible by construction — seeing this means a bug or bad params).
fn log_lean(
    mode: LeanMode,
    pair: &str,
    pool: &PoolConfig,
    fair: f64,
    params: &LeanParams,
    d: &LeanDecision,
) {
    let px = |p: Option<f64>| p.map_or_else(|| "pulled".to_string(), |v| format!("{v:.6}"));
    let bid_bound = fair * (1.0 - params.floor_bps / 10_000.0);
    let ask_bound = fair * (1.0 + params.floor_bps / 10_000.0);
    let bid_ok = d.bid.is_none_or(|b| b <= bid_bound * (1.0 + 1e-12));
    let ask_ok = d.ask.is_none_or(|a| a >= ask_bound * (1.0 - 1e-12));
    if !bid_ok || !ask_ok {
        warn!(
            pair = %pair, fair, bid = %px(d.bid), ask = %px(d.ask),
            floor_bps = params.floor_bps,
            "lean quote crossed the fair floor — this must never happen; check lean params"
        );
    }
    let x = d.x.map_or_else(|| "-".to_string(), |x| format!("{x:.3}"));
    match mode {
        LeanMode::Shadow => {
            let fmt = |p: Option<f64>| p.map_or_else(|| "-".to_string(), |v| format!("{v:.6}"));
            let live_bid = pool.buy_spread().map(|s| bid_price(fair, s));
            let live_ask = pool.sell_spread().map(|s| ask_price(fair, s));
            info!(
                pair = %pair, fair, x = %x,
                lean_bid = %px(d.bid), lean_ask = %px(d.ask),
                live_bid = %fmt(live_bid), live_ask = %fmt(live_ask),
                pulled = d.pulled.unwrap_or(""),
                "lean shadow"
            );
        }
        LeanMode::Live => info!(
            pair = %pair, fair, x = %x,
            bid = %px(d.bid), ask = %px(d.ask),
            pulled = d.pulled.unwrap_or(""),
            "lean quote"
        ),
        LeanMode::Off => {}
    }
}

/// Fetch each URL once per tick, but always read its current shared state.
/// A second pool never turns cache reuse into a confirming observation, and
/// a hold seen by RFQ cannot be bypassed by a tick-local cached verdict.
struct FeedGuards {
    prices: PriceCache,
    staleness_secs: u64,
    fetched: std::collections::HashSet<String>,
    otc_retries: HashMap<String, (u32, tokio::time::Instant)>,
}

impl FeedGuards {
    fn new(prices: PriceCache, staleness_secs: u64) -> Self {
        Self {
            prices,
            staleness_secs,
            fetched: Default::default(),
            otc_retries: HashMap::new(),
        }
    }

    fn begin_tick(&mut self) {
        self.fetched.clear();
    }

    async fn fetch(&mut self, feed_url: &str, feed: &impl PriceFeed) -> Option<Quote> {
        if self
            .otc_retries
            .get(feed_url)
            .is_some_and(|(_, retry)| *retry > tokio::time::Instant::now())
        {
            return None;
        }
        if self.fetched.insert(feed_url.to_string()) {
            let started = tokio::time::Instant::now();
            match feed.fetch().await {
                Ok(quote) => {
                    self.otc_retries.remove(feed_url);
                    self.prices.admit(started, feed_url, quote, unix_now());
                }
                Err(e) => {
                    self.prices.invalidate(feed_url);
                    if is_otc_url(feed_url) {
                        let (failures, retry) = self
                            .otc_retries
                            .entry(feed_url.into())
                            .or_insert((0, started));
                        *retry = tokio::time::Instant::now() + otc_poll_delay(failures, false);
                        match e.downcast_ref::<OtcRefusal>() {
                            Some(OtcRefusal("operator_disabled")) => {
                                debug!(reason_code = "operator_disabled", "OTC price paused");
                            }
                            reason => {
                                warn!(
                                    reason_code = reason.map_or("fetch_failed", |r| r.0),
                                    "OTC price unavailable"
                                );
                            }
                        }
                    } else {
                        warn!(feed = %stitch_bot::changelog::params::redact(&feed_url), error = %e, "feed fetch failed; skipping its pools this tick");
                    }
                }
            }
        }
        self.prices.get(feed_url)
    }

    /// Read again after signing. Admission uses the same live history as
    /// RFQ; any refusal is visible to both loops before the batch can post.
    /// The off-hours policy is assessed again at post time and must be
    /// covered by the one the drafts were `priced` under (see
    /// [`off_hours::covers`]): orders priced live must not post once the
    /// market has closed (a held print can carry the same price), and held
    /// orders must not post past `held_max_hours` or once the held extra has
    /// grown past theirs. `priced_quote` is the print the batch was priced
    /// from: an issuer spread set, changed or withdrawn while the signer
    /// worked withholds it too, as on the RFQ path (`recheck_after_signing`),
    /// since the band alone can't see a few bps of spread.
    ///
    /// A move-clamped print passes the maker-side gate ([`quotable`]) here
    /// too, and the clamp extra the batch was priced with (`priced_clamp`,
    /// `None` off a live print) must cover the one the print requires now
    /// ([`clamped::covers`]): live-priced orders don't post once the feed
    /// clamps, nor do clamped ones once the gap has grown past their extra.
    #[allow(clippy::too_many_arguments)]
    async fn revalidate(
        &mut self,
        feed_url: &str,
        feed: &impl PriceFeed,
        config: Option<&off_hours::OffHoursConfig>,
        priced: Option<OffHours>,
        priced_quote: &Quote,
        clamped_extra_bps: u32,
        priced_clamp: Option<u32>,
    ) -> Option<f64> {
        self.fetched.remove(feed_url);
        let quote = self.fetch(feed_url, feed).await?;
        let now = unix_now();
        let clamp_now = quotable(&quote, now, self.staleness_secs)
            .ok()?
            .map(|c| clamped::extra_bps(c, clamped_extra_bps));
        let current = off_hours::assess(&quote, config, now).ok()?;
        (off_hours::covers(priced, current)
            && clamped::covers(priced_clamp, clamp_now)
            && quote.spread.offsets() == priced_quote.spread.offsets())
        .then_some(quote.price)
    }

    /// Async work earlier in the pool may have let either loop supersede
    /// its snapshot. Do not start another leg using that old price surface,
    /// price and issuer spread alike. The strict gate ([`usable`]): this
    /// guards the taker and closer, which never act on a degraded print,
    /// clamped included.
    fn is_current(&self, feed_url: &str, quote: &Quote) -> bool {
        let now = unix_now();
        self.prices.get(feed_url).is_some_and(|current| {
            current.price == quote.price
                && current.session == quote.session
                && current.spread.offsets() == quote.spread.offsets()
                && usable(&current, now, self.staleness_secs).is_ok()
                && usable(quote, now, self.staleness_secs).is_ok()
        })
    }
}

/// Log when a pool's feed session changes (live, offshore, held), with the
/// market age and extra spread now in effect. Quiet while it holds.
fn log_session_change(
    last: &mut HashMap<usize, Session>,
    pool_idx: usize,
    feed_url: &str,
    quote: &Quote,
    off_hours: Option<OffHours>,
) {
    if last.insert(pool_idx, quote.session) == Some(quote.session) {
        return;
    }
    match off_hours {
        Some(off) => info!(
            feed = %stitch_bot::changelog::params::redact(&feed_url),
            session = off.session.label(),
            market_age_hours = format!("{:.1}", off.market_age_hours()),
            market_source = quote.market_source.as_deref().unwrap_or("unknown"),
            extra_bps = off.extra_bps,
            max_notional_debt = off.max_notional_debt,
            "off-hours price: quoting wider and smaller"
        ),
        None => {
            info!(feed = %stitch_bot::changelog::params::redact(&feed_url), session = quote.session.label(), "live price: quoting as configured")
        }
    }
}

/// Log when a pool starts or stops quoting a move-clamped print, with the
/// extra in effect. Quiet while it holds, and while the feed is live.
fn log_clamp_change(
    last: &mut HashMap<usize, Option<u32>>,
    pool_idx: usize,
    feed_url: &str,
    quote: &Quote,
    clamp_extra: Option<u32>,
) {
    let before = last.insert(pool_idx, clamp_extra).flatten();
    if before == clamp_extra {
        return;
    }
    match clamp_extra {
        Some(extra_bps) => info!(
            feed = %stitch_bot::changelog::params::redact(feed_url),
            extra_bps,
            gap_bps = quote.clamp_gap_bps.unwrap_or(0.0),
            "feed price is move-clamped: quoting wider; taker and closer sit it out"
        ),
        None => {
            info!(feed = %stitch_bot::changelog::params::redact(feed_url), "feed price is no longer clamped: quoting as configured")
        }
    }
}

fn print_help() {
    println!(
        "stitch {VERSION}\n\
         The Textile filler network operator bot.\n\n\
         USAGE:\n    \
         STITCH_PRIVATE_KEY_FILE=/path/to/key stitch --config <path> [--dry-run]\n    \
         STITCH_PRIVATE_KEY_FILE=/path/to/key stitch approve --config <path> [--exact] [--dry-run]\n\n\
         COMMANDS:\n    \
         approve           Approve the config's input tokens to Permit2, then exit.\n                      \
         Required before going live; uses a max allowance unless --exact.\n    \
         allowance         Show the Permit2 allowances of a Fireblocks wallet. With\n                      \
         --token <address|symbol> --cap <tokens>, send the custodian one\n                      \
         capped approve(Permit2, cap) to approve in Fireblocks. Never\n                      \
         unlimited. Works with --dry-run; --yes skips the confirmation.\n    \
         withdraw          Move tokens out of the bot's wallet, then exit. Takes\n                      \
         --token <address|native|shares> --amount <number|all> --to <address>.\n                      \
         `shares` is the vault's share token on a vault bot (fees).\n    \
         connect           Register this wallet with Textile and write the maker\n                      \
         credential, then exit. Required before an RFQ bot can quote.\n    \
         register          Optional: mint this bot's ERC-8004 agent identity on its\n                      \
         chain and record the id under [erc8004]. Takes --name and\n                      \
         --description (stored onchain), or --agent-id <id> to link an\n                      \
         identity the wallet already owns. Works with --dry-run;\n                      \
         --no-record prints the id without writing the config.\n    \
         init              Interactively create stitch.toml/.env/.key, then exit.\n\n\
         OPTIONS:\n    \
         --config <path>   Operator config (TOML). Read fresh on every start.\n    \
         --dry-run         Sign/plan without posting orders or sending tx.\n    \
         --exact           With `approve`: approve only the committed liquidity,\n                      \
         not an unlimited allowance (must re-approve as it's spent).\n    \
         --venue <url>     With `connect`: override the enroll endpoint. Defaults to\n                      \
         the config's [rfq].url, else its indexer_url.\n    \
         --update          Update to the latest release, then exit.\n    \
         -V, --version     Print version and exit.\n    \
         -h, --help        Print this help and exit.\n\n\
         The wallet key is never in the config — pass STITCH_PRIVATE_KEY or \
         STITCH_PRIVATE_KEY_FILE in the env."
    );
}

/// A future that resolves on the first shutdown signal: Ctrl-C on any platform,
/// plus SIGTERM on Unix (what systemd and `docker stop` send).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "could not install SIGTERM handler; Ctrl-C only");
                ctrl_c.await;
                return;
            }
        };
        tokio::select! {
            _ = ctrl_c => {},
            _ = term.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        ctrl_c.await;
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Only emit ANSI color codes when stdout is a real terminal. When the output
    // is piped (the desktop app captures it) or redirected to a file/journald,
    // colors would otherwise show up as literal escape sequences.
    let use_ansi = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let rust_log = std::env::var("RUST_LOG").unwrap_or_default();
    tracing_subscriber::fmt()
        .with_ansi(use_ansi)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_new(stitch_bot::signer::awskms::quiet_sdk_logs(
                &rust_log,
            ))
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    match parse(std::env::args().skip(1))? {
        Command::Version => {
            println!("stitch {VERSION}");
            Ok(())
        }
        Command::Help => {
            print_help();
            Ok(())
        }
        Command::Update => run_update().await,
        Command::Init { dir } => run_init(dir),
        Command::Connect { config, venue_url } => run_connect(config, venue_url).await,
        Command::Approve {
            config,
            dry_run,
            exact,
        } => run_approve(config, dry_run, exact).await,
        Command::Run { config, dry_run } => run(config, dry_run).await,
        Command::Withdraw {
            config,
            token,
            amount,
            to,
        } => run_withdraw(config, token, amount, to).await,
        Command::Register {
            config,
            name,
            description,
            agent_id,
            dry_run,
            record,
        } => run_register(config, name, description, agent_id, dry_run, record).await,
        Command::Allowance {
            config,
            token,
            cap,
            dry_run,
            yes,
        } => run_allowance(config, token.zip(cap), dry_run, yes).await,
    }
}

/// `stitch allowance`: read a custody wallet's Permit2 allowances, or with a
/// token and a cap, ask the custodian to set one. See
/// [`stitch_bot::chain::custody_allowance`] for what it will and won't send.
async fn run_allowance(
    config_path: String,
    request: Option<(String, String)>,
    dry_run: bool,
    yes: bool,
) -> anyhow::Result<()> {
    use stitch_bot::chain::custody_allowance as allowance;

    let cfg = Config::from_toml(
        &std::fs::read_to_string(&config_path)
            .with_context(|| format!("reading config {config_path}"))?,
    )?;
    let custody = allowance::custody_of(&cfg)?;
    let fireblocks =
        stitch_bot::signer::fireblocks::FireblocksSigner::from_config(&custody.fireblocks)?;
    let rpc = stitch_bot::chain::rpc::Rpc::new(cfg.rpc_endpoints());
    let ctx = allowance::Ctx {
        cfg: &cfg,
        custody: &custody,
        journal: allowance::journal_path(std::path::Path::new(&config_path)),
        rpc: &rpc,
        fireblocks: &fireblocks,
    };
    let mut out = std::io::stdout();
    let Some((token, cap)) = request else {
        return allowance::report(&ctx, &mut out).await;
    };
    let mut confirm = |question: &str| -> anyhow::Result<bool> {
        if yes {
            return Ok(true);
        }
        print!("{question} Type yes to send: ");
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .context("reading the confirmation")?;
        Ok(answer.trim() == "yes")
    };
    allowance::set(&ctx, &token, &cap, dry_run, &mut confirm, &mut out).await?;
    Ok(())
}

/// `stitch approve`: ensure the config's input tokens are approved to Permit2,
/// then exit. Max allowance by default; `--exact` approves only the committed
/// liquidity. `--dry-run` reports without sending.
async fn run_approve(config_path: String, dry_run: bool, exact: bool) -> anyhow::Result<()> {
    let cfg = Config::from_toml(
        &std::fs::read_to_string(&config_path)
            .with_context(|| format!("reading config {config_path}"))?,
    )?;
    // A vault approves Permit2 for both legs in its own constructor and has no
    // operator-admin approval method, so there is nothing to send here and
    // nothing an operator could do by hand. Succeed rather than bail: setup
    // scripts run `approve` unconditionally, and aborting sent operators
    // looking for a vault method that does not exist.
    if cfg.vault.is_some() {
        info!(
            "[vault] is set — the vault approved Permit2 for both legs in its \
             constructor, so there is nothing to approve. Nothing sent."
        );
        return Ok(());
    }
    let signer = build_signer(&cfg).await?;
    stitch_bot::chain::rpc::register_external_journal(
        cfg.chain_id,
        signer.address(),
        std::path::Path::new(&config_path)
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("perps-funding-pending.json"),
    );
    let permit2: Address = cfg.permit2.parse().context("invalid permit2 address")?;
    let wallet =
        Wallet::new(cfg.rpc_endpoints(), signer, cfg.chain_id).with_gas_caps(cfg.gas_caps());
    let mode = if exact {
        ApprovalMode::Exact
    } else {
        ApprovalMode::Max
    };
    info!(
        maker = %wallet.address(), chain_id = cfg.chain_id, mode = ?mode, dry_run,
        "stitch approve: ensuring Permit2 approvals"
    );
    // A wallet with code can't quote and — when it's 7702-delegated — can't even
    // get its approvals through the node's one-in-flight limit. Say so before
    // sending, not after a rejected transaction.
    ensure_maker_is_plain_eoa(&wallet).await?;
    let sent = run_approvals(&wallet, permit2, &cfg, mode, dry_run).await?;
    if dry_run {
        info!("dry-run complete; no transactions sent");
    } else {
        info!(approvals_sent = sent, "approvals complete");
    }
    Ok(())
}

/// `stitch withdraw`: move tokens out of the bot's wallet and exit. Signs with
/// the config's signer, same as quoting does. The panel's Funds tab runs this
/// as a one-shot; it also works from a shell. A vault bot's signer wallet is
/// still a wallet (gas, dust, a mistaken transfer, and the vault shares its fees
/// are minted as when it is the fee recipient): this moves what *it* holds,
/// never the vault's capital, which leaves by the vault's own redeem.
async fn run_withdraw(
    config_path: String,
    token: String,
    amount: String,
    to: String,
) -> anyhow::Result<()> {
    let cfg = Config::from_toml(
        &std::fs::read_to_string(&config_path)
            .with_context(|| format!("reading config {config_path}"))?,
    )?;
    let signer = build_signer(&cfg).await?;
    stitch_bot::chain::rpc::register_external_journal(
        cfg.chain_id,
        signer.address(),
        std::path::Path::new(&config_path)
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("perps-funding-pending.json"),
    );
    let wallet =
        Wallet::new(cfg.rpc_endpoints(), signer, cfg.chain_id).with_gas_caps(cfg.gas_caps());
    let plan =
        stitch_bot::chain::withdraw::plan_withdraw(&cfg, &wallet, &token, &amount, &to).await?;
    let hash = stitch_bot::chain::withdraw::send_withdraw(&wallet, &plan).await?;
    println!(
        "withdrew {} of {} to {} in tx {hash}",
        plan.amount, plan.symbol, plan.to
    );
    Ok(())
}

/// `stitch register`: give the bot an ERC-8004 agent identity on its own
/// chain and record the id under `[erc8004]`. Safe to rerun: a config that
/// already names an id sends nothing, and a wallet that already owns an
/// identity is refused a second mint and pointed at `--agent-id`.
///
/// The last stdout line of a mint or a link is `agent_id=<id>`, for callers
/// that read the result rather than the config (the panel, with `record` off).
async fn run_register(
    config_path: String,
    name: Option<String>,
    description: Option<String>,
    agent_id: Option<u64>,
    dry_run: bool,
    record: bool,
) -> anyhow::Result<()> {
    use stitch_bot::chain::erc8004;

    let cfg = Config::from_toml(
        &std::fs::read_to_string(&config_path)
            .with_context(|| format!("reading config {config_path}"))?,
    )?;
    let registry = erc8004::registry_for_chain(cfg.chain_id).ok_or_else(|| {
        anyhow!(
            "ERC-8004 has no Identity Registry on chain {} that Stitch knows of, so there is \
             nothing to register with",
            cfg.chain_id
        )
    })?;
    if let (Some(id), None) = (erc8004::configured_agent_id(&cfg), agent_id) {
        println!(
            "already registered as agent #{id} on {}: {}\nNothing sent.",
            registry.network,
            erc8004::scan_url(registry, id)
        );
        return Ok(());
    }
    let signer = build_signer(&cfg).await?;
    let wallet =
        Wallet::new(cfg.rpc_endpoints(), signer, cfg.chain_id).with_gas_caps(cfg.gas_caps());
    let owner = wallet.address();

    if let Some(id) = agent_id {
        erc8004::ensure_owns(wallet.rpc(), registry, owner, id).await?;
        if dry_run {
            println!(
                "agent #{id} on {} is owned by {owner}. Dry run: config not changed.",
                registry.network
            );
            return Ok(());
        }
        if record {
            record_agent_id(&config_path, id)?;
        }
        println!(
            "linked agent #{id} on {}: {}",
            registry.network,
            erc8004::scan_url(registry, id)
        );
        println!("agent_id={id}");
        return Ok(());
    }

    erc8004::ensure_no_identity_yet(wallet.rpc(), registry, owner).await?;
    erc8004::ensure_nothing_in_flight(wallet.rpc(), owner).await?;
    let defaults = erc8004::default_profile(
        &default_agent_label(&config_path),
        &erc8004::pair_labels(&cfg),
        registry.network,
    );
    let profile = erc8004::profile_from_input(
        name.as_deref().unwrap_or(&defaults.name),
        description.as_deref().unwrap_or(&defaults.description),
    )?;
    let plan = erc8004::plan_register(&cfg, owner, profile)?;
    println!(
        "stitch register on {} (chain {})",
        registry.network, cfg.chain_id
    );
    println!("  registry  {}", registry.address);
    println!("  owner     {owner}");
    println!(
        "  stored    {} (data URI, {} bytes)",
        plan.json,
        plan.agent_uri.len()
    );

    let rpc = wallet.rpc();
    let gas = rpc
        .estimate_gas(owner, registry.address, &plan.calldata, U256::ZERO)
        .await
        .context("estimating register(agentURI)")?;
    let price = rpc.gas_price().await.context("reading the gas price")?;
    println!(
        "  cost      about {} {} ({gas} gas)",
        erc8004::format_coin(gas * price),
        registry.gas_coin
    );
    if dry_run {
        println!("Dry run: nothing sent.");
        return Ok(());
    }

    let (id, hash) = erc8004::send_register(&wallet, &plan).await?;
    println!(
        "registered as agent #{id} on {} in tx {hash}",
        registry.network
    );
    println!("{}", erc8004::scan_url(registry, id));
    if record {
        record_agent_id(&config_path, id).with_context(|| {
            format!(
                "agent #{id} is minted, but writing it to {config_path} failed. Run \
                 `stitch register --agent-id {id}` to record it"
            )
        })?;
    }
    println!("agent_id={id}");
    Ok(())
}

/// Write `[erc8004] agent_id` into the config on disk, read fresh so an edit
/// made while the mint was in flight isn't overwritten.
fn record_agent_id(config_path: &str, id: u64) -> anyhow::Result<()> {
    let path = std::path::Path::new(config_path);
    let current =
        std::fs::read_to_string(path).with_context(|| format!("reading config {config_path}"))?;
    let next = setup::set_erc8004_agent_id(&current, id)?;
    setup::write_toml_atomic(path, &next)
}

/// The name the CLI starts from when `--name` isn't given: the bot the
/// config path names, else "Stitch". Canonicalized first so a bare
/// `stitch.toml` still has a folder to name it by.
fn default_agent_label(config_path: &str) -> String {
    std::path::Path::new(config_path)
        .canonicalize()
        .ok()
        .and_then(|p| stitch_bot::chain::erc8004::label_from_config_path(&p))
        .unwrap_or_else(|| "Stitch".to_string())
}

/// `stitch init`: pick a corridor, take the key without echo, write the config.
fn run_init(dir: Option<String>) -> anyhow::Result<()> {
    use std::io::Write;
    use zeroize::Zeroize;

    // Default to the current working directory, not the executable's location:
    // the install guides tell operators to `cd ~/Stitch && stitch init`, and the
    // installer puts the binary elsewhere (e.g. ~/.cargo/bin).
    let target = match dir {
        Some(d) => std::path::PathBuf::from(d),
        None => std::env::current_dir().context("could not determine the current directory")?,
    };

    if setup::has_operator_files(&target) {
        println!(
            "{} already has Stitch operator files (overwriting replaces stitch.toml \
             and the stitch.key private key).",
            target.display()
        );
        print!("Overwrite it? [y/N]: ");
        std::io::stdout().flush().ok();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Left the existing config untouched.");
            return Ok(());
        }
    }

    // Only offer corridors that are actually deployed. A pending one's preset
    // still points at a zero reactor, so writing a config for it would create a
    // seemingly valid bot that quotes into nothing — the same state the panel's
    // create/switch handlers refuse. Filter it out of the picker so the CLI can't
    // reach it either.
    let corridors = setup::deployable_catalog();
    println!("\nChoose a corridor:");
    for (i, c) in corridors.iter().enumerate() {
        println!("  {}) {} — {}", i + 1, c.display_name, c.network_label);
    }
    print!("Enter a number [1]: ");
    std::io::stdout().flush().ok();
    let mut choice = String::new();
    std::io::stdin().read_line(&mut choice)?;
    let idx = match choice.trim() {
        "" => 0,
        s => s
            .parse::<usize>()
            .ok()
            .filter(|n| *n >= 1 && *n <= corridors.len())
            .map(|n| n - 1)
            .ok_or_else(|| anyhow!("not a valid choice: {s}"))?,
    };
    let corridor = corridors[idx];

    // When stdin is not a TTY (e.g. piped input in smoke-tests), rpassword's
    // default console path fails. Fall back to reading from stdin directly.
    // `IsTerminal` is cross-platform, so this builds on Windows too.
    let mut key = {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            rpassword::prompt_password("\nPaste the operator wallet private key (hidden): ")?
        } else {
            print!("\nPaste the operator wallet private key (hidden): ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let trimmed = line.trim().to_string();
            line.zeroize();
            trimmed
        }
    };
    let parsed =
        stitch_bot::signer::parse_private_key(&key).context("that private key is not valid hex")?;
    let operator = address_from_signing_key(&parsed);
    println!("Operator wallet: {operator:?}");

    let paths = setup::write_config(&target, corridor, &key)?;
    key.zeroize();

    let current = std::fs::read_to_string(&paths.toml)?;
    let next = setup::apply_rfq_default_preset(&current)?;
    setup::write_toml_atomic(&paths.toml, &next)?;
    println!("This bot quotes Swap via RFQ — it will not rest orders on the public book.");
    println!("Connect it to Textile (`stitch connect`, or the panel's Settings → RFQ)");
    println!("before going live: until then it has no maker credential and quotes nothing.");

    println!("\nConfig written to {}", paths.dir.display());
    println!("  {}", paths.toml.display());
    println!("  {}", paths.env.display());
    println!("  {} (key, owner-only)", paths.key.display());
    println!("\nNext steps:");
    print_next_steps(&paths);
    Ok(())
}

/// Print copy-pasteable approve + dry-run commands for the host shell, with the
/// key/config paths quoted so directories with spaces don't break.
#[cfg(unix)]
fn print_next_steps(paths: &setup::ConfigPaths) {
    // POSIX single-quote. Source stitch.env (it sets STITCH_PRIVATE_KEY_FILE).
    let q = |s: String| format!("'{}'", s.replace('\'', "'\\''"));
    let env = q(paths.env.display().to_string());
    let toml = q(paths.toml.display().to_string());
    println!("  set -a; . {env}; set +a");
    println!("  stitch connect --config {toml}");
    println!("  stitch approve --config {toml}");
    println!("  stitch --config {toml} --dry-run");
}

/// PowerShell variant: `VAR=value cmd` is POSIX-only and doesn't set an env var
/// for the child on Windows, so set `$env:` then run. Single-quote for literals.
#[cfg(windows)]
fn print_next_steps(paths: &setup::ConfigPaths) {
    let q = |s: String| format!("'{}'", s.replace('\'', "''"));
    let key = q(paths.key.display().to_string());
    let toml = q(paths.toml.display().to_string());
    println!("  $env:STITCH_PRIVATE_KEY_FILE = {key}");
    println!("  stitch connect --config {toml}");
    println!("  stitch approve --config {toml}");
    println!("  stitch --config {toml} --dry-run");
}

/// `stitch connect`: register this bot's wallet with Textile, then write the
/// `[rfq]` block and `rfq-api.key` beside the config.
///
/// The panel does the same thing from Settings → RFQ. This exists so the
/// documented CLI-only install (init → approve → run) is a complete path to a
/// live bot — without it, `stitch init` writes an RFQ-only config that has no
/// way to obtain a credential and quotes nothing.
///
/// Signing uses the bot's own signer, so a Turnkey/MPCVault bot enrolls the
/// same wallet it trades from. Re-running is safe: the venue returns the same
/// maker, and the config is rewritten from the fresh response.
async fn run_connect(config_path: String, venue_url: Option<String>) -> anyhow::Result<()> {
    let path = std::path::Path::new(&config_path);
    let current =
        std::fs::read_to_string(path).with_context(|| format!("reading config {config_path}"))?;
    let cfg = Config::from_toml(&current)?;
    let signer = build_signer(&cfg).await?;
    println!("Operator wallet: {:?}", signer.address());

    // The API files a change record under whichever maker's key ships it, so
    // anything this bot still owes Textile goes out under the current key
    // before registering (which can rotate it) and installing the new one.
    stitch_bot::changelog::ship::deliver_owed(path)
        .await
        .context("delivering owed parameter-change records before the maker key changes")?;
    let venue = stitch_bot::venue::enroll::enroll_url_from_config(&cfg, venue_url.as_deref());
    println!("Registering with {venue} ...");
    let enrolled = stitch_bot::venue::enroll::register_maker(&cfg, &signer, &venue).await?;

    // Same rule the panel applies: a bot that can quote Swap leaves the public
    // ladder, because those resting orders are invisible to takers and still
    // hold inventory RFQ would otherwise quote.
    let (edited, outcome) =
        stitch_bot::venue::enroll::apply_enrollment(&current, &cfg, &enrolled, true)?;

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    setup::write_rfq_api_key(dir, &enrolled.api_key)?;
    setup::write_toml_atomic(path, &edited)?;

    println!(
        "\nRegistered as {} ({}).",
        enrolled.maker_slug, enrolled.environment
    );
    println!("  {}", path.display());
    println!(
        "  {} (credential, owner-only)",
        dir.join(setup::RFQ_API_KEY_FILE).display()
    );
    match outcome {
        stitch_bot::venue::enroll::EnrollOutcome::Live => {
            println!("\nThis bot now quotes Swap via RFQ. Restart it to pick the change up.");
        }
        stitch_bot::venue::enroll::EnrollOutcome::Flagged => {
            println!(
                "\nTextile has flagged this maker, so no quote requests will arrive. The \
                 credential is saved; contact Textile before re-running `stitch connect` — \
                 re-running rotates the maker key."
            );
        }
        stitch_bot::venue::enroll::EnrollOutcome::Waiting => {
            // A bot from `stitch init` has the ladder off, so telling that
            // operator "your ladder keeps running" would hide that the bot is
            // deliberately dark until the operator confirms their address.
            let meanwhile = if cfg.book_enabled {
                "RFQ stays off and your ladder keeps running."
            } else {
                "RFQ stays off, and this bot has no public ladder — it will quote nothing \
                 until the address is confirmed."
            };
            println!(
                "\nRegistered, but no corridor is seated for this maker yet — a maker is seated \
                 once its operator confirms an email address. {meanwhile}\n\
                 Give Textile an address (the Stitch panel asks for one on Connect, or mail \
                 contact@textilecredit.com with the maker id in [rfq].maker_id), click the link \
                 we send, then re-run `stitch connect` to pick the seat up.\n\
                 See docs/migrate-book-to-rfq.md#standalone-cli."
            );
        }
    }
    Ok(())
}

/// Record what changed in the config since the change log last saw it,
/// before the bot runs on it, and decide whether records ship.
///
/// Stitch reads its config once, here, so every change that takes effect
/// passes this point. With `[change_log] ship` on, a config that can't be
/// recorded doesn't run: the operator opted into an audited bot, and an
/// unrecorded change going live is the one thing that must not happen. Off,
/// it warns and carries on. A dry run neither records nor ships: it quotes
/// nothing, so nothing has taken effect, and the real start records it.
fn record_config_at_startup(
    config_path: &str,
    config_text: &str,
    cfg: &Config,
    dry_run: bool,
) -> anyhow::Result<stitch_bot::changelog::ship::Mode> {
    use stitch_bot::changelog::ship;
    if dry_run {
        return Ok(ship::Mode::Off);
    }
    let path = std::path::Path::new(config_path);
    match stitch_bot::changelog::record_startup(path, config_text, stitch_bot::time::unix_now_ms())
    {
        Ok(recorded) => {
            if recorded > 0 {
                info!(
                    records = recorded,
                    "recorded parameter changes since the change log last saw this config"
                );
            }
            Ok(ship::mode(
                cfg.change_log.ship,
                ship::unshipped_opt_out(path),
            ))
        }
        Err(e) if cfg.change_log.ship => Err(e).context(
            "[change_log] ship is on, so Stitch won't run a config it couldn't record. The \
             directory next to stitch.toml has to be writable by the bot (the panel's per-bot \
             layout and the Textile compose file both mount it read-write)",
        ),
        Err(e) => {
            warn!("couldn't record parameter changes at startup: {e:#}");
            Ok(ship::Mode::Off)
        }
    }
}

async fn run(config_path: String, dry_run: bool) -> anyhow::Result<()> {
    let config_text = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading config {config_path}"))?;
    let cfg = Config::from_toml(&config_text)?;
    let shipping = record_config_at_startup(&config_path, &config_text, &cfg, dry_run)?;
    let signer = build_signer(&cfg).await?;
    let maker = signer.address();
    if !dry_run {
        let dir = std::path::Path::new(&config_path)
            .parent()
            .unwrap_or(std::path::Path::new("."));
        stitch_bot::chain::rpc::register_external_journal(
            cfg.chain_id,
            maker,
            dir.join("perps-funding-pending.json"),
        );
    }
    let permit2: Address = cfg.permit2.parse().context("invalid permit2 address")?;
    let reactor: Address = cfg.reactor.parse().context("invalid reactor address")?;

    print_startup_banner();

    info!(
        version = VERSION, maker = %maker, chain_id = cfg.chain_id,
        pools = cfg.pools.len(), dry_run, "Stitch starting"
    );
    warn_if_outdated().await;

    // One feed per distinct URL — pools can point at different price sources
    // (a shared feed can't price cNGN, COPM, and KES at once). Falls back to the
    // bot-level `[feed]` when a pool sets no `feed_url`.
    // `[issuer_spread]`: one gate checks every served spread for both loops,
    // and keeps the highest accepted revision next to the config (not in a
    // dry run). A state file it can't read stops the bot rather than let an
    // older spread back in.
    let spread_gate = cfg
        .issuer_spread
        .clone()
        .map(|table| {
            stitch_bot::pricing::issuer_spread::Gate::new(
                table,
                cfg.chain_id,
                stitch_bot::chain::rpc::Rpc::new(cfg.rpc_endpoints()),
                (!dry_run).then(|| std::path::Path::new(&config_path)),
            )
        })
        .transpose()
        .context("loading the [issuer_spread] state")?
        .map(std::sync::Arc::new);
    let mut feeds: HashMap<String, HttpFeed> = HashMap::new();
    for pool in &cfg.pools {
        // `offHours=1` is appended for an off-hours pool, so it never shares
        // a fetch, cached print or jump guard with a plain pool.
        let url = pool.feed_request_url(&cfg.feed.url);
        feeds.entry(url.clone()).or_insert_with(|| {
            HttpFeed::new(&url)
                .with_basis(cfg.price_basis())
                .with_spread_gate(spread_gate.clone())
        });
    }
    if cfg.curve_live() {
        info!(
            "inventory curve is live: quoting around the feed's centre before manual adjustments"
        );
    }
    let indexer = Indexer::from_base_url(&cfg.indexer_url);

    // Blue-leg I/O: a signing wallet (pays gas, sends fill()) and the subgraph
    // discoverer. The discoverer is only built when a subgraph is configured.
    let wallet = Wallet::new(cfg.rpc_endpoints(), signer.clone(), cfg.chain_id)
        .with_gas_caps(cfg.gas_caps());

    // Preflight: a maker can't fill orders it hasn't approved Permit2 to pull,
    // so block a live start on a missing approval (orders would post but
    // silently revert on fill). In dry-run we only warn, so signing can still be
    // exercised offline. A flaky RPC shouldn't hard-block dry-run, but a live
    // start stays cautious and surfaces the error.
    //
    // Vault mode is different: Permit2 pulls from the OperatorVault, which
    // approved both legs in its own constructor. `unapproved_tokens` inspects
    // the strategy EOA, so a vault bot would exit here even when the vault is
    // ready.
    if cfg.vault.is_some() {
        info!(
            "[vault] is set — skipping strategy-wallet Permit2 preflight; \
             the vault approved Permit2 in its constructor"
        );
    } else {
        // Same reason the approve path checks: the book rejects orders from a
        // wallet with code, so a delegated maker would quote into nothing.
        match ensure_maker_is_plain_eoa(&wallet).await {
            Ok(()) => {}
            Err(e) if dry_run => {
                warn!(error = %format!("{e:#}"), "maker wallet is not a plain EOA; continuing dry-run")
            }
            Err(e) => return Err(e),
        }
        match unapproved_tokens(&wallet, permit2, &cfg).await {
            Ok(missing) if !missing.is_empty() => {
                for m in &missing {
                    warn!(token = %m.token, reasons = ?m.reasons, "input token not approved to Permit2");
                }
                if dry_run {
                    warn!("missing Permit2 approvals: orders would post but fail to fill. Run `stitch approve` before going live.");
                } else {
                    anyhow::bail!(
                        "missing Permit2 approvals for {} token(s); run `stitch approve` first, or pass --dry-run to test without them",
                        missing.len()
                    );
                }
            }
            Ok(_) => info!("Permit2 approvals present for all enabled sides"),
            Err(e) if dry_run => {
                warn!(error = %e, "could not verify Permit2 approvals; continuing dry-run")
            }
            Err(e) => return Err(e).context("verifying Permit2 approvals"),
        }
    }

    let discoverer = cfg
        .subgraph_url
        .as_ref()
        .map(|u| Discoverer::new(u.clone()));
    let closer_pools = cfg.pools.iter().filter(|p| p.closer_enabled()).count();
    info!(
        blue_leg = discoverer.is_some(),
        closer_pools, "closer configured"
    );

    // Taker leg: the reactor's native fee is part of every fill's cost, so
    // read it on-chain once (the controller hard-caps it at 5 bps). If the
    // read fails the leg stays off for this run — never guess a fee.
    let taker_pools = cfg.pools.iter().filter(|p| p.limit_taker_enabled()).count();
    let taker_fee_bps = if taker_pools > 0 {
        match resolve_fee_bps(&wallet, reactor).await {
            Ok(fee) => {
                info!(
                    taker_pools,
                    fee_bps = fee,
                    "limit-order taker leg configured"
                );
                Some(fee)
            }
            Err(e) => {
                warn!(error = %e, "could not read the reactor fee; taker leg disabled for this run");
                None
            }
        }
    } else {
        None
    };

    let poster = Poster {
        indexer: &indexer,
        signer: signer.clone(),
        permit2,
        chain_id: cfg.chain_id,
        maker,
        reactor,
        dry_run,
    };

    if !cfg.book_enabled {
        info!("public ladder off — this bot will not rest orders on the book");
    }

    // One live history/cache per feed URL for both producers. A dry run
    // neither reads nor writes restart anchors.
    let anchor_dir = (!dry_run)
        .then(|| std::path::Path::new(&config_path).parent())
        .flatten();
    // RFQ's per-book windows are bounded by the ladder window. Admission
    // uses that widest window regardless of which loop fetched the sample;
    // a quote usable by any reader must always pass the jump guard.
    let prices = PriceCache::new(
        anchor_dir,
        FeedPolicy {
            jump: cfg.price_guard.jump(),
            staleness_secs: cfg.feed.staleness_secs,
        },
    )
    .with_spread_gate(spread_gate.clone());
    let mut feed_guards = FeedGuards::new(prices.clone(), cfg.feed.staleness_secs);

    // RFQ responder: spawned only when `[rfq].enabled`. With the config
    // off this is a no-op. The public ladder is a separate `book_enabled`
    // switch.
    let perps_task = stitch_bot::perps::maybe_spawn_with_signer(
        &cfg,
        dry_run,
        std::path::Path::new(&config_path),
        signer.clone(),
    );
    let change_log_task = stitch_bot::changelog::ship::spawn(
        &cfg,
        std::path::Path::new(&config_path),
        Some(maker.to_string()),
        shipping,
    );
    let rfq_task = stitch_bot::rfq::maybe_spawn(
        &cfg,
        signer.clone(),
        dry_run,
        std::path::Path::new(&config_path).parent(),
        prices,
    );

    // Per closer pool: position id → unix time we last submitted a fill for it,
    // so a pending tx or lagging subgraph can't trigger a duplicate `fill()`.
    let mut closer_pending: HashMap<Address, HashMap<U256, u64>> = HashMap::new();
    // Per pair: resting-order id → unix time we last submitted an executeBatch
    // for it, so a pending fill or indexer lag can't double-take an order.
    let mut taker_pending: HashMap<String, HashMap<String, u64>> = HashMap::new();
    // Per pool: unix time of the last heartbeat line. A working bot at steady
    // state posts nothing most ticks (fully committed, or a side has no
    // inventory), so without this the log looks dead. We emit a line whenever a
    // side posts, and at least every HEARTBEAT_SECS otherwise, so "it's alive"
    // and "why a side is quiet" are always visible.
    let mut last_heartbeat: HashMap<String, u64> = HashMap::new();
    // Per pool index: the feed session last quoted on, to log transitions.
    let mut last_sessions: HashMap<usize, Session> = HashMap::new();
    let mut last_clamps: HashMap<usize, Option<u32>> = HashMap::new();
    const HEARTBEAT_SECS: u64 = 60;
    let slot_nonce_state_path = slot_nonce_state_path(&config_path, cfg.chain_id, maker);
    let initial_next_nonce = unix_now().saturating_mul(1000);
    let (next_nonce, slot_nonces, slot_inputs, slot_deadlines) = if dry_run {
        (
            initial_next_nonce,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        )
    } else {
        load_slot_nonce_state(
            &slot_nonce_state_path,
            cfg.chain_id,
            maker,
            initial_next_nonce,
        )?
    };
    if !dry_run {
        info!(
            path = %slot_nonce_state_path.display(),
            slots = slot_nonces.len(),
            slot_inputs = slot_inputs.len(),
            next_nonce,
            "loaded slot nonce state"
        );
    }
    // `last_quote` (the last posted price per side, "buy:<pair>"/"sell:<pair>")
    // gates re-signing until the price moves past the refresh threshold or the
    // order nears its TTL (a flat market must still keep a live order).
    let mut state = QuoteState {
        last_quote: HashMap::new(),
        last_policy: HashMap::new(),
        last_spread: HashMap::new(),
        next_nonce,
        slot_nonces,
        slot_inputs,
        slot_deadlines,
    };
    // Probed once: the ladder's per-token balance and allowance ride in one
    // request where Multicall3 exists, and fall back to one call each where it
    // does not. A node that is down at startup just gets the slow path.
    let reader = match Batcher::detect(wallet.rpc()).await {
        Ok(reader) => reader,
        Err(e) => {
            warn!(
                error = %format!("{e:#}"),
                "could not probe for Multicall3; ladder reads go out one call at a time"
            );
            Batcher::sequential()
        }
    };
    info!(batched = reader.is_batched(), "ladder chain reads resolved");
    let gas_reserve = cfg.gas_reserve();
    let ctx = TickCtx {
        poster: &poster,
        wallet: &wallet,
        reader,
        state_path: &slot_nonce_state_path,
        gas_reserve,
        max_loss_bps: cfg.price_guard.max_loss_bps,
    };
    // Sides quoting "max" liquidity target an even share of each token's funded
    // balance instead of letting the first corridor keep draining it.
    let max_sides_by_token = count_max_sides(&cfg);
    // Per pair: the inventory lean's smoothed offsets, share, and jump guard.
    let mut lean_states: HashMap<String, LeanState> = HashMap::new();
    // Per pool index: the rolling TWAP the maker/taker center on when
    // configured. Keyed by index (not token pair) so two [[pools]] blocks that
    // share a pair — or override feed_url differently — each keep their own
    // history and window instead of silently sharing one Twap.
    let mut twaps: HashMap<usize, Twap> = HashMap::new();
    for pool in &cfg.pools {
        if let Some(window) = pool.twap_window() {
            info!(
                collateral = %pool.collateral,
                window_secs = window,
                max_deviation_bps = pool.twap_deviation_bps(),
                "TWAP quoting on: spreads center on the rolling feed average"
            );
            if pool.refresh_threshold_bps > 0 {
                warn!(
                    collateral = %pool.collateral,
                    refresh_threshold_bps = pool.refresh_threshold_bps,
                    "a re-quote deadband on a slow-moving TWAP center lets quotes sit stale \
                     between threshold crossings; set refresh_threshold_bps = 0 (or remove it) \
                     to keep the book pinned to the smoothed center"
                );
            }
        }
    }
    let mut interval = tokio::time::interval(Duration::from_secs(cfg.tick_interval_secs.max(1)));

    // Exit cleanly on Ctrl-C / SIGTERM. We only check between ticks, so a signal
    // mid-tick lets the current tick finish (no half-sent fill or dangling sign)
    // before we stop.
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received; stopping after current tick");
                if let Some(task) = &perps_task { task.abort(); }
                if let Some(task) = &change_log_task { task.abort(); }
                if let Some(task) = &rfq_task {
                    task.abort();
                }
                return Ok(());
            }
            _ = interval.tick() => {}
        }
        let mut budgets = TickBudgets::new(max_sides_by_token.clone());
        feed_guards.begin_tick();

        'pools: for (pool_idx, pool) in cfg.pools.iter().enumerate() {
            // Each pool prices off its own feed (or the bot-level default).
            let feed_url = pool.feed_request_url(&cfg.feed.url);
            let feed_url = feed_url.as_str();
            let feed = feeds.get(feed_url).expect("feed built at startup");
            let Some(quote) = feed_guards.fetch(feed_url, feed).await else {
                continue;
            };
            // Read the clock per pool, AFTER the awaited fetch — not once at
            // tick start. Earlier pools' signing/posting awaits (or the fetch
            // itself) can stall past the TWAP window; a tick-start `now` would
            // understate that gap, defeat the TWAP's bot-observation-gap
            // reset, and place the averaging window in the pre-stall past.
            // A pool sharing an earlier pool's feed reuses that pool's print,
            // so the stall ages it too: `usable` below judges its age against
            // this `now`.
            let now = unix_now();
            // A fresh timestamp with a garbage price (zero, negative, NaN), or
            // a print the feed flags degraded, is as untradeable as a stale
            // one: go dark for the pool instead of letting the maker, taker,
            // closer — or a TWAP carrying an old valid sample — keep quoting
            // through it. Skipping before `observe` also keeps the print out
            // of the TWAP. The one degraded print the ladder quotes is a
            // move-clamped one (see `pricing::clamped`): `clamped` carries
            // it, the book below widens for it, and the taker and closer sit
            // it out.
            let clamped = match quotable(&quote, now, cfg.feed.staleness_secs) {
                Ok(clamped) => clamped,
                Err(Unusable::Stale) => {
                    warn!(feed = %stitch_bot::changelog::params::redact(&feed_url), feed_ts = quote.timestamp, now, "stale or invalid feed timestamp; skipping pool");
                    continue;
                }
                Err(Unusable::BadPrice) => {
                    warn!(feed = %stitch_bot::changelog::params::redact(&feed_url), price = quote.price, "unusable feed price; skipping pool");
                    continue;
                }
                Err(Unusable::Degraded) => {
                    warn!(feed = %stitch_bot::changelog::params::redact(&feed_url), price = quote.price, reason = quote.degraded_reason.label(), "feed flagged the price degraded (held, fallback or no quotable reason); skipping pool");
                    continue;
                }
                Err(Unusable::UnknownSession) => {
                    warn!(feed = %stitch_bot::changelog::params::redact(&feed_url), price = quote.price, "feed labelled the price with an unknown session; skipping pool");
                    continue;
                }
            };
            // A session-bound feed's offshore or held print: quoted wider and
            // smaller, and only by a pool with an off_hours block. A live
            // print (every other feed) leaves everything below unchanged.
            let off_hours = match off_hours::assess(&quote, pool.off_hours.as_ref(), now) {
                Ok(off) => off,
                Err(refusal) => {
                    warn!(feed = %stitch_bot::changelog::params::redact(&feed_url), session = quote.session.label(), "{}", refusal.describe());
                    continue;
                }
            };
            log_session_change(&mut last_sessions, pool_idx, feed_url, &quote, off_hours);
            // An issuer's verified spread, when this pool takes one, replaces
            // its offsets for the ladder and the taker leg below. The RFQ
            // books take the same spread in `Engine::module_book`.
            let pool =
                pool.with_issuer_spread(quote.spread.verified(), cfg.issuer_spread_even_only());
            let pool: &PoolConfig = &pool;
            // A clamped print widens both sides by the pool's extra, floored
            // by the feed's gap. `None` on a live print.
            let clamp_extra = clamped.map(|c| clamped::extra_bps(c, pool.clamped_extra_bps()));
            log_clamp_change(&mut last_clamps, pool_idx, feed_url, &quote, clamp_extra);
            let (debt, collateral): (Address, Address) =
                match (pool.debt.parse(), pool.collateral.parse()) {
                    (Ok(d), Ok(c)) => (d, c),
                    _ => {
                        warn!(pool = %pool.collateral, "invalid token address; skipping");
                        continue;
                    }
                };
            let pair = format!(
                "{}/{}",
                pool.collateral.to_lowercase(),
                pool.debt.to_lowercase()
            );

            // ----- Price surface. `spot` is this tick's feed value; `mid` is
            // the center the maker, taker, and lean quote off — the rolling
            // TWAP when configured, so the book holds near the settled mean
            // instead of chasing every tick. The guard bounds how far a
            // lagging center may post through spot on a persistent move. -----
            let spot = quote.price;
            let (mid, guard) = match pool.twap_window() {
                Some(window) => {
                    let twap = twaps
                        .entry(pool_idx)
                        .or_insert_with(|| Twap::new(window, cfg.feed.staleness_secs));
                    if let Some(reason) = twap.observe(quote.timestamp, spot, now) {
                        // A reset drops the TWAP back to spot: the smoothing is
                        // gone until the window refills. Never silent — an
                        // operator watching a flapping feed or a slept laptop
                        // needs to know the fade behavior isn't live.
                        warn!(pair = %pair, reason, "TWAP history reset — quoting off spot until the window refills");
                    }
                    (
                        twap.value(now).unwrap_or(spot),
                        Some(SpotDeviationGuard::new(spot, pool.twap_deviation_bps())),
                    )
                }
                None => (spot, None),
            };

            // ----- Inventory lean. Shadow computes and logs next to the live
            // quotes (no behavior change); Live replaces the maker prices. The
            // share is re-read on fills and at most once per 60s otherwise. -----
            let lean = match (pool.lean_mode(), pool.lean_params()) {
                (LeanMode::Off, _) | (_, None) => None,
                (mode, Some(params)) => {
                    let lean_state = lean_states
                        .entry(pair.clone())
                        .or_insert_with(|| LeanState::new(&params));
                    if lean_state.needs_inventory(now) {
                        match read_inventory(&wallet, maker, collateral, debt, &gas_reserve).await {
                            Ok((coll, debt_bal)) => lean_state.set_inventory(
                                coll,
                                pool.collateral_decimals,
                                debt_bal,
                                pool.debt_decimals,
                                mid,
                                now,
                                &params,
                            ),
                            Err(e) => warn!(
                                pair = %pair, error = %format!("{e:#}"),
                                "could not read inventory; lean keeps its last offsets"
                            ),
                        }
                    }
                    let decision = lean_state.decide(mid, &params);
                    log_lean(mode, &pair, pool, mid, &params, &decision);
                    Some((mode, decision))
                }
            };

            let mut posted_bid = 0usize;
            let mut posted_ask = 0usize;
            // RFQ-only (`book_enabled = false`): do not rest orders on the
            // public book. Spreads and liquidity still size the RFQ responder;
            // the taker/closer legs below are unchanged.
            if cfg.book_enabled {
                for side in [Side::Bid, Side::Ask] {
                    let price_override = match lean {
                        Some((LeanMode::Live, decision)) => {
                            let lean_price = match side {
                                Side::Bid => decision.bid,
                                Side::Ask => decision.ask,
                            };
                            match lean_price {
                                Some(price) => Some(price),
                                // The lean pulled this side (critical inventory or
                                // a fair jump): stop reposting and let the live
                                // orders age out through their TTL.
                                None => continue,
                            }
                        }
                        _ => None,
                    };
                    let outcome = quote_side(
                        &ctx,
                        &mut state,
                        &mut budgets,
                        pool,
                        &pair,
                        debt,
                        collateral,
                        side,
                        mid,
                        spot,
                        price_override,
                        guard,
                        off_hours,
                        clamp_extra,
                        now,
                        feed_guards.revalidate(
                            feed_url,
                            feed,
                            pool.off_hours.as_ref(),
                            off_hours,
                            &quote,
                            pool.clamped_extra_bps(),
                            clamp_extra,
                        ),
                    )
                    .await;
                    match outcome {
                        // A ledger failure or a post-sign price refusal makes
                        // the rest of this pool's tick unsafe too.
                        SideOutcome::AbortPool => continue 'pools,
                        SideOutcome::Done { posted, fills } => {
                            if fills > 0 {
                                // Orders of ours filled since the last post: the
                                // inventory moved, so re-read the share next tick.
                                if let Some(lean_state) = lean_states.get_mut(&pair) {
                                    lean_state.note_fill(now);
                                }
                            }
                            match side {
                                Side::Bid => posted_bid = posted,
                                Side::Ask => posted_ask = posted,
                            }
                        }
                    }
                }
            }
            // Heartbeat: always on a post, otherwise throttled to HEARTBEAT_SECS
            // so a healthy-but-idle bot still shows a pulse (and its live price).
            let last = last_heartbeat.entry(pair.clone()).or_insert(0);
            if posted_bid + posted_ask > 0 || now.saturating_sub(*last) >= HEARTBEAT_SECS {
                *last = now;
                match off_hours {
                    None => info!(
                        pair = %pair,
                        price = spot,
                        mid,
                        bids_posted = posted_bid,
                        asks_posted = posted_ask,
                        clamp_extra_bps = clamp_extra.unwrap_or(0),
                        "tick"
                    ),
                    Some(off) => info!(
                        pair = %pair,
                        price = spot,
                        mid,
                        bids_posted = posted_bid,
                        asks_posted = posted_ask,
                        session = off.session.label(),
                        market_age_hours = format!("{:.1}", off.market_age_hours()),
                        extra_bps = off.extra_bps,
                        "tick"
                    ),
                }
            }
            // The taker and closer fill on-chain at this tick's price. Neither
            // has a size the off-hours cap could bound, so both sit out until
            // the session is live again; the book above is the off-hours quote.
            // The same goes for a move-clamped print: they act on the price
            // itself, not around it, so they wait for a live one. (`is_current`
            // below refuses any degraded print too; this says so up front.)
            if off_hours.is_some() || clamp_extra.is_some() {
                continue 'pools;
            }
            // ----- Taker leg: fill users' resting limit orders that crossed our
            // own quote (a user ask at/below our bid, a user bid at/above our
            // ask). Same feed tick, same spreads — no separate strategy. -----
            if !feed_guards.is_current(feed_url, &quote) {
                continue 'pools;
            }
            if let Some(fee_bps) = taker_fee_bps {
                if pool.limit_taker_enabled() {
                    // With the lean live, the taker prices off the same lean
                    // quotes as the maker — one price surface, and a pulled
                    // side takes nothing. A side without a configured spread
                    // stays off either way (the lean never enables a side).
                    // The same TWAP center and spot-deviation guard apply, so
                    // the maker's book and the taker's fills never disagree.
                    let (taker_bid, taker_ask) = match lean {
                        Some((LeanMode::Live, decision)) => (
                            pool.buy_spread().and(decision.bid),
                            pool.sell_spread().and(decision.ask),
                        ),
                        _ => (
                            pool.buy_spread().map(|s| bid_price(mid, s)),
                            pool.sell_spread().map(|s| ask_price(mid, s)),
                        ),
                    };
                    let taker_bid = taker_bid.map(|p| Side::Bid.guarded_price(p, guard));
                    let taker_ask = taker_ask.map(|p| Side::Ask.guarded_price(p, guard));
                    let taker_ctx = TakerCtx {
                        collateral,
                        debt,
                        collateral_decimals: pool.collateral_decimals,
                        debt_decimals: pool.debt_decimals,
                        bid: taker_bid,
                        ask: taker_ask,
                        fee_bps,
                        min_profit_debt: pool
                            .limit_taker_min_profit_debt
                            .as_deref()
                            .unwrap_or("0")
                            .parse()
                            .unwrap_or(U256::ZERO),
                        max_orders: pool.limit_taker_max_orders.unwrap_or(10) as usize,
                        gas_reserve,
                    };
                    let pending = taker_pending.entry(pair.clone()).or_default();
                    for (side, outcome) in take_pool_once(
                        &wallet,
                        &indexer,
                        &taker_ctx,
                        cfg.chain_id,
                        permit2,
                        reactor,
                        dry_run,
                        pending,
                        now,
                    )
                    .await
                    {
                        match outcome {
                            Ok(TakeOutcome::Nothing) => {}
                            Ok(TakeOutcome::Planned { orders, spend }) => info!(
                                pair = %pair, side, orders, spend = %spend,
                                "[dry-run] would fill resting limit orders"
                            ),
                            Ok(TakeOutcome::Filled {
                                hash,
                                orders,
                                spend,
                            }) => {
                                info!(
                                    pair = %pair, side, hash = %hash, orders, spend = %spend,
                                    "filled resting limit orders"
                                );
                                // A taker fill spends one wallet asset and
                                // receives the other — that's an inventory
                                // move like any maker fill, so the lean
                                // re-reads the share next tick.
                                if let Some(lean_state) = lean_states.get_mut(&pair) {
                                    lean_state.note_fill(now);
                                }
                            }
                            Err(e) => {
                                warn!(pair = %pair, side, error = %e, "taker tick failed")
                            }
                        }
                    }
                }
            }

            // ----- Blue leg: close this pool's in-the-money auction positions. -----
            if !feed_guards.is_current(feed_url, &quote) {
                continue 'pools;
            }
            if let Some(discoverer) = discoverer.as_ref() {
                if pool.closer_enabled() {
                    let closer_pool = match build_closer_pool(pool) {
                        Ok(p) => p,
                        Err(e) => {
                            warn!(error = %e, "invalid closer config; skipping pool");
                            continue;
                        }
                    };
                    let strategy = StrategyConfig {
                        // Deliberately the instantaneous feed, not the TWAP
                        // mid: the closer values a one-shot on-chain fill at
                        // execution time, where the current price is the
                        // right mark. The TWAP smooths standing quotes that
                        // rest in the book waiting to be picked off.
                        oracle_rate_ray: oracle_rate_ray(
                            quote.price,
                            pool.debt_decimals,
                            pool.collateral_decimals,
                        ),
                        min_margin_collateral: pool
                            .min_margin_collateral
                            .as_deref()
                            .unwrap_or("0")
                            .parse()
                            .unwrap_or(U256::ZERO),
                        skip_past_window: pool.skip_past_window.unwrap_or(true),
                        now,
                    };
                    let pending = closer_pending.entry(closer_pool.pool_address).or_default();
                    match close_pool_once(
                        &wallet,
                        discoverer,
                        &closer_pool,
                        &strategy,
                        dry_run,
                        pending,
                    )
                    .await
                    {
                        Ok(CloseOutcome::Nothing) => {}
                        Ok(CloseOutcome::Planned { positions, debt_in }) => info!(
                            pool = %closer_pool.pool_address, positions, debt_in = %debt_in,
                            "[dry-run] would close batch"
                        ),
                        Ok(CloseOutcome::Filled {
                            hash,
                            positions,
                            debt_in,
                        }) => {
                            info!(
                                pool = %closer_pool.pool_address, hash = %hash, positions,
                                debt_in = %debt_in, "closed batch"
                            );
                            // Closing spends debt and receives collateral from
                            // the same wallet the lean measures.
                            if let Some(lean_state) = lean_states.get_mut(&pair) {
                                lean_state.note_fill(now);
                            }
                        }
                        Err(e) => {
                            warn!(pool = %closer_pool.pool_address, error = %e, "close tick failed")
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn quote(price: f64, timestamp: u64) -> Quote {
        Quote {
            price,
            timestamp,
            degraded: false,
            spread: Default::default(),
            reference: None,
            bid: None,
            ask: None,
            session: Default::default(),
            market_at: None,
            market_source: None,
            degraded_reason: Default::default(),
            clamp_gap_bps: None,
        }
    }

    use stitch_bot::pricing::jump::Hold;

    fn prices() -> PriceCache {
        PriceCache::new(
            None,
            FeedPolicy {
                jump: stitch_bot::config::PriceGuardConfig::default().jump(),
                staleness_secs: 300,
            },
        )
    }

    fn guards(prices: PriceCache) -> FeedGuards {
        FeedGuards::new(prices, 300)
    }

    struct Ticking(std::sync::atomic::AtomicU64);

    impl PriceFeed for Ticking {
        async fn fetch(&self) -> anyhow::Result<Quote> {
            let at = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(quote(10.0, at))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_pools_on_one_feed_do_not_confirm_a_cold_start_in_one_tick() {
        let now = unix_now();
        let feed = Ticking(std::sync::atomic::AtomicU64::new(now - 1));
        let mut g = guards(prices());
        assert_eq!(g.fetch("a", &feed).await, None);
        assert_eq!(g.fetch("a", &feed).await, None);
        assert_eq!(g.prices.hold("a"), Some(Hold::WarmingUp));
        tokio::time::advance(Duration::from_secs(1)).await;
        g.begin_tick();
        assert_eq!(g.fetch("a", &feed).await, Some(quote(10.0, now)));
        assert_eq!(g.fetch("a", &feed).await, Some(quote(10.0, now)));
    }

    struct Down;

    impl PriceFeed for Down {
        async fn fetch(&self) -> anyhow::Result<Quote> {
            anyhow::bail!("connection refused")
        }
    }

    #[tokio::test]
    async fn a_failed_fetch_skips_every_pool_on_the_feed_for_the_tick() {
        let mut g = guards(prices());
        assert_eq!(g.fetch("a", &Down).await, None);
        let now = unix_now();
        let feed = Ticking(now.into());
        assert_eq!(g.fetch("a", &feed).await, None);
        assert_eq!(feed.0.load(std::sync::atomic::Ordering::SeqCst), now);
        g.begin_tick();
        assert_eq!(g.fetch("a", &feed).await, None); // first healthy read only
        assert_eq!(g.prices.hold("a"), Some(Hold::WarmingUp));
    }

    #[tokio::test(start_paused = true)]
    async fn an_issuer_spread_set_since_the_snapshot_stops_the_next_leg() {
        use stitch_bot::pricing::issuer_spread::{IssuerSpread, SpreadSlot};
        let now = unix_now();
        let rfq = prices();
        let tick = guards(rfq.clone());
        rfq.admit(tokio::time::Instant::now(), "a", quote(1.0, now), now);
        tokio::time::advance(Duration::from_secs(1)).await;
        rfq.admit(tokio::time::Instant::now(), "a", quote(1.0, now), now);
        assert!(tick.is_current("a", &quote(1.0, now)));
        // Same price, but the RFQ loop's read now carries an issuer spread:
        // the taker and closer mustn't start on the tick's spread-less one.
        let mut with_spread = quote(1.0, now);
        with_spread.spread = SpreadSlot::Verified(IssuerSpread {
            buy_bps: 25,
            sell_bps: 30,
            revision: 12,
        });
        rfq.admit(tokio::time::Instant::now(), "a", with_spread.clone(), now);
        assert!(!tick.is_current("a", &quote(1.0, now)));
        assert!(tick.is_current("a", &with_spread));
    }

    #[tokio::test(start_paused = true)]
    async fn rfq_and_tick_share_holds_recovery_and_cached_pool_reads() {
        let now = unix_now();
        let rfq = prices();
        let mut tick = guards(rfq.clone());
        let feed = MutableFeed(std::sync::RwLock::new(Some(quote(1.0, now))));
        assert_eq!(tick.fetch("a", &feed).await, None);
        // Its concurrent startup response cannot confirm the tick's candidate.
        rfq.admit(tokio::time::Instant::now(), "a", quote(1.0, now), now);
        assert_eq!(tick.fetch("a", &Down).await, None);
        assert_eq!(rfq.hold("a"), Some(Hold::WarmingUp));
        // RFQ's next poll confirms the same shared candidate.
        tokio::time::advance(Duration::from_secs(1)).await;
        rfq.admit(tokio::time::Instant::now(), "a", quote(1.0, now), now);
        assert_eq!(tick.fetch("a", &Down).await, Some(quote(1.0, now)));
        // RFQ sees a conflicting replica at the same timestamp. Its hold
        // removes the quote even for a pool reusing this tick's old fetch.
        rfq.admit(tokio::time::Instant::now(), "a", quote(10.0, now), now);
        assert_eq!(tick.fetch("a", &Down).await, None);
        assert!(!tick.is_current("a", &quote(1.0, now)));
        assert!(matches!(rfq.hold("a"), Some(Hold::Jumped { .. })));
        // A fresh fetch back at the trusted level recovers both readers.
        tick.begin_tick();
        assert_eq!(tick.fetch("a", &feed).await, Some(quote(1.0, now)));
        assert_eq!(rfq.get("a"), Some(quote(1.0, now)));
        assert_eq!(rfq.hold("a"), None);
        // A jump first seen by the tick loop likewise invalidates RFQ.
        *feed.0.write().unwrap() = Some(quote(10.0, now));
        tick.begin_tick();
        assert_eq!(tick.fetch("a", &feed).await, None);
        assert_eq!(rfq.get("a"), None);
        // Repeated reads in either loop cannot warm up a separate baseline.
        rfq.admit(tokio::time::Instant::now(), "a", quote(10.0, now), now);
        assert_eq!(rfq.get("a"), None);
        tick.begin_tick();
        assert_eq!(tick.fetch("a", &feed).await, None);
        // Histories remain isolated by URL.
        assert_eq!(rfq.hold("b"), None);
        rfq.admit(tokio::time::Instant::now(), "b", quote(10.0, now), now);
        tokio::time::advance(Duration::from_secs(1)).await;
        rfq.admit(tokio::time::Instant::now(), "b", quote(10.0, now), now);
        assert_eq!(rfq.get("b"), Some(quote(10.0, now)));
        assert_eq!(rfq.get("a"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_change_at_the_same_price_stops_the_ladder_and_later_legs() {
        let now = unix_now();
        let rfq = prices();
        let mut tick = guards(rfq.clone());
        let live = quote(1.0, now);
        let feed = MutableFeed(std::sync::RwLock::new(Some(live.clone())));
        rfq.admit(tokio::time::Instant::now(), "a", live.clone(), now);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(tick.fetch("a", &feed).await, Some(live.clone()));
        let cfg = off_hours_config();
        assert_eq!(
            tick.revalidate("a", &feed, Some(&cfg), None, &quote(1.0, 0), 10, None)
                .await,
            Some(1.0)
        );
        // The market closes while the batch is signed: the held price is the
        // last market price, so only the session tells them apart.
        let held = Quote {
            session: Session::Held,
            market_at: Some(now),
            ..live.clone()
        };
        *feed.0.write().unwrap() = Some(held.clone());
        assert_eq!(
            tick.revalidate("a", &feed, Some(&cfg), None, &quote(1.0, 0), 10, None)
                .await,
            None
        );
        assert!(!tick.is_current("a", &live));
        let priced = off_hours::assess(&held, Some(&cfg), now).unwrap();
        assert_eq!(
            tick.revalidate("a", &feed, Some(&cfg), priced, &quote(1.0, 0), 10, None)
                .await,
            Some(1.0)
        );
        assert!(tick.is_current("a", &held));
    }

    fn off_hours_config() -> off_hours::OffHoursConfig {
        off_hours::OffHoursConfig {
            offshore_extra_bps: 50,
            held_extra_bps: 100,
            held_extra_bps_per_hour: 10,
            held_max_extra_bps: 300,
            held_max_hours: 2.0,
            max_notional_debt: "1000000".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_ladder_is_reassessed_after_signing() {
        let now = unix_now();
        let rfq = prices();
        let mut tick = guards(rfq.clone());
        let cfg = off_hours_config();
        let held_since = |secs: u64| Quote {
            session: Session::Held,
            market_at: Some(now - secs),
            ..quote(1.0, now)
        };
        // Drafts built 1h59m into the hold, at its extra then.
        let drafted = held_since(7_140);
        let priced = off_hours::assess(&drafted, Some(&cfg), now).unwrap();
        let feed = MutableFeed(std::sync::RwLock::new(Some(drafted.clone())));
        rfq.admit(tokio::time::Instant::now(), "a", drafted.clone(), now);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(tick.fetch("a", &feed).await, Some(drafted.clone()));
        assert_eq!(
            tick.revalidate("a", &feed, Some(&cfg), priced, &quote(1.0, 0), 10, None)
                .await,
            Some(1.0)
        );
        // Signing ran past held_max_hours: same session, same price, refused.
        let past = held_since(7_260);
        *feed.0.write().unwrap() = Some(past);
        assert_eq!(
            tick.revalidate("a", &feed, Some(&cfg), priced, &quote(1.0, 0), 10, None)
                .await,
            None
        );
        // An extra smaller than the one now required is refused too.
        let tighter = off_hours::assess(&held_since(60), Some(&cfg), now).unwrap();
        *feed.0.write().unwrap() = Some(drafted);
        assert_eq!(
            tick.revalidate("a", &feed, Some(&cfg), tighter, &quote(1.0, 0), 10, None)
                .await,
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_clamp_while_signing_withholds_a_batch_priced_narrower() {
        use stitch_bot::pricing::clamped::DegradedReason;
        let now = unix_now();
        let rfq = prices();
        let mut tick = guards(rfq.clone());
        let live = quote(1.0, now);
        let clamped = |gap: f64| Quote {
            degraded: true,
            degraded_reason: DegradedReason::Clamped,
            clamp_gap_bps: Some(gap),
            ..live.clone()
        };
        let feed = MutableFeed(std::sync::RwLock::new(Some(live.clone())));
        rfq.admit(tokio::time::Instant::now(), "a", live.clone(), now);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(tick.fetch("a", &feed).await, Some(live.clone()));
        async fn revalidate(
            tick: &mut FeedGuards,
            feed: &MutableFeed,
            priced: &Quote,
            priced_clamp: Option<u32>,
        ) -> Option<f64> {
            tick.revalidate("a", feed, None, None, priced, 10, priced_clamp)
                .await
        }
        // Priced live, still live.
        assert_eq!(revalidate(&mut tick, &feed, &live, None).await, Some(1.0));
        // The feed clamps while the live-priced batch is signed: withheld.
        *feed.0.write().unwrap() = Some(clamped(4.0));
        assert_eq!(revalidate(&mut tick, &feed, &live, None).await, None);
        // A batch priced on the clamp posts.
        assert_eq!(
            revalidate(&mut tick, &feed, &live, Some(10)).await,
            Some(1.0)
        );
        // ...until the gap outgrows the extra it was priced with.
        *feed.0.write().unwrap() = Some(clamped(12.5));
        assert_eq!(revalidate(&mut tick, &feed, &live, Some(10)).await, None);
        assert_eq!(
            revalidate(&mut tick, &feed, &live, Some(13)).await,
            Some(1.0)
        );
        // A freeze is never posted through.
        *feed.0.write().unwrap() = Some(Quote {
            degraded_reason: DegradedReason::Held,
            ..clamped(0.0)
        });
        assert_eq!(revalidate(&mut tick, &feed, &live, Some(50)).await, None);
        // The taker and closer gate refuses a clamped print outright.
        assert!(!tick.is_current("a", &clamped(4.0)));
    }

    struct MutableFeed(std::sync::RwLock<Option<Quote>>);

    impl PriceFeed for MutableFeed {
        async fn fetch(&self) -> anyhow::Result<Quote> {
            self.0
                .read()
                .unwrap()
                .clone()
                .ok_or_else(|| anyhow::anyhow!("feed unavailable"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_startup_tick_response_cannot_confirm_the_rfq_candidate() {
        struct DelayedFeed {
            sample: Quote,
            entered: tokio::sync::Notify,
            resume: tokio::sync::Semaphore,
        }
        impl PriceFeed for DelayedFeed {
            async fn fetch(&self) -> anyhow::Result<Quote> {
                self.entered.notify_one();
                self.resume.acquire().await.unwrap().forget();
                Ok(self.sample.clone())
            }
        }
        let now = unix_now();
        let rfq = prices();
        let mut tick = guards(rfq.clone());
        let feed = DelayedFeed {
            sample: quote(1.0, now),
            entered: tokio::sync::Notify::new(),
            resume: tokio::sync::Semaphore::new(0),
        };
        let (result, ()) = tokio::join!(tick.fetch("a", &feed), async {
            feed.entered.notified().await;
            rfq.admit(tokio::time::Instant::now(), "a", quote(1.0, now), now);
            tokio::time::advance(Duration::from_secs(5)).await;
            feed.resume.add_permits(1);
        });
        assert_eq!(result, None);
        assert_eq!(rfq.get("a"), None);
        assert_eq!(rfq.hold("a"), Some(Hold::WarmingUp));
        // A new poll after the delayed response can confirm the same sample.
        tick.begin_tick();
        feed.resume.add_permits(1);
        assert_eq!(tick.fetch("a", &feed).await, Some(quote(1.0, now)));
    }

    struct DelayedSigner {
        inner: stitch_bot::signer::LocalSigner,
        entered: tokio::sync::Notify,
        resume: tokio::sync::Semaphore,
    }

    #[async_trait::async_trait]
    impl stitch_bot::signer::Signer for DelayedSigner {
        async fn sign_digest(&self, digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            self.entered.notify_one();
            self.resume.acquire().await.unwrap().forget();
            self.inner.sign_digest(digest).await
        }
        fn address(&self) -> Address {
            self.inner.address()
        }
    }

    #[tokio::test]
    async fn a_signed_ladder_is_revalidated_before_any_order_reaches_the_venue() {
        use axum::{routing::post, Json, Router};
        use serde_json::{json, Value};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use stitch_bot::book::maker::drafts_within_band;
        use stitch_bot::book::poster::OrderDraft;
        use stitch_bot::signer::{parse_private_key, LocalSigner, Signer};

        let now = unix_now();
        let mut degraded = quote(1.0, now);
        degraded.degraded = true;
        // An issuer set a spread while the ladder (priced without one) was
        // being signed: inside the band, so only the spread check refuses it.
        let mut spread_set = quote(1.001, now);
        spread_set.spread = stitch_bot::pricing::issuer_spread::SpreadSlot::Verified(
            stitch_bot::pricing::issuer_spread::IssuerSpread {
                buy_bps: 25,
                sell_bps: 30,
                revision: 12,
            },
        );
        for (name, next, expected) in [
            ("healthy", Some(quote(1.001, now)), 2),
            ("issuer spread changed", Some(spread_set.clone()), 0),
            ("outside band", Some(quote(1.05, now)), 0),
            ("degraded", Some(degraded), 0),
            ("stale", Some(quote(1.0, now - 600)), 0),
            ("bad price", Some(quote(0.0, now)), 0),
            // Favorable to the ask, so only the jump gate should refuse it.
            ("jump", Some(quote(0.5, now)), 0),
            ("unavailable", None, 0),
        ] {
            tokio::time::pause();
            let feed = MutableFeed(std::sync::RwLock::new(Some(quote(1.0, now))));
            let mut guards = guards(prices());
            assert_eq!(guards.fetch("feed", &feed).await, None);
            tokio::time::advance(Duration::from_secs(1)).await;
            guards.begin_tick();
            assert_eq!(guards.fetch("feed", &feed).await, Some(quote(1.0, now)));
            // The loopback HTTP venue below needs a running clock.
            tokio::time::resume();

            let mut pool = Config::from_toml(include_str!("../stitch.example.toml"))
                .unwrap()
                .pools[0]
                .clone();
            pool.debt_decimals = 6;
            pool.collateral_decimals = 6;
            let drafts: Vec<_> = [1_050_000u64, 1_000_000]
                .into_iter()
                .enumerate()
                .map(|(i, output)| OrderDraft {
                    nonce: i as u64 + 1,
                    slot_key: format!("ask:{i}"),
                    client_order_id: None,
                    input_amount: U256::from(1_000_000),
                    output_amount: U256::from(output),
                })
                .collect();
            assert!(drafts_within_band(Side::Ask, &pool, &drafts, 1.0, 100));
            let signer = Arc::new(DelayedSigner {
                inner: LocalSigner::new(parse_private_key(&"01".repeat(32)).unwrap()),
                entered: tokio::sync::Notify::new(),
                resume: tokio::sync::Semaphore::new(0),
            });
            let received = Arc::new(AtomicUsize::new(0));
            let count = received.clone();
            let app = Router::new().route(
                "/graphql",
                post(move |Json(body): Json<Value>| {
                    let count = count.clone();
                    async move {
                        let orders = body["variables"]["input"].as_array().unwrap();
                        assert_eq!(orders.len(), 2);
                        assert!(orders
                            .iter()
                            .all(|o| o["signature"].as_str().unwrap().starts_with("0x")));
                        count.fetch_add(orders.len(), Ordering::SeqCst);
                        Json(
                            json!({"data": {"submitFillerOrders": [{"id": "one"}, {"id": "two"}]}}),
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let indexer =
                Indexer::new(format!("http://{}/graphql", listener.local_addr().unwrap()));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let poster = Poster {
                indexer: &indexer,
                signer: signer.clone(),
                maker: signer.address(),
                permit2: Address::new([2; 20]),
                reactor: Address::new([3; 20]),
                chain_id: 8453,
                dry_run: false,
            };
            let (result, ()) = tokio::join!(
                poster.post_many(
                    300,
                    Address::new([4; 20]),
                    Address::new([5; 20]),
                    &drafts,
                    "ask",
                    1.0,
                    async {
                        guards
                            .revalidate("feed", &feed, None, None, &quote(1.0, now), 10, None)
                            .await
                            .is_some_and(|spot| {
                                drafts_within_band(Side::Ask, &pool, &drafts, spot, 100)
                            })
                    }
                ),
                async {
                    tokio::time::timeout(Duration::from_secs(2), signer.entered.notified())
                        .await
                        .unwrap();
                    *feed.0.write().unwrap() = next.clone();
                    signer.resume.add_permits(drafts.len());
                }
            );
            server.abort();
            assert_eq!(result.posted, expected, "{name}");
            assert_eq!(result.withheld, expected == 0, "{name}");
            assert_eq!(received.load(Ordering::SeqCst), expected, "{name}");
            // A later pool in this tick also sees the post-sign read.
            assert_eq!(
                guards.fetch("feed", &Ticking(1.into())).await,
                if name == "jump" { None } else { next },
                "{name}"
            );
        }
    }
}
