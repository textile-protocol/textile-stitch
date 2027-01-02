// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! The RFQ responder — Stitch's private-quote leg.
//!
//! Answers the venue's private quote requests over a WebSocket
//! (`/v2/maker/stream`): publish indicative levels every second, and reply to
//! each `quoteRequest` with a firm, taker-bound, Permit2-signed `LimitOrder`
//! within the venue's reply budget (~5.5 s hard, <400 ms target). The public
//! ladder is a separate switch (`book_enabled`); RFQ-only bots skip it.
//!
//! Kill switch: the whole module is spawned from `run()` only when
//! `[rfq].enabled = true` and the bot has at least one pool. Anything
//! less and no code here executes — a disabled config is behaviorally
//! identical to a build without the module.
//!
//! Shared with the ladder: the same feed URLs, the same
//! `quote::bid_price`/`ask_price` spreads, the same [`crate::protocol::eip712`] Permit2
//! digest and the same order-bytes encoder — one pricing and signing story,
//! two distribution channels. RFQ tightens staleness per feed (see
//! [`crate::config::rfq_staleness_secs`]) so a 900s ladder template cannot
//! keep firm quotes on a 14-minute-old print; the ladder still uses
//! `[feed].staleness_secs` as written. Both loops share live guard state and
//! the price cache. Fetching stays independent: RFQ runs its own 1 s cadence
//! so a slow ladder tick cannot stall its feed refresh. Also independent:
//! the nonce ledger (RFQ nonces live in a disjoint namespace, see [`nonce`])
//! and — the point of dual-run —
//! **inventory**. RFQ quotes `min(balance, Permit2 allowance)` in full, minus
//! its own in-flight quotes ([`reserve`]) and, when the token is the chain's
//! gas coin, the gas reserve
//! ([`crate::chain::gas_reserve`]); a ladder holding the whole
//! wallet on the book does not shrink a firm quote, and a firm quote does not
//! shrink the next ladder. Two channels pledging one balance means a fill can
//! revert when both land at once, which beats halving the depth of both.

mod desk;
mod fills;
mod guard;
pub mod iso8601;
mod liquidity;
pub mod math;
mod modules;
pub mod nonce;
pub mod order;
pub mod reserve;
pub mod responder;
pub mod session;
pub mod wire;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use alloy_primitives::{Address, Bytes, U256};
use anyhow::Context as _;
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use tokio_tungstenite::tungstenite::protocol::Message;
use tracing::{debug, error, info, warn};

use crate::book::taker::encode_order_bytes;
use crate::chain::gas_caps::GasCaps;
use crate::chain::gas_reserve::GasReserve;
use crate::chain::multicall::{
    decode_uint, encode_get_eth_balance, Batcher, Call, CANONICAL_MULTICALL3,
};
use crate::chain::rpc::{transaction_may_still_land, Rpc, RpcEndpoints, Wallet};
use crate::chain::snapshot::{record, Publisher, RecordedRead};
use crate::closer::executor::{encode_allowance, encode_balance_of};
use crate::config::{rfq_staleness_secs_for_pool, Config};
use crate::pricing::feed::{HttpFeed, PriceFeed, Quote};
use crate::pricing::off_hours;
use crate::pricing::tick::{quotable, Unusable};
use crate::protocol::attest::{
    check_attestation, check_window, price_wad, LiveVault, NavAttestation,
};
use crate::protocol::typed_data::{nav_attestation_payload, permit2_payload};
use crate::signer::DynSigner;
use crate::time::unix_now;

use crate::protocol::vault::{
    address_from_word, apply_vault_order_policy, clamp_vault_deadline, encode_close_only,
    encode_close_redeem_epoch, encode_closed_redeem_epoch_id, encode_corridor_asset,
    encode_corridor_decimals, encode_epochs, encode_free_corridor, encode_free_settlement,
    encode_last_settled_nav, encode_liquid_settlement, encode_max_order_input_corridor,
    encode_max_order_input_settlement, encode_max_order_lifetime, encode_min_liquid_settlement,
    encode_paused, encode_quotable_corridor, encode_quotable_settlement,
    encode_redemption_epoch_duration, encode_settlement_asset, encode_settlement_decimals,
    encode_trading_epoch, quotable_settlement_for_route, trading_nonce, vault_nonce_low,
    RedeemEpochView, VaultQuotePolicy,
};
use crate::time::unix_now_ms;
use iso8601::{format_iso_ms, parse_iso_ms};
use nonce::rfq_nonce;
use order::{build_order, RfqOrderSpec};
use reserve::{Reservations, RESERVATIONS_FILE};
use responder::{
    book_from_pool, decide_quote, decide_quote_curved, levels_for, levels_for_curved,
    wallet_tokens, CorridorBook, CurveNote, InventoryView, QuoteNotes,
};
use session::AuthedSession;
use wire::{
    AttestRejectFrame, AttestRejectReason, AttestRequestFrame, AttestResponseFrame,
    CloseRedeemAckFrame, CloseRedeemRejectFrame, CloseRedeemRejectReason, CloseRedeemRequestFrame,
    LevelsFrame, MakerFrame, QuoteRejectFrame, QuoteRequestFrame, QuoteResponseFrame, RejectReason,
    VenueFrame,
};

/// How long a redeem-epoch close may spend waiting for its receipt. Well past
/// the venue's reply budget on purpose — the ack has already gone back, and
/// this is only the window in which a fee bump can still rescue the nonce.
const CLOSE_REDEEM_RECEIPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Everything the responder task needs, resolved once at spawn so the hot
/// path never re-reads config or environment.
pub struct RfqRuntime {
    perps: Option<crate::perps::PerpsConfig>,
    url: String,
    api_key: String,
    maker_id: String,
    /// This bot's name on the venue; `None` keeps the pre-instance behaviour.
    instance_id: Option<String>,
    /// `[rfq].allowed_takers`, parsed. `None` quotes every taker.
    allowed_takers: Option<BTreeSet<Address>>,
    chain_id: u64,
    permit2: Address,
    reactor: Address,
    validation_contract: Address,
    rpc: RpcEndpoints,
    /// `[gas]` ceilings for every wallet the responder builds.
    gas_caps: GasCaps,
    /// Gas held out of the wallet's funded figure when a quoted token is the
    /// chain's gas coin.
    gas_reserve: GasReserve,
    books: Vec<CorridorBook>,
    signer: DynSigner,
    /// `rfq-reservations.json` next to stitch.toml. None only when the process
    /// has no config dir (env-only key); then the ledger is memory-only.
    reservations_path: Option<std::path::PathBuf>,
    /// The folder holding stitch.toml, where the bot leaves its latest chain
    /// reads for the panel ([`crate::chain::snapshot`]). None for an env-only
    /// process, which then publishes nothing.
    config_dir: Option<std::path::PathBuf>,
    /// OperatorVault this bot quotes for. `None` is the EOA sign+fund path.
    vault: Option<Address>,
    /// VaultOrderExecutor to list beside the taker on vault orders. Always
    /// `None` without a vault.
    vault_order_executor: Option<Address>,
    /// Live `tradingEpoch()` for vault nonces. Unused when `vault` is None.
    trading_epoch: Arc<RwLock<u64>>,
    /// Per-order caps and lifetime. Unused when `vault` is None.
    vault_policy: Arc<RwLock<Option<VaultQuotePolicy>>>,
    /// Redeem epochs with a close in flight. Process-scoped so reconnecting
    /// the maker stream cannot forget a transaction task that is still alive.
    closing: Arc<Mutex<HashMap<U256, u64>>>,
    modules: Option<crate::modules::runtime::Runtime>,
    /// Profit unwind on the curve, when it runs. Process-scoped like the
    /// reservation ledger, so the cost basis outlives sessions.
    unwind: Option<Arc<modules::Unwind>>,
    /// `[price_guard]`: the jump guard on every fetch, the band on every
    /// order and level.
    price_guard: crate::config::PriceGuardConfig,
    /// Which of the feed's prices to read: the same one the tick loop reads,
    /// since both write the one cache (see [`crate::config::Config::price_basis`]).
    price_basis: crate::pricing::feed::PriceBasis,
    /// The exposed claims the balance loop reads fills for, and the fills it
    /// saw. Process-scoped like the loop; each session's engine shares it.
    fills: fills::FillWatch,
    /// `[[rfq.desk_feeds]]`, their latest readings and the desk in-flight
    /// ledger. Process-scoped, like `fills`.
    desks: desk::Desks,
}

/// How old a wallet reading may be before a `max` side goes dark.
/// Fail closed: a stale or missing reading is no inventory.
const INVENTORY_TTL_SECS: u64 = 3;

/// How often the refresh loop re-reads the wallet.
///
/// Every tick is RPC we pay for and nothing here moves between blocks except
/// when we trade, so the cadence is set by the TTL above rather than by how
/// fresh we could be: one full cycle plus a round trip has to land inside
/// [`INVENTORY_TTL_SECS`] or a side goes dark between refreshes. 2s leaves a
/// second of slack and halves what the loop cost at 1s.
const INVENTORY_REFRESH_SECS: u64 = 2;

// A refresh slower than the TTL takes every `max` side dark between cycles.
// Checked here rather than in a test: the two numbers are only ever changed
// together, and this refuses to build instead of failing later.
const _: () = assert!(INVENTORY_REFRESH_SECS < INVENTORY_TTL_SECS);

/// Latest `min(balance, Permit2 allowance)` per token, shared between the
/// refresh loop and the session task. Quote path only reads — never waits
/// on RPC, so a slow node can't blow the reply budget.
#[derive(Clone, Default)]
struct InventoryCache(Arc<RwLock<HashMap<Address, (U256, U256, u64)>>>);

impl InventoryCache {
    fn view(&self, now_secs: u64) -> InventoryView {
        let Ok(map) = self.0.read() else {
            return InventoryView::default();
        };
        let live = map
            .iter()
            .filter(|(_, (_, _, at))| now_secs.saturating_sub(*at) <= INVENTORY_TTL_SECS);
        InventoryView::with_balances(
            live.clone()
                .map(|(token, (funded, _, _))| (*token, *funded))
                .collect(),
            live.map(|(token, (_, balance, _))| (*token, *balance))
                .collect(),
        )
    }

    /// `funded` is `min(balance, allowance)` minus the gas reserve — what RFQ
    /// may pledge. `balance` is the raw wallet balance — what the quote
    /// curve's inventory share is made of: a leg the operator never approved
    /// to Permit2 is still held naira, and a share read off `funded` would
    /// keep a loaded one-sided pool quoting at the aggressive empty end.
    fn set(&self, token: Address, funded: U256, balance: U256, at: u64) {
        if let Ok(mut map) = self.0.write() {
            map.insert(token, (funded, balance, at));
        }
    }
}

/// Spawn the responder if — and only if — the config turns it on. Every
/// failure here refuses to spawn (fail closed) and leaves the ladder alone.
///
/// `config_dir` is the folder holding `stitch.toml`, so a panel-written
/// `rfq-api.key` sitting next to it is found even when the process env was
/// baked at container-create time (a later Settings save only restarts).
pub fn maybe_spawn(
    cfg: &Config,
    signer: DynSigner,
    dry_run: bool,
    config_dir: Option<&Path>,
    prices: PriceCache,
) -> Option<tokio::task::JoinHandle<()>> {
    if !cfg.rfq_active() {
        return None;
    }
    if dry_run {
        info!("RFQ responder configured but skipped: --dry-run never sends firm quotes");
        return None;
    }
    let rfq = cfg.rfq.as_ref()?; // rfq_active() implies Some

    let api_key = match load_rfq_api_key(config_dir) {
        Ok(k) => k,
        Err(e) => {
            error!(
                error = %format!("{e:#}"),
                "RFQ responder NOT started: the maker API key is missing"
            );
            return None;
        }
    };
    let runtime = match build_runtime(cfg, rfq, api_key, signer, config_dir) {
        Ok(rt) => rt,
        Err(e) => {
            error!(error = %format!("{e:#}"), "RFQ responder NOT started: invalid configuration");
            return None;
        }
    };
    info!(
        url = %runtime.url,
        maker_id = %runtime.maker_id,
        instance_id = ?runtime.instance_id,
        corridors = ?runtime.books.iter().map(|b| b.slug.as_str()).collect::<Vec<_>>(),
        "starting RFQ responder"
    );
    // `[rfq]` accepts unknown keys, so a misspelled `allowed_takers` would
    // otherwise go unnoticed and quote everyone. Say which way it went.
    match &runtime.allowed_takers {
        Some(takers) => info!(
            takers = takers.len(),
            "RFQ restricted to {} takers",
            takers.len()
        ),
        None => info!("RFQ open to every taker"),
    }
    Some(tokio::spawn(run(runtime, prices)))
}

/// True when a maker credential is configured for this bot, checking every
/// source [`load_rfq_api_key`] accepts. `env` looks a variable up in the
/// environment the bot will actually start with — the panel passes the bot's
/// own `stitch.env` plus the inherited process env, which is what the process
/// and Docker runtimes hand the child.
///
/// Lives next to `load_rfq_api_key` so the panel's Start guard cannot drift
/// from what the runtime accepts — same order, same standard. In particular a
/// variable that *names* a file is only a credential if that file reads back
/// non-blank: `read_env_secret` errors on an unreadable path and the loader
/// falls straight past it, so a guard that accepted the bare variable would
/// wave through a bot that then can't spawn its responder.
///
/// Only the process runtime consults the environment (see the Start guard), and
/// there the panel and the bot share a filesystem view, so reading the path here
/// answers the same question the child will ask.
pub fn api_key_configured(
    api_key_env: &str,
    config_dir: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> bool {
    let value = |name: &str| {
        env(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    // `read_env_secret` *returns* out of the `_FILE` branch the moment that
    // variable holds a non-blank path — success or failure. So a set `_FILE`
    // is the whole env answer: it never falls back to the raw variable, only
    // onward to the sibling file. Mirror that exactly, or the guard accepts a
    // raw key the loader will never reach.
    if let Some(path) = value(&format!("{api_key_env}_FILE")) {
        // The process runtime gives the child the bot directory as its working
        // directory, so a relative path in `stitch.env` resolves there — not
        // against wherever the panel happens to be running. Resolving it the
        // panel's way would both refuse a key the bot can read and accept a
        // same-named file next to the panel that the bot cannot.
        let path = Path::new(&path);
        let resolved = match (path.is_relative(), config_dir) {
            (true, Some(dir)) => dir.join(path),
            _ => path.to_path_buf(),
        };
        if file_holds_secret(&resolved) {
            return true;
        }
    } else if value(api_key_env).is_some() {
        return true;
    }
    config_dir.is_some_and(|dir| file_holds_secret(&dir.join(crate::setup::RFQ_API_KEY_FILE)))
}

/// A secret file counts only when it reads back non-blank — the same bar
/// `load_rfq_api_key` applies before it will use one.
fn file_holds_secret(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|s| !s.trim().is_empty())
}

/// Where a generated instance id is remembered, next to stitch.toml.
pub const INSTANCE_ID_FILE: &str = "rfq-instance-id";

/// This bot's name on the venue.
///
/// Order: `[rfq].instance_id`, then `rfq-instance-id` beside the config,
/// generating and persisting one on first use. Persisted rather than fresh per
/// process on purpose — the venue supersedes a session only when the same id
/// reconnects, so a stable id means a restart reclaims its own socket at once,
/// while a fresh one each time would leave the old session to time out and let
/// restarts pile sockets up.
///
/// `None` when there is nowhere to persist to (an env-only deployment) and
/// nothing was configured: the venue then falls back to one session per
/// credential chain, which is the behaviour that predates instance ids. Better
/// that than an id that changes on every restart.
pub(crate) fn resolve_instance_id(
    configured: Option<&str>,
    config_dir: Option<&Path>,
) -> Option<String> {
    if let Some(existing) = existing_instance_id(configured, config_dir) {
        return Some(existing);
    }
    let path = config_dir?.join(INSTANCE_ID_FILE);
    let generated = format!("stitch-{:016x}", rand::rngs::OsRng.next_u64());
    match std::fs::write(&path, format!("{generated}\n")) {
        Ok(()) => {
            info!(
                path = %path.display(),
                instance_id = %generated,
                "generated this bot's RFQ instance id"
            );
            Some(generated)
        }
        Err(e) => {
            // Unwritable config dir: an id we cannot remember is worse than
            // none, because it would change on every restart.
            warn!(
                path = %path.display(),
                error = %e,
                "could not persist an RFQ instance id; falling back to one session per chain"
            );
            None
        }
    }
}

/// Read the venue identity without creating or replacing it. Fleet authorization
/// must bind the existing RFQ session, never a display name or a new identity.
pub(crate) fn existing_instance_id(
    configured: Option<&str>,
    config_dir: Option<&Path>,
) -> Option<String> {
    if let Some(name) = configured.map(str::trim).filter(|n| !n.is_empty()) {
        return Some(name.to_string());
    }
    let path = config_dir?.join(INSTANCE_ID_FILE);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let existing = existing.trim().to_string();
        if !existing.is_empty() {
            return Some(existing);
        }
    }
    None
}

/// Resolve the maker API key without ever logging it.
///
/// Order: `{NAME}_FILE` (preferred, same as the wallet), then `{NAME}`, then
/// `rfq-api.key` next to the config. The last is what the panel writes.
/// Always [`crate::config::RFQ_API_KEY_ENV`]: the variable is never taken
/// from stitch.toml, because a name the file picks can be the signer's.
pub(crate) fn load_rfq_api_key(config_dir: Option<&Path>) -> anyhow::Result<String> {
    load_rfq_api_key_from(crate::config::RFQ_API_KEY_ENV, config_dir)
}

/// [`load_rfq_api_key`] with the variable name as a parameter, so tests can
/// use one no other test touches.
fn load_rfq_api_key_from(api_key_env: &str, config_dir: Option<&Path>) -> anyhow::Result<String> {
    let file_env = format!("{api_key_env}_FILE");
    if let Ok(key) = crate::signer::read_env_secret(&file_env, api_key_env) {
        if !key.is_empty() {
            return Ok(key);
        }
    }
    let Some(dir) = config_dir else {
        anyhow::bail!("set {file_env} or {api_key_env}");
    };
    let path = dir.join(crate::setup::RFQ_API_KEY_FILE);
    let key = std::fs::read_to_string(&path).map_err(|_| {
        anyhow::anyhow!("set {file_env} or {api_key_env}, or place rfq-api.key next to stitch.toml")
    })?;
    let key = key.trim().to_string();
    anyhow::ensure!(
        !key.is_empty(),
        "rfq-api.key is empty; paste a new key in Settings"
    );
    Ok(key)
}

fn build_runtime(
    cfg: &Config,
    rfq: &crate::config::RfqConfig,
    api_key: String,
    signer: DynSigner,
    config_dir: Option<&Path>,
) -> anyhow::Result<RfqRuntime> {
    let curve = modules::book_curve(cfg);
    let books = cfg
        .pools
        .iter()
        .map(|p| book_from_pool(p, &cfg.feed.url, rfq_staleness_secs_for_pool(&cfg.feed, p)))
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .map(|book| CorridorBook { curve, ..book })
        .collect::<Vec<_>>();
    anyhow::ensure!(!books.is_empty(), "no pools to quote over RFQ");
    // Modules price off the first corridor (see `module_tick`).
    let module_price_source = books[0].feed_url.clone();
    Ok(RfqRuntime {
        perps: cfg.perps.clone(),
        url: rfq.url.clone(),
        api_key,
        maker_id: rfq.maker_id.clone(),
        instance_id: resolve_instance_id(rfq.instance_id.as_deref(), config_dir),
        allowed_takers: rfq.allowed_takers()?,
        chain_id: cfg.chain_id,
        permit2: cfg.permit2.parse().context("invalid permit2 address")?,
        reactor: cfg.reactor.parse().context("invalid reactor address")?,
        validation_contract: rfq
            .validation_contract
            .parse()
            .context("invalid [rfq].validation_contract")?,
        rpc: cfg.rpc_endpoints(),
        gas_caps: cfg.gas_caps(),
        gas_reserve: cfg.gas_reserve(),
        books,
        signer,
        reservations_path: config_dir.map(|dir| dir.join(RESERVATIONS_FILE)),
        config_dir: config_dir.map(Path::to_path_buf),
        vault: cfg
            .vault
            .as_ref()
            .map(|v| v.address.parse().context("invalid [vault].address"))
            .transpose()?,
        vault_order_executor: cfg
            .vault
            .as_ref()
            .and_then(|v| v.order_executor.as_deref())
            .map(|a| a.parse().context("invalid [vault].order_executor"))
            .transpose()?,
        trading_epoch: Arc::new(RwLock::new(0)),
        vault_policy: Arc::new(RwLock::new(None)),
        closing: Arc::new(Mutex::new(HashMap::new())),
        modules: modules_runtime(cfg, config_dir, &module_price_source)?,
        unwind: modules::unwind_runtime(cfg, config_dir),
        price_guard: cfg.price_guard,
        price_basis: cfg.price_basis(),
        fills: fills::FillWatch::default(),
        desks: desk_runtime(cfg, rfq, config_dir)?,
    })
}

/// The desk feeds as the responder runs them, with the in-flight ledger
/// loaded from disk. An unreadable ledger refuses to start rather than
/// forget what was promised to a desk.
fn desk_runtime(
    cfg: &Config,
    rfq: &crate::config::RfqConfig,
    config_dir: Option<&Path>,
) -> anyhow::Result<desk::Desks> {
    let feeds: Vec<desk::DeskFeedRuntime> = rfq
        .desk_feeds()?
        .into_iter()
        .map(|spec| desk::DeskFeedRuntime {
            staleness_secs: crate::config::desk_feed_staleness_secs(&cfg.feed, &spec.feed_url),
            spec,
        })
        .collect();
    if feeds.is_empty() {
        return Ok(desk::Desks::default());
    }
    let claims = match config_dir {
        Some(dir) => desk::DeskClaims::load(dir.join(desk::DESK_CLAIMS_FILE), unix_now())
            .context("desk claims ledger unreadable")?,
        // A restart would forget every promise to a desk and let it past its
        // account, so desk feeds don't run without a place to keep them.
        None => anyhow::bail!(
            "[[rfq.desk_feeds]] needs a config dir to keep its desk claims ({}) across restarts",
            desk::DESK_CLAIMS_FILE
        ),
    };
    Ok(desk::Desks {
        feeds,
        cache: desk::DeskCache::default(),
        claims: Arc::new(Mutex::new(claims)),
    })
}

/// The modules runtime, when modules run. With modules off, a floor change
/// an earlier run sent can still land, so a saved one starts a settling-only
/// runtime ([`crate::modules::runtime::settling_only_config`]): a lower's
/// quote cap holds until the liquidity loop settles it.
///
/// A saved change for another chain or vault refuses to start: its nonce and
/// floor can only be settled there, and reading them here could release the
/// cap while it can still land.
fn modules_runtime(
    cfg: &Config,
    config_dir: Option<&std::path::Path>,
    price_source: &str,
) -> anyhow::Result<Option<crate::modules::runtime::Runtime>> {
    use crate::modules::runtime::{pending_floor_saved, settling_only_config, Runtime};
    let modules_on = cfg.modules_enabled && cfg.modules.runtime_on();
    let dir = match config_dir {
        Some(dir) => dir,
        None if modules_on => anyhow::bail!("modules need a persistent config directory"),
        None => return Ok(None),
    };
    let on_vault = cfg.vault.is_some();
    let config = if modules_on {
        let off = cfg.modules.vault_only_enabled();
        if !on_vault && !off.is_empty() {
            info!(
                modules = %off.join(", "),
                "modules on a wallet bot: these need a vault and stay off; the inventory curve runs"
            );
        }
        cfg.modules.runnable(on_vault)
    } else if pending_floor_saved(dir) {
        warn!("modules are off, but a liquidity floor change may still land; settling it first");
        settling_only_config(&cfg.modules)
    } else {
        return Ok(None);
    };
    let runtime = Runtime::new(config, dir, price_source)?;
    let vault = cfg
        .vault
        .as_ref()
        .and_then(|v| v.address.parse::<Address>().ok());
    if let Some(why) = runtime
        .saved_pending_floor()
        .and_then(|saved| saved.foreign_to(cfg.chain_id, vault))
    {
        anyhow::bail!("not starting RFQ: {why}");
    }
    Ok(Some(runtime))
}

/// A curve quote as the module status records it. Prices turn into soft
/// currency per dollar, the unit the curve's knobs and the panel use; the
/// order prices are debt per collateral, so the lean is `flat / curved`.
fn curve_quote_status(
    book: &CorridorBook,
    plan: &responder::QuotePlan,
    note: CurveNote,
    now: u64,
) -> crate::modules::runtime::CurveQuote {
    let mut quote = crate::modules::runtime::CurveQuote {
        at: now,
        bot_buys: plan.bid,
        live: false,
        size: responder::plan_size(plan, book),
        share_before: None,
        share_after: None,
        lean_bps: None,
        flat_reason: None,
    };
    match note {
        CurveNote::Priced {
            live,
            flat,
            curved,
            f0,
            f1,
            ..
        } => {
            quote.live = live;
            quote.share_before = Some(f0);
            quote.share_after = Some(f1);
            quote.lean_bps = Some((flat / curved - 1.0) * 10_000.0);
        }
        CurveNote::Flat(reason) => quote.flat_reason = Some(reason.to_string()),
    }
    quote
}

/// The curve's inputs as the module status records them this tick, or
/// `None` while they make no share. `price` is the print the flat quote is
/// built from, debt per collateral like the reference.
fn curve_reading_status(
    book: &CorridorBook,
    price: f64,
    inputs: &responder::CurveInputs,
    fee_bps: u32,
    now: u64,
) -> Option<crate::modules::runtime::CurveReading> {
    let (mid, half_range_bps) = inputs.reference?;
    let (share, value) = responder::holdings_share(book, inputs.holdings, mid)?;
    Some(crate::modules::runtime::CurveReading {
        at: now,
        share,
        value,
        reference_mid: 1.0 / mid,
        half_range_bps,
        fee_bps,
        feed_price: (price.is_finite() && price > 0.0).then(|| 1.0 / price),
    })
}

/// Profit unwind's reading for the module status, in soft currency per
/// dollar, from the snapshot and the lift priced this tick. The share is
/// valued at the feed, as on a flat price.
#[allow(clippy::too_many_arguments)]
fn unwind_reading_status(
    book: &CorridorBook,
    holdings: Option<responder::Holdings>,
    snapshot: crate::pricing::unwind::Snapshot,
    shift: crate::pricing::unwind::Shift,
    feed_price: f64,
    fee_bps: u32,
    live: bool,
    now: u64,
) -> crate::modules::runtime::UnwindReading {
    let feed_mid = 1.0 / feed_price;
    let share = responder::holdings_share(book, holdings, feed_price);
    crate::modules::runtime::UnwindReading {
        at: now,
        share: share.map(|(f, _)| f),
        value: share.map(|(_, v)| v),
        fee_bps,
        cost: snapshot.cost_ngn,
        snapshot_at: snapshot.at,
        feed_mid,
        gain: shift.gain_ngn,
        full_shift: shift.full_ngn,
        live,
    }
}

/// A quote profit unwind lifted or previewed, as the module status records
/// it. The lift is in soft currency per dollar, so `base / unwound`.
fn unwind_quote_status(
    book: &CorridorBook,
    plan: &responder::QuotePlan,
    note: responder::UnwindNote,
    now: u64,
) -> crate::modules::runtime::UnwindQuote {
    crate::modules::runtime::UnwindQuote {
        at: now,
        bot_buys: plan.bid,
        live: note.live,
        size: responder::plan_size(plan, book),
        share_before: note.f0,
        share_after: note.f1,
        lift_bps: (note.base / note.unwound - 1.0) * 10_000.0,
    }
}

/// Whether `[rfq].allowed_takers` lets this request through.
///
/// No list quotes everyone. A manual sale always passes: its taker is pinned
/// to the dealer the operator authorised for that sale, checked against the
/// saved record before this runs, so the list has nothing to add. A recall
/// request is an ordinary taker request here and gets no exemption.
fn taker_allowed(allowed: Option<&BTreeSet<Address>>, taker: Address, manual_sale: bool) -> bool {
    manual_sale || allowed.is_none_or(|takers| takers.contains(&taker))
}

fn same_addr(value: &str, addr: Address) -> bool {
    value.parse::<Address>().is_ok_and(|parsed| parsed == addr)
}

fn pair_matches(book: &CorridorBook, token_a: &str, token_b: &str) -> bool {
    (same_addr(token_a, book.collateral) && same_addr(token_b, book.debt))
        || (same_addr(token_a, book.debt) && same_addr(token_b, book.collateral))
}

fn book_for_request<'a>(
    books: &'a [CorridorBook],
    req: &QuoteRequestFrame,
) -> Option<&'a CorridorBook> {
    books
        .iter()
        .find(|b| pair_matches(b, &req.sell_token, &req.buy_token))
        .or_else(|| books.iter().find(|b| b.slug == req.corridor_id))
}

/// The wallet *this* session's orders are attributed to, or `None` when the
/// venue has not said unambiguously.
///
/// The venue only guarantees `(chainId, fundingWallet)` unique, so one maker
/// can hold several slots on a chain and the list is not a lookup by chain
/// alone. The authenticated signer is what picks the slot — it is the key that
/// just proved itself in the handshake — so bind on it. Taking the first slot
/// for the chain instead would refuse a perfectly valid second bot with a
/// mismatch that is really the bot reading someone else's row.
///
/// Falling back to a lone slot keeps the check armed against a venue that
/// predates `signingAddress`. Several slots and none naming this signer is the
/// one case with no answer, and an unarmed check beats a wrong refusal: the
/// venue already vouched for the session, so refusing here would take a
/// working maker off the market over a list the bot cannot read.
fn venue_funding_wallet(accepted: &wire::SessionAcceptedFrame, chain_id: u64) -> Option<Address> {
    let on_chain: Vec<&wire::MakerWalletFrame> = accepted
        .funding_wallets
        .iter()
        .filter(|w| w.chain_id == chain_id)
        .collect();
    if let Ok(signer) = accepted.signing_address.parse::<Address>() {
        let bound = on_chain.iter().find(|w| {
            w.signing_address
                .as_deref()
                .and_then(|s| s.parse::<Address>().ok())
                == Some(signer)
        });
        if let Some(w) = bound {
            return w.funding_wallet.parse().ok();
        }
    }
    match on_chain.as_slice() {
        [only] => only.funding_wallet.parse().ok(),
        _ => None,
    }
}

/// Why this session must not quote, or `None` when it may.
///
/// The venue attributes every order to the funding wallet on the maker record
/// the credential names — not to `[vault].address`. Those are set in different
/// places: the wallet is fixed when the bot enrolls, the vault address is a
/// line in stitch.toml. Point `[vault].address` at a newly deployed vault
/// without re-enrolling and the bot keeps its old maker id, so it reads the
/// new vault's inventory and publishes it as the old vault's — levels carry no
/// vault, so nothing downstream can tell. A `restricted=<new vault>` swap then
/// answers `no_restricted_liquidity` against a bot that looks perfectly
/// healthy, while an unrestricted fill would be signed for a vault whose
/// balance was never the one quoted.
///
/// A vault maker therefore refuses the session outright rather than quoting
/// someone else's inventory. An EOA maker has nothing to compare — its funding
/// wallet is the signing key — and a venue that does not send the field at all
/// leaves the check unarmed rather than breaking the older pairing.
fn vault_session_mismatch(
    accepted: &wire::SessionAcceptedFrame,
    chain_id: u64,
    vault: Option<Address>,
) -> Option<String> {
    let vault = vault?;
    let funding = venue_funding_wallet(accepted, chain_id)?;
    if funding == vault {
        return None;
    }
    Some(format!(
        "maker {} funds from {funding} on chain {chain_id}, but [vault].address is {vault}. \
         Quoting would publish this vault's inventory as {funding}'s. Re-enroll the bot \
         against the vault (Connect in the Stitch panel) and put the maker id it issues in \
         [rfq].maker_id.",
        accepted.maker_id
    ))
}

/// Map a configured pool onto a venue-assigned slug. Token match wins so a
/// leftover `rfq_corridor` typo cannot hide a pair the venue already routed.
fn bind_assigned_book(
    book: &CorridorBook,
    accepted: &wire::SessionAcceptedFrame,
    chain_id: u64,
) -> Option<CorridorBook> {
    let from_pair = accepted
        .corridor_pairs
        .iter()
        .find(|p| p.chain_id == chain_id && pair_matches(book, &p.collateral_token, &p.debt_token));
    let slug = if let Some(pair) = from_pair {
        Some(pair.slug.clone())
    } else if !book.slug.is_empty() && accepted.corridors.iter().any(|c| c == &book.slug) {
        Some(book.slug.clone())
    } else {
        None
    };
    match slug {
        Some(slug) => {
            let mut bound = book.clone();
            bound.slug = slug;
            Some(bound)
        }
        None => {
            if book.slug.is_empty() {
                warn!(
                    collateral = %book.collateral,
                    debt = %book.debt,
                    "pool not assigned by the venue; skipping"
                );
            } else {
                warn!(
                    corridor = %book.slug,
                    "configured rfq_corridor not assigned by the venue; skipping"
                );
            }
            None
        }
    }
}

/// Reconnect-forever driver: one authenticated session at a time, exponential
/// backoff 1s → 30s on any failure, reset after each successful acceptance.
async fn run(rt: RfqRuntime, prices: PriceCache) {
    // The dependency graph compiles two rustls crypto providers (ring via this
    // module, aws-lc-rs via other deps); pick ring explicitly or the TLS
    // connector refuses to guess at runtime. First install wins; harmless if
    // something else got there first.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // A desk feed's loop writes its print to the cache itself, so a pool on
    // the same URL doesn't get a second writer.
    let desk_urls: HashSet<&str> = rt
        .desks
        .feeds
        .iter()
        .map(|f| f.spec.feed_url.as_str())
        .collect();
    let mut feed_urls: Vec<String> = rt
        .books
        .iter()
        .map(|b| b.feed_url.clone())
        .filter(|url| !desk_urls.contains(url.as_str()))
        .collect();
    feed_urls.sort();
    feed_urls.dedup();
    for url in feed_urls {
        tokio::spawn(price_loop(url, rt.price_basis, prices.clone()));
    }
    for feed in &rt.desks.feeds {
        info!(
            feed = %crate::changelog::params::redact(&feed.spec.feed_url),
            pair = crate::config::feed_pair(&feed.spec.feed_url).unwrap_or_default(),
            takers = feed.spec.takers.len(),
            max_deviation_bps = feed.spec.max_deviation_bps,
            "desk feed: its wallets are priced off the desk and capped by its account"
        );
        tokio::spawn(desk_loop(
            feed.spec.feed_url.clone(),
            rt.price_basis,
            prices.clone(),
            rt.desks.cache.clone(),
        ));
    }

    // Every RFQ side (Exact cap or live wallet) refreshes funded amounts
    // off the quote path. Exact is a cap on top of the wallet, not a bypass.
    let inventory = InventoryCache::default();
    let tokens = wallet_tokens(&rt.books, rt.unwind.is_some());
    if !tokens.is_empty() || rt.vault.is_some() {
        let wallet =
            Wallet::new(&rt.rpc, rt.signer.clone(), rt.chain_id).with_gas_caps(rt.gas_caps);
        tokio::spawn(inventory_loop(
            wallet,
            rt.permit2,
            tokens,
            rt.gas_reserve,
            inventory.clone(),
            rt.vault,
            rt.vault_order_executor,
            rt.trading_epoch.clone(),
            rt.vault_policy.clone(),
            rt.closing.clone(),
            rt.modules.clone(),
            rt.config_dir
                .as_deref()
                .map(|dir| Publisher::spawn(dir, rt.chain_id)),
            rt.fills.clone(),
        ));
    }
    // The liquidity schedule sends from the bot's wallet, off the quote path.
    // Display decimals come from the corridor: modules require its debt to be
    // the vault's settlement asset.
    if let (Some(vault), Some(modules), Some(book)) =
        (rt.vault, rt.modules.clone(), rt.books.first())
    {
        // A lower an earlier run sent keeps the loop alive to settle it, even
        // with the schedule, or modules, since turned off.
        if modules.config.liquidity.enabled || modules.saved_pending_floor().is_some() {
            let wallet =
                Wallet::new(&rt.rpc, rt.signer.clone(), rt.chain_id).with_gas_caps(rt.gas_caps);
            tokio::spawn(liquidity::liquidity_loop(
                wallet,
                vault,
                modules,
                book.debt_decimals,
            ));
        }
    }

    // The reservation ledger outlives sessions AND process restarts: every
    // quote signed before a disconnect or a panel save stays fillable until
    // its deadline + skew. A fresh in-memory ledger would re-advertise
    // inventory already committed (audit M-04). A corrupt file refuses to
    // quote rather than start empty over live signatures.
    let mut reservations = match &rt.reservations_path {
        Some(path) => match Reservations::load(path, unix_now()) {
            Ok(ledger) => ledger,
            Err(e) => {
                error!(
                    error = %format!("{e:#}"),
                    path = %path.display(),
                    "RFQ responder stopping: reservation ledger unreadable"
                );
                return;
            }
        },
        None => {
            warn!("RFQ reservations are memory-only: no config dir to persist them");
            Reservations::new()
        }
    };
    let mut backoff = Backoff::default();
    let mut supersedes: u32 = 0;
    loop {
        match session::connect_and_auth(
            &rt.url,
            &rt.api_key,
            &rt.maker_id,
            rt.instance_id.as_deref(),
            rt.allowed_takers.as_ref(),
            &rt.signer,
        )
        .await
        {
            Ok(authed) => {
                let started = std::time::Instant::now();
                let (err, ledger) = session_loop(
                    &rt,
                    &prices,
                    &inventory,
                    authed,
                    std::mem::take(&mut reservations),
                )
                .await;
                reservations = ledger;
                // Acceptance alone is not health. A duplicate identity is
                // accepted and then closed inside a second, every second, so
                // clearing the backoff here pinned the bot to a 1 Hz retry
                // loop against a venue that will keep closing it.
                let lived = started.elapsed();
                if is_healthy_session(lived) {
                    backoff.reset();
                }
                supersedes = next_supersede_streak(supersedes, lived, &err);
                if session::is_handover(&err) {
                    info!(
                        detail = %format!("{err:#}"),
                        "RFQ venue handed this session over; reconnecting immediately"
                    );
                } else if session::is_superseded(&err) {
                    log_supersede(supersedes, &rt.maker_id, &err);
                } else {
                    warn!(
                        error = %format!("{err:#}"),
                        "RFQ session ended (closed or failed); reconnecting"
                    );
                }
                backoff.note(&err);
            }
            Err(e) => {
                // A failed attempt is an ending too, and has to run through the
                // same transition: a handshake that fails between two short
                // supersedes breaks the streak, exactly as a session that ran
                // would. Zero duration because nothing ever served.
                supersedes = next_supersede_streak(supersedes, std::time::Duration::ZERO, &e);
                if session::is_handover(&e) {
                    debug!(detail = %format!("{e:#}"), "venue redirected us; retrying immediately");
                } else if session::is_superseded(&e) {
                    // Taken over before the session was even accepted — same
                    // duplicate-identity story, so say the same thing.
                    log_supersede(supersedes, &rt.maker_id, &e);
                } else if let Some(retry_after) = session::rate_limited(&e) {
                    warn!(
                        retry_after_secs = retry_after.map(|d| d.as_secs()),
                        "RFQ venue rate-limited this IP address (429); waiting before reconnecting. \
                         Bots sharing one address share the venue's limit"
                    );
                } else {
                    warn!(error = %format!("{e:#}"), "RFQ connect/auth failed");
                }
                backoff.note(&e);
            }
        }
        if let Some(modules) = &rt.modules {
            modules.quote_status(crate::modules::runtime::QuoteState::WaitingForSession,
                "RFQ session disconnected or authentication incomplete. Check the RFQ connection and bot logs.", unix_now());
        }
        tokio::time::sleep(backoff.next_delay()).await;
    }
}

/// A session must last this long to count as healthy enough to clear the
/// reconnect backoff. The duplicate-identity loop cycles in about a second, and
/// a real session lasts hours, so anything under this is "we are being closed
/// as fast as we connect" rather than "we were serving and something broke".
const HEALTHY_SESSION: std::time::Duration = std::time::Duration::from_secs(10);

/// Consecutive supersedes before this stops looking like a failover and starts
/// looking like a misconfiguration worth an error line.
const SUPERSEDE_ALERT_THRESHOLD: u32 = 3;

fn is_healthy_session(lived: std::time::Duration) -> bool {
    lived >= HEALTHY_SESSION
}

/// Consecutive supersedes of sessions that never got going — the flap streak.
///
/// A session that *ran* before being taken over resets it, because that is a
/// standby failover doing its job, and three of those spread over days is not a
/// flap. Only "accepted, then closed before it could serve" counts, which is the
/// shape a second process quoting as the same identity produces. Any other way
/// of ending (a handover, a dead socket, a silent venue) also clears it: the
/// alert is for the clean-cut duplicate case, not a general error tally.
fn next_supersede_streak(previous: u32, lived: std::time::Duration, err: &anyhow::Error) -> u32 {
    if session::is_superseded(err) && !is_healthy_session(lived) {
        previous.saturating_add(1)
    } else {
        0
    }
}

/// One supersede is the standby handoff. A run of them is two processes sharing
/// one bot identity, which the operator has to fix — nothing the bot retries
/// will resolve it, so say what to look for.
///
/// The advice has to name the thing that actually collides. The venue supersedes
/// on `(maker id, funding wallet, instance id)`; sharing a wallet or a chain is
/// fine and supported, so telling someone to split API keys per chain would not
/// stop a same-chain collision.
fn log_supersede(count: u32, maker_id: &str, err: &anyhow::Error) {
    if count >= SUPERSEDE_ALERT_THRESHOLD {
        error!(
            count,
            maker_id,
            error = %format!("{err:#}"),
            "another process keeps taking this RFQ session over — two bots are using one \
             instance id. Give each its own [rfq].instance_id, or its own config directory \
             so each generates its own rfq-instance-id"
        );
    } else {
        warn!(
            error = %format!("{err:#}"),
            "RFQ session superseded by another session; reconnecting"
        );
    }
}

/// Reconnect pacing, with a fast lane for handovers.
///
/// Two different failures wear the same shape here. A venue that is genuinely
/// down wants exponential backoff, so a fleet of bots doesn't hammer it back
/// into the ground. A venue that is *moving* — a deploy handing sockets from
/// the outgoing task to the warm incoming one — wants almost no delay: the
/// replacement is already accepting, and every second spent sleeping is a
/// second the corridor reports no makers for no reason. Backing off through a
/// deploy is most of what used to make one cost minutes.
///
/// Every delay is jittered. A deploy resets every bot's socket in the same
/// instant, and bots on one host share one address that the venue rate-limits,
/// so retrying on the same beat lands them all in the same window. A 429 waits
/// at least as long as the venue's `Retry-After`.
///
/// The fast lane is bounded in attempts rather than time, because the thing it
/// is riding out is "the ALB handed me the wrong one of N tasks", which is a
/// handful of retries spread over the new task's warm-up, not a wait.
struct Backoff {
    secs: u64,
    fast_attempts: u32,
    /// What the venue's last 429 asked for, consumed by the next delay.
    retry_after: Option<std::time::Duration>,
}

/// Fast retries allowed after a handover before normal backoff resumes.
/// Finite, so a venue stuck refusing every socket can't be spun on forever.
const HANDOVER_FAST_RETRIES: u32 = 20;

/// First fast-lane pause. Long enough not to spin, short enough that a
/// handover is invisible next to a WebSocket handshake.
const HANDOVER_RETRY_MS: u64 = 250;

/// Fast-lane pauses double up to this. Twenty retries then cover about half a
/// minute of a replacement task that isn't the engine yet, instead of five
/// seconds, without ever leaving the bot more than two seconds late.
const HANDOVER_RETRY_MAX_MS: u64 = 2_000;

/// Least wait after a login failed because the signer didn't answer before the
/// challenge expired. The abandoned request may still be in the custodian's
/// queue, and retrying on the normal 1s/2s/4s schedule stacks another signing
/// request (and approval prompt) on top of it every few seconds. One challenge
/// lifetime gives the first one time to clear.
const SLOW_SIGNER_RETRY_FLOOR: std::time::Duration = std::time::Duration::from_secs(30);

/// Normal backoff ceiling.
const BACKOFF_MAX_SECS: u64 = 30;

/// Longest `Retry-After` honoured. A venue asking for more is treated as asking
/// for this; the bot should not sit out for an hour on one header.
const RETRY_AFTER_MAX: std::time::Duration = std::time::Duration::from_secs(300);

impl Default for Backoff {
    fn default() -> Self {
        Self {
            secs: 1,
            fast_attempts: 0,
            retry_after: None,
        }
    }
}

impl Backoff {
    /// A session that ran clears both lanes.
    fn reset(&mut self) {
        self.secs = 1;
        self.fast_attempts = 0;
        self.retry_after = None;
    }

    /// Record why the last attempt ended, opening or closing the fast lane.
    fn note(&mut self, err: &anyhow::Error) {
        if session::is_handover(err) {
            self.fast_attempts = self.fast_attempts.saturating_add(1);
            self.retry_after = None;
        } else {
            self.fast_attempts = 0;
            self.retry_after = session::rate_limited(err)
                .flatten()
                .map(|wait| wait.min(RETRY_AFTER_MAX))
                .or_else(|| session::is_slow_signature(err).then_some(SLOW_SIGNER_RETRY_FLOOR));
        }
    }

    /// How long to wait before the next attempt, advancing the backoff.
    fn next_delay(&mut self) -> std::time::Duration {
        self.next_delay_with(rand::random::<f64>())
    }

    /// [`Self::next_delay`] with the jitter draw passed in, `jitter` in
    /// `[0, 1)`. Zero gives the undithered schedule.
    ///
    /// Backoff delays shrink by up to half (`d/2 < delay <= d`), so a fleet
    /// that failed together spreads out without anyone waiting longer than the
    /// schedule says. A `Retry-After` is a floor, so its jitter only adds, by
    /// up to a quarter.
    fn next_delay_with(&mut self, jitter: f64) -> std::time::Duration {
        let jitter = jitter.clamp(0.0, 1.0);
        if self.fast_attempts > 0 && self.fast_attempts <= HANDOVER_FAST_RETRIES {
            let doublings = (self.fast_attempts - 1).min(16);
            let base = (HANDOVER_RETRY_MS << doublings).min(HANDOVER_RETRY_MAX_MS);
            return shrink_by_jitter(std::time::Duration::from_millis(base), jitter);
        }
        let base = std::time::Duration::from_secs(self.secs);
        self.secs = (self.secs * 2).min(BACKOFF_MAX_SECS);
        let backoff = shrink_by_jitter(base, jitter);
        match self.retry_after.take() {
            Some(wait) => backoff.max(wait + wait.mul_f64(jitter / 4.0)),
            None => backoff,
        }
    }
}

/// `d` less up to half of it.
fn shrink_by_jitter(d: std::time::Duration, jitter: f64) -> std::time::Duration {
    d - d.mul_f64(jitter / 2.0)
}

/// Venue caps post-auth inbound frames at 40/s. Reconnect replay can
/// deliver many `quoteExpired`s back-to-back. Debounce those into one
/// levels flush after this quiet window, retaining executable claims in
/// the snapshot without emitting one book per notice.
const LEVELS_REPUBLISH_COALESCE: std::time::Duration = std::time::Duration::from_millis(25);
const LEVELS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Venue `SESSION_MSGS_PER_SEC` is 40, counted by `admitMessage` on
/// every JSON frame (levels, quoteResponse, quoteReject). A rolling
/// window of those sends, not the last batch, is what we budget against.
const LEVELS_RATE_BUDGET: usize = 40;

#[derive(Clone, Copy, Debug)]
struct OutboundBatch {
    at: tokio::time::Instant,
    frames: usize,
}

#[derive(Clone, Debug, Default)]
struct RateWindow {
    batches: Vec<OutboundBatch>,
}

/// Interval tick publishes only when nothing is waiting on the expiry
/// debounce and we have not done an *expiry* flush in the last second.
/// Ordinary interval sends do not stamp `last` — that would skip the
/// next tick whenever serialize/send takes any time and collapse the
/// book to a ~2s cadence. `None` means no expiry flush yet, so the
/// first tick must emit.
fn should_emit_interval_levels(last: Option<tokio::time::Instant>, trailing_pending: bool) -> bool {
    !trailing_pending && last.map(|t| t.elapsed() >= LEVELS_INTERVAL).unwrap_or(true)
}

fn trailing_due(at: Option<tokio::time::Instant>) -> bool {
    at.is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
}

/// Drop corridors that actually went out. A dark sibling must stay
/// pending, but a successful send must not be resent on the next
/// expiry or the pending set grows until a flush blows the 40/s cap.
fn drop_emitted_pending(pending: &mut HashSet<String>, emitted: &[String]) {
    for slug in emitted {
        pending.remove(slug);
    }
}

/// Any nonempty expiry send stamps the interval suppressor. A dark
/// sibling still pending must not look like "no flush happened".
fn recorded_levels_flush(emitted: &[String]) -> Option<tokio::time::Instant> {
    (!emitted.is_empty()).then(tokio::time::Instant::now)
}

/// How long to push the next interval tick after we skip one because
/// an expiry flush was too recent. Without this the interval keeps its
/// old phase and the book goes dark for an extra full period.
fn interval_delay_after_expiry_flush(
    last: Option<tokio::time::Instant>,
) -> Option<std::time::Duration> {
    let remaining = LEVELS_INTERVAL.saturating_sub(last?.elapsed());
    (remaining > std::time::Duration::ZERO).then_some(remaining)
}

fn prune_outbound(window: &mut RateWindow) {
    window.batches.retain(|b| b.at.elapsed() < LEVELS_INTERVAL);
}

fn record_outbound(window: &mut RateWindow, frames: usize) {
    prune_outbound(window);
    if frames > 0 {
        window.batches.push(OutboundBatch {
            at: tokio::time::Instant::now(),
            frames,
        });
    }
}

fn outbound_used(window: &RateWindow) -> usize {
    window
        .batches
        .iter()
        .filter(|b| b.at.elapsed() < LEVELS_INTERVAL)
        .map(|b| b.frames)
        .sum()
}

/// Skip only when this pending send plus every JSON frame still inside
/// the 1s window would trip the 40/s cap. Last-batch snapshots miss
/// earlier expiry flushes and quote replies in the same second.
fn should_skip_trailing_for_rate_budget(window: &RateWindow, pending: usize) -> bool {
    outbound_used(window) + pending > LEVELS_RATE_BUDGET
}

/// When we defer a trailing flush, fire it as soon as enough oldest
/// batches age out for `pending` to fit. Dropping `trailing_at` would
/// leave only the interval tick, which inbound can starve under `biased`.
fn next_trailing_after_budget(window: &RateWindow, pending: usize) -> Option<tokio::time::Instant> {
    if pending == 0 || pending > LEVELS_RATE_BUDGET {
        return None;
    }
    let mut live: Vec<OutboundBatch> = window
        .batches
        .iter()
        .copied()
        .filter(|b| b.at.elapsed() < LEVELS_INTERVAL)
        .collect();
    live.sort_by_key(|b| b.at);
    let mut used: usize = live.iter().map(|b| b.frames).sum();
    if used + pending <= LEVELS_RATE_BUDGET {
        return None;
    }
    for b in live {
        used = used.saturating_sub(b.frames);
        if used + pending <= LEVELS_RATE_BUDGET {
            return Some(b.at + LEVELS_INTERVAL);
        }
    }
    None
}

async fn send_session_frame(
    stream: &mut session::WsStream,
    frame: &MakerFrame,
    outbound: &mut RateWindow,
) -> anyhow::Result<()> {
    stream
        .send(Message::text(serde_json::to_string(frame)?))
        .await
        .context("sending session frame")?;
    record_outbound(outbound, 1);
    Ok(())
}

/// Corridors that would actually go out. Dark / stale feeds are in
/// `pending` but emit nothing, so the rate budget must not count them.
fn ready_level_slugs(
    engine: &mut Engine,
    prices: &PriceCache,
    only: Option<&HashSet<String>>,
) -> Vec<String> {
    engine
        .level_frames(prices, unix_now_ms())
        .into_iter()
        .filter_map(|frame| {
            let MakerFrame::Levels(lvl) = frame else {
                return None;
            };
            if only.is_some_and(|set| !set.contains(&lvl.corridor_id)) {
                return None;
            }
            Some(lvl.corridor_id)
        })
        .collect()
}

/// Sends current books. `only` limits the send to those slugs so an
/// expiry flush does not re-emit every sibling and trip the 40/s cap
/// after a normal interval tick. Returns the corridor ids that went out.
async fn send_level_frames(
    stream: &mut session::WsStream,
    engine: &mut Engine,
    prices: &PriceCache,
    only: Option<&HashSet<String>>,
    outbound: &mut RateWindow,
) -> anyhow::Result<Vec<String>> {
    let frames = engine.level_frames(prices, unix_now_ms());
    let mut emitted = Vec::with_capacity(frames.len());
    for frame in frames {
        let MakerFrame::Levels(lvl) = &frame else {
            continue;
        };
        if only.is_some_and(|set| !set.contains(&lvl.corridor_id)) {
            continue;
        }
        emitted.push(lvl.corridor_id.clone());
        send_session_frame(stream, &frame, outbound).await?;
        engine
            .published_levels
            .insert(lvl.corridor_id.clone(), lvl.clone());
    }
    Ok(emitted)
}

async fn flush_expired_levels(
    stream: &mut session::WsStream,
    engine: &mut Engine,
    prices: &PriceCache,
    pending: &mut HashSet<String>,
    last_levels_flush: &mut Option<tokio::time::Instant>,
    outbound: &mut RateWindow,
) -> anyhow::Result<Option<tokio::time::Instant>> {
    if pending.is_empty() {
        return Ok(None);
    }
    let ready = ready_level_slugs(engine, prices, Some(pending));
    if let Some(at) = next_trailing_for_dark_pending(pending, &ready) {
        return Ok(Some(at));
    }
    if should_skip_trailing_for_rate_budget(outbound, ready.len()) {
        return Ok(next_trailing_after_budget(outbound, ready.len()));
    }
    let emitted = send_level_frames(stream, engine, prices, Some(pending), outbound).await?;
    drop_emitted_pending(pending, &emitted);
    if let Some(at) = recorded_levels_flush(&emitted) {
        *last_levels_flush = Some(at);
    }
    Ok(None)
}

/// Pending corridors whose feed is still dark keep a trailing retry.
/// Clearing it after a skipped interval tick would miss a feed that
/// recovers inside the venue's 1s republish wait.
fn next_trailing_for_dark_pending(
    pending: &HashSet<String>,
    ready: &[String],
) -> Option<tokio::time::Instant> {
    if pending.is_empty() || !ready.is_empty() {
        return None;
    }
    Some(tokio::time::Instant::now() + LEVELS_REPUBLISH_COALESCE)
}

/// Replay can deliver `quoteExpired` for a claim already pruned at expiry.
/// Arm the trailing flush only when the claim identifies a known corridor.
fn trailing_after_quote_expired(
    pending: &mut HashSet<String>,
    slug: Option<String>,
) -> Option<tokio::time::Instant> {
    let slug = slug?;
    pending.insert(slug);
    Some(tokio::time::Instant::now() + LEVELS_REPUBLISH_COALESCE)
}

/// One authenticated session: 1 s level publishing + request dispatch, until
/// the stream dies or the venue goes silent past its own heartbeat timeout.
/// Takes the cross-session reservation ledger and always hands it back.
async fn session_loop(
    rt: &RfqRuntime,
    prices: &PriceCache,
    inventory: &InventoryCache,
    authed: AuthedSession,
    reservations: Reservations,
) -> (anyhow::Error, Reservations) {
    match session_loop_inner(rt, prices, inventory, authed, reservations).await {
        (Ok(()), ledger) => (anyhow::anyhow!("venue closed the stream"), ledger),
        (Err(e), ledger) => (e, ledger),
    }
}

async fn session_loop_inner(
    rt: &RfqRuntime,
    prices: &PriceCache,
    inventory: &InventoryCache,
    authed: AuthedSession,
    reservations: Reservations,
) -> (anyhow::Result<()>, Reservations) {
    let AuthedSession {
        mut stream,
        accepted,
    } = authed;

    if let Some(issue) = vault_session_mismatch(&accepted, rt.chain_id, rt.vault) {
        error!("{issue}");
        return (Err(anyhow::anyhow!("{issue}")), reservations);
    }

    // Bind each pool to a venue slug: tokens first, then a configured label.
    let books: Vec<CorridorBook> = rt
        .books
        .iter()
        .filter_map(|b| bind_assigned_book(b, &accepted, rt.chain_id))
        .collect();
    if books.is_empty() {
        info!("venue assigned no corridors yet; staying connected");
    }

    let mut engine = Engine {
        recall: rt
            .perps
            .as_ref()
            .zip(rt.config_dir.as_ref())
            .and_then(|(p, dir)| crate::perps::recall::Runtime::load(p, dir, unix_now()).ok()),
        books,
        configured: rt.books.clone(),
        allowed_takers: rt.allowed_takers.clone(),
        reservations,
        inventory: inventory.clone(),
        counter: 0,
        chain_id: rt.chain_id,
        permit2: rt.permit2,
        reactor: rt.reactor,
        validation_contract: rt.validation_contract,
        signer: rt.signer.clone(),
        vault: rt.vault,
        vault_order_executor: rt.vault_order_executor,
        trading_epoch: rt.trading_epoch.clone(),
        vault_policy: rt.vault_policy.clone(),
        nonce_salt: rand::random(),
        rpc: Rpc::new(&rt.rpc),
        rpc_endpoints: rt.rpc.clone(),
        gas_caps: rt.gas_caps,
        closing: rt.closing.clone(),
        modules: rt.modules.clone(),
        unwind: rt.unwind.clone(),
        pending_rebalance: None,
        price_guard: rt.price_guard,
        venue_fee_bps: 0,
        published_levels: HashMap::new(),
        level_slack_bps: level_slack_by_slug(&accepted),
        fills: rt.fills.clone(),
        desks: rt.desks.clone(),
    };
    // Claims loaded from disk are exposed; their fills can be read at once.
    engine.publish_fill_watch(unix_now());
    // Upgrade path: a ledger written before `input_token` existed loads as
    // tokenless. Stamp every bound book now, while the quoted pool is still
    // here, so a later remove cannot drop that claim from the shared total.
    engine.tag_loaded_books();

    // Venue liveness: it pings on heartbeat_interval; nothing at all for the
    // whole timeout means the link is dead even if TCP hasn't noticed.
    let heartbeat_timeout =
        std::time::Duration::from_millis(accepted.heartbeat_timeout_ms.max(1_000));
    let mut last_rx = tokio::time::Instant::now();
    let mut last_levels_flush: Option<tokio::time::Instant> = None;
    let mut outbound = RateWindow::default();
    let mut trailing_at: Option<tokio::time::Instant> = None;
    let mut pending_republish: HashSet<String> = HashSet::new();
    let mut interval = tokio::time::interval(LEVELS_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // The `?`s live in an inner block so the ledger is handed back to the
    // reconnect driver on every exit path.
    let result: anyhow::Result<()> = async {
        loop {
            // Once the debounce is due, flush before reading more inbound.
            // A continuously ready `stream.next()` would otherwise starve
            // the trailing timer under `biased` and the venue's 1s wait
            // would finish on a dropped book.
            if trailing_due(trailing_at) {
                trailing_at = None;
                trailing_at = flush_expired_levels(
                    &mut stream,
                    &mut engine,
                    prices,
                    &mut pending_republish,
                    &mut last_levels_flush,
                    &mut outbound,
                )
                .await?;
                continue;
            }
            tokio::select! {
                // Without `biased;`, Tokio randomizes ready branches.
                // Inbound first so a ready `quoteExpired` beats a ready
                // levels tick, so the republish follows the venue's
                // snapshot drop and still accounts for executable claims. A *due* trailing flush is handled
                // above, so inbound only wins until the debounce fires.
                biased;
                msg = stream.next() => {
                    let msg = msg.context("venue closed the stream")??;
                    last_rx = tokio::time::Instant::now();
                    match msg {
                        Message::Text(text) => {
                            let frame = match serde_json::from_str::<VenueFrame>(text.as_str()) {
                                Ok(f) => f,
                                Err(e) => {
                                    debug!(error = %e, raw = %text, "unparseable venue frame; ignoring");
                                    continue;
                                }
                            };
                            let expired_corridor = match &frame {
                                VenueFrame::QuoteExpired(e) => engine
                                    .reservations
                                    .corridor(&e.rfq_id)
                                    .map(str::to_owned),
                                _ => None,
                            };
                            // A Live curve's levels move with every quote it
                            // reserves, so they go out again right after the
                            // reply rather than on the next 1 s tick.
                            let curved_corridor = match &frame {
                                VenueFrame::QuoteRequest(req) => engine.live_curve_slug(req),
                                _ => None,
                            };
                            if let Some(reply) = engine.dispatch(frame, prices).await {
                                send_session_frame(&mut stream, &reply, &mut outbound).await?;
                            }
                            if let Some(at) =
                                trailing_after_quote_expired(&mut pending_republish, expired_corridor)
                            {
                                trailing_at = Some(at);
                            }
                            // Just that corridor, inline and inside the rate
                            // budget. Not through the trailing flush: that
                            // stamps the expiry-flush clock and would hold back
                            // every other corridor's 1 s tick under steady flow.
                            if let Some(slug) = curved_corridor {
                                if !should_skip_trailing_for_rate_budget(&outbound, 1) {
                                    let only = HashSet::from([slug]);
                                    send_level_frames(
                                        &mut stream,
                                        &mut engine,
                                        prices,
                                        Some(&only),
                                        &mut outbound,
                                    )
                                    .await?;
                                }
                            }
                        }
                        Message::Ping(payload) => {
                            stream.send(Message::Pong(payload)).await.context("sending pong")?;
                        }
                        Message::Close(reason) => {
                            if session::handover_close(
                                reason.as_ref().map(|f| u16::from(f.code)).unwrap_or(0),
                            ) {
                                info!(?reason, "venue handing this session over; reconnecting now");
                            } else {
                                // The reconnect driver classifies and logs this
                                // close (supersede vs plain failure) with the
                                // code and reason in the error; a warn here just
                                // doubled every line.
                                debug!(?reason, "venue closed the session");
                            }
                            return Err(session::close_error(&reason));
                        }
                        _ => {}
                    }
                }
                _ = async {
                    match trailing_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    trailing_at = None;
                    trailing_at = flush_expired_levels(
                        &mut stream,
                        &mut engine,
                        prices,
                        &mut pending_republish,
                        &mut last_levels_flush,
                        &mut outbound,
                    )
                    .await?;
                }
                _ = interval.tick() => {
                    anyhow::ensure!(
                        last_rx.elapsed() < heartbeat_timeout,
                        "venue silent for {:?} (heartbeat timeout)", last_rx.elapsed()
                    );
                    engine.reservations.prune(unix_now_ms() / 1_000);
                    engine.publish_fill_watch(unix_now_ms() / 1_000);
                    // The first tick is immediate. After an expiry flush,
                    // emitting every book again in the same second is
                    // 2×books and trips the 40/s cap. Ordinary interval
                    // sends do not stamp last_levels_flush, so the next
                    // tick still fires on cadence.
                    if !should_emit_interval_levels(last_levels_flush, trailing_at.is_some()) {
                        if let Some(delay) =
                            interval_delay_after_expiry_flush(last_levels_flush)
                        {
                            interval.reset_after(delay);
                        }
                        continue;
                    }
                    let emitted =
                        send_level_frames(&mut stream, &mut engine, prices, None, &mut outbound)
                            .await?;
                    drop_emitted_pending(&mut pending_republish, &emitted);
                }
            }
        }
    }
    .await;
    (result, engine.reservations)
}

/// Quoting state for one session. Owns the nonce counter and (for the
/// session's lifetime) the reservation ledger — the ledger itself is handed
/// back to the reconnect driver when the session ends, because signed quotes
/// outlive sockets. Everything price-shaped delegates to [`responder`].
struct Engine {
    recall: Option<crate::perps::recall::Runtime>,
    books: Vec<CorridorBook>,
    /// Every pool as configured, including the ones the venue did not assign.
    ///
    /// `books` only holds what is quotable this session. A pool the venue
    /// dropped still owns any live claim signed under it, so its slug has to
    /// stay visible to tagging and to shared-token accounting — otherwise that
    /// claim goes missing from the corridors that are still quoting.
    configured: Vec<CorridorBook>,
    /// `[rfq].allowed_takers`. `None` quotes every taker; see
    /// [`taker_allowed`] for who else gets through.
    allowed_takers: Option<BTreeSet<Address>>,
    reservations: Reservations,
    inventory: InventoryCache,
    counter: u64,
    chain_id: u64,
    permit2: Address,
    reactor: Address,
    validation_contract: Address,
    signer: DynSigner,
    vault: Option<Address>,
    /// Listed beside the taker on every vault order when set — see
    /// `[vault].order_executor`.
    vault_order_executor: Option<Address>,
    trading_epoch: Arc<RwLock<u64>>,
    vault_policy: Arc<RwLock<Option<VaultQuotePolicy>>>,
    /// Per-process namespace for vault nonces. Two bots sharing one vault can
    /// sign in the same millisecond with equal counters; without this the
    /// nonces collide and the venue rejects the second reply `nonce_reserved`.
    nonce_salt: u64,
    /// For the vault reads behind attestation co-signing. Off the quote
    /// path: a co-sign request is one per settled epoch, not per RFQ.
    rpc: Rpc,
    /// Kept alongside `rpc` so a redeem close can build its own [`Wallet`]:
    /// the broadcast outlives the frame that asked for it, and nothing that
    /// sends a transaction may borrow the session loop.
    rpc_endpoints: RpcEndpoints,
    /// `[gas]` ceilings for that [`Wallet`].
    gas_caps: GasCaps,
    /// Process-scoped redeem epochs with a close in flight. The venue asks
    /// again every tick until the chain says Closed, and a second close would
    /// be a second nonce spent on a revert.
    closing: Arc<Mutex<HashMap<U256, u64>>>,
    modules: Option<crate::modules::runtime::Runtime>,
    unwind: Option<Arc<modules::Unwind>>,
    pending_rebalance: Option<modules::PendingRebalance>,
    price_guard: crate::config::PriceGuardConfig,
    /// The venue fee on the last quote request, in bps. A Live quote curve
    /// sizes its endpoints with it, and the levels carry no request of their
    /// own; the fee is per chain, so the last one seen is the one in force.
    venue_fee_bps: u32,
    /// The last levels frame sent per corridor slug: what the venue judges a
    /// Live curve's firm reply against (see [`responder::worse_than_levels_bps`]).
    published_levels: HashMap<String, LevelsFrame>,
    /// Each corridor's `levelSlackBps` from the session handshake, by slug.
    level_slack_bps: HashMap<String, f64>,
    /// Shared with the balance loop: which claims it reads fills for, and
    /// the fills it saw (see [`fills`]).
    fills: fills::FillWatch,
    /// Desk feeds and what's in flight to each desk (see [`desk`]).
    desks: desk::Desks,
}

/// Each assigned corridor's `levelSlackBps`, by slug. A venue that predates the
/// field sends none, and [`Engine::level_slack_bps`] falls back to its default.
fn level_slack_by_slug(accepted: &wire::SessionAcceptedFrame) -> HashMap<String, f64> {
    accepted
        .corridor_pairs
        .iter()
        .filter_map(|p| Some((p.slug.clone(), f64::from(p.level_slack_bps?))))
        .collect()
}

impl Engine {
    /// Release the claims whose orders the balance loop saw filled, then
    /// hand it the claims left to watch. Call before reading any balance:
    /// the loop publishes the balances that show a fill before the fill
    /// itself, and never goes back to an older block, so every balance read
    /// after this already has the filled trade in it.
    fn release_fills(&mut self, now_secs: u64) {
        let spent = self.fills.take_spent();
        if !spent.is_empty() {
            let filled = self.reservations.release_filled(&spent);
            for rfq_id in &filled {
                info!(rfq_id = %rfq_id, "quote filled on-chain; its reserved inventory is released");
            }
            // A desk quote keeps counting for a while after its fill: the
            // desk's account shows it up to a minute later.
            self.desks.claims().mark_filled(&filled, now_secs);
        }
        self.desks.claims().prune(now_secs);
        self.publish_fill_watch(now_secs);
    }

    /// The exposed claims' nonces, for the balance loop's next read.
    fn publish_fill_watch(&self, now_secs: u64) {
        self.fills.watch(self.reservations.watched_nonces(now_secs));
    }

    /// How far past its published levels the venue lets a firm reply on
    /// `slug` sit before it strikes it, in bps.
    fn level_slack_bps(&self, slug: &str) -> f64 {
        self.level_slack_bps
            .get(slug)
            .copied()
            .unwrap_or(responder::DEFAULT_LEVEL_SLACK_BPS)
    }

    /// The slug of the Live quote-curve corridor `req` is for, if it is one.
    fn live_curve_slug(&self, req: &QuoteRequestFrame) -> Option<String> {
        book_for_request(&self.books, req)
            .filter(|b| b.curve.is_some_and(|c| c.live))
            .map(|b| b.slug.clone())
    }

    fn sync_vault_epoch(&mut self) {
        if self.vault.is_none() {
            return;
        }
        let Ok(epoch) = self.trading_epoch.read() else {
            return;
        };
        let epoch = *epoch;
        // `trading_epoch` starts at 0 until the first inventory RPC. Treat
        // that sentinel as "not loaded" so a restart does not clear the
        // on-disk ledger when the real epoch (always ≥ 1) arrives.
        if epoch == 0 {
            return;
        }
        // The ledger persists the epoch its claims were signed under, so a
        // bump that happened while the process was down is caught the same
        // way as a live one.
        self.reservations.sync_vault_epoch(epoch);
    }

    /// Write `input_token` onto tokenless rows that match any book we know.
    ///
    /// Both lists, because they name a pool differently: `books` carries the
    /// venue-assigned slug a quote was signed under, `configured` the
    /// `rfq_corridor` label from the config. A pool the venue no longer assigns
    /// is missing from `books` entirely, and its label is the only handle left
    /// on a claim it still owns.
    fn tag_loaded_books(&mut self) {
        let tags: Vec<(String, String, String)> = self
            .books
            .iter()
            .chain(&self.configured)
            .filter(|b| !b.slug.is_empty())
            .map(|b| {
                (
                    b.slug.clone(),
                    format!("{:#x}", b.debt),
                    format!("{:#x}", b.collateral),
                )
            })
            .collect();
        self.reservations.tag_books(
            tags.iter()
                .map(|(slug, debt, collat)| (slug.as_str(), debt.as_str(), collat.as_str())),
        );
    }

    /// Every live claim paying `token`, across both sides of every book that
    /// trades it. `U256::MAX` while a claim can't be attributed, as in
    /// [`Self::reserved_on`].
    pub(super) fn reserved_token(&self, token: Address, now_secs: u64) -> U256 {
        if self
            .reservations
            .has_unattributable_claim(self.known_slugs(), now_secs)
        {
            return U256::MAX;
        }
        let books = || self.books.iter().chain(&self.configured);
        self.reservations.reserved_paying_token(
            &format!("{token:#x}"),
            books().filter(|b| b.debt == token).map(|b| b.slug.as_str()),
            books()
                .filter(|b| b.collateral == token)
                .map(|b| b.slug.as_str()),
            now_secs,
        )
    }

    /// Every slug that names a pool we can attribute a claim to.
    fn known_slugs(&self) -> impl Iterator<Item = &str> {
        self.books
            .iter()
            .chain(&self.configured)
            .map(|b| b.slug.as_str())
            .filter(|s| !s.is_empty())
    }

    /// In-flight claim on the token this side pays. Tagged reservations
    /// count even after their pool is removed; untagged (pre-token) ones
    /// still need a live book whose slug shares this token.
    fn reserved_on(&self, book: &CorridorBook, bid: bool, now_secs: u64) -> U256 {
        let token = if bid { book.debt } else { book.collateral };
        let slugs = self
            .books
            .iter()
            .chain(&self.configured)
            .filter_map(|other| {
                let other_token = if bid { other.debt } else { other.collateral };
                (other_token == token).then_some(other.slug.as_str())
            });
        // A claim we can't pin to any book may have spent this token, and its
        // amount is in units we can't convert — the row's side names a leg of a
        // book we can't identify. Saturating takes every book dark until it is
        // tagged or expires, which is the only honest answer:
        // `available_capacity` subtracts this from the funded balance, so MAX
        // leaves nothing to publish and nothing to sign.
        if self
            .reservations
            .has_unattributable_claim(self.known_slugs(), now_secs)
        {
            return U256::MAX;
        }
        self.reservations
            .reserved_paying(&format!("{token:#x}"), slugs, bid, now_secs)
    }

    /// Levels for every corridor whose feed print passes [`quotable`]. A
    /// stale, degraded or missing print publishes nothing — the venue's >5 s
    /// gap rule takes the corridor dark, so it stops routing RFQs that
    /// [`Self::respond`] would refuse anyway. A move-clamped print publishes
    /// levels widened by `module_book`, the same book a firm quote on that
    /// print prices from.
    fn level_frames(&mut self, prices: &PriceCache, now_ms: u64) -> Vec<MakerFrame> {
        use crate::modules::runtime::QuoteState;
        self.sync_vault_epoch();
        if let Some(r) = &mut self.recall {
            r.prune(now_ms / 1000);
        }
        let now_secs = now_ms / 1_000;
        self.release_fills(now_secs);
        let inventory = self.inventory.view(now_secs);
        let policy = self.vault_policy.read().ok().and_then(|g| *g);
        if self.vault.is_some() && policy.is_none() {
            if let Some(modules) = &self.modules {
                modules.quote_status(
                    QuoteState::WaitingForVault,
                    "Waiting for vault policy reads from RPC",
                    now_secs,
                );
            }
            return Vec::new();
        }
        if self.books.is_empty() {
            if let Some(modules) = &self.modules {
                modules.quote_status(
                    QuoteState::NoCorridor,
                    "The RFQ venue has not accepted a matching corridor for this bot",
                    now_secs,
                );
            }
        }
        self.module_tick(prices, now_secs);
        self.publish_liquidity_commitments(now_secs);
        let order_caps: Vec<(Address, U256)> = policy
            .map(|policy| {
                vec![
                    (policy.settlement, policy.max_input_settlement),
                    (policy.corridor, policy.max_input_corridor),
                ]
            })
            .unwrap_or_default();
        self.books
            .iter()
            .filter_map(|book| {
                if let Some(policy) = policy {
                    if !policy.matches_pair(book.debt, book.collateral) {
                        if let Some(modules) = &self.modules {
                            modules.quote_status(QuoteState::NoCorridor, "The configured tokens do not match this vault", now_secs);
                        }
                        return None;
                    }
                }
                let Some(quote) = prices.get(&book.feed_url) else {
                    if let Some(modules) = &self.modules {
                        match prices.hold(&book.feed_url) {
                            Some(hold) => modules.quote_status(QuoteState::SuspectPrice, &hold.describe(self.price_guard.settle_secs), now_secs),
                            None => modules.quote_status(QuoteState::WaitingForPrice, "Waiting for the first reference price. Check the price feed and bot logs.", now_secs),
                        }
                    }
                    return None;
                };
                if let Err(why) = quotable(&quote, now_secs, book.staleness_secs) {
                    if let Some(modules) = &self.modules {
                        modules.quote_status(QuoteState::StalePrice, unusable_price_status(why), now_secs);
                    }
                    return None;
                }
                if let Err(refusal) = off_hours::assess(&quote, book.off_hours.as_ref(), now_secs) {
                    if let Some(modules) = &self.modules {
                        modules.quote_status(QuoteState::StalePrice, &refusal.describe(), now_secs);
                    }
                    return None;
                }
                let effective = self.module_book(book, &quote, now_secs)?;
                self.observe_unwind(book, &quote, now_secs);
                let inputs = self.curve_inputs(book, &quote, now_secs);
                if let Some(modules) = &self.modules {
                    if book.curve.is_some() {
                        if let Some(reading) =
                            curve_reading_status(book, quote.price, &inputs, self.venue_fee_bps, now_secs)
                        {
                            modules.curve_reading(reading);
                        }
                    }
                    if let Some((snapshot, shift)) = self.unwind_shift(book, &quote, now_secs) {
                        modules.unwind_reading(unwind_reading_status(
                            book,
                            inputs.holdings,
                            snapshot,
                            shift,
                            quote.price,
                            self.venue_fee_bps,
                            self.unwind_live(),
                            now_secs,
                        ));
                    }
                }
                let mut levels = levels_for_curved(
                    &effective,
                    quote.price,
                    &inputs,
                    self.venue_fee_bps,
                    self.reservations.reserved(&book.slug, true, now_secs),
                    self.reservations.reserved(&book.slug, false, now_secs),
                    self.reserved_on(book, true, now_secs),
                    self.reserved_on(book, false, now_secs),
                    format_iso_ms(now_ms),
                    &inventory,
                    &order_caps,
                );
                if self.vault.is_none() {
                    if let Some(cap) = self.recall.as_ref().and_then(|r| r.capacity(self.chain_id, self.signer.address(), book.collateral, book.debt, now_ms)) {
                        levels.recall_asks = levels_for(&effective, quote.price, U256::ZERO, U256::ZERO, U256::ZERO, U256::ZERO,
                            format_iso_ms(now_ms), &crate::perps::recall::inventory(book.collateral, cap.atoms), &[]).asks;
                    }
                }
                let mut levels = guard::levels_in_band(levels, quote.price, self.price_guard.max_loss_bps);
                if !levels.bids.is_empty() {
                    levels.configured_bid_bps = configured_bps(book.buy_spread);
                }
                if !levels.asks.is_empty() {
                    levels.configured_ask_bps = configured_bps(book.sell_spread);
                }
                Some(MakerFrame::Levels(levels))
            })
            .collect()
    }

    /// Handle one venue frame; `Some` is a reply to send.
    async fn dispatch(&mut self, frame: VenueFrame, prices: &PriceCache) -> Option<MakerFrame> {
        match frame {
            VenueFrame::QuoteRequest(req) => Some(self.respond(req, prices).await),
            VenueFrame::AttestRequest(req) => Some(self.cosign(req, prices).await),
            VenueFrame::CloseRedeemRequest(req) => Some(self.close_redeem(req).await),
            VenueFrame::QuoteResult(r) => {
                if r.rfq_id.starts_with("module-rebalance:") {
                    return None;
                }
                // Only never-exposed losing replies release early. A selected
                // signature remains executable despite closing the venue window.
                let recall_released = self
                    .recall
                    .as_mut()
                    .is_some_and(|recall| recall.quote_result(&r.rfq_id, &r.result));
                match r.result.as_str() {
                    "selected" => {
                        self.reservations.mark_exposed(&r.rfq_id);
                        self.desks.claims().mark_exposed(&r.rfq_id);
                        self.publish_fill_watch(unix_now());
                        info!(rfq_id = %r.rfq_id, result = %r.result, "quote result");
                    }
                    "no_quote" | "lost_price" | "invalid" | "late" => {
                        self.desks.claims().release_unexposed(&r.rfq_id);
                        if self.reservations.release_unexposed(&r.rfq_id) || recall_released {
                            info!(
                                rfq_id = %r.rfq_id,
                                result = %r.result,
                                "quote result released inventory"
                            );
                        } else {
                            debug!(
                                rfq_id = %r.rfq_id,
                                result = %r.result,
                                "quote result; no local reservation"
                            );
                        }
                    }
                    _ => {
                        info!(rfq_id = %r.rfq_id, result = %r.result, "quote result");
                    }
                }
                None
            }
            VenueFrame::QuoteExpired(e) => {
                if e.rfq_id.starts_with("module-rebalance:") {
                    return None;
                }
                // This may precede selected during reconnect/replay. It still
                // identifies a signature the taker can hold, not a revocation.
                self.reservations.mark_exposed(&e.rfq_id);
                self.desks.claims().mark_exposed(&e.rfq_id);
                if let Some(recall) = &mut self.recall {
                    recall.mark_exposed(&e.rfq_id);
                }
                self.publish_fill_watch(unix_now());
                debug!(rfq_id = %e.rfq_id, "quote window closed; signed inventory remains reserved");
                None
            }
            VenueFrame::Challenge(_) | VenueFrame::SessionAccepted(_) => {
                warn!("unexpected session frame mid-stream (venue restart or supersede?)");
                None
            }
        }
    }

    /// Firm-quote path. Every early exit is a reject frame so the venue never
    /// waits out the reply deadline on our account.
    async fn respond(&mut self, req: QuoteRequestFrame, prices: &PriceCache) -> MakerFrame {
        self.sync_vault_epoch();
        self.release_fills(unix_now());
        let reject = |reason| {
            MakerFrame::QuoteReject(QuoteRejectFrame {
                rfq_id: req.rfq_id.clone(),
                reason,
            })
        };

        // One signature per live RFQ id. Replayed requests must not replace
        // the claim for an earlier authorization with a new nonce/amount.
        if self.reservations.corridor(&req.rfq_id).is_some()
            || self
                .recall
                .as_ref()
                .is_some_and(|recall| recall.has_reservation(&req.rfq_id))
        {
            return reject(RejectReason::Busy);
        }

        let manual_id = crate::modules::manual::request_id(&req.rfq_id);
        if req.rfq_id.starts_with("module-rebalance:") && manual_id.is_none() {
            return reject(RejectReason::Busy);
        }
        let manual_sale = if let Some(id) = manual_id {
            let Some(modules) = &self.modules else {
                return reject(RejectReason::Busy);
            };
            match crate::modules::manual::read(&modules.dir, id) {
                Ok(sale)
                    if sale.chain_id == self.chain_id
                        && Some(sale.vault) == self.vault
                        && req.taker.parse::<Address>().ok() == Some(sale.taker)
                        && req.sell_token.parse::<Address>().ok()
                            == Some(sale.settlement_token)
                        && req.buy_token.parse::<Address>().ok() == Some(sale.corridor_token)
                        && req.sell_amount.is_none()
                        && req
                            .buy_amount
                            .as_deref()
                            .and_then(|v| v.parse::<U256>().ok())
                            == Some(sale.corridor_amount) =>
                {
                    Some(sale)
                }
                _ => return reject(RejectReason::Busy),
            }
        } else {
            None
        };
        let Ok(taker) = req.taker.parse::<Address>() else {
            warn!(raw = %req.taker, "unparseable taker address");
            return reject(RejectReason::Busy);
        };
        // Before any feed, deadline or pricing work: a taker off the list gets
        // the same answer whatever the market is doing.
        if !taker_allowed(self.allowed_takers.as_ref(), taker, manual_sale.is_some()) {
            debug!(rfq_id = %req.rfq_id, %taker, "taker not on [rfq].allowed_takers");
            return reject(RejectReason::TakerNotAllowed);
        }
        let Some(book) = book_for_request(&self.books, &req) else {
            warn!(corridor = %req.corridor_id, "quote request for an unknown corridor");
            return reject(RejectReason::Busy);
        };
        let book = book.clone();
        if req.chain_id != self.chain_id {
            warn!(
                req_chain = req.chain_id,
                our_chain = self.chain_id,
                "chain id mismatch"
            );
            return reject(RejectReason::Busy);
        }
        // A desk's wallet on the desk's book is priced and capped by the desk
        // feed; a desk the bot can't read refuses its wallets outright.
        let desk = match self.desk_gate(taker, &book, unix_now()) {
            desk::Gate::Busy(why) => {
                debug!(rfq_id = %req.rfq_id, %taker, why, "desk taker refused");
                return reject(RejectReason::Busy);
            }
            gate => gate,
        };

        let now_ms = unix_now_ms();
        let now_secs = now_ms / 1_000;
        let Some(quote) = prices.get(&book.feed_url) else {
            return reject(RejectReason::StaleFeed);
        };
        // The book's own window, not the runtime's: this is the firm-quote
        // gate, so it must match the one the levels were published under. A
        // move-clamped print passes, and `module_book` widens it below.
        match quotable(&quote, now_secs, book.staleness_secs) {
            Ok(_) => {}
            Err(Unusable::Degraded | Unusable::UnknownSession) => {
                return reject(RejectReason::DegradedFeed)
            }
            Err(Unusable::Stale | Unusable::BadPrice) => return reject(RejectReason::StaleFeed),
        }
        // A pool that quotes the feed's own bid and ask has nothing to quote
        // from a print without them: as good as no print.
        if book.feed_sides && quote.sides().is_none() {
            return reject(RejectReason::StaleFeed);
        }
        // An off-hours print this pool can't quote (no off_hours block, held
        // too long). One it can is widened and capped in `module_book`.
        if let Err(refusal) = off_hours::assess(&quote, book.off_hours.as_ref(), now_secs) {
            warn!(rfq_id = %req.rfq_id, session = quote.session.label(), "{}", refusal.describe());
            return reject(RejectReason::DegradedFeed);
        }

        // Deadline first: a request whose maxExpiresAt is unreadable or
        // already past can never yield a valid order, so it fails before any
        // pricing. The order lives exactly to the venue's maxExpiresAt
        // (floored to seconds, so never past it); the quote's own expiry is
        // the shorter of the TTL and the *floored* deadline — clamping to the
        // raw millisecond maxExpiresAt would let expiresAt outlive the signed
        // deadline by up to 999ms and the venue rejects that as
        // quote_outlives_order.
        let Some(max_expires_ms) = parse_iso_ms(&req.max_expires_at) else {
            warn!(raw = %req.max_expires_at, "unparseable maxExpiresAt");
            return reject(RejectReason::Busy);
        };
        // A stalled socket can deliver a request already past its replyBy:
        // the venue would only classify our reply as late, so signing and
        // reserving would pin inventory for the whole TTL for nothing.
        let Some(reply_by_ms) = parse_iso_ms(&req.reply_by) else {
            warn!(raw = %req.reply_by, "unparseable replyBy");
            return reject(RejectReason::Busy);
        };
        if now_ms >= reply_by_ms {
            return reject(RejectReason::Busy);
        }
        let mut deadline_secs = max_expires_ms / 1_000;
        if deadline_secs <= now_secs {
            return reject(RejectReason::Busy);
        }
        if self.vault.is_some() {
            let Some(policy) = self.vault_policy.read().ok().and_then(|g| *g) else {
                warn!("vault policy not loaded yet");
                return reject(RejectReason::Busy);
            };
            let Some(clamped) =
                clamp_vault_deadline(now_secs, deadline_secs, policy.max_lifetime_secs)
            else {
                warn!("vault maxOrderLifetime leaves no usable deadline");
                return reject(RejectReason::Busy);
            };
            deadline_secs = clamped;
        }
        if let Some(sale) = &manual_sale {
            let modules = self.modules.as_ref().expect("manual runtime");
            deadline_secs = deadline_secs
                .min(sale.expires_at)
                .min(now_secs + modules.config.rebalance.order_lifetime_secs);
            if deadline_secs <= now_secs {
                return reject(RejectReason::Busy);
            }
        }
        let mut expires_ms = (now_ms + req.quote_ttl_ms).min(deadline_secs * 1_000);

        let Some(effective_book) = self.module_book(&book, &quote, now_secs) else {
            return reject(RejectReason::Busy);
        };
        let mut recall_offer = None;
        self.venue_fee_bps = req.fee_bps;
        // Fold in balances that landed since the last levels tick, so profit
        // unwind never prices off a cost that new naira has already pulled
        // down. The input is kept to recheck after signing.
        self.observe_unwind(&book, &quote, now_secs);
        let curve_inputs = self.curve_inputs(&book, &quote, now_secs);
        let (plan, notes) = match decide_quote_curved(
            &effective_book,
            &req,
            quote.price,
            &curve_inputs,
            self.reservations.reserved(&book.slug, true, now_secs),
            self.reservations.reserved(&book.slug, false, now_secs),
            self.reserved_on(&book, true, now_secs),
            self.reserved_on(&book, false, now_secs),
            &self.inventory.view(now_secs),
        ) {
            Ok(out) => out,
            Err(RejectReason::Inventory) if self.vault.is_none() && manual_sale.is_none() => {
                let Some(o) = req.recall.as_ref() else {
                    return reject(RejectReason::Inventory);
                };
                let Some(cap) = self.recall.as_ref().and_then(|r| {
                    r.offer(
                        o,
                        self.chain_id,
                        self.signer.address(),
                        book.collateral,
                        book.debt,
                        now_ms,
                    )
                }) else {
                    return reject(RejectReason::Inventory);
                };
                if req.buy_token.parse::<Address>().ok() != Some(book.collateral) {
                    return reject(RejectReason::Busy);
                }
                let plan = match decide_quote(
                    &effective_book,
                    &req,
                    quote.price,
                    U256::ZERO,
                    U256::ZERO,
                    U256::ZERO,
                    U256::ZERO,
                    &crate::perps::recall::inventory(book.collateral, cap.atoms),
                ) {
                    Ok(p) if !p.bid && p.input <= cap.atoms => p,
                    _ => return reject(RejectReason::Inventory),
                };
                deadline_secs = o.created_at + 90; // validated, overflow-checked by Runtime::offer
                expires_ms = (o.created_at + 60) * 1000;
                recall_offer = Some((o.clone(), cap.executor));
                // Recalled collateral has its own flat levels and reservation
                // ledger; it is not part of the liquid wallet's pricing curve.
                (plan, QuoteNotes::default())
            }
            Err(reason) => return reject(reason),
        };
        match notes.curve {
            Some(CurveNote::Priced {
                live,
                flat,
                curved,
                f_wallet,
                f0,
                f1,
                s0,
                s1,
                size_debt,
                promised_debt,
                cheapest_until,
            }) => {
                // The shadow trail the rollout reads for days before anything
                // is decided; also the live audit line once it is. Both
                // prices are ORDER prices (spread only, fee injected on top),
                // so the comparison carries no fee bias. `curved` is the
                // plain curve's; profit unwind logs its lift on its own line.
                tracing::info!(
                    corridor = %book.slug,
                    rfq = %req.rfq_id,
                    bid = plan.bid,
                    live,
                    f_wallet = format!("{f_wallet:.4}"),
                    f0 = format!("{f0:.4}"),
                    f1 = format!("{f1:.4}"),
                    size_debt = format!("{size_debt:.2}"),
                    promised_debt = format!("{promised_debt:.2}"),
                    s0 = format!("{s0:.2}"),
                    s1 = format!("{s1:.2}"),
                    cheapest_until = format!("{:.0}%", cheapest_until * 100.0),
                    flat = format!("{flat:.9}"),
                    curved = format!("{curved:.9}"),
                    curve_bps = format!("{:+.2}", (curved / flat - 1.0) * 10_000.0),
                    "curve quote"
                );
            }
            Some(CurveNote::Flat(reason)) => {
                // Quoting flat while loaded is the state the curve exists to
                // defend against; a long run on this path must be visible.
                tracing::warn!(
                    corridor = %book.slug,
                    rfq = %req.rfq_id,
                    reason,
                    "curve is on but this quote went out flat"
                );
            }
            None => {}
        }
        if let Some(u) = notes.unwind {
            // Profit unwind's line: the cost and full lift it sized on,
            // whether it quoted, and the lifted price against the one it
            // lifts (the curve's or the flat one). In its preview that is the
            // price it would have quoted.
            tracing::info!(
                corridor = %book.slug,
                rfq = %req.rfq_id,
                bid = plan.bid,
                live = u.live,
                f0 = format!("{:.4}", u.f0),
                f1 = format!("{:.4}", u.f1),
                cost = format!("{:.2}", u.lift.cost_ngn),
                full_ngn = format!("{:.2}", u.lift.full_ngn),
                base = format!("{:.9}", u.base),
                unwound = format!("{:.9}", u.unwound),
                unwind_bps = format!("{:+.2}", (u.unwound / u.base - 1.0) * 10_000.0),
                "profit unwind quote"
            );
        }
        if let (Some(modules), Some(note)) = (&self.modules, notes.curve) {
            modules.curve_quote(curve_quote_status(&book, &plan, note, now_secs));
        }
        if let (Some(modules), Some(note)) = (&self.modules, notes.unwind) {
            modules.unwind_quote(unwind_quote_status(&book, &plan, note, now_secs));
        }
        // A desk's wallet: both the public plan and the desk-priced one are
        // sized down to what the desk's account still has room for, then the
        // one better for the taker goes out. Sizing first means a request
        // past the room still gets the desk's price on the part that fits,
        // and the venue fills the rest from other makers. A recall reply
        // keeps its own pricing and is only capped below.
        let mut desk_priced = None;
        let plan = match (&desk, &recall_offer) {
            (
                desk::Gate::Desk {
                    feed,
                    info,
                    read_at,
                },
                None,
            ) => {
                let room = self.desk_room(*feed, info, plan.bid, *read_at);
                let public = desk::fit_to_room(&plan, &room, req.fee_bps);
                let priced = match self
                    .desk_plan(*feed, info, &book, &req, &quote, prices, now_secs)
                {
                    Ok((desk_plan, desk_book, desk_quote)) => {
                        desk::fit_to_room(&desk_plan, &room, req.fee_bps)
                            .map(|fit| (desk_plan, fit, desk_book, desk_quote))
                    }
                    Err(why) => {
                        debug!(rfq_id = %req.rfq_id, %taker, why, "desk price unusable; quoting public");
                        None
                    }
                };
                let (asked, chosen, price) = match (priced, public) {
                    (Some((asked, fit, desk_book, desk_quote)), public)
                        if public.as_ref().is_none_or(|p| desk::taker_prefers(&fit, p)) =>
                    {
                        desk_priced = Some((desk_book, desk_quote));
                        (asked, fit, "desk")
                    }
                    (_, Some(fit)) => (plan.clone(), fit, "public"),
                    (_, None) => {
                        info!(
                            rfq_id = %req.rfq_id,
                            bid = plan.bid,
                            room = %room.payout,
                            debt_leg_cap = %room.debt_leg,
                            asked = %plan.input,
                            "desk account has no room on this side; refusing (taker_limit)"
                        );
                        return reject(RejectReason::TakerLimit);
                    }
                };
                if chosen.input < asked.input {
                    info!(
                        rfq_id = %req.rfq_id,
                        bid = chosen.bid,
                        price,
                        room = %room.payout,
                        debt_leg_cap = %room.debt_leg,
                        asked = %asked.input,
                        signed = %chosen.input,
                        "desk quote sized down to the desk's room"
                    );
                }
                chosen
            }
            _ => plan,
        };
        // On a Live curve or a live profit unwind lift the levels and the
        // reply can price differently: the reply starts at the far end of
        // this side's outstanding quotes while the levels only catch up on
        // the next publish, and a reply the curve can't price goes out flat
        // against levels that were curved.
        // The venue judges every reply against the levels it routed on, so
        // every reply here is checked, flat ones included. Replying more than
        // the corridor's slack past them is a strike; declining is not. The
        // session loop republishes this corridor right after every request,
        // so this only bites inside that gap.
        // Recall replies use recall_asks, not the liquid curve's published levels.
        let along_share =
            book.curve.is_some_and(|c| c.live) || curve_inputs.unwind.is_some_and(|u| u.live);
        if recall_offer.is_none() && along_share {
            let slack = self.level_slack_bps(&book.slug);
            let worse = self.published_levels.get(&book.slug).and_then(|levels| {
                responder::worse_than_levels_bps(
                    &plan,
                    levels,
                    book.debt_decimals,
                    book.collateral_decimals,
                )
            });
            if let Some(worse) = worse.filter(|w| *w > slack) {
                warn!(
                    corridor = %book.slug,
                    rfq_id = %req.rfq_id,
                    worse_bps = format!("{worse:.2}"),
                    slack_bps = slack,
                    "quote is past the published levels' slack; declining"
                );
                return reject(RejectReason::Busy);
            }
        }
        if let Some(modules) = &self.modules {
            if modules.config.is_live(crate::modules::Module::Inventory) && plan.bid {
                let Some(context) = self.module_context(&book, &quote, now_secs) else {
                    return reject(RejectReason::Busy);
                };
                if !crate::modules::post_buy_allowed(
                    &modules.config,
                    &context,
                    plan.input,
                    plan.output,
                ) {
                    return reject(RejectReason::Size);
                }
            }
        }
        let plan = if self.vault.is_some() {
            let Some(policy) = self.vault_policy.read().ok().and_then(|g| *g) else {
                return reject(RejectReason::Busy);
            };
            if !policy.matches_pair(plan.input_token, plan.output_token) {
                warn!(
                    input = %plan.input_token,
                    output = %plan.output_token,
                    "vault quote is not the settlement/corridor pair"
                );
                return reject(RejectReason::Busy);
            }
            let cap = policy.max_input_for(plan.input_token);
            if plan.input > cap {
                warn!(
                    input = %plan.input,
                    cap = %cap,
                    "vault quote exceeds maxOrderInput"
                );
                return reject(RejectReason::Busy);
            }
            plan
        } else {
            plan
        };
        if let desk::Gate::Desk {
            feed,
            info,
            read_at,
        } = &desk
        {
            if let Some(why) = self.desk_cap_refusal(*feed, info, &plan, *read_at) {
                warn!(
                    rfq_id = %req.rfq_id,
                    %taker,
                    ?why,
                    bid = plan.bid,
                    input = %plan.input,
                    output = %plan.output,
                    "desk quote is over the desk's cap; refusing it (taker_limit)"
                );
                return reject(RejectReason::TakerLimit);
            }
        }

        if let Some(sale) = &manual_sale {
            let modules = self.modules.as_ref().expect("manual runtime");
            let Some(ctx) = self.module_context(&book, &quote, now_secs) else {
                return reject(RejectReason::Busy);
            };
            if plan.bid
                || sale
                    .allows(&modules.config, &ctx, plan.input, plan.output)
                    .is_err()
            {
                modules.status("Manual sale waiting: check fresh balances, outstanding quotes, size and minimum proceeds");
                return reject(RejectReason::Size);
            }
        }
        let maker = self.vault.unwrap_or_else(|| self.signer.address());
        let nonce = if let Some(sale) = &manual_sale {
            let modules = self.modules.as_ref().expect("manual runtime");
            let epoch = self.trading_epoch.read().ok().map(|g| *g).unwrap_or(0);
            let result = crate::modules::manual::pace(
                &modules.dir,
                &sale.id,
                now_secs,
                modules.config.rebalance.cooldown_secs,
            )
            .and_then(|()| crate::modules::manual::nonce(&modules.dir, &sale.id, epoch));
            match result {
                Ok(nonce) => nonce,
                Err(_) => return reject(RejectReason::Busy),
            }
        } else if self.vault.is_some() {
            let epoch = self.trading_epoch.read().ok().map(|g| *g).unwrap_or(0);
            if epoch == 0 {
                warn!("vault tradingEpoch not loaded yet");
                return reject(RejectReason::Busy);
            }
            trading_nonce(
                epoch,
                vault_nonce_low(self.nonce_salt, now_ms, self.counter),
            )
        } else {
            rfq_nonce(now_ms, self.counter)
        };
        self.counter += 1;
        let mut order = build_order(&RfqOrderSpec {
            reactor: self.reactor,
            maker,
            nonce,
            deadline_secs,
            input_token: plan.input_token,
            input_amount: plan.input,
            output_token: plan.output_token,
            output_amount: plan.output,
            validation_contract: self.validation_contract,
            taker,
            order_executor: self.vault_order_executor,
        });
        if let Some((_, executor)) = &recall_offer {
            order.additional_validation_data =
                order::encode_preferred_filler_validation(&[*executor], deadline_secs);
        }
        if let Some(vs_print_bps) = guard::order_refusal(
            &order,
            plan.bid,
            &book,
            &quote,
            self.price_guard.max_loss_bps,
        ) {
            error!(
                rfq_id = %req.rfq_id,
                input = %order.input_amount,
                output = %order.output_amount,
                price = quote.price,
                vs_print_bps = ?vs_print_bps,
                max_loss_bps = self.price_guard.max_loss_bps,
                "order is outside the price band; not signing it"
            );
            return reject(RejectReason::Busy);
        }
        // Bound the signature by what is left of the reply budget.
        //
        // `replyBy` was checked on the way in, but pricing has taken time since,
        // and on an MPC backend signing is a network round trip rather than a
        // microsecond of local ECDSA. Two things go wrong without a bound. A
        // signature that lands after `replyBy` produces a quote the venue has
        // already stopped listening for — yet the reservation below would still
        // pin that inventory for the whole TTL, against nothing. And because
        // `run_connected` awaits `dispatch` inline, a backend sitting on its own
        // poll timeout would stall the socket for every *other* RFQ and level
        // update too, turning one slow signature into a dead session.
        //
        // Dropping the future cancels our wait, not the provider's work: a
        // remote signer may still finish and bill the request. That is the right
        // trade — the alternative is holding the socket for a signature we can
        // no longer use. Local signing never reaches the timeout.
        let budget_ms = reply_by_ms.saturating_sub(unix_now_ms());
        if budget_ms == 0 {
            warn!(rfq_id = %req.rfq_id, "reply budget spent before signing");
            return reject(RejectReason::Busy);
        }
        let payload = permit2_payload(&order, self.permit2, self.chain_id);
        let signing = tokio::time::timeout(
            std::time::Duration::from_millis(budget_ms),
            self.signer.sign_typed(&payload),
        );
        let signature = match signing.await {
            Ok(Ok(sig)) => sig,
            Ok(Err(e)) => {
                error!(error = %format!("{e:#}"), rfq_id = %req.rfq_id, "signing failed");
                return reject(RejectReason::Busy);
            }
            Err(_) => {
                warn!(
                    budget_ms,
                    rfq_id = %req.rfq_id,
                    "signing did not finish inside the reply budget"
                );
                return reject(RejectReason::Busy);
            }
        };

        let recall_authorization = if let Some((o, executor)) = &recall_offer {
            let payload = crate::protocol::typed_data::recall_payload(
                self.chain_id,
                *executor,
                alloy_primitives::keccak256(encode_order_bytes(&order)),
                taker,
                plan.sell_amount,
                o.created_at,
                o.max_recall_price.parse().expect("validated recall price"),
            );
            match tokio::time::timeout(
                std::time::Duration::from_millis(reply_by_ms.saturating_sub(unix_now_ms())),
                self.signer.sign_typed(&payload),
            )
            .await
            {
                Ok(Ok(sig)) => Some(wire::RecallAuthorization {
                    route: "gmx-recall-v1".into(),
                    authorization: alloy_primitives::hex::encode_prefixed(sig),
                    max_debit: plan.sell_amount.to_string(),
                }),
                _ => return reject(RejectReason::Busy),
            }
        } else {
            None
        };

        if let Some(sale) = &manual_sale {
            let modules = self.modules.as_ref().expect("manual runtime");
            if crate::modules::manual::read(&modules.dir, &sale.id)
                .ok()
                .as_ref()
                != Some(sale)
                || sale.validate(unix_now()).is_err()
                || crate::modules::manual::nonce(
                    &modules.dir,
                    &sale.id,
                    self.trading_epoch.read().ok().map(|g| *g).unwrap_or(0),
                )
                .ok()
                    != Some(nonce)
            {
                return reject(RejectReason::Busy);
            }
        }
        if let Err(reason) = guard::recheck_after_signing(
            prices,
            &order,
            plan.bid,
            &book,
            self.price_guard.max_loss_bps,
            Some(&quote),
            now_secs,
        ) {
            warn!(rfq_id = %req.rfq_id, ?reason, "the reference price changed while signing; signature withheld");
            return reject(reason);
        }
        if let Err(reason) = self.desk_holds_after_signing(
            &desk,
            desk_priced.as_ref(),
            taker,
            &book,
            &order,
            &plan,
            prices,
            now_secs,
        ) {
            warn!(rfq_id = %req.rfq_id, ?reason, "the desk feed moved while signing; signature withheld");
            return reject(reason);
        }
        if recall_offer.is_none() && !self.fits_liquidity_cap(&book, &plan, unix_now()) {
            warn!(rfq_id = %req.rfq_id, "the liquidity cap tightened while signing; signature withheld");
            return reject(RejectReason::Inventory);
        }
        if !self.unwind_holds_after_signing(&book, curve_inputs.unwind, plan.bid, prices) {
            warn!(rfq_id = %req.rfq_id, "profit unwind's cost fell while signing; signature withheld");
            return reject(RejectReason::Busy);
        }

        // The reservation starts the moment the signed order exists — even if
        // the send fails, the signature may have left the process.
        if let Some((offer, _)) = &recall_offer {
            let Some(runtime) = self.recall.as_mut() else {
                return reject(RejectReason::Busy);
            };
            if runtime
                .offer(
                    offer,
                    self.chain_id,
                    self.signer.address(),
                    book.collateral,
                    book.debt,
                    unix_now_ms(),
                )
                .is_none()
                || runtime
                    .reserve(
                        &req.rfq_id,
                        &book.slug,
                        plan.input_token,
                        plan.input,
                        deadline_secs,
                    )
                    .is_err()
            {
                return reject(RejectReason::Busy);
            }
        } else {
            self.reservations.reserve_order(
                req.rfq_id.clone(),
                book.slug.clone(),
                plan.bid,
                plan.input,
                deadline_secs,
                format!("{:#x}", plan.input_token),
                nonce,
            );
        }
        if let desk::Gate::Desk { feed, .. } = &desk {
            if let Err(e) = self.desks.claims().reserve(
                &req.rfq_id,
                &self.desks.feeds[*feed].spec.feed_url,
                plan.bid,
                plan.input,
                deadline_secs,
            ) {
                error!(rfq_id = %req.rfq_id, error = %format!("{e:#}"), "desk quote withheld: its desk claim couldn't be saved");
                return reject(RejectReason::Busy);
            }
        }
        if self.modules.is_some() && self.reservations.flush().is_err() {
            error!("module-enabled quote withheld: reservation persistence failed");
            return reject(RejectReason::Busy);
        }
        // Only now is the quote going out; every exit above withholds it.
        if let (Some(_), Some(modules)) = (&manual_sale, &self.modules) {
            modules.status("Manual sale quoted; awaiting buyer settlement");
        }
        let configured_spread_bps = if matches!(desk, desk::Gate::Customer) && manual_sale.is_none()
        {
            configured_bps(if plan.bid {
                book.buy_spread
            } else {
                book.sell_spread
            })
        } else {
            None
        };
        MakerFrame::QuoteResponse(QuoteResponseFrame {
            configured_spread_bps,
            recall: recall_authorization,
            rfq_id: req.rfq_id,
            sell_amount: plan.sell_amount.to_string(),
            buy_amount: plan.buy_amount.to_string(),
            fee_amount: plan.fee.to_string(),
            expires_at: format_iso_ms(expires_ms),
            encoded_order: alloy_primitives::hex::encode_prefixed(encode_order_bytes(&order)),
            signature: alloy_primitives::hex::encode_prefixed(signature),
            signer: self.signer.address().to_string(),
        })
    }
}

fn configured_bps(spread: Option<crate::pricing::quote::Spread>) -> Option<f64> {
    match spread {
        Some(crate::pricing::quote::Spread::Bps(bps)) => Some(bps),
        _ => None,
    }
}

impl Engine {
    /// Close a redeem epoch for the vault this bot signs for.
    ///
    /// `closeRedeemEpoch` gates on `msg.sender`. This key may close whenever
    /// it likes; the venue's keeper is on the permissionless path and waits
    /// `redemptionEpochDuration + valuationTimeout` (audit v0.2 L-02), which
    /// on a five-minute redeem epoch is still a day. So the venue asks.
    ///
    /// The checks below are the bot's own. Closing bumps the trading epoch,
    /// which kills every order signed under it and holds the vault close-only
    /// until settlement — a frame is not enough to spend that on, so the
    /// epoch is read from the chain and has to be an open redeem epoch with
    /// shares in it, past its own duration, with no other close outstanding.
    ///
    /// The ack goes back before the transaction does. A nonce, a gas
    /// estimate and a receipt run far past any reply budget, and this runs
    /// inline in the session loop, so the broadcast moves to its own task and
    /// the venue reads the outcome off the chain on its next tick.
    async fn close_redeem(&self, req: CloseRedeemRequestFrame) -> MakerFrame {
        let reject = |reason| {
            MakerFrame::CloseRedeemReject(CloseRedeemRejectFrame {
                request_id: req.request_id.clone(),
                reason,
            })
        };
        let Some(vault) = self.vault else {
            return reject(CloseRedeemRejectReason::WrongVault);
        };
        let asked = req.vault.parse::<Address>().ok();
        if asked != Some(vault) || req.chain_id != self.chain_id {
            return reject(CloseRedeemRejectReason::WrongVault);
        }
        if !self.signer.can_sign_transactions() {
            warn!(
                signer = %self.signer.address(),
                "signer cannot broadcast a redeem epoch close"
            );
            return reject(CloseRedeemRejectReason::Busy);
        }
        let Ok(epoch_id) = req.epoch_id.parse::<U256>() else {
            warn!(request_id = %req.request_id, raw = %req.epoch_id, "unparseable epoch id");
            return reject(CloseRedeemRejectReason::NotDue);
        };
        // Same rule as the co-sign path: nothing here may outlive the venue's
        // deadline, or a slow RPC holds quotes and heartbeats hostage.
        let Some(reply_by_ms) = parse_iso_ms(&req.reply_by) else {
            warn!(request_id = %req.request_id, raw = %req.reply_by, "unparseable replyBy");
            return reject(CloseRedeemRejectReason::Busy);
        };
        let Some(budget) = remaining_reply_budget(reply_by_ms, unix_now_ms()) else {
            return reject(CloseRedeemRejectReason::Busy);
        };

        let calls = [
            Call::new(vault, encode_epochs(epoch_id)),
            Call::new(vault, encode_redemption_epoch_duration()),
            Call::new(vault, encode_closed_redeem_epoch_id()),
            Call::new(vault, encode_trading_epoch()),
        ];
        let reader = Batcher::sequential();
        let words = match tokio::time::timeout(budget, reader.read(&self.rpc, &calls)).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                warn!(request_id = %req.request_id, error = %e, "vault read failed; not closing");
                return reject(CloseRedeemRejectReason::Busy);
            }
            Err(_) => {
                warn!(request_id = %req.request_id, "vault read ran past replyBy; not closing");
                return reject(CloseRedeemRejectReason::Busy);
            }
        };
        let word = |i: usize| words.get(i).and_then(|o| o.as_ref());
        let (Some(raw_epoch), Some(duration), Some(outstanding), Some(trading_epoch)) = (
            word(0),
            word(1).map(decode_uint),
            word(2).map(decode_uint),
            word(3).map(decode_uint).map(|epoch| epoch.to::<u64>()),
        ) else {
            return reject(CloseRedeemRejectReason::Busy);
        };
        let Some(view) = RedeemEpochView::decode(raw_epoch.as_ref()) else {
            warn!(request_id = %req.request_id, "vault does not speak the epoch ABI");
            return reject(CloseRedeemRejectReason::Busy);
        };
        // One closed redeem epoch at a time: the contract reverts with
        // RedeemEpochOutstanding, so there is nothing to spend a nonce on.
        if outstanding != U256::ZERO || !view.closable_now(duration.saturating_to(), unix_now()) {
            release_close_claim(&self.closing, epoch_id);
            info!(
                request_id = %req.request_id,
                epoch = %epoch_id,
                state = view.state,
                units = %view.units,
                outstanding = %outstanding,
                "refused to close redeem epoch"
            );
            return reject(CloseRedeemRejectReason::NotDue);
        }

        // Gas is the operator's, and a close with none is a broadcast that
        // fails after the venue has been told it is handled.
        let Some(budget) = remaining_reply_budget(reply_by_ms, unix_now_ms()) else {
            return reject(CloseRedeemRejectReason::Busy);
        };
        match tokio::time::timeout(budget, self.rpc.get_balance(self.signer.address())).await {
            Ok(Ok(balance)) if balance == U256::ZERO => {
                warn!(
                    signer = %self.signer.address(),
                    "no native balance to close a redeem epoch"
                );
                return reject(CloseRedeemRejectReason::Unfunded);
            }
            Ok(Ok(_)) => {}
            // A balance we could not read is not a balance of zero.
            Ok(Err(e)) => {
                debug!(error = %format!("{e:#}"), "gas balance read failed; closing anyway");
            }
            Err(_) => {
                warn!("gas balance read ran past replyBy; not closing");
                return reject(CloseRedeemRejectReason::Busy);
            }
        }

        // Do not acknowledge after the venue's timer has already discarded
        // the request, even if the balance future completed on the boundary.
        if remaining_reply_budget(reply_by_ms, unix_now_ms()).is_none() {
            return reject(CloseRedeemRejectReason::Busy);
        }

        if !self.claim_close(epoch_id, trading_epoch) {
            return reject(CloseRedeemRejectReason::InFlight);
        }

        let wallet = Wallet::new(&self.rpc_endpoints, self.signer.clone(), self.chain_id)
            .with_gas_caps(self.gas_caps);
        let closing = self.closing.clone();
        let request_id = req.request_id.clone();
        tokio::spawn(async move {
            let data = Bytes::from(encode_close_redeem_epoch(epoch_id));
            let sent = wallet
                .send_and_wait(vault, data, U256::ZERO, CLOSE_REDEEM_RECEIPT_TIMEOUT)
                .await;
            let release = match sent {
                Ok(_) => {
                    info!(request_id = %request_id, epoch = %epoch_id, "closed redeem epoch");
                    true
                }
                Err(e) => {
                    let may_land = transaction_may_still_land(&e);
                    warn!(
                    request_id = %request_id,
                    epoch = %epoch_id,
                    claim_held = may_land,
                    error = %format!("{e:#}"),
                    "redeem epoch close failed"
                    );
                    !may_land
                }
            };
            if release {
                release_close_claim(&closing, epoch_id);
            }
        });

        MakerFrame::CloseRedeemAck(CloseRedeemAckFrame {
            request_id: req.request_id,
        })
    }

    /// Take the close for `epoch_id`, or `false` if this bot already has one
    /// in flight. A poisoned lock counts as held: a close nobody is tracking
    /// is worse than one that waits for the next ask.
    fn claim_close(&self, epoch_id: U256, trading_epoch: u64) -> bool {
        let claimed = self
            .closing
            .lock()
            .map(|mut held| held.insert(epoch_id, trading_epoch).is_none())
            .unwrap_or(false);
        if claimed {
            // Closing bumps tradingEpoch and makes the vault close-only. Stop
            // publishing and signing against the pre-close snapshot now; the
            // inventory loop keeps this dark while the claim is held, then a
            // post-close refresh installs the new epoch and policy.
            if let Ok(mut policy) = self.vault_policy.write() {
                *policy = None;
            }
        }
        claimed
    }

    /// Countersign a NAV attestation for the vault this bot signs for.
    ///
    /// The bot's key is one of the two the vault needs to settle an epoch, so
    /// this is a signature over value, not a formality: the figures are
    /// checked against the bot's own read of the vault and the price against
    /// its own feed before anything is signed. See `protocol::attest`.
    async fn cosign(&self, req: AttestRequestFrame, prices: &PriceCache) -> MakerFrame {
        let reject = |reason| {
            MakerFrame::AttestReject(AttestRejectFrame {
                request_id: req.request_id.clone(),
                reason,
            })
        };
        let Some(vault) = self.vault else {
            return reject(AttestRejectReason::WrongVault);
        };
        let asked = req.vault.parse::<Address>().ok();
        if asked != Some(vault) || req.chain_id != self.chain_id {
            return reject(AttestRejectReason::WrongVault);
        }
        let att = match NavAttestation::parse(&req.attestation) {
            Ok(att) => att,
            Err(e) => {
                warn!(request_id = %req.request_id, error = %e, "unparseable attestation");
                return reject(AttestRejectReason::Figures);
            }
        };
        if att.vault != vault
            || att.chain_id != U256::from(self.chain_id)
            || att.epoch_id.to_string() != req.epoch_id
        {
            return reject(AttestRejectReason::Figures);
        }
        // The venue stops waiting at replyBy, and this runs inline in the
        // session loop, so nothing below may outlive it: a stalled RPC or a
        // slow MPC signer would otherwise hold quotes and heartbeats hostage.
        let Some(reply_by_ms) = parse_iso_ms(&req.reply_by) else {
            warn!(request_id = %req.request_id, raw = %req.reply_by, "unparseable replyBy");
            return reject(AttestRejectReason::Busy);
        };
        let budget = || std::time::Duration::from_millis(reply_by_ms.saturating_sub(unix_now_ms()));
        if budget().is_zero() {
            return reject(AttestRejectReason::Busy);
        }
        // Everything below checks the figures at this moment. A long or
        // future-dated window would let the risk key use this signature long
        // after that, so it is refused before any read.
        if let Err(reason) = check_window(&att, unix_now()) {
            info!(
                request_id = %req.request_id,
                valid_after = %att.valid_after,
                valid_until = %att.valid_until,
                "attestation window refused; not co-signing"
            );
            return reject(reason);
        }

        // Our own mark for the corridor leg, settlement per corridor asset,
        // from the book on the vault's pair in either orientation (see
        // `guard::BookSide`). From every configured pool, not just the ones
        // the venue seats this session on: the feed loops run for all of
        // them, and a vault whose corridor the venue unassigned still has
        // epochs to settle.
        let policy = self.vault_policy.read().ok().and_then(|p| *p);
        let Some(policy) = policy else {
            return reject(AttestRejectReason::Busy);
        };
        let Some((book, side)) =
            guard::vault_book(&self.configured, policy.settlement, policy.corridor)
        else {
            warn!(
                request_id = %req.request_id,
                settlement = %policy.settlement,
                corridor = %policy.corridor,
                "no configured pool trades this vault's pair; not co-signing"
            );
            return reject(AttestRejectReason::StaleFeed);
        };
        // A degraded print is one the source itself doesn't stand behind.
        // Warp won't attest off one, and the second key won't vouch with one.
        let own_price = match guard::attest_mark(prices, book, side) {
            Ok(mark) => mark,
            Err(reason) => return reject(reason),
        };

        let calls = [
            Call::new(vault, encode_free_settlement()),
            Call::new(vault, encode_free_corridor()),
            Call::new(vault, encode_last_settled_nav()),
            Call::new(vault, encode_settlement_decimals()),
            Call::new(vault, encode_corridor_decimals()),
            Call::new(vault, encode_epochs(att.epoch_id)),
        ];
        let reader = Batcher::sequential();
        let read = tokio::time::timeout(budget(), reader.read(&self.rpc, &calls));
        let words = match read.await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                warn!(request_id = %req.request_id, error = %e, "vault read failed; not co-signing");
                return reject(AttestRejectReason::Busy);
            }
            Err(_) => {
                warn!(request_id = %req.request_id, "vault read ran past replyBy; not co-signing");
                return reject(AttestRejectReason::Busy);
            }
        };
        let word = |i: usize| words.get(i).and_then(|o| o.as_ref()).map(decode_uint);
        let (
            Some(free_settlement),
            Some(free_corridor),
            Some(last_settled_nav),
            Some(sd),
            Some(cd),
        ) = (word(0), word(1), word(2), word(3), word(4))
        else {
            return reject(AttestRejectReason::Busy);
        };
        let (Ok(settlement_decimals), Ok(corridor_decimals)) = (u8::try_from(sd), u8::try_from(cd))
        else {
            return reject(AttestRejectReason::Busy);
        };
        // Warp only attests closed epochs; the strategy key holds itself to the
        // same rule rather than signing for an epoch that is still taking requests.
        let Some(epoch) = words
            .get(5)
            .and_then(|o| o.as_ref())
            .and_then(|raw| RedeemEpochView::decode(raw.as_ref()))
        else {
            return reject(AttestRejectReason::Busy);
        };
        if !epoch.is_closed() {
            info!(request_id = %req.request_id, epoch = %req.epoch_id, state = epoch.state, "epoch not closed; not co-signing");
            return reject(AttestRejectReason::NotClosed);
        }
        let live = LiveVault {
            free_settlement,
            free_corridor,
            last_settled_nav,
            settlement_decimals,
            corridor_decimals,
        };
        if let Err(reason) = check_attestation(&att, &live, price_wad(own_price)) {
            info!(
                request_id = %req.request_id,
                epoch = %req.epoch_id,
                ?reason,
                version = att.version(),
                nav = %att.nav_or_derived(&live),
                attested_price = %att.corridor_asset_price,
                own_price,
                "refused to co-sign attestation"
            );
            return reject(reason);
        }

        // Dropping the future cancels our wait, not the provider's work, same
        // as the quote path: better a refused co-sign than a socket held for a
        // signature the venue has already stopped waiting for.
        let payload = nav_attestation_payload(&att);
        let signing = tokio::time::timeout(budget(), self.signer.sign_typed(&payload));
        let signature = match signing.await {
            Ok(Ok(sig)) => sig,
            Ok(Err(e)) => {
                warn!(request_id = %req.request_id, error = %e, "signer failed on attestation");
                return reject(AttestRejectReason::Busy);
            }
            Err(_) => {
                warn!(request_id = %req.request_id, "signer ran past replyBy; not co-signing");
                return reject(AttestRejectReason::Busy);
            }
        };
        if let Err(reason) =
            guard::recheck_attestation_after_signing(prices, book, side, &att, &live)
        {
            warn!(request_id = %req.request_id, ?reason, "the reference price changed while co-signing; signature withheld");
            return reject(reason);
        }
        info!(
            request_id = %req.request_id,
            epoch = %req.epoch_id,
            version = att.version(),
            nav = %att.nav_or_derived(&live),
            "co-signed attestation"
        );
        MakerFrame::AttestResponse(AttestResponseFrame {
            request_id: req.request_id,
            signature: alloy_primitives::hex::encode_prefixed(signature),
            signer: self.signer.address().to_string(),
        })
    }
}

/// Panel text for a print the levels loop won't publish off. A degraded print
/// keeps the `StalePrice` state: the panel reads the status file into a closed
/// enum, so a new state would break the Modules page on a panel older than
/// the bot. The message is what tells the two apart.
fn unusable_price_status(why: Unusable) -> &'static str {
    match why {
        Unusable::Stale | Unusable::BadPrice => {
            "Reference price is stale, future-dated or invalid. Check the price feed."
        }
        Unusable::Degraded => {
            "The price feed flagged its price as degraded (a held or fallback value). Quoting is paused until it serves a live price again. A price that is only clamped is quoted, wider."
        }
        Unusable::UnknownSession => {
            "The price feed labelled its price with a session this Stitch doesn't know. Quoting is paused until it serves a live price again."
        }
    }
}

fn release_close_claim(closing: &Mutex<HashMap<U256, u64>>, epoch_id: U256) {
    if let Ok(mut held) = closing.lock() {
        held.remove(&epoch_id);
    }
}

/// Drop ambiguous close claims once the chain's trading epoch proves their
/// transaction landed. Returns whether any close is still unresolved.
fn reconcile_close_claims(closing: &Mutex<HashMap<U256, u64>>, trading_epoch: u64) -> bool {
    closing
        .lock()
        .map(|mut held| {
            held.retain(|_, submitted_at| *submitted_at == trading_epoch);
            !held.is_empty()
        })
        .unwrap_or(true)
}

fn remaining_reply_budget(reply_by_ms: u64, now_ms: u64) -> Option<std::time::Duration> {
    let remaining_ms = reply_by_ms.saturating_sub(now_ms);
    (remaining_ms > 0).then(|| std::time::Duration::from_millis(remaining_ms))
}

fn refreshed_vault_policy(
    close_in_flight: bool,
    policy: VaultQuotePolicy,
) -> Option<VaultQuotePolicy> {
    (!close_in_flight).then_some(policy)
}

pub use crate::pricing::cache::PriceCache;

/// Apply one fetch to the RFQ cache. A successful quote goes through the jump
/// guard and replaces the last print only if the guard trusts it; a failed
/// fetch (including an invalid HTTP timestamp) drops it so the next
/// `quoteRequest` is `StaleFeed`. Consumers still check the sample's age at
/// use. Both producers update the same history and visible reference.
fn on_feed_fetch(
    started: tokio::time::Instant,
    cache: &PriceCache,
    url: &str,
    result: anyhow::Result<Quote>,
) {
    match result {
        Ok(quote) => {
            cache.admit(started, url, quote, unix_now());
        }
        Err(e) => {
            debug!(feed = %crate::changelog::params::redact(url), error = %e, "rfq feed fetch failed");
            cache.invalidate(url);
        }
    }
}

/// Refresh one feed URL every second while live. A failed fetch invalidates the cached
/// quote — RFQ fails closed instead of holding the last print. The jump
/// guard starts from the print it last trusted before a restart, when the
/// config folder has one (see [`crate::pricing::anchor`]).
async fn price_loop(url: String, basis: crate::pricing::feed::PriceBasis, cache: PriceCache) {
    let feed = HttpFeed::new(&url)
        .with_basis(basis)
        .with_spread_gate(cache.spread_gate());
    let otc = crate::pricing::feed::is_otc_url(&url);
    let mut failures = 0;
    loop {
        let started = tokio::time::Instant::now();
        let result = feed.fetch().await;
        let live = result.is_ok();
        if otc && !live {
            cache.invalidate(&url);
            let reason = result
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<crate::pricing::feed::OtcRefusal>())
                .map_or("fetch_failed", |refusal| refusal.0);
            debug!(reason_code = reason, "OTC price withheld");
        } else {
            on_feed_fetch(started, &cache, &url, result);
        }
        let delay = if otc {
            crate::pricing::feed::otc_poll_delay(&mut failures, live)
        } else {
            std::time::Duration::from_secs(1)
        };
        tokio::time::sleep(delay).await;
    }
}

/// Apply one desk feed fetch: the desk reading to the desk cache, the print
/// (a 200's) to the price cache through the jump guard, as a pool feed's.
/// Anything without a usable print drops the cached one, so desk pricing
/// fails closed to the public price. A failed fetch leaves the last desk
/// reading in place; [`desk::gate`] stops trusting it after the grace period.
fn on_desk_fetch(
    started: tokio::time::Instant,
    prices: &PriceCache,
    desks: &desk::DeskCache,
    url: &str,
    fetched: crate::pricing::desk::DeskFetch,
    now: u64,
) {
    use crate::pricing::desk::{DeskFetch, DeskReading};
    match fetched {
        DeskFetch::Answered { reading, quote } => {
            match quote {
                Ok(quote) => {
                    prices.admit(started, url, quote, now);
                }
                Err(e) => {
                    debug!(reason_code = %e, "desk feed has no usable price");
                    prices.invalidate(url);
                }
            }
            let gone = reading == DeskReading::Gone;
            let before = desks.record(url, reading.clone(), now);
            if gone && before.as_ref() != Some(&reading) {
                warn!(
                    feed = %crate::changelog::params::redact(url),
                    "desk feed is not found (404); its wallets are quoted as ordinary customers"
                );
            }
        }
        DeskFetch::Failed(e) => {
            debug!(reason_code = %e, "desk feed fetch failed");
            prices.invalidate(url);
        }
    }
}

/// Poll each desk independently. Back off only after withholding its price.
async fn desk_loop(
    url: String,
    basis: crate::pricing::feed::PriceBasis,
    prices: PriceCache,
    desks: desk::DeskCache,
) {
    let client = crate::net::http_client();
    let asked_off_hours = off_hours::requests_off_hours(&url);
    let mut failures = 0;
    loop {
        let started = tokio::time::Instant::now();
        let fetched = match crate::pricing::desk::fetch(&client, &url).await {
            Ok((status, body)) => {
                crate::pricing::desk::classify(status, &body, basis, asked_off_hours, unix_now())
            }
            Err(_) => crate::pricing::desk::DeskFetch::Failed("transport_failed".into()),
        };
        use crate::pricing::desk::{DeskFetch, DeskReading, DeskStatus};
        let live = matches!(&fetched, DeskFetch::Answered {
            reading: DeskReading::Shared(info), quote: Ok(_),
        } if info.status == DeskStatus::Live);
        on_desk_fetch(started, &prices, &desks, &url, fetched, unix_now());
        tokio::time::sleep(crate::pricing::feed::otc_poll_delay(&mut failures, live)).await;
    }
}

/// What RFQ may pledge: `min(ERC20 balance, Permit2 allowance)`. Allowance is
/// the fill-time constraint — a balance the wallet hasn't approved is not
/// quotable. The live ladder is deliberately not subtracted: on a dual-run
/// corridor both channels quote the whole wallet, and the venue's
/// `reserveReply` counts firm quotes against firm quotes only. In-flight RFQ
/// quotes are still netted off, in [`reserve`].
///
/// Two reads per token, every token in one batch. A bot seated on five
/// corridors holds six tokens, which was twelve round trips a second before
/// this was a batch.
fn funded_calls(owner: Address, permit2: Address, tokens: &[Address]) -> Vec<Call> {
    tokens
        .iter()
        .flat_map(|token| {
            [
                Call::new(*token, encode_balance_of(owner)),
                Call::new(*token, encode_allowance(owner, permit2)),
            ]
        })
        .collect()
}

/// `(min(balance, allowance), raw balance)` per token, in `tokens` order,
/// with the gas reserve taken off the funded amount of the chain's gas coin
/// (see [`GasReserve::funded`]); the raw balance is kept unreduced for the
/// quote curve's inventory share. A token whose pair of reads did not both
/// come back is `None`: it keeps its last reading until the TTL drops it,
/// rather than reading as zero and taking the side dark on one reverting
/// token.
fn decode_funded(
    tokens: &[Address],
    results: &[Option<Bytes>],
    gas_reserve: &GasReserve,
) -> Vec<(Address, Option<(U256, U256)>)> {
    tokens
        .iter()
        .enumerate()
        .map(|(i, token)| {
            let funded = match (results.get(i * 2), results.get(i * 2 + 1)) {
                (Some(Some(balance)), Some(Some(allowance))) => {
                    let balance = decode_uint(balance);
                    Some((
                        gas_reserve.funded(*token, balance, decode_uint(allowance)),
                        balance,
                    ))
                }
                _ => None,
            };
            (*token, funded)
        })
        .collect()
}

/// Refresh quotable amounts for every `max` token on a timer. A failed read
/// leaves the previous value in place; the TTL then fails the side closed
/// instead of quoting a stale high balance forever.
///
/// Every cycle is one batched request where it used to be one per view (see
/// [`crate::chain::multicall`]). The batcher is probed once and then reused;
/// a probe that cannot reach the node reads one call at a time for that cycle
/// and tries again on the next, rather than pinning the process to the
/// expensive path because the node blipped at startup.
///
/// A vault running modules also needs the vault's free balances. Where
/// Multicall3 exists those two views ride in this same batch, so modules cost
/// no request of their own; `allowFailure` keeps a reverting module view from
/// taking quote inventory dark. Without Multicall3 they would be two more
/// sequential calls in front of every refresh, so that chain gets the separate
/// [`modules::balance_loop`] instead.
#[allow(clippy::too_many_arguments)]
async fn inventory_loop(
    wallet: Wallet,
    permit2: Address,
    tokens: Vec<Address>,
    gas_reserve: GasReserve,
    cache: InventoryCache,
    vault: Option<Address>,
    vault_order_executor: Option<Address>,
    trading_epoch: Arc<RwLock<u64>>,
    vault_policy: Arc<RwLock<Option<VaultQuotePolicy>>>,
    closing: Arc<Mutex<HashMap<U256, u64>>>,
    modules: Option<crate::modules::runtime::Runtime>,
    snapshot: Option<Publisher>,
    fills: fills::FillWatch,
) {
    let mut vault_pair: Option<(Address, Address, Address, u64)> = None;
    let mut batcher: Option<Batcher> = None;
    let mut clock = fills::BlockClock::default();
    loop {
        if batcher.is_none() {
            match Batcher::detect(wallet.rpc()).await {
                Ok(resolved) => {
                    info!(
                        batched = resolved.is_batched(),
                        "rfq inventory reads resolved"
                    );
                    if let (false, Some(address), Some(modules)) =
                        (resolved.is_batched(), vault, modules.clone())
                    {
                        tokio::spawn(modules::balance_loop(
                            wallet.rpc().clone(),
                            address,
                            modules,
                        ));
                    }
                    batcher = Some(resolved);
                }
                Err(e) => debug!(
                    error = %format!("{e:#}"),
                    "could not probe for Multicall3; reading one call at a time this cycle"
                ),
            }
        }
        let reader = batcher.unwrap_or_else(Batcher::sequential);

        if vault_pair.is_none() {
            if let Some(address) = vault {
                match read_vault_assets(wallet.rpc(), reader, address).await {
                    Ok(pair) => vault_pair = Some((address, pair.0, pair.1, pair.2)),
                    Err(e) => warn!(
                        error = %format!("{e:#}"),
                        "vault asset read failed; RFQ inventory stays dark"
                    ),
                }
            }
        }
        if let Some((address, settlement, corridor, max_lifetime)) = vault_pair {
            let module_balances = modules.as_ref().filter(|_| reader.is_batched());
            // Orders from a vault name it as swapper, so its Permit2 nonces
            // are the vault's.
            let fill_reads = fills::FillReads::new(reader, permit2, address, fills.watched());
            let also = [
                fill_reads.calls().to_vec(),
                snapshot_calls(
                    snapshot.as_ref(),
                    reader,
                    wallet.address(),
                    &[settlement, corridor],
                ),
            ]
            .concat();
            match read_vault_inventory(
                wallet.rpc(),
                reader,
                permit2,
                address,
                vault_order_executor,
                settlement,
                corridor,
                module_balances.is_some(),
                also,
            )
            .await
            {
                Ok(VaultReading {
                    inventory: (settlement_qty, corridor_qty, epoch, max_settlement, max_corridor),
                    free,
                    recorded,
                    also,
                }) => {
                    let fill = fill_reads.decode(&also);
                    if !clock.admits(fill.block) {
                        debug!(block = ?fill.block, "vault reading is from an older block than one already used; dropped");
                        tokio::time::sleep(std::time::Duration::from_secs(INVENTORY_REFRESH_SECS))
                            .await;
                        continue;
                    }
                    // Stamp after the RPC batch. A pre-read clock can already
                    // exceed INVENTORY_TTL_SECS on a slow endpoint, which would
                    // keep both sides dark forever.
                    let now = unix_now();
                    // Vault quantities are QUOTABLE amounts — allowance-capped
                    // and policy-gated in decode_vault_inventory — not wallet
                    // balances. Stored into both slots because capacity is
                    // their only reader: the inventory curve's share on a
                    // vault reads the free balances below, never these.
                    cache.set(settlement, settlement_qty, settlement_qty, now);
                    cache.set(corridor, corridor_qty, corridor_qty, now);
                    if let Some(snapshot) = &snapshot {
                        snapshot.publish(now, recorded);
                    }
                    if let (Some(modules), Some((free_settlement, free_corridor, liquid))) =
                        (module_balances, free)
                    {
                        if let Ok(mut slot) = modules.balances.write() {
                            *slot = Some(crate::modules::runtime::Balances {
                                settlement: free_settlement,
                                corridor: free_corridor,
                                liquid,
                                at: now,
                            });
                        }
                    }
                    if let Ok(mut slot) = trading_epoch.write() {
                        *slot = epoch;
                    }
                    let close_in_flight = reconcile_close_claims(&closing, epoch);
                    if let Ok(mut slot) = vault_policy.write() {
                        *slot = refreshed_vault_policy(
                            close_in_flight,
                            VaultQuotePolicy {
                                settlement,
                                corridor,
                                max_input_settlement: max_settlement,
                                max_input_corridor: max_corridor,
                                max_lifetime_secs: max_lifetime,
                            },
                        );
                    }
                    // Last: the balances that show these fills are out first.
                    fills.saw_spent(fill.spent);
                }
                Err(e) => warn!(
                    error = %format!("{e:#}"),
                    "vault inventory refresh failed; last reading kept until TTL"
                ),
            }
        } else if vault.is_none() {
            // Only the wallet path holds gas back: a vault's capital never
            // pays for the bot's transactions, the signer wallet does.
            let funded = funded_calls(wallet.address(), permit2, &tokens);
            let fills_at = funded.len();
            let fill_reads =
                fills::FillReads::new(reader, permit2, wallet.address(), fills.watched());
            let calls = [
                funded,
                fill_reads.calls().to_vec(),
                snapshot_calls(snapshot.as_ref(), reader, wallet.address(), &[]),
            ]
            .concat();
            match reader.read(wallet.rpc(), &calls).await {
                Ok(results) => {
                    let fill = fill_reads.decode(results.get(fills_at..).unwrap_or_default());
                    if !clock.admits(fill.block) {
                        debug!(block = ?fill.block, "wallet reading is from an older block than one already used; dropped");
                        tokio::time::sleep(std::time::Duration::from_secs(INVENTORY_REFRESH_SECS))
                            .await;
                        continue;
                    }
                    let now = unix_now();
                    if let Some(snapshot) = &snapshot {
                        snapshot.publish(now, record(&calls, &results));
                    }
                    for (token, funded) in decode_funded(&tokens, &results, &gas_reserve) {
                        match funded {
                            Some((funded, balance)) => cache.set(token, funded, balance, now),
                            // One token reverting must not cost the others
                            // their refresh, which is why the batch allows
                            // failures instead of failing whole.
                            None => warn!(
                                token = %token,
                                "rfq inventory read failed for this token; last reading kept until TTL"
                            ),
                        }
                    }
                    // Last: the balances that show these fills are out first.
                    fills.saw_spent(fill.spent);
                }
                Err(e) => warn!(
                    error = %format!("{e:#}"),
                    "rfq inventory refresh failed; last reading kept until TTL"
                ),
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(INVENTORY_REFRESH_SECS)).await;
    }
}

/// The vault's two assets and its order-lifetime cap — fixed at deploy, so
/// this is read once and kept.
fn vault_asset_calls(vault: Address) -> Vec<Call> {
    vec![
        Call::new(vault, encode_settlement_asset()),
        Call::new(vault, encode_corridor_asset()),
        Call::new(vault, encode_max_order_lifetime()),
    ]
}

/// Every answer is required: without all three there is no pair to quote, so
/// a missing one is an error rather than a zero.
fn decode_vault_assets(results: &[Option<Bytes>]) -> anyhow::Result<(Address, Address, u64)> {
    let word = |i: usize, what: &str| -> anyhow::Result<U256> {
        results
            .get(i)
            .and_then(|r| r.as_ref())
            .map(decode_uint)
            .ok_or_else(|| anyhow::anyhow!("reading vault {what}"))
    };
    let settlement = address_from_word(word(0, "settlementAsset")?);
    let corridor = address_from_word(word(1, "corridorAsset")?);
    anyhow::ensure!(
        !settlement.is_zero() && !corridor.is_zero(),
        "vault assets unset"
    );
    let max_lifetime = word(2, "maxOrderLifetime")?.to::<u64>();
    anyhow::ensure!(max_lifetime > 0, "vault maxOrderLifetime is zero");
    Ok((settlement, corridor, max_lifetime))
}

async fn read_vault_assets(
    rpc: &Rpc,
    reader: Batcher,
    vault: Address,
) -> anyhow::Result<(Address, Address, u64)> {
    let results = reader.read(rpc, &vault_asset_calls(vault)).await?;
    decode_vault_assets(&results)
}

/// The ten views a vault maker quotes off, in one batch. `settlement` and
/// `corridor` are the vault's own assets, already resolved — the two
/// allowances are the vault's Permit2 approvals on them.
fn vault_inventory_calls(
    permit2: Address,
    vault: Address,
    settlement: Address,
    corridor: Address,
) -> Vec<Call> {
    vec![
        Call::new(vault, encode_quotable_settlement()),
        Call::new(vault, encode_liquid_settlement()),
        Call::new(vault, encode_quotable_corridor()),
        Call::new(vault, encode_max_order_input_settlement()),
        Call::new(vault, encode_max_order_input_corridor()),
        Call::new(vault, encode_close_only()),
        Call::new(vault, encode_paused()),
        Call::new(vault, encode_trading_epoch()),
        Call::new(settlement, encode_allowance(vault, permit2)),
        Call::new(corridor, encode_allowance(vault, permit2)),
    ]
}

/// `(quotable settlement, quotable corridor, epoch, per-order caps)`.
///
/// Quotable prices liquid + yield-adapter holdings. validateEnvelope admits
/// settlement input only up to min(quotable, liquid) *at fill time*: with an
/// executor listed on the order, `VaultOrderExecutor.fill` recalls from the
/// adapter first, so the whole position is fillable and publishing only the
/// liquid part would hide a staked vault's inventory. Without one the fill is
/// a direct reactor call that cannot recall, so publishing the larger number
/// signs sizes the vault will reject.
///
/// Every view is required. A partial answer cannot be applied — quoting
/// without `paused` or `closeOnly` is quoting through a stop — so a missing
/// one fails the refresh and the TTL takes the vault dark.
fn decode_vault_inventory(
    results: &[Option<Bytes>],
    executor_routed: bool,
) -> anyhow::Result<(U256, U256, u64, U256, U256)> {
    const VIEWS: [&str; 10] = [
        "quotableSettlement",
        "liquidSettlement",
        "quotableCorridor",
        "maxOrderInputSettlement",
        "maxOrderInputCorridor",
        "closeOnly",
        "paused",
        "tradingEpoch",
        "settlement Permit2 allowance",
        "corridor Permit2 allowance",
    ];
    let word = |i: usize| -> anyhow::Result<U256> {
        results
            .get(i)
            .and_then(|r| r.as_ref())
            .map(decode_uint)
            .ok_or_else(|| anyhow::anyhow!("reading vault {}", VIEWS[i]))
    };
    let settlement_qty = quotable_settlement_for_route(word(0)?, word(1)?, executor_routed);
    let corridor_qty = word(2)?;
    let max_settlement = word(3)?;
    let max_corridor = word(4)?;
    let close_only = !word(5)?.is_zero();
    let paused = !word(6)?.is_zero();
    let epoch = word(7)?.to::<u64>();
    let settlement_allowance = word(8)?;
    let corridor_allowance = word(9)?;
    let (settlement_qty, corridor_qty) =
        apply_vault_order_policy(settlement_qty, corridor_qty, close_only, paused);
    Ok((
        settlement_qty.min(settlement_allowance),
        corridor_qty.min(corridor_allowance),
        epoch,
        max_settlement,
        max_corridor,
    ))
}

/// The vault's free balances and liquid floor for modules, appended after the
/// ten quote views. `liquidSettlement()` is already one of those.
fn module_balance_calls(vault: Address) -> Vec<Call> {
    vec![
        Call::new(vault, encode_free_settlement()),
        Call::new(vault, encode_free_corridor()),
        Call::new(vault, encode_min_liquid_settlement()),
    ]
}

/// `(freeSettlement, freeCorridor, liquid reading)` off the tail of the
/// batch, with `liquid` read alongside it, or `None` when either free balance
/// failed. The liquid reading is `None` on its own when one of its views
/// failed. Never an error: modules wait on a missing reading, and quote
/// inventory must not.
fn decode_module_balances(
    tail: &[Option<Bytes>],
    liquid: Option<&Bytes>,
) -> Option<(U256, U256, Option<crate::modules::runtime::LiquidReading>)> {
    let [Some(settlement), Some(corridor), floor] = tail else {
        return None;
    };
    let liquid = match (liquid, floor) {
        (Some(liquid), Some(floor)) => Some(crate::modules::runtime::LiquidReading {
            liquid: decode_uint(liquid),
            floor: decode_uint(floor),
        }),
        _ => None,
    };
    Some((decode_uint(settlement), decode_uint(corridor), liquid))
}

/// Reads that only the panel uses, riding the batch the bot sends anyway: the
/// signer's gas balance and its balance of each of `tokens`. Nothing without
/// a snapshot to publish, and nothing on a chain without Multicall3, where
/// each would be a request of its own.
fn snapshot_calls(
    snapshot: Option<&Publisher>,
    reader: Batcher,
    owner: Address,
    tokens: &[Address],
) -> Vec<Call> {
    if snapshot.is_none() || !reader.is_batched() {
        return Vec::new();
    }
    std::iter::once(Call::new(
        CANONICAL_MULTICALL3,
        encode_get_eth_balance(owner),
    ))
    .chain(
        tokens
            .iter()
            .map(|token| Call::new(*token, encode_balance_of(owner))),
    )
    .collect()
}

/// One vault refresh: what to quote, the module balances when asked for, and
/// every read that answered, for the panel.
struct VaultReading {
    inventory: (U256, U256, u64, U256, U256),
    free: Option<(U256, U256, Option<crate::modules::runtime::LiquidReading>)>,
    recorded: Vec<RecordedRead>,
    /// The answers to `also`, in order.
    also: Vec<Option<Bytes>>,
}

/// The quote views, then the module balances when `with_module_balances`,
/// then `also` — in one batch either way.
#[allow(clippy::too_many_arguments)]
async fn read_vault_inventory(
    rpc: &Rpc,
    reader: Batcher,
    permit2: Address,
    vault: Address,
    order_executor: Option<Address>,
    settlement: Address,
    corridor: Address,
    with_module_balances: bool,
    also: Vec<Call>,
) -> anyhow::Result<VaultReading> {
    let quote_calls = vault_inventory_calls(permit2, vault, settlement, corridor);
    let quote_views = quote_calls.len();
    let module_calls = match with_module_balances {
        true => module_balance_calls(vault),
        false => Vec::new(),
    };
    let module_views = module_calls.len();
    let calls = [quote_calls, module_calls, also].concat();
    let results = reader.read(rpc, &calls).await?;
    let (quote, tail) = results.split_at(quote_views.min(results.len()));
    let inventory = decode_vault_inventory(quote, order_executor.is_some())?;
    // The quote views' own `liquidSettlement()`, which decoded above.
    let liquid = quote.get(1).and_then(Option::as_ref);
    let free = with_module_balances
        .then(|| decode_module_balances(&tail[..module_views.min(tail.len())], liquid))
        .flatten();
    Ok(VaultReading {
        inventory,
        free,
        recorded: record(&calls, &results),
        also: tail.get(module_views..).unwrap_or_default().to_vec(),
    })
}

#[cfg(test)]
mod tests {
    mod clamped;
    mod feed_freshness;
    mod off_hours;
    mod price_guard;

    use super::wire::{QuoteExpiredFrame, QuoteResultFrame};
    use super::*;

    /// Turning modules off while a floor lower may still land must not drop
    /// its quote cap: a saved lower starts a settling-only runtime.
    #[tokio::test]
    async fn modules_off_still_cap_quotes_for_a_saved_lower() {
        let cfg = crate::config::Config::from_toml(
            r#"
            chain_id = 8453
            rpc_url = "http://x"
            indexer_url = "http://x"
            permit2 = "0x0000000000000000000000000000000000000000"
            reactor = "0x0000000000000000000000000000000000000000"
            tick_interval_secs = 5
            [feed]
            url = "https://feed"
            staleness_secs = 30
            [[pools]]
            collateral = "0x0000000000000000000000000000000000000001"
            collateral_decimals = 6
            debt = "0x0000000000000000000000000000000000000002"
            debt_decimals = 6
            buy_offset_bps = 200
            buy_order_size_debt = "5000000000"
            ttl_secs = 60
            refresh_threshold_bps = 0
            [vault]
            address = "0x00000000000000000000000000000000000000aa"
        "#,
        )
        .unwrap();
        assert!(!cfg.modules_enabled);
        let dir =
            std::env::temp_dir().join(format!("stitch-modules-off-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(modules_runtime(&cfg, Some(&dir), "http://feed")
            .unwrap()
            .is_none());

        let vault: Address = "0x00000000000000000000000000000000000000aa"
            .parse()
            .unwrap();
        let saved = crate::modules::runtime::PendingFloorRecord {
            version: crate::modules::VERSION,
            target: U256::from(100u64),
            lowers: true,
            chain_id: 8453,
            vault,
            sender: Address::repeat_byte(0xbb),
            nonce: 5,
            signed_tx: None,
        };
        let mut saving = cfg.modules.clone();
        saving.liquidity.enabled = true;
        crate::modules::runtime::Runtime::new(saving, &dir, "http://feed")
            .unwrap()
            .save_pending_floor(Some(saved))
            .unwrap();
        let settling = modules_runtime(&cfg, Some(&dir), "http://feed")
            .unwrap()
            .expect("a settling-only runtime");
        // Nothing runs, so the normalized runtime config is Off throughout.
        let c = &settling.config;
        assert!(crate::modules::Module::ALL.into_iter().all(|m| !c.runs(m)));
        assert!(
            !(c.inventory.enabled
                || c.spreads.enabled
                || c.rebalance.enabled
                || c.liquidity.enabled),
            "nothing but the cap"
        );
        assert_eq!(
            settling.liquidity_quote_cap(u64::MAX - 1),
            Some(U256::from(100u64))
        );
        assert!(settling.saved_pending_floor().is_some());

        // Pointed at another vault, or another chain, the bot refuses to
        // start rather than settle the change against the wrong one.
        for (chain_id, other) in [(8453, Address::repeat_byte(0xcc)), (1, vault)] {
            let mut moved = cfg.clone();
            moved.chain_id = chain_id;
            moved.vault.as_mut().unwrap().address = other.to_string();
            let err = modules_runtime(&moved, Some(&dir), "http://feed")
                .err()
                .expect("refused");
            assert!(err.to_string().contains("may still land"), "{err:#}");
        }
    }
    use crate::config::RfqCapacity;
    use crate::pricing::desk::{DeskInfo, DeskReading, DeskStatus};
    use crate::pricing::quote::Spread;
    use crate::signer::{recover_address, LocalSigner};
    use crate::time::unix_now;
    use alloy_primitives::{address, U256};
    use k256::ecdsa::SigningKey;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    const COLLATERAL: &str = "0x0000000000000000000000000000000000000001";
    const DEBT: &str = "0x0000000000000000000000000000000000000002";

    // --- inventory reads -------------------------------------------------
    //
    // These used to be one `eth_call` per view on a one-second loop. They are
    // one batch now, so what is worth pinning is that the batch is decoded
    // into the same numbers, in the right order, and that a hole in it is
    // never read as a zero — a zero here is "quote nothing", and a wrong zero
    // would take a funded maker off the market.

    fn word(v: u64) -> Option<Bytes> {
        Some(Bytes::from(U256::from(v).to_be_bytes::<32>().to_vec()))
    }

    #[test]
    fn funded_calls_are_a_balance_and_an_allowance_per_token_in_order() {
        let owner = address!("0000000000000000000000000000000000000009");
        let permit2 = address!("000000000000000000000000000000000000000a");
        let tokens = [COLLATERAL.parse().unwrap(), DEBT.parse().unwrap()];
        let calls = funded_calls(owner, permit2, &tokens);
        assert_eq!(calls.len(), 4, "two reads per token, batched");
        assert_eq!(calls[0].target, tokens[0]);
        assert_eq!(calls[1].target, tokens[0]);
        assert_eq!(calls[2].target, tokens[1]);
        assert_eq!(calls[0].data, encode_balance_of(owner));
        assert_eq!(calls[1].data, encode_allowance(owner, permit2));
    }

    #[test]
    fn funded_is_the_lesser_of_balance_and_allowance() {
        let tokens: Vec<Address> = vec![COLLATERAL.parse().unwrap(), DEBT.parse().unwrap()];
        // Token 0: approved for less than it holds. Token 1: the other way.
        let results = vec![word(100), word(40), word(7), word(900)];
        assert_eq!(
            decode_funded(&tokens, &results, &GasReserve::default()),
            vec![
                (tokens[0], Some((U256::from(40u64), U256::from(100u64)))),
                (tokens[1], Some((U256::from(7u64), U256::from(7u64)))),
            ]
        );
    }

    #[test]
    fn one_reverting_token_does_not_cost_the_others_their_reading() {
        let tokens: Vec<Address> = vec![COLLATERAL.parse().unwrap(), DEBT.parse().unwrap()];
        // Token 0's allowance call reverted; token 1 answered in full.
        let results = vec![word(100), None, word(7), word(900)];
        let decoded = decode_funded(&tokens, &results, &GasReserve::default());
        assert_eq!(decoded[0], (tokens[0], None), "keeps its last reading");
        assert_eq!(
            decoded[1],
            (tokens[1], Some((U256::from(7u64), U256::from(7u64))))
        );
    }

    #[test]
    fn a_truncated_batch_reads_as_missing_rather_than_zero() {
        let tokens: Vec<Address> = vec![COLLATERAL.parse().unwrap(), DEBT.parse().unwrap()];
        let decoded = decode_funded(&tokens, &[word(100), word(40)], &GasReserve::default());
        assert_eq!(decoded[1], (tokens[1], None));
    }

    #[test]
    fn the_gas_coin_is_quoted_net_of_the_gas_reserve() {
        const COIN: u64 = 1_000_000_000_000_000_000;
        let celo = crate::chain::gas_reserve::native_erc20(42220).unwrap();
        let usdt: Address = DEBT.parse().unwrap();
        let reserve = GasReserve::for_chain(42220);
        // CELO: 10 held, 5 kept for gas, approved without limit -> 5.
        // USDT: untouched by the reserve.
        let results = vec![word(10 * COIN), word(u64::MAX), word(100), word(u64::MAX)];
        assert_eq!(
            decode_funded(&[celo, usdt], &results, &reserve),
            vec![
                // The reserve nets the FUNDED amount; the raw balance stays.
                (celo, Some((U256::from(5 * COIN), U256::from(10 * COIN)))),
                (usdt, Some((U256::from(100u64), U256::from(100u64)))),
            ]
        );
        // Under the reserve, the gas coin quotes nothing rather than wrapping.
        let drained = decode_funded(&[celo], &[word(2 * COIN), word(u64::MAX)], &reserve);
        assert_eq!(
            drained,
            vec![(celo, Some((U256::ZERO, U256::from(2 * COIN))))]
        );
    }

    fn vault_inventory_results() -> Vec<Option<Bytes>> {
        vec![
            word(1_000),    // quotableSettlement
            word(10),       // liquidSettlement — most of it is staked
            word(2_000),    // quotableCorridor
            word(500),      // maxOrderInputSettlement
            word(600),      // maxOrderInputCorridor
            word(0),        // closeOnly
            word(0),        // paused
            word(4),        // tradingEpoch
            word(u64::MAX), // settlement Permit2 allowance
            word(u64::MAX), // corridor Permit2 allowance
        ]
    }

    /// A vault RPC for the inventory loop. `batched` deploys Multicall3; without
    /// it every view is its own `eth_call`. `module_views` answers
    /// `freeSettlement()`/`freeCorridor()`: `None` reverts inside a batch, and
    /// on the sequential path hangs forever, the way a stuck node would.
    /// Returns the URL plus counters for quote batches, module reads, and every
    /// request.
    async fn vault_rpc(
        batched: bool,
        module_views: Option<(u64, u64)>,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use crate::chain::multicall::{Call3, Result3};
        use alloy_sol_types::SolValue;
        use axum::{routing::post, Json, Router};
        use serde_json::{json, Value};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let quote_reads = Arc::new(AtomicUsize::new(0));
        let module_reads = Arc::new(AtomicUsize::new(0));
        let (quote_count, module_count) = (quote_reads.clone(), module_reads.clone());
        // One answer per calldata, the same tables batched or not.
        let single = move |data: &[u8]| -> Option<Bytes> {
            let quote_views = [
                encode_quotable_settlement(),
                encode_liquid_settlement(),
                encode_quotable_corridor(),
                encode_max_order_input_settlement(),
                encode_max_order_input_corridor(),
                encode_close_only(),
                encode_paused(),
                encode_trading_epoch(),
            ];
            let results = vault_inventory_results();
            if data == encode_settlement_asset() {
                word(2)
            } else if data == encode_corridor_asset() {
                word(1)
            } else if data == encode_max_order_lifetime() {
                word(120)
            } else if let Some(i) = quote_views.iter().position(|v| v.as_slice() == data) {
                results[i].clone()
            } else if data == encode_free_settlement() {
                module_views.and_then(|(s, _)| word(s))
            } else if data == encode_free_corridor() {
                module_views.and_then(|(_, c)| word(c))
            } else if data == encode_min_liquid_settlement() {
                module_views.and_then(|_| word(400))
            } else {
                // The two Permit2 allowances.
                word(u64::MAX)
            }
        };
        let app = Router::new().route(
            "/",
            post(move |Json(req): Json<Value>| {
                let (quote_count, module_count) = (quote_count.clone(), module_count.clone());
                async move {
                    let result = if req["method"] == "eth_getCode" {
                        if batched { "0x01" } else { "0x" }.to_string()
                    } else {
                        let data = alloy_primitives::hex::decode(
                            req["params"][0]["data"].as_str().unwrap(),
                        )
                        .unwrap();
                        if batched {
                            let (calls,) =
                                <(Vec<Call3>,)>::abi_decode_params_validate(&data[4..]).unwrap();
                            // Ten quote views, three module views when
                            // modules run, and the block number the fill
                            // reads ride with.
                            match calls.len() {
                                3 => {}
                                11 | 14 => {
                                    quote_count.fetch_add(1, Ordering::SeqCst);
                                }
                                count => panic!("unexpected inventory batch of {count} calls"),
                            }
                            if calls.len() == 14 {
                                module_count.fetch_add(1, Ordering::SeqCst);
                            }
                            let results: Vec<Result3> = calls
                                .iter()
                                .map(|c| single(c.callData.as_ref()))
                                .map(|value| Result3 {
                                    success: value.is_some(),
                                    returnData: value.unwrap_or_default(),
                                })
                                .collect();
                            alloy_primitives::hex::encode_prefixed((results,).abi_encode_params())
                        } else {
                            if data == encode_trading_epoch() {
                                quote_count.fetch_add(1, Ordering::SeqCst);
                            }
                            if data == encode_free_settlement() {
                                module_count.fetch_add(1, Ordering::SeqCst);
                            }
                            match single(&data) {
                                Some(out) => alloy_primitives::hex::encode_prefixed(out),
                                // Keep module balances unavailable, as for a hung RPC.
                                None => std::future::pending::<String>().await,
                            }
                        }
                    };
                    Json(json!({ "jsonrpc": "2.0", "id": req["id"], "result": result }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, quote_reads, module_reads, server)
    }

    /// An engine with modules on and nothing read yet.
    fn module_engine() -> (Engine, std::path::PathBuf) {
        let mut engine = test_engine();
        let dir = enable_modules(&mut engine, crate::modules::Mode::Shadow, 0, 0);
        engine.inventory = InventoryCache::default();
        *engine.trading_epoch.write().unwrap() = 0;
        *engine.vault_policy.write().unwrap() = None;
        *engine.modules.as_ref().unwrap().balances.write().unwrap() = None;
        (engine, dir)
    }

    fn spawn_inventory_loop(engine: &Engine, url: &str) -> tokio::task::JoinHandle<()> {
        tokio::spawn(inventory_loop(
            Wallet::new(url, engine.signer.clone(), engine.chain_id),
            engine.permit2,
            vec![],
            GasReserve::default(),
            engine.inventory.clone(),
            engine.vault,
            None,
            engine.trading_epoch.clone(),
            engine.vault_policy.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            engine.modules.clone(),
            None,
            engine.fills.clone(),
        ))
    }

    fn assert_quote_inventory_fresh(engine: &Engine) {
        let now = unix_now();
        let inventory = engine.inventory.view(now);
        assert_eq!(
            inventory.funded(DEBT.parse().unwrap()),
            Some(U256::from(10))
        );
        assert_eq!(
            inventory.funded(COLLATERAL.parse().unwrap()),
            Some(U256::from(2_000))
        );
        assert_eq!(*engine.trading_epoch.read().unwrap(), 4);
        let policy = engine.vault_policy.read().unwrap().unwrap();
        assert_eq!(policy.max_input_settlement, U256::from(500));
        assert_eq!(policy.max_input_corridor, U256::from(600));
    }

    /// A wallet bot publishes what it read for the panel, gas included, and
    /// the panel's extra reads ride the same batch: no request of their own.
    #[tokio::test]
    async fn the_inventory_batch_publishes_its_reads_for_the_panel() {
        use crate::chain::mock_node::{mock_rpc, MockChain};
        use std::sync::atomic::Ordering;
        let node = mock_rpc(
            MockChain::default()
                .balance(COLLATERAL, 5_000)
                .balance(DEBT, 7_000)
                .native(42)
                .with_multicall3(),
        )
        .await;
        let engine = test_engine();
        let dir =
            std::env::temp_dir().join(format!("stitch-rfq-snapshot-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let tokens: Vec<Address> = vec![COLLATERAL.parse().unwrap(), DEBT.parse().unwrap()];
        let refresh = tokio::spawn(inventory_loop(
            Wallet::new(&node.url, engine.signer.clone(), engine.chain_id),
            engine.permit2,
            tokens.clone(),
            GasReserve::default(),
            engine.inventory.clone(),
            None,
            None,
            engine.trading_epoch.clone(),
            engine.vault_policy.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            None,
            Some(Publisher::spawn(&dir, engine.chain_id)),
            engine.fills.clone(),
        ));
        let owner = engine.signer.address();
        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(s) = crate::chain::snapshot::load(&dir) {
                    return s;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("snapshot published");
        refresh.abort();
        let _ = refresh.await;
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(snapshot.is_fresh(engine.chain_id, unix_now(), 5));
        assert_eq!(
            snapshot
                .lookup(tokens[1], &encode_balance_of(owner))
                .map(|b| decode_uint(&b)),
            Some(U256::from(7_000))
        );
        assert!(snapshot
            .lookup(tokens[0], &encode_allowance(owner, engine.permit2))
            .is_some());
        assert_eq!(
            snapshot
                .lookup(CANONICAL_MULTICALL3, &encode_get_eth_balance(owner))
                .map(|b| decode_uint(&b)),
            Some(U256::from(42))
        );
        // The Multicall3 probe and one batch: the panel's reads cost nothing.
        assert_eq!(node.hits.load(Ordering::SeqCst), 2);
    }

    /// A selected quote that fills lets its inventory go on the next balance
    /// read rather than at its deadline: that batch shows the order's Permit2
    /// nonce spent at the same block as the balances that already hold the
    /// trade. A quote still open keeps its claim.
    #[tokio::test]
    async fn a_filled_quote_releases_its_inventory_on_the_next_balance_read() {
        use crate::chain::mock_node::{mock_rpc, MockChain};
        let filled = rfq_nonce(1_754_388_000_000, 0);
        let open = rfq_nonce(1_754_388_000_001, 0);
        let bit = |n: U256| (n & U256::from(0xffu8)).to::<usize>();
        // The mock answers one bitmap for every word, so the two must sit on
        // different bits for "open" to read as unspent.
        assert_ne!(bit(filled), bit(open));
        let node = mock_rpc(
            MockChain::default()
                .balance(COLLATERAL, 5_000)
                .balance(DEBT, 7_000)
                .with_multicall3()
                .at_block(100)
                .view(
                    "0x000000000022D473030F116dDEE9F6B43aC78BA3",
                    "nonceBitmap(address,uint256)",
                    U256::from(1u8) << bit(filled),
                ),
        )
        .await;
        let mut engine = test_engine();
        let deadline = unix_now() + 60;
        for (id, nonce) in [("rfq_filled", filled), ("rfq_open", open)] {
            engine.reservations.reserve_order(
                id,
                "cngn-usdc",
                true,
                U256::from(400u64),
                deadline,
                DEBT,
                nonce,
            );
            engine.reservations.mark_exposed(id);
        }
        engine.publish_fill_watch(unix_now());
        let refresh = tokio::spawn(inventory_loop(
            Wallet::new(&node.url, engine.signer.clone(), engine.chain_id),
            engine.permit2,
            vec![COLLATERAL.parse().unwrap(), DEBT.parse().unwrap()],
            GasReserve::default(),
            engine.inventory.clone(),
            None,
            None,
            engine.trading_epoch.clone(),
            engine.vault_policy.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            None,
            None,
            engine.fills.clone(),
        ));
        let released = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                engine.release_fills(unix_now());
                if engine.reservations.reserved("cngn-usdc", true, unix_now()) == U256::from(400u64)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        refresh.abort();
        let _ = refresh.await;
        assert!(
            released.is_ok(),
            "the filled quote still holds its inventory"
        );
        // The balances that show the trade were published before the release.
        assert!(engine
            .inventory
            .view(unix_now())
            .funded(DEBT.parse().unwrap())
            .is_some());
        assert_eq!(
            engine.fills.watched(),
            vec![open],
            "only the open quote is still watched"
        );
    }

    /// Without a block number the batch can't be ordered against the
    /// balances, so nothing is released and claims hold to their deadline.
    #[tokio::test]
    async fn a_batch_without_a_block_number_releases_nothing() {
        use crate::chain::mock_node::{mock_rpc, MockChain};
        let filled = rfq_nonce(1_754_388_000_000, 0);
        let node = mock_rpc(
            MockChain::default()
                .balance(DEBT, 7_000)
                .with_multicall3()
                .view(
                    "0x000000000022D473030F116dDEE9F6B43aC78BA3",
                    "nonceBitmap(address,uint256)",
                    U256::MAX,
                ),
        )
        .await;
        let mut engine = test_engine();
        engine.reservations.reserve_order(
            "rfq_filled",
            "cngn-usdc",
            true,
            U256::from(400u64),
            unix_now() + 60,
            DEBT,
            filled,
        );
        engine.reservations.mark_exposed("rfq_filled");
        engine.publish_fill_watch(unix_now());
        let refresh = tokio::spawn(inventory_loop(
            Wallet::new(&node.url, engine.signer.clone(), engine.chain_id),
            engine.permit2,
            vec![DEBT.parse().unwrap()],
            GasReserve::default(),
            engine.inventory.clone(),
            None,
            None,
            engine.trading_epoch.clone(),
            engine.vault_policy.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            None,
            None,
            engine.fills.clone(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while engine
                .inventory
                .view(unix_now())
                .funded(DEBT.parse().unwrap())
                .is_none()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("balances published");
        refresh.abort();
        let _ = refresh.await;
        engine.release_fills(unix_now());
        assert_eq!(
            engine.reservations.reserved("cngn-usdc", true, unix_now()),
            U256::from(400u64)
        );
    }

    #[tokio::test]
    async fn module_balances_ride_the_quote_inventory_batch() {
        use std::sync::atomic::Ordering;
        let (url, quote_reads, module_reads, server) = vault_rpc(true, Some((700, 800))).await;
        let (engine, dir) = module_engine();
        let refresh = spawn_inventory_loop(&engine, &url);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        refresh.abort();
        let _ = refresh.await;
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();

        assert_quote_inventory_fresh(&engine);
        let balances = engine
            .modules
            .as_ref()
            .unwrap()
            .balances
            .read()
            .unwrap()
            .expect("module balances published from the inventory batch");
        assert_eq!(balances.settlement, U256::from(700));
        assert_eq!(balances.corridor, U256::from(800));
        assert_eq!(
            balances.liquid,
            Some(crate::modules::runtime::LiquidReading {
                // `liquidSettlement()` is also a quote view; the mock answers 10.
                liquid: U256::from(10),
                floor: U256::from(400),
            })
        );
        // No separate module batch: `vault_rpc` panics on any batch size
        // other than assets (3) and inventory (10, or 14 with module views).
        assert_eq!(
            quote_reads.load(Ordering::SeqCst),
            module_reads.load(Ordering::SeqCst),
            "every inventory batch carries the module views"
        );
    }

    #[tokio::test]
    async fn a_reverting_module_view_does_not_take_quote_inventory_dark() {
        let (url, _, _, server) = vault_rpc(true, None).await;
        let (engine, dir) = module_engine();
        let refresh = spawn_inventory_loop(&engine, &url);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        refresh.abort();
        let _ = refresh.await;
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();

        assert_quote_inventory_fresh(&engine);
        assert!(engine
            .modules
            .as_ref()
            .unwrap()
            .balances
            .read()
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn without_multicall3_a_hung_module_read_does_not_block_quote_inventory() {
        use std::sync::atomic::Ordering;
        let (url, quote_reads, module_reads, server) = vault_rpc(false, None).await;
        let (engine, dir) = module_engine();
        let refresh = spawn_inventory_loop(&engine, &url);
        // Keep the module RPC hung for longer than quote inventory's TTL.
        // At least two further ordinary refreshes must complete during that time.
        tokio::time::sleep(std::time::Duration::from_secs(INVENTORY_TTL_SECS + 2)).await;
        refresh.abort();
        let _ = refresh.await;
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();

        assert!(quote_reads.load(Ordering::SeqCst) >= 3);
        assert_eq!(
            module_reads.load(Ordering::SeqCst),
            1,
            "the separate module loop reached its read once, and never overlapped"
        );
        assert_quote_inventory_fresh(&engine);
        assert!(engine
            .modules
            .as_ref()
            .unwrap()
            .balances
            .read()
            .unwrap()
            .is_none());
        assert!(
            engine
                .inventory
                .view(unix_now() + INVENTORY_TTL_SECS + 1)
                .funded(DEBT.parse().unwrap())
                .is_none(),
            "a hung module read must not extend quote inventory freshness"
        );
    }

    #[test]
    fn the_vault_batch_decodes_in_view_order() {
        let (settlement, corridor, epoch, max_s, max_c) =
            decode_vault_inventory(&vault_inventory_results(), true).unwrap();
        assert_eq!(
            settlement,
            U256::from(1_000u64),
            "executor-routed quotes the staked position"
        );
        assert_eq!(corridor, U256::from(2_000u64));
        assert_eq!(epoch, 4);
        assert_eq!(max_s, U256::from(500u64));
        assert_eq!(max_c, U256::from(600u64));

        // Without an executor the fill cannot recall from the adapter, so only
        // the idle balance is quotable.
        let (settlement, _, _, _, _) =
            decode_vault_inventory(&vault_inventory_results(), false).unwrap();
        assert_eq!(settlement, U256::from(10u64));
    }

    #[test]
    fn a_paused_vault_quotes_nothing_and_close_only_quotes_one_side() {
        let mut paused = vault_inventory_results();
        paused[6] = word(1);
        let (settlement, corridor, ..) = decode_vault_inventory(&paused, true).unwrap();
        assert_eq!((settlement, corridor), (U256::ZERO, U256::ZERO));

        let mut close_only = vault_inventory_results();
        close_only[5] = word(1);
        let (settlement, corridor, ..) = decode_vault_inventory(&close_only, true).unwrap();
        assert_eq!(settlement, U256::ZERO);
        assert_eq!(corridor, U256::from(2_000u64));
    }

    #[test]
    fn a_vault_publishes_no_more_than_it_has_approved_to_permit2() {
        let mut results = vault_inventory_results();
        results[8] = word(25); // settlement approved for 25 of its 1000
        let (settlement, corridor, ..) = decode_vault_inventory(&results, true).unwrap();
        assert_eq!(settlement, U256::from(25u64));
        assert_eq!(corridor, U256::from(2_000u64));
    }

    /// Quoting without `paused` is quoting through a stop, so a partial batch
    /// fails the whole refresh and the TTL takes the vault dark.
    #[test]
    fn a_missing_vault_view_fails_the_refresh() {
        for i in 0..10 {
            let mut results = vault_inventory_results();
            results[i] = None;
            assert!(
                decode_vault_inventory(&results, true).is_err(),
                "view #{i} missing must not decode"
            );
        }
        assert!(decode_vault_inventory(&[], true).is_err());
    }

    #[test]
    fn vault_assets_refuse_an_unset_pair_or_a_zero_lifetime() {
        let settlement = address!("0000000000000000000000000000000000000011");
        let corridor = address!("0000000000000000000000000000000000000012");
        let as_word = |a: Address| Some(Bytes::from(a.into_word().0.to_vec()));

        let ok = vec![as_word(settlement), as_word(corridor), word(300)];
        assert_eq!(
            decode_vault_assets(&ok).unwrap(),
            (settlement, corridor, 300)
        );

        let unset = vec![as_word(Address::ZERO), as_word(corridor), word(300)];
        assert!(decode_vault_assets(&unset).is_err());

        let no_lifetime = vec![as_word(settlement), as_word(corridor), word(0)];
        assert!(decode_vault_assets(&no_lifetime).is_err());

        assert!(decode_vault_assets(&[as_word(settlement)]).is_err());
    }

    fn handover(code: u16) -> anyhow::Error {
        anyhow::Error::new(session::VenueHandover {
            code,
            reason: "test".into(),
        })
    }

    #[test]
    fn only_the_redirect_codes_count_as_a_handover() {
        assert!(session::handover_close(4005), "not-the-engine redirects");
        assert!(session::handover_close(4006), "draining redirects");
        assert!(session::handover_close(4007), "stale seats redirect");
        // Everything in 4000-4004 is the maker's problem, not the task's:
        // reconnecting instantly would hammer the venue with a credential it
        // has already rejected.
        for code in [0u16, 1006, 4000, 4001, 4002, 4003, 4004] {
            assert!(
                !session::handover_close(code),
                "{code} must not open the fast lane"
            );
        }
    }

    #[test]
    fn is_handover_sees_through_added_context() {
        let wrapped = handover(4006).context("connecting to venue");
        assert!(session::is_handover(&wrapped));
        assert!(!session::is_handover(&anyhow::anyhow!(
            "503 Service Unavailable"
        )));
    }

    #[test]
    fn a_supersede_close_is_classified_as_one() {
        let err = session::close_error(&Some(CloseFrame {
            code: 4001u16.into(),
            reason: "superseded".into(),
        }));
        assert!(session::is_superseded(&err));
        // And not as a handover: reconnecting instantly against a venue that
        // keeps handing our identity to someone else is the flap loop.
        assert!(!session::is_handover(&err));
        assert!(session::is_superseded(&err.context("reading venue frame")));

        let unauthorized = session::close_error(&Some(CloseFrame {
            code: 4000u16.into(),
            reason: "unauthorized".into(),
        }));
        assert!(!session::is_superseded(&unauthorized));
    }

    fn superseded() -> anyhow::Error {
        session::close_error(&Some(CloseFrame {
            code: 4001u16.into(),
            reason: "superseded".into(),
        }))
    }

    const SHORT: std::time::Duration = std::time::Duration::from_secs(1);
    const LONG: std::time::Duration = std::time::Duration::from_secs(3_600);

    #[test]
    fn the_flap_streak_only_counts_sessions_that_never_got_going() {
        // The flap: accepted, superseded a second later, over and over.
        let mut streak = 0;
        for expected in 1..=4 {
            streak = next_supersede_streak(streak, SHORT, &superseded());
            assert_eq!(streak, expected);
        }
        assert!(streak >= SUPERSEDE_ALERT_THRESHOLD, "the alert fires");
    }

    #[test]
    fn a_standby_takeover_after_a_real_session_is_not_a_flap() {
        // Three isolated failovers over days, each after a session that served
        // for an hour. Counting those hit the duplicate-process alert with
        // nothing wrong — the streak has to reset when a session actually ran.
        let mut streak = 0;
        for _ in 0..3 {
            streak = next_supersede_streak(streak, LONG, &superseded());
            assert_eq!(streak, 0);
            assert!(streak < SUPERSEDE_ALERT_THRESHOLD);
        }
    }

    #[test]
    fn a_healthy_session_clears_a_streak_in_progress() {
        let mut streak = next_supersede_streak(0, SHORT, &superseded());
        streak = next_supersede_streak(streak, SHORT, &superseded());
        assert_eq!(streak, 2);
        streak = next_supersede_streak(streak, LONG, &superseded());
        assert_eq!(streak, 0, "the duplicate went away; start over");
    }

    #[test]
    fn any_other_ending_clears_the_streak() {
        let mut streak = next_supersede_streak(0, SHORT, &superseded());
        assert_eq!(streak, 1);
        streak = next_supersede_streak(streak, SHORT, &handover(4006));
        assert_eq!(streak, 0, "a deploy handover is not a duplicate identity");
        streak = next_supersede_streak(1, SHORT, &anyhow::anyhow!("503"));
        assert_eq!(streak, 0, "nor is a dead socket");
    }

    #[test]
    fn a_failed_handshake_breaks_the_streak_too() {
        // The reconnect driver runs its Err path through the same transition,
        // with a zero duration because nothing served. Two short supersedes, a
        // handshake failure, then one more supersede must not read as three in
        // a row.
        let mut streak = next_supersede_streak(0, SHORT, &superseded());
        streak = next_supersede_streak(streak, SHORT, &superseded());
        assert_eq!(streak, 2);
        streak = next_supersede_streak(
            streak,
            std::time::Duration::ZERO,
            &anyhow::anyhow!("connecting to venue: 503"),
        );
        assert_eq!(streak, 0);
        streak = next_supersede_streak(streak, SHORT, &superseded());
        assert_eq!(streak, 1, "the alert stays quiet");
        assert!(streak < SUPERSEDE_ALERT_THRESHOLD);
    }

    #[test]
    fn being_superseded_during_a_handshake_still_counts() {
        // Taken over before acceptance is the same duplicate-identity story, so
        // the zero duration must not exempt it.
        let streak = next_supersede_streak(2, std::time::Duration::ZERO, &superseded());
        assert_eq!(streak, 3);
    }

    #[test]
    fn only_a_session_that_lasted_clears_the_backoff() {
        // The flap loop: accepted, superseded ~1s later, over and over. Health
        // has to mean "it ran", or the backoff never grows and the bot retries
        // at 1 Hz forever.
        assert!(!is_healthy_session(std::time::Duration::from_millis(900)));
        assert!(!is_healthy_session(
            HEALTHY_SESSION - std::time::Duration::from_millis(1)
        ));
        assert!(is_healthy_session(HEALTHY_SESSION));
        assert!(is_healthy_session(std::time::Duration::from_secs(3_600)));
    }

    #[test]
    fn an_unreset_backoff_walks_a_supersede_loop_out_to_the_ceiling() {
        // Same shape as the reconnect driver when every session dies instantly:
        // note(err) with no reset in between.
        let mut b = Backoff::default();
        let mut delays = Vec::new();
        for _ in 0..7 {
            b.note(&anyhow::anyhow!(
                "venue closed the session: 4001 superseded"
            ));
            delays.push(b.next_delay_with(0.0).as_secs());
        }
        assert_eq!(delays, vec![1, 2, 4, 8, 16, 30, 30]);
    }

    const MS: fn(u64) -> std::time::Duration = std::time::Duration::from_millis;
    const SECS: fn(u64) -> std::time::Duration = std::time::Duration::from_secs;

    fn rate_limited(retry_after: Option<u64>) -> anyhow::Error {
        anyhow::Error::new(session::VenueRateLimited {
            retry_after: retry_after.map(SECS),
        })
        .context("connecting to venue")
    }

    #[test]
    fn a_handover_retries_quickly_while_a_failure_backs_off() {
        let mut b = Backoff::default();

        // A deploy handover: barely any sleeping. The warm replacement is
        // already accepting sockets.
        b.note(&handover(4006));
        assert_eq!(b.next_delay_with(0.0), MS(250));
        b.note(&handover(4005));
        assert_eq!(b.next_delay_with(0.0), MS(500));

        // A real outage goes back to exponential, and the handover retries it
        // just made must not have eaten the budget.
        b.note(&anyhow::anyhow!("503"));
        assert_eq!(b.next_delay_with(0.0), SECS(1));
        b.note(&anyhow::anyhow!("503"));
        assert_eq!(b.next_delay_with(0.0), SECS(2));
    }

    #[test]
    fn the_fast_lane_spreads_out_and_is_finite() {
        let mut b = Backoff::default();
        let mut delays = Vec::new();
        for _ in 0..HANDOVER_FAST_RETRIES {
            b.note(&handover(4005));
            delays.push(b.next_delay_with(0.0));
        }
        assert_eq!(
            &delays[..5],
            &[MS(250), MS(500), MS(1_000), MS(2_000), MS(2_000)]
        );
        assert!(delays.iter().all(|d| *d <= MS(HANDOVER_RETRY_MAX_MS)));
        // About half a minute of a replacement that isn't the engine yet.
        let covered: std::time::Duration = delays.iter().sum();
        assert!(covered >= SECS(30), "fast lane only covers {covered:?}");

        // A venue refusing every socket must not be spun on forever.
        b.note(&handover(4005));
        assert_eq!(b.next_delay_with(0.0), SECS(1));
    }

    #[test]
    fn a_session_that_ran_clears_both_lanes() {
        let mut b = Backoff::default();
        b.note(&anyhow::anyhow!("503"));
        let _ = b.next_delay_with(0.0);
        let _ = b.next_delay_with(0.0);
        b.reset();
        assert_eq!(b.next_delay_with(0.0), SECS(1));
    }

    #[test]
    fn jitter_only_ever_shortens_a_backoff_and_by_at_most_half() {
        for jitter in [0.0, 0.25, 0.5, 0.999] {
            let mut b = Backoff::default();
            b.note(&anyhow::anyhow!("503"));
            let _ = b.next_delay_with(0.0); // 1s
            b.note(&anyhow::anyhow!("503"));
            let _ = b.next_delay_with(0.0); // 2s
            b.note(&anyhow::anyhow!("503"));
            let delay = b.next_delay_with(jitter); // 4s, jittered
            assert!(delay > SECS(2) && delay <= SECS(4), "{jitter}: {delay:?}");

            let mut fast = Backoff::default();
            fast.note(&handover(4005));
            let delay = fast.next_delay_with(jitter);
            assert!(delay > MS(125) && delay <= MS(250), "{jitter}: {delay:?}");
        }
        // Two bots that failed together with different draws come back apart.
        let (mut a, mut b) = (Backoff::default(), Backoff::default());
        a.note(&handover(4005));
        b.note(&handover(4005));
        assert_ne!(a.next_delay_with(0.1), b.next_delay_with(0.9));
    }

    #[test]
    fn a_429_waits_out_the_venues_retry_after() {
        // The log this came from: 429s at 2s, 4s, 8s, 16s into a 60s window,
        // every one of them refused again.
        let mut b = Backoff::default();
        b.note(&rate_limited(Some(53)));
        let delay = b.next_delay_with(0.0);
        assert_eq!(delay, SECS(53));
        let jittered = {
            let mut b = Backoff::default();
            b.note(&rate_limited(Some(53)));
            b.next_delay_with(0.999)
        };
        assert!(jittered >= SECS(53) && jittered < SECS(67), "{jittered:?}");

        // The floor is used once; the next failure is back on the schedule,
        // which kept advancing underneath it.
        b.note(&anyhow::anyhow!("503"));
        assert_eq!(b.next_delay_with(0.0), SECS(2));
    }

    #[test]
    fn a_429_never_shortens_the_backoff_and_a_huge_retry_after_is_capped() {
        let mut b = Backoff::default();
        for _ in 0..6 {
            b.note(&anyhow::anyhow!("503"));
            let _ = b.next_delay_with(0.0);
        }
        b.note(&rate_limited(Some(1)));
        assert_eq!(b.next_delay_with(0.0), SECS(30));

        let mut b = Backoff::default();
        b.note(&rate_limited(Some(86_400)));
        assert_eq!(b.next_delay_with(0.0), RETRY_AFTER_MAX);

        // No usable header: plain backoff.
        let mut b = Backoff::default();
        b.note(&rate_limited(None));
        assert_eq!(b.next_delay_with(0.0), SECS(1));
    }

    fn handshake_timeout(stage: session::HandshakeStage) -> anyhow::Error {
        anyhow::Error::new(session::HandshakeTimeout {
            stage,
            elapsed: SECS(29),
            budget: SECS(29),
        })
    }

    #[test]
    fn a_signer_that_missed_the_challenge_waits_out_a_challenge_lifetime() {
        // Each retry is another signing request at the custodian, so the
        // first retry waits at least one challenge lifetime.
        let mut b = Backoff::default();
        b.note(&handshake_timeout(session::HandshakeStage::Signature));
        assert_eq!(b.next_delay_with(0.0), SLOW_SIGNER_RETRY_FLOOR);

        // Slow network steps are not the signer's fault: normal schedule.
        for stage in [
            session::HandshakeStage::Connect,
            session::HandshakeStage::Challenge,
            session::HandshakeStage::Acceptance,
        ] {
            let mut b = Backoff::default();
            b.note(&handshake_timeout(stage));
            assert_eq!(b.next_delay_with(0.0), SECS(1), "{stage:?}");
        }
    }

    /// A signer that takes longer than any reply budget, for pinning the
    /// timeout. Stands in for an MPC backend whose policy path needs a human,
    /// or whose provider is simply slow.
    struct SlowSigner {
        address: Address,
    }

    #[async_trait::async_trait]
    impl crate::signer::Signer for SlowSigner {
        async fn sign_digest(&self, _digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            unreachable!("the reply budget must cut this off long before it returns")
        }

        fn address(&self) -> Address {
            self.address
        }
    }

    struct TypedOnlySigner {
        address: Address,
    }

    struct FailingQuoteSigner;

    #[async_trait::async_trait]
    impl crate::signer::Signer for FailingQuoteSigner {
        async fn sign_digest(&self, _digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            anyhow::bail!("synthetic signing failure")
        }

        fn address(&self) -> Address {
            Address::repeat_byte(1)
        }
    }

    #[tokio::test]
    async fn a_failed_signature_never_creates_a_claim() {
        let mut engine = test_engine();
        engine.signer = Arc::new(FailingQuoteSigner);
        assert!(matches!(
            engine
                .respond(exact_input_request("failed"), &fresh_prices())
                .await,
            MakerFrame::QuoteReject(_)
        ));
        assert!(engine.reservations.is_empty());
    }

    #[tokio::test]
    async fn never_exposed_losers_release_once_and_restore_capacity() {
        for result in ["no_quote", "invalid", "late", "lost_price"] {
            let mut engine = test_engine();
            let prices = fresh_prices();
            assert!(matches!(
                engine.respond(exact_input_request("loser"), &prices).await,
                MakerFrame::QuoteResponse(_)
            ));
            for _ in 0..2 {
                engine
                    .dispatch(
                        VenueFrame::QuoteResult(QuoteResultFrame {
                            rfq_id: "loser".into(),
                            result: result.into(),
                        }),
                        &prices,
                    )
                    .await;
            }
            assert!(engine.reservations.is_empty());
            let MakerFrame::QuoteResponse(next) =
                engine.respond(exact_input_request("next"), &prices).await
            else {
                panic!("losing quote should free inventory");
            };
            assert_eq!(next.buy_amount, "979902009");
        }
    }

    #[async_trait::async_trait]
    impl crate::signer::Signer for TypedOnlySigner {
        async fn sign_digest(&self, _digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            unreachable!("a typed-only signer must be rejected before transaction signing")
        }

        fn address(&self) -> Address {
            self.address
        }

        fn can_sign_transactions(&self) -> bool {
            false
        }
    }

    /// A signature that misses `replyBy` is worthless — the venue has stopped
    /// listening — but signing it anyway costs twice over: the reservation
    /// below pins inventory for the whole TTL against a quote nobody will take,
    /// and because `run_connected` awaits `dispatch` inline, the socket stalls
    /// for every other RFQ and level update while we wait.
    #[tokio::test]
    async fn a_signature_that_misses_the_reply_budget_rejects_and_reserves_nothing() {
        let mut engine = test_engine();
        let address = engine.signer.address();
        engine.signer = Arc::new(SlowSigner { address });
        let prices = fresh_prices();

        let mut req = exact_input_request("rfq_slow");
        // A realistic budget: the venue's pilot default.
        req.reply_by = format_iso_ms(unix_now_ms() + 750);

        let started = std::time::Instant::now();
        let MakerFrame::QuoteReject(rej) = engine.respond(req, &prices).await else {
            panic!("a signature that can't arrive in time must not become a quote");
        };
        assert_eq!(rej.reason, RejectReason::Busy);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the wait must be bounded by the reply budget, not the signer's own timeout \
             (took {:?})",
            started.elapsed()
        );
        assert!(
            engine.reservations.is_empty(),
            "a quote that was never sent must not pin inventory"
        );
    }

    fn test_engine() -> Engine {
        let key = SigningKey::from_slice(
            &alloy_primitives::hex::decode(
                "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d",
            )
            .unwrap(),
        )
        .unwrap();
        Engine {
            recall: None,
            books: vec![CorridorBook {
                clamped_extra_bps: crate::pricing::clamped::DEFAULT_EXTRA_BPS,
                slug: "cngn-usdc".into(),
                collateral: COLLATERAL.parse().unwrap(),
                debt: DEBT.parse().unwrap(),
                collateral_decimals: 6,
                debt_decimals: 6,
                buy_spread: Some(Spread::Bps(200.0)),
                sell_spread: Some(Spread::Bps(200.0)),
                buy_capacity_debt: Some(RfqCapacity::Exact(U256::from(1_500_000_000u64))),
                sell_capacity_collateral: Some(RfqCapacity::Exact(U256::from(1_500_000_000u64))),
                feed_url: "http://feed".into(),
                staleness_secs: 240,
                curve: None,
                feed_sides: false,
                off_hours: None,
                issuer_spread: None,
            }],
            configured: Vec::new(),
            allowed_takers: None,
            reservations: Reservations::new(),
            inventory: {
                let cache = InventoryCache::default();
                let now = unix_now();
                let ten_k = U256::from(10_000_000_000u64);
                cache.set(DEBT.parse().unwrap(), ten_k, ten_k, now);
                cache.set(COLLATERAL.parse().unwrap(), ten_k, ten_k, now);
                cache
            },
            counter: 0,
            chain_id: 8453,
            permit2: "0x000000000022D473030F116dDEE9F6B43aC78BA3"
                .parse()
                .unwrap(),
            reactor: "0x00000000000000000000000000000000000000e1"
                .parse()
                .unwrap(),
            validation_contract: "0x00000000000000000000000000000000000000f1"
                .parse()
                .unwrap(),
            signer: Arc::new(LocalSigner::new(key)),
            vault: None,
            vault_order_executor: None,
            trading_epoch: Arc::new(RwLock::new(0)),
            vault_policy: Arc::new(RwLock::new(None)),
            nonce_salt: 7,
            rpc: Rpc::new("http://127.0.0.1:1"),
            rpc_endpoints: "http://127.0.0.1:1".into(),
            gas_caps: GasCaps::for_chain(8453),
            closing: Arc::new(Mutex::new(HashMap::new())),
            modules: None,
            unwind: None,
            pending_rebalance: None,
            price_guard: crate::config::PriceGuardConfig::default(),
            venue_fee_bps: 0,
            published_levels: HashMap::new(),
            level_slack_bps: HashMap::new(),
            fills: fills::FillWatch::default(),
            desks: desk::Desks::default(),
        }
    }

    fn close_redeem_request(vault: &str, chain_id: u64) -> VenueFrame {
        VenueFrame::CloseRedeemRequest(CloseRedeemRequestFrame {
            request_id: "cls_1".into(),
            chain_id,
            vault: vault.into(),
            epoch_id: "3".into(),
            reply_by: "2026-08-05T10:00:04.000Z".into(),
        })
    }

    /// A bot without a vault, or asked about another vault or chain, refuses
    /// before it touches the chain or its key — the close spends a nonce and
    /// kills every order signed under the trading epoch.
    #[tokio::test]
    async fn refuses_to_close_for_a_vault_it_does_not_sign_for() {
        let vault = "0x2222222222222222222222222222222222222222";
        let mut engine = test_engine();
        let reply = engine
            .dispatch(close_redeem_request(vault, 8453), &PriceCache::default())
            .await;
        let Some(MakerFrame::CloseRedeemReject(rej)) = reply else {
            panic!("expected a reject for a bot with no vault");
        };
        assert_eq!(rej.reason, CloseRedeemRejectReason::WrongVault);

        engine.vault = Some(vault.parse().unwrap());
        let other = "0x3333333333333333333333333333333333333333";
        let reply = engine
            .dispatch(close_redeem_request(other, 8453), &PriceCache::default())
            .await;
        let Some(MakerFrame::CloseRedeemReject(rej)) = reply else {
            panic!("expected a reject for another vault");
        };
        assert_eq!(rej.reason, CloseRedeemRejectReason::WrongVault);

        let reply = engine
            .dispatch(close_redeem_request(vault, 1), &PriceCache::default())
            .await;
        let Some(MakerFrame::CloseRedeemReject(rej)) = reply else {
            panic!("expected a reject for another chain");
        };
        assert_eq!(rej.reason, CloseRedeemRejectReason::WrongVault);
    }

    /// A replyBy already in the past is not worth an RPC: the venue has
    /// stopped listening, and it asks again next tick.
    #[tokio::test]
    async fn refuses_a_close_it_cannot_answer_in_time() {
        let vault = "0x2222222222222222222222222222222222222222";
        let mut engine = test_engine();
        engine.vault = Some(vault.parse().unwrap());
        let VenueFrame::CloseRedeemRequest(mut req) = close_redeem_request(vault, 8453) else {
            unreachable!()
        };
        req.reply_by = "2020-01-01T00:00:00.000Z".into();
        let reply = engine
            .dispatch(VenueFrame::CloseRedeemRequest(req), &PriceCache::default())
            .await;
        let Some(MakerFrame::CloseRedeemReject(rej)) = reply else {
            panic!("expected a reject for an expired budget");
        };
        assert_eq!(rej.reason, CloseRedeemRejectReason::Busy);
    }

    #[tokio::test]
    async fn refuses_a_close_when_the_signer_cannot_broadcast_transactions() {
        let vault = "0x2222222222222222222222222222222222222222";
        let mut engine = test_engine();
        engine.vault = Some(vault.parse().unwrap());
        engine.signer = Arc::new(TypedOnlySigner {
            address: engine.signer.address(),
        });

        let reply = engine
            .dispatch(close_redeem_request(vault, 8453), &PriceCache::default())
            .await;
        let Some(MakerFrame::CloseRedeemReject(rej)) = reply else {
            panic!("expected a reject for a signer that cannot send transactions");
        };
        assert_eq!(rej.reason, CloseRedeemRejectReason::Busy);
    }

    #[test]
    fn each_close_rpc_gets_only_the_reply_budget_that_remains() {
        assert_eq!(
            remaining_reply_budget(1_500, 1_250),
            Some(std::time::Duration::from_millis(250))
        );
        assert_eq!(remaining_reply_budget(1_500, 1_500), None);
        assert_eq!(remaining_reply_budget(1_500, 1_750), None);
    }

    #[test]
    fn inventory_refresh_cannot_relight_quotes_while_a_close_is_in_flight() {
        let policy = VaultQuotePolicy {
            settlement: DEBT.parse().unwrap(),
            corridor: COLLATERAL.parse().unwrap(),
            max_input_settlement: U256::MAX,
            max_input_corridor: U256::MAX,
            max_lifetime_secs: 60,
        };
        assert!(refreshed_vault_policy(true, policy).is_none());
        let restored = refreshed_vault_policy(false, policy).expect("refresh restores policy");
        assert_eq!(restored.settlement, policy.settlement);
    }

    /// One close per epoch. The venue asks every tick until the chain says
    /// Closed; a second nonce would only buy a revert.
    #[test]
    fn claims_an_epoch_close_once() {
        let engine = test_engine();
        *engine.vault_policy.write().unwrap() = Some(VaultQuotePolicy {
            settlement: DEBT.parse().unwrap(),
            corridor: COLLATERAL.parse().unwrap(),
            max_input_settlement: U256::MAX,
            max_input_corridor: U256::MAX,
            max_lifetime_secs: 60,
        });
        let mut reconnected = test_engine();
        reconnected.closing = engine.closing.clone();

        assert!(engine.claim_close(U256::from(3), 7));
        assert!(engine.vault_policy.read().unwrap().is_none());
        assert!(!reconnected.claim_close(U256::from(3), 7));
        assert!(engine.claim_close(U256::from(4), 7));
    }

    #[test]
    fn an_epoch_bump_reconciles_an_ambiguous_close_claim() {
        let closing = Mutex::new(HashMap::from([(U256::from(3), 7)]));

        assert!(reconcile_close_claims(&closing, 7));
        assert!(!reconcile_close_claims(&closing, 8));
        assert!(closing.lock().unwrap().is_empty());
    }

    fn attest_request(vault: &str, chain_id: u64) -> VenueFrame {
        VenueFrame::AttestRequest(AttestRequestFrame {
            request_id: "att_1".into(),
            chain_id,
            vault: vault.into(),
            epoch_id: "7".into(),
            attestation: wire::NavAttestationWire {
                vault: vault.into(),
                chain_id: chain_id.to_string(),
                epoch_id: "7".into(),
                corridor_asset_price: "1500000000000000000".into(),
                nav: Some("16000000".into()),
                last_settled_nav: "12345".into(),
                free_settlement: "10000000".into(),
                free_corridor: "4000000000000000000".into(),
                valid_after: "1700000000".into(),
                valid_until: "1700003600".into(),
            },
            reply_by: "2026-08-05T10:00:04.000Z".into(),
        })
    }

    /// A bot without a vault, or asked about another vault or chain, refuses
    /// before it touches the chain or its key.
    #[tokio::test]
    async fn refuses_to_cosign_for_a_vault_it_does_not_sign_for() {
        let vault = "0x2222222222222222222222222222222222222222";
        let mut engine = test_engine();
        let reply = engine
            .dispatch(attest_request(vault, 8453), &PriceCache::default())
            .await;
        let Some(MakerFrame::AttestReject(rej)) = reply else {
            panic!("expected a reject: {reply:?}");
        };
        assert_eq!(rej.reason, AttestRejectReason::WrongVault);
        assert_eq!(rej.request_id, "att_1");

        engine.vault = Some(vault.parse().unwrap());
        let reply = engine
            .dispatch(attest_request(vault, 1), &PriceCache::default())
            .await;
        assert!(matches!(
            reply,
            Some(MakerFrame::AttestReject(AttestRejectFrame {
                reason: AttestRejectReason::WrongVault,
                ..
            }))
        ));
        // Right vault, but the venue's replyBy (2026-08-05 in the fixture) is
        // long gone: refused before any read or signing.
        let reply = engine
            .dispatch(attest_request(vault, 8453), &PriceCache::default())
            .await;
        assert!(matches!(
            reply,
            Some(MakerFrame::AttestReject(AttestRejectFrame {
                reason: AttestRejectReason::Busy,
                ..
            }))
        ));
    }

    #[test]
    fn a_shared_debt_token_shares_bid_reservations_across_pools() {
        let mut engine = test_engine();
        let mut sibling = engine.books[0].clone();
        sibling.slug = "wbrl-usdt-celo".into();
        sibling.collateral = "0x0000000000000000000000000000000000000003"
            .parse()
            .unwrap();
        engine.books.push(sibling);
        engine
            .reservations
            .reserve("rfq_cngn", "cngn-usdc", true, U256::from(400u64), 1_000);

        assert_eq!(
            engine.reserved_on(&engine.books[0], true, 0),
            U256::from(400u64)
        );
        assert_eq!(
            engine.reserved_on(&engine.books[1], true, 0),
            U256::from(400u64),
            "a wBRL bid must see the live cNGN USDT claim"
        );
        assert_eq!(engine.reserved_on(&engine.books[0], false, 0), U256::ZERO);
        assert_eq!(
            engine.reserved_on(&engine.books[1], false, 0),
            U256::ZERO,
            "asks pay different collaterals, so they stay separate"
        );
    }

    /// A pool the venue stopped assigning is absent from `books`, so its live
    /// claim used to be invisible to both tagging and the shared-token total.
    /// The configured list keeps its slug in view.
    #[test]
    fn a_configured_but_unassigned_pool_still_owns_its_claim() {
        let mut engine = test_engine();
        // Same USDT debt, so a bid on it competes for the same balance.
        let mut unassigned = engine.books[0].clone();
        unassigned.slug = "cngn-usdt-celo".into();
        unassigned.collateral = "0x0000000000000000000000000000000000000003"
            .parse()
            .unwrap();
        engine.configured.push(unassigned);
        engine.reservations.reserve(
            "rfq_dropped",
            "cngn-usdt-celo",
            true,
            U256::from(400u64),
            1_000,
        );

        assert_eq!(
            engine.reserved_on(&engine.books[0], true, 0),
            U256::from(400u64),
            "the quoting book must see the unassigned pool's live claim"
        );

        // And session start can stamp it, since the label is still known.
        engine.tag_loaded_books();
        assert_eq!(engine.reservations.live_tokenless_count(0), 0);
    }

    /// Nothing names the corridor a claim was signed under — not a live book,
    /// not the config. It spent *something*, so nothing may be sized against a
    /// balance it might have spent.
    #[test]
    fn an_unattributable_claim_takes_every_book_dark() {
        let mut engine = test_engine();
        engine.reservations.reserve(
            "rfq_orphan",
            "venue-slug-nobody-configured",
            true,
            U256::from(400u64),
            1_000,
        );

        // Nothing says which of our tokens it spent, or in what units, so both
        // sides saturate and the book goes dark until it expires.
        assert_eq!(engine.reserved_on(&engine.books[0], true, 0), U256::MAX);
        assert_eq!(engine.reserved_on(&engine.books[0], false, 0), U256::MAX);
    }

    #[test]
    fn a_removed_pool_still_counts_against_the_shared_token() {
        let mut engine = test_engine();
        let mut sibling = engine.books[0].clone();
        sibling.slug = "wbrl-usdt-celo".into();
        sibling.collateral = "0x0000000000000000000000000000000000000003"
            .parse()
            .unwrap();
        engine.books.push(sibling);
        engine.reservations.reserve_paying(
            "rfq_cngn",
            "cngn-usdc",
            true,
            U256::from(400u64),
            1_000,
            Some(DEBT),
        );
        engine.books.remove(0);

        assert_eq!(
            engine.reserved_on(&engine.books[0], true, 0),
            U256::from(400u64),
            "a leftover cNGN USDT signature must still shrink the wBRL bid"
        );
    }

    #[test]
    fn a_tokenless_claim_is_tagged_from_the_live_book_before_removal() {
        let mut engine = test_engine();
        let mut sibling = engine.books[0].clone();
        sibling.slug = "wbrl-usdt-celo".into();
        sibling.collateral = "0x0000000000000000000000000000000000000003"
            .parse()
            .unwrap();
        engine.books.push(sibling);
        engine
            .reservations
            .reserve("rfq_cngn", "cngn-usdc", true, U256::from(400u64), 1_000);
        engine.tag_loaded_books();
        engine.books.remove(0);

        assert_eq!(
            engine.reserved_on(&engine.books[0], true, 0),
            U256::from(400u64),
            "upgrade-era tokenless claims must be stamped before the pool can vanish"
        );
    }

    fn fresh_prices() -> PriceCache {
        let prices = PriceCache::default();
        prices.set(
            "http://feed".into(),
            Quote {
                price: 1.0,
                timestamp: unix_now(),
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
            },
        );
        prices
    }

    fn exact_input_request(rfq_id: &str) -> QuoteRequestFrame {
        let deadline = unix_now_ms() + 120_000;
        QuoteRequestFrame {
            recall: None,
            rfq_id: rfq_id.into(),
            corridor_id: "cngn-usdc".into(),
            chain_id: 8453,
            sell_token: COLLATERAL.into(),
            buy_token: DEBT.into(),
            sell_amount: Some("1000000000".into()),
            buy_amount: None,
            taker: "0x0000000000000000000000000000000000000003".into(),
            reply_by: format_iso_ms(unix_now_ms() + 750),
            quote_ttl_ms: 5_000,
            max_expires_at: format_iso_ms(deadline),
            fee_bps: 1,
        }
    }

    fn allowlist(takers: &[&str]) -> Option<BTreeSet<Address>> {
        Some(takers.iter().map(|t| t.parse().unwrap()).collect())
    }

    #[test]
    fn the_taker_allowlist_passes_listed_takers_and_manual_sales_only() {
        let listed: Address = "0x0000000000000000000000000000000000000003"
            .parse()
            .unwrap();
        let other = Address::repeat_byte(5);
        let list = allowlist(&["0x0000000000000000000000000000000000000003"]);
        assert!(taker_allowed(None, other, false), "no list quotes everyone");
        assert!(taker_allowed(list.as_ref(), listed, false));
        assert!(!taker_allowed(list.as_ref(), other, false));
        assert!(
            taker_allowed(list.as_ref(), other, true),
            "manual sales pass"
        );
    }

    #[tokio::test]
    async fn a_taker_off_the_allowlist_is_rejected_before_the_feed_is_read() {
        let mut engine = test_engine();
        engine.allowed_takers = allowlist(&["0x00000000000000000000000000000000000000ab"]);
        // No price at all: the allowlist answers first, so the reason is the
        // policy one rather than `stale_feed`.
        let reply = engine
            .respond(exact_input_request("rfq_off_list"), &PriceCache::default())
            .await;
        let MakerFrame::QuoteReject(rejected) = reply else {
            panic!("an unlisted taker must not be quoted, got {reply:?}");
        };
        assert_eq!(rejected.reason, RejectReason::TakerNotAllowed);
        assert!(engine.reservations.is_empty());

        // A recall request is still a taker request.
        let mut recall = exact_input_request("rfq_recall_off_list");
        recall.recall = Some(wire::RecallOffer {
            route: "gmx-recall-v1".into(),
            assignment_id: "asg_1".into(),
            executor: "0x00000000000000000000000000000000000000e2".into(),
            created_at: unix_now(),
            accept_by: format_iso_ms(unix_now_ms() + 60_000),
            settle_by: format_iso_ms(unix_now_ms() + 90_000),
            capacity_atoms: "150000".into(),
            max_recall_price: "1".into(),
            revision: 1,
        });
        let reply = engine.respond(recall, &fresh_prices()).await;
        assert!(
            matches!(&reply, MakerFrame::QuoteReject(r) if r.reason == RejectReason::TakerNotAllowed),
            "{reply:?}"
        );
    }

    #[tokio::test]
    async fn a_listed_taker_is_quoted_as_usual() {
        let mut engine = test_engine();
        engine.allowed_takers = allowlist(&[
            "0x00000000000000000000000000000000000000ab",
            "0x0000000000000000000000000000000000000003",
        ]);
        let reply = engine
            .respond(exact_input_request("rfq_on_list"), &fresh_prices())
            .await;
        let MakerFrame::QuoteResponse(quoted) = reply else {
            panic!("a listed taker must be quoted, got {reply:?}");
        };
        let MakerFrame::QuoteResponse(open) = test_engine()
            .respond(exact_input_request("rfq_open"), &fresh_prices())
            .await
        else {
            panic!("an open engine must quote");
        };
        assert_eq!(quoted.buy_amount, open.buy_amount);
        assert!(!engine.reservations.is_empty());
    }

    /// A pool quoting the feed's own sides, both switched on by zero spreads.
    fn feed_sides_engine() -> Engine {
        let mut engine = test_engine();
        engine.books[0].buy_spread = Some(Spread::Bps(0.0));
        engine.books[0].sell_spread = Some(Spread::Bps(0.0));
        engine.books[0].feed_sides = true;
        engine
    }

    fn sided_prices(bid: f64, ask: f64) -> PriceCache {
        let prices = PriceCache::default();
        prices.set(
            "http://feed".into(),
            Quote {
                price: 1.0,
                timestamp: unix_now(),
                degraded: false,
                spread: Default::default(),
                reference: None,
                bid: Some(bid),
                ask: Some(ask),
                session: Default::default(),
                market_at: None,
                market_source: None,
                degraded_reason: Default::default(),
                clamp_gap_bps: None,
            },
        );
        prices
    }

    #[tokio::test]
    async fn a_feed_sides_pool_quotes_the_feeds_bid_end_to_end() {
        // The feed's 0.99 bid at a 1.0 mid is exactly a 100 bps bid, so a
        // plain engine with that spread is the independent answer.
        let MakerFrame::QuoteResponse(sided) = feed_sides_engine()
            .respond(exact_input_request("rfq_sided"), &sided_prices(0.99, 1.01))
            .await
        else {
            panic!("a feed_sides pool with a sided print must quote");
        };
        let mut plain = test_engine();
        plain.books[0].buy_spread = Some(Spread::Bps(100.0));
        let MakerFrame::QuoteResponse(spread) = plain
            .respond(exact_input_request("rfq_plain"), &fresh_prices())
            .await
        else {
            panic!("the plain engine must quote");
        };
        assert_eq!(sided.sell_amount, spread.sell_amount);
        assert_eq!(sided.buy_amount, spread.buy_amount);
    }

    #[tokio::test]
    async fn a_feed_sides_pool_reads_a_print_without_sides_as_stale() {
        let mut engine = feed_sides_engine();
        let reply = engine
            .respond(exact_input_request("rfq_unsided"), &fresh_prices())
            .await;
        let MakerFrame::QuoteReject(rejected) = reply else {
            panic!("no sides, no quote: {reply:?}");
        };
        assert_eq!(rejected.reason, RejectReason::StaleFeed);
        assert!(engine.reservations.is_empty());
        // The levels go through the same book, so they skip the tick too.
        let unsided = fresh_prices().get("http://feed").unwrap();
        let book = engine.books[0].clone();
        assert!(engine.module_book(&book, &unsided, unix_now()).is_none());
    }

    const DESK_URL: &str = "http://desk";
    /// The taker `exact_input_request` sends.
    const DESK_TAKER: &str = "0x0000000000000000000000000000000000000003";

    fn desk_info(account_collateral: u64, account_debt: u64, max_order_debt: u64) -> DeskInfo {
        DeskInfo {
            status: DeskStatus::Live,
            chain_id: 8453,
            collateral: COLLATERAL.parse().unwrap(),
            debt: DEBT.parse().unwrap(),
            takers: [DESK_TAKER.parse().unwrap()].into_iter().collect(),
            account_collateral: U256::from(account_collateral),
            account_debt: U256::from(account_debt),
            max_order_debt: U256::from(max_order_debt),
        }
    }

    /// `test_engine` with one desk feed for `DESK_TAKER`, its latest reading
    /// a live desk with room for everything.
    fn desk_engine() -> Engine {
        let mut engine = test_engine();
        engine.desks = desk::Desks {
            feeds: vec![desk::DeskFeedRuntime {
                spec: crate::config::DeskFeed {
                    feed_url: DESK_URL.into(),
                    takers: [DESK_TAKER.parse().unwrap()].into_iter().collect(),
                    max_deviation_bps: 200,
                    max_order_debt: None,
                },
                staleness_secs: 240,
            }],
            ..Default::default()
        };
        let big = 1_000_000_000_000u64;
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(big, big, big)),
            unix_now(),
        );
        engine
    }

    fn record_desk(engine: &Engine, reading: DeskReading, at: u64) {
        engine.desks.cache.record(DESK_URL, reading, at);
    }

    fn desk_quote(bid: f64, ask: f64) -> Quote {
        Quote {
            price: (bid + ask) / 2.0,
            timestamp: unix_now(),
            degraded: false,
            spread: Default::default(),
            reference: None,
            bid: Some(bid),
            ask: Some(ask),
            session: Default::default(),
            market_at: None,
            market_source: None,
            degraded_reason: Default::default(),
            clamp_gap_bps: None,
        }
    }

    /// The pool at 1.0 (`fresh_prices`) and the desk at `bid`/`ask`.
    fn desk_prices(bid: f64, ask: f64) -> PriceCache {
        let prices = fresh_prices();
        prices.set(DESK_URL.into(), desk_quote(bid, ask));
        prices
    }

    fn desk_held(engine: &Engine, bid: bool, at: u64) -> U256 {
        engine.desks.claims().held(DESK_URL, bid, at)
    }

    /// What the pool quotes with its buy spread set to `bps`, everyone alike.
    async fn plain_bid_at(bps: u32, rfq: &str) -> QuoteResponseFrame {
        let mut plain = test_engine();
        plain.books[0].buy_spread = Some(Spread::Bps(f64::from(bps)));
        let MakerFrame::QuoteResponse(r) = plain
            .respond(exact_input_request(rfq), &fresh_prices())
            .await
        else {
            panic!("the plain engine must quote");
        };
        r
    }

    /// The taker sells debt for collateral: the bot pays collateral.
    fn ask_request(rfq_id: &str) -> QuoteRequestFrame {
        QuoteRequestFrame {
            sell_token: DEBT.into(),
            buy_token: COLLATERAL.into(),
            ..exact_input_request(rfq_id)
        }
    }

    #[tokio::test]
    async fn a_desk_wallet_gets_the_desks_bid_and_the_quote_is_held_against_its_account() {
        let mut engine = desk_engine();
        // The desk bids 0.995 at a 1.0 pool price: a 50 bps bid.
        let MakerFrame::QuoteResponse(desk) = engine
            .respond(exact_input_request("rfq_desk"), &desk_prices(0.995, 1.005))
            .await
        else {
            panic!("a desk wallet with a live desk must be quoted");
        };
        let expected = plain_bid_at(50, "rfq_plain").await;
        assert_eq!(desk.buy_amount, expected.buy_amount);
        assert_eq!(desk.sell_amount, expected.sell_amount);
        assert_eq!(
            desk_held(&engine, true, unix_now()),
            desk.buy_amount.parse::<U256>().unwrap()
        );
        assert_eq!(desk_held(&engine, false, unix_now()), U256::ZERO);
    }

    #[tokio::test]
    async fn the_public_price_goes_out_when_it_is_better_for_the_desk() {
        let mut engine = desk_engine();
        // The desk bids 0.97, worse than the pool's 200 bps bid.
        let MakerFrame::QuoteResponse(r) = engine
            .respond(exact_input_request("rfq_pub"), &desk_prices(0.97, 1.03))
            .await
        else {
            panic!("the public plan still quotes");
        };
        assert_eq!(
            r.buy_amount,
            plain_bid_at(200, "rfq_plain").await.buy_amount
        );
        assert_eq!(
            desk_held(&engine, true, unix_now()),
            r.buy_amount.parse::<U256>().unwrap(),
            "a public-priced quote to the desk still counts"
        );
    }

    #[tokio::test]
    async fn a_desk_price_far_from_the_pool_falls_back_to_public() {
        // Mid 1.04: 400 bps off the pool, past the 200 bps guard, even though
        // its 1.03 bid would pay the taker far more.
        for (bid, ask) in [(1.03, 1.05), (0.95, 0.97)] {
            let mut engine = desk_engine();
            let MakerFrame::QuoteResponse(r) = engine
                .respond(exact_input_request("rfq_far"), &desk_prices(bid, ask))
                .await
            else {
                panic!("the public plan still quotes");
            };
            assert_eq!(
                r.buy_amount,
                plain_bid_at(200, "rfq_plain").await.buy_amount
            );
        }
        // A desk that isn't live, or has no print, quotes public too.
        let mut engine = desk_engine();
        let stale = DeskInfo {
            status: DeskStatus::Stale,
            ..desk_info(u64::MAX, u64::MAX, u64::MAX)
        };
        record_desk(&engine, DeskReading::Shared(stale), unix_now());
        let MakerFrame::QuoteResponse(r) = engine
            .respond(exact_input_request("rfq_stale"), &desk_prices(0.995, 1.005))
            .await
        else {
            panic!("a stale desk still gets the public price");
        };
        assert_eq!(
            r.buy_amount,
            plain_bid_at(200, "rfq_plain").await.buy_amount
        );
    }

    async fn reject_reason(
        engine: &mut Engine,
        req: QuoteRequestFrame,
        prices: &PriceCache,
    ) -> RejectReason {
        match engine.respond(req, prices).await {
            MakerFrame::QuoteReject(r) => r.reason,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// The quote `engine` sends for `req`; panics on a refusal.
    async fn quoted(
        engine: &mut Engine,
        req: QuoteRequestFrame,
        prices: &PriceCache,
    ) -> QuoteResponseFrame {
        match engine.respond(req, prices).await {
            MakerFrame::QuoteResponse(r) => r,
            other => panic!("expected a quote, got {other:?}"),
        }
    }

    fn atoms(raw: &str) -> U256 {
        raw.parse().unwrap()
    }

    #[tokio::test]
    async fn each_side_is_sized_down_to_the_desks_account() {
        let prices = desk_prices(0.995, 1.005);
        // The bid would pay ~995 USDT (995e6 atomic); the account has 900.
        let mut engine = desk_engine();
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(u64::MAX, 900_000_000, u64::MAX)),
            unix_now(),
        );
        let r = quoted(&mut engine, exact_input_request("rfq_bid"), &prices).await;
        assert_eq!(atoms(&r.buy_amount), U256::from(900_000_000u64));
        assert!(atoms(&r.sell_amount) < U256::from(1_000_000_000u64));
        assert_eq!(
            desk_held(&engine, true, unix_now()),
            U256::from(900_000_000u64),
            "the sized quote is what's held"
        );
        // The same account has room on the other side: the ask pays collateral.
        assert!(matches!(
            engine.respond(ask_request("rfq_ask"), &prices).await,
            MakerFrame::QuoteResponse(_)
        ));

        let mut engine = desk_engine();
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(900_000_000, u64::MAX, u64::MAX)),
            unix_now(),
        );
        let r = quoted(&mut engine, ask_request("rfq_ask"), &prices).await;
        assert_eq!(atoms(&r.buy_amount), U256::from(900_000_000u64));
        assert!(matches!(
            engine
                .respond(exact_input_request("rfq_bid"), &prices)
                .await,
            MakerFrame::QuoteResponse(_)
        ));
    }

    #[tokio::test]
    async fn the_debt_leg_is_held_to_max_order_debt_and_the_toml_ceiling() {
        let prices = desk_prices(0.995, 1.005);
        let mut engine = desk_engine();
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(u64::MAX, u64::MAX, 900_000_000)),
            unix_now(),
        );
        let cap = U256::from(900_000_000u64);
        let r = quoted(&mut engine, exact_input_request("rfq_feed_cap"), &prices).await;
        assert_eq!(atoms(&r.buy_amount), cap);
        // On an ask the debt leg is what the bot receives: the taker's 1000
        // USDT less the fee, cut to 900.
        let r = quoted(&mut engine, ask_request("rfq_ask_cap"), &prices).await;
        let gross = atoms(&r.sell_amount);
        assert!(gross <= math::gross_of(cap, 1).unwrap(), "{gross}");
        assert!(gross > U256::from(899_000_000u64), "{gross}");

        let mut engine = desk_engine();
        engine.desks.feeds[0].spec.max_order_debt = Some(cap);
        let r = quoted(&mut engine, exact_input_request("rfq_toml_cap"), &prices).await;
        assert_eq!(atoms(&r.buy_amount), cap);
        engine.desks.feeds[0].spec.max_order_debt = Some(U256::from(2_000_000_000u64));
        assert!(matches!(
            engine
                .respond(exact_input_request("rfq_under"), &prices)
                .await,
            MakerFrame::QuoteResponse(_)
        ));
    }

    #[tokio::test]
    async fn in_flight_quotes_and_recent_fills_count_against_the_account() {
        let prices = desk_prices(0.995, 1.005);
        let mut engine = desk_engine();
        // Room for one ~995 bid, not two. Under the wallet's own 1500, so the
        // desk cap is what sizes the second, not the pool.
        let account = U256::from(1_200_000_000u64);
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(u64::MAX, 1_200_000_000, u64::MAX)),
            unix_now(),
        );
        let first = quoted(&mut engine, exact_input_request("rfq_1"), &prices).await;
        let paid = atoms(&first.buy_amount);
        let second = quoted(&mut engine, exact_input_request("rfq_2"), &prices).await;
        assert_eq!(
            atoms(&second.buy_amount),
            account - paid,
            "the signed first quote is still in flight"
        );
        // Both are held, so nothing is left.
        assert_eq!(
            reject_reason(&mut engine, exact_input_request("rfq_full"), &prices).await,
            RejectReason::TakerLimit
        );
        let lose = |id: &str| {
            VenueFrame::QuoteResult(QuoteResultFrame {
                rfq_id: id.into(),
                result: "lost_price".into(),
            })
        };
        engine.dispatch(lose("rfq_2"), &prices).await;

        // It wins and fills: the reservation goes, the desk claim holds.
        engine
            .dispatch(
                VenueFrame::QuoteResult(QuoteResultFrame {
                    rfq_id: "rfq_1".into(),
                    result: "selected".into(),
                }),
                &prices,
            )
            .await;
        let nonces = engine.reservations.watched_nonces(unix_now());
        assert_eq!(nonces.len(), 1);
        engine.fills.saw_spent(nonces);
        let third = quoted(&mut engine, exact_input_request("rfq_3"), &prices).await;
        assert_eq!(
            atoms(&third.buy_amount),
            account - paid,
            "a fill keeps counting until the account can show it"
        );
        engine.dispatch(lose("rfq_3"), &prices).await;
        assert!(
            engine.reservations.is_empty(),
            "the fill released the wallet claim"
        );
        let now = unix_now();
        assert_eq!(desk_held(&engine, true, now), paid);
        assert_eq!(
            desk_held(&engine, true, now + desk::FILL_HOLD_SECS - 1),
            paid
        );
        // Two minutes on it's gone, though the order's deadline is later.
        assert_eq!(
            desk_held(&engine, true, now + desk::FILL_HOLD_SECS + 1),
            U256::ZERO
        );

        // A losing quote releases its desk claim, as it does its reservation.
        let mut engine = desk_engine();
        assert!(matches!(
            engine
                .respond(exact_input_request("rfq_lost"), &prices)
                .await,
            MakerFrame::QuoteResponse(_)
        ));
        engine
            .dispatch(
                VenueFrame::QuoteResult(QuoteResultFrame {
                    rfq_id: "rfq_lost".into(),
                    result: "lost_price".into(),
                }),
                &prices,
            )
            .await;
        assert!(engine.desks.claims().is_empty());
    }

    #[tokio::test]
    async fn a_side_with_no_room_is_refused_as_a_taker_limit() {
        let prices = desk_prices(0.995, 1.005);
        let mut engine = desk_engine();
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(u64::MAX, 0, u64::MAX)),
            unix_now(),
        );
        assert_eq!(
            reject_reason(&mut engine, exact_input_request("rfq_empty"), &prices).await,
            RejectReason::TakerLimit
        );
        assert!(engine.reservations.is_empty() && engine.desks.claims().is_empty());
        // So is a per-trade cap of zero, on either side.
        let mut engine = desk_engine();
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(u64::MAX, u64::MAX, 0)),
            unix_now(),
        );
        assert_eq!(
            reject_reason(&mut engine, ask_request("rfq_no_cap"), &prices).await,
            RejectReason::TakerLimit
        );
    }

    #[tokio::test]
    async fn the_desk_price_still_wins_when_only_part_of_the_request_fits() {
        // The desk bids 0.995, the pool 0.98 (200 bps). At the desk price the
        // full request pays ~995, past the 990 room; at the pool price it
        // pays ~980, which fits. Sizing first keeps the better price on what
        // fits instead of the worse price on everything.
        let prices = desk_prices(0.995, 1.005);
        let mut engine = desk_engine();
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(u64::MAX, 990_000_000, u64::MAX)),
            unix_now(),
        );
        let r = quoted(&mut engine, exact_input_request("rfq_part"), &prices).await;
        let (buy, sell) = (atoms(&r.buy_amount), atoms(&r.sell_amount));
        assert_eq!(buy, U256::from(990_000_000u64));
        assert!(sell < U256::from(1_000_000_000u64));
        // At the desk's bid: 990 USDT for ~995 cNGN, not 0.98 per cNGN.
        let rate = buy.to::<u128>() as f64 / sell.to::<u128>() as f64;
        assert!((rate - 0.995).abs() < 0.0005, "{rate}");
    }

    #[tokio::test]
    async fn an_unreadable_desk_feed_holds_its_last_desk_then_refuses_its_wallets() {
        // No print (the feed is down), last desk 200 s ago: caps from it, public price.
        let mut engine = desk_engine();
        let big = 1_000_000_000_000u64;
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(big, big, big)),
            unix_now() - 200,
        );
        let MakerFrame::QuoteResponse(r) = engine
            .respond(exact_input_request("rfq_grace"), &fresh_prices())
            .await
        else {
            panic!("inside the grace period the desk wallet is quoted");
        };
        assert_eq!(
            r.buy_amount,
            plain_bid_at(200, "rfq_plain").await.buy_amount
        );
        assert!(!engine.desks.claims().is_empty());

        record_desk(
            &engine,
            DeskReading::Shared(desk_info(big, big, big)),
            unix_now() - 301,
        );
        assert_eq!(
            reject_reason(
                &mut engine,
                exact_input_request("rfq_late"),
                &desk_prices(0.995, 1.005)
            )
            .await,
            RejectReason::Busy
        );
        // Never read at all: refused too.
        let mut engine = desk_engine();
        engine.desks.cache = desk::DeskCache::default();
        assert_eq!(
            reject_reason(
                &mut engine,
                exact_input_request("rfq_never"),
                &fresh_prices()
            )
            .await,
            RejectReason::Busy
        );
    }

    #[tokio::test]
    async fn a_removed_desk_feed_makes_its_wallet_an_ordinary_customer() {
        let mut engine = desk_engine();
        record_desk(&engine, DeskReading::Gone, unix_now());
        let MakerFrame::QuoteResponse(r) = engine
            .respond(exact_input_request("rfq_gone"), &desk_prices(0.995, 1.005))
            .await
        else {
            panic!("a 404 desk wallet is quoted as anyone");
        };
        assert_eq!(
            r.buy_amount,
            plain_bid_at(200, "rfq_plain").await.buy_amount
        );
        assert!(engine.desks.claims().is_empty(), "no caps, no desk ledger");
    }

    #[tokio::test]
    async fn a_taker_the_desk_feeds_do_not_name_is_untouched() {
        let other = |rfq: &str| QuoteRequestFrame {
            taker: OTHER.into(),
            ..exact_input_request(rfq)
        };
        let mut engine = desk_engine();
        // Even with the desk feed unreadable and the desk's own price better.
        engine.desks.cache = desk::DeskCache::default();
        let MakerFrame::QuoteResponse(r) = engine
            .respond(other("rfq_other"), &desk_prices(0.995, 1.005))
            .await
        else {
            panic!("an ordinary taker is quoted as before");
        };
        assert_eq!(
            r.buy_amount,
            plain_bid_at(200, "rfq_plain").await.buy_amount
        );
        assert!(engine.desks.claims().is_empty());
    }

    /// Signs with `inner`, but first swaps the desk print for `moved`, as a
    /// price loop tick landing while a remote signer works.
    struct DeskMovingSigner {
        inner: DynSigner,
        prices: PriceCache,
        moved: Quote,
    }

    #[async_trait::async_trait]
    impl crate::signer::Signer for DeskMovingSigner {
        async fn sign_digest(&self, digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            self.prices.set(DESK_URL.into(), self.moved.clone());
            self.inner.sign_digest(digest).await
        }

        fn address(&self) -> Address {
            self.inner.address()
        }
    }

    #[tokio::test]
    async fn a_desk_priced_quote_is_withheld_when_the_desks_side_moves_while_signing() {
        let cases = [
            (desk_quote(0.994, 1.005), Some(RejectReason::Busy)),
            (desk_quote(0.996, 1.005), None),
            (
                Quote {
                    timestamp: unix_now() - 600,
                    ..desk_quote(0.995, 1.005)
                },
                Some(RejectReason::StaleFeed),
            ),
        ];
        for (moved, refused) in cases {
            let prices = desk_prices(0.995, 1.005);
            let mut engine = desk_engine();
            engine.signer = Arc::new(DeskMovingSigner {
                inner: engine.signer.clone(),
                prices: prices.clone(),
                moved: moved.clone(),
            });
            let reply = engine
                .respond(exact_input_request("rfq_moved"), &prices)
                .await;
            match refused {
                Some(reason) => {
                    assert!(
                        matches!(&reply, MakerFrame::QuoteReject(r) if r.reason == reason),
                        "{moved:?}: {reply:?}"
                    );
                    assert!(engine.desks.claims().is_empty() && engine.reservations.is_empty());
                }
                None => assert!(matches!(reply, MakerFrame::QuoteResponse(_)), "{reply:?}"),
            }
        }
    }

    /// Signs with `inner`, but first moves the pool's own print to `moved`.
    struct PoolMovingSigner {
        inner: DynSigner,
        prices: PriceCache,
        moved: Quote,
    }

    #[async_trait::async_trait]
    impl crate::signer::Signer for PoolMovingSigner {
        async fn sign_digest(&self, digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            self.prices.set("http://feed".into(), self.moved.clone());
            self.inner.sign_digest(digest).await
        }

        fn address(&self) -> Address {
            self.inner.address()
        }
    }

    #[tokio::test]
    async fn a_desk_priced_quote_is_withheld_when_the_pool_moves_past_the_desks_deviation() {
        // The desk sits at the pool's 1.0. While signing the pool moves 3%:
        // well inside the 15% price guard, but past the desk's 200 bps.
        for (pool_after, refused) in [(1.03, true), (1.01, false)] {
            let prices = desk_prices(0.995, 1.005);
            let mut engine = desk_engine();
            let moved = Quote {
                price: pool_after,
                timestamp: unix_now(),
                ..prices.get("http://feed").unwrap()
            };
            engine.signer = Arc::new(PoolMovingSigner {
                inner: engine.signer.clone(),
                prices: prices.clone(),
                moved,
            });
            let reply = engine
                .respond(exact_input_request("rfq_pool_moved"), &prices)
                .await;
            if refused {
                assert!(
                    matches!(&reply, MakerFrame::QuoteReject(r) if r.reason == RejectReason::Busy),
                    "pool at {pool_after}: {reply:?}"
                );
                assert!(engine.desks.claims().is_empty() && engine.reservations.is_empty());
            } else {
                assert!(
                    matches!(reply, MakerFrame::QuoteResponse(_)),
                    "pool at {pool_after}: {reply:?}"
                );
            }
        }
    }

    /// Signs with `inner`, but first records `reading` for the desk feed, as
    /// a desk poll landing while a remote signer works.
    struct DeskListingSigner {
        inner: DynSigner,
        cache: desk::DeskCache,
        reading: DeskReading,
    }

    #[async_trait::async_trait]
    impl crate::signer::Signer for DeskListingSigner {
        async fn sign_digest(&self, digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            self.cache
                .record(DESK_URL, self.reading.clone(), unix_now());
            self.inner.sign_digest(digest).await
        }

        fn address(&self) -> Address {
            self.inner.address()
        }
    }

    #[tokio::test]
    async fn a_taker_the_desk_lists_while_signing_gets_no_uncapped_quote() {
        let prices = desk_prices(0.995, 1.005);
        let mut engine = desk_engine();
        let big = 1_000_000_000_000u64;
        // Priced as an ordinary customer: the feed doesn't list it yet.
        record_desk(
            &engine,
            DeskReading::Shared(DeskInfo {
                takers: Default::default(),
                ..desk_info(big, big, big)
            }),
            unix_now(),
        );
        engine.signer = Arc::new(DeskListingSigner {
            inner: engine.signer.clone(),
            cache: engine.desks.cache.clone(),
            reading: DeskReading::Shared(desk_info(big, big, big)),
        });
        let reply = engine
            .respond(exact_input_request("rfq_listed"), &prices)
            .await;
        assert!(
            matches!(&reply, MakerFrame::QuoteReject(r) if r.reason == RejectReason::Busy),
            "{reply:?}"
        );
        assert!(engine.desks.claims().is_empty() && engine.reservations.is_empty());
    }

    #[tokio::test]
    async fn a_fill_keeps_counting_while_the_desk_feed_is_down() {
        let prices = desk_prices(0.995, 1.005);
        let mut engine = desk_engine();
        let now = unix_now();
        // Room for one ~995 bid. The last reading is from before the fill,
        // and the feed has been down since (inside the grace period).
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(u64::MAX, 1_200_000_000, u64::MAX)),
            now - 250,
        );
        {
            let mut claims = engine.desks.claims();
            claims
                .reserve(
                    "rfq_filled",
                    DESK_URL,
                    true,
                    U256::from(900_000_000u64),
                    now - 200,
                )
                .unwrap();
            claims.mark_filled(&["rfq_filled".into()], now - 130);
        }
        // By the clock its fill hold is over, but the account was read before
        // the fill could show: the fill still counts, leaving 300.
        let r = quoted(&mut engine, exact_input_request("rfq_next"), &prices).await;
        assert_eq!(atoms(&r.buy_amount), U256::from(300_000_000u64));
        // A reading from after the hold shows the fill itself, and the claim
        // stops counting on top of it.
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(u64::MAX, 1_200_000_000, u64::MAX)),
            unix_now(),
        );
        assert!(matches!(
            engine
                .respond(exact_input_request("rfq_after"), &prices)
                .await,
            MakerFrame::QuoteResponse(_)
        ));
    }

    #[tokio::test]
    async fn a_200_without_a_desk_is_a_failed_read_not_an_ordinary_customer() {
        use crate::pricing::desk::classify;
        use crate::pricing::feed::PriceBasis;
        let big = 1_000_000_000_000u64;
        let bare = format!(
            r#"{{"price":1.0,"bid":0.995,"ask":1.005,"timestamp":{}}}"#,
            unix_now()
        );
        let fetch = |engine: &Engine, prices: &PriceCache| {
            on_desk_fetch(
                tokio::time::Instant::now(),
                prices,
                &engine.desks.cache,
                DESK_URL,
                classify(200, &bare, PriceBasis::Served, false, unix_now()),
                unix_now(),
            )
        };

        // Inside the grace period: the last good desk caps, the price is public.
        let mut engine = desk_engine();
        let last_good = DeskReading::Shared(desk_info(big, 900_000_000, big));
        let at = unix_now() - 200;
        record_desk(&engine, last_good.clone(), at);
        let prices = desk_prices(0.995, 1.005);
        fetch(&engine, &prices);
        assert_eq!(engine.desks.cache.get(DESK_URL), Some((last_good, at)));
        assert!(
            prices.get(DESK_URL).is_none(),
            "no desk price off a desk-less body"
        );
        let r = quoted(&mut engine, exact_input_request("rfq_capped"), &prices).await;
        assert_eq!(
            atoms(&r.buy_amount),
            U256::from(900_000_000u64),
            "still capped by the last good account"
        );

        // Past it: the desk's wallet is refused, not quoted uncapped.
        let mut engine = desk_engine();
        record_desk(
            &engine,
            DeskReading::Shared(desk_info(big, big, big)),
            unix_now() - 301,
        );
        let prices = desk_prices(0.995, 1.005);
        fetch(&engine, &prices);
        assert_eq!(
            reject_reason(&mut engine, exact_input_request("rfq_late"), &prices).await,
            RejectReason::Busy
        );
        // And with no reading at all, it never becomes a customer either.
        let mut engine = desk_engine();
        engine.desks.cache = desk::DeskCache::default();
        let prices = fresh_prices();
        fetch(&engine, &prices);
        assert!(engine.desks.cache.get(DESK_URL).is_none());
        assert_eq!(
            reject_reason(&mut engine, exact_input_request("rfq_never"), &prices).await,
            RejectReason::Busy
        );
    }

    #[test]
    fn a_desk_fetch_updates_both_caches_and_a_failure_keeps_the_last_desk() {
        use crate::pricing::desk::DeskFetch;
        let prices = desk_prices(0.995, 1.005);
        let desks = desk::DeskCache::default();
        let live = DeskReading::Shared(desk_info(1, 2, 3));
        on_desk_fetch(
            tokio::time::Instant::now(),
            &prices,
            &desks,
            DESK_URL,
            DeskFetch::Answered {
                reading: live.clone(),
                quote: Err("HTTP 503".into()),
            },
            100,
        );
        assert_eq!(desks.get(DESK_URL), Some((live.clone(), 100)));
        assert!(prices.get(DESK_URL).is_none(), "no price without a 200");

        on_desk_fetch(
            tokio::time::Instant::now(),
            &prices,
            &desks,
            DESK_URL,
            DeskFetch::Failed("connection refused".into()),
            160,
        );
        assert_eq!(
            desks.get(DESK_URL),
            Some((live, 100)),
            "the last good desk and its age"
        );

        on_desk_fetch(
            tokio::time::Instant::now(),
            &prices,
            &desks,
            DESK_URL,
            DeskFetch::Answered {
                reading: DeskReading::Gone,
                quote: Err("feed not found".into()),
            },
            170,
        );
        assert_eq!(desks.get(DESK_URL), Some((DeskReading::Gone, 170)));
    }

    #[tokio::test]
    async fn polling_withdraws_and_restores_only_the_disabled_desk() {
        use axum::{http::StatusCode, response::IntoResponse, routing::get, Json, Router};
        use serde_json::json;
        use std::sync::atomic::{AtomicBool, Ordering};

        let paused = Arc::new(AtomicBool::new(true));
        let serve = paused.clone();
        let app = Router::new().route("/price", get(move || {
            let disabled = serve.load(Ordering::SeqCst);
            async move {
                let status = if disabled { "disabled" } else { "live" };
                let desk = json!({
                    "status": status, "chainId": 8453,
                    "collateralToken": COLLATERAL, "debtToken": DEBT, "takers": [DESK_TAKER],
                    "account": { "collateral": "1000000000000", "debt": "1000000000000" },
                    "maxOrderDebt": "1000000000000",
                });
                if disabled {
                    (StatusCode::SERVICE_UNAVAILABLE,
                            [("X-Otc-Reason", "operator_disabled")], Json(json!({
                        "status": status, "reasonCode": "operator_disabled", "desk": desk
                    }))).into_response()
                } else {
                    (StatusCode::OK, Json(json!({
                        "price": 1.0, "bid": 0.995, "ask": 1.005, "timestamp": unix_now(), "desk": desk
                    }))).into_response()
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/price?otc=fixture&pair=cngn-usdt",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut engine = desk_engine();
        engine.desks.feeds[0].spec.feed_url = url.clone();
        let prices = fresh_prices();
        let canonical = prices.get("http://feed").unwrap();
        prices.set(url.clone(), desk_quote(0.995, 1.005));
        prices.set(DESK_URL.into(), desk_quote(0.995, 1.005));
        let unrelated = prices.get(DESK_URL).unwrap();
        let dedicated_url = format!("{url}&dedicated=1");
        prices.set(dedicated_url.clone(), desk_quote(0.995, 1.005));
        let dedicated = tokio::spawn(price_loop(
            dedicated_url.clone(),
            crate::pricing::feed::PriceBasis::Served,
            prices.clone(),
        ));
        let task = tokio::spawn(desk_loop(
            url.clone(),
            crate::pricing::feed::PriceBasis::Served,
            prices.clone(),
            engine.desks.cache.clone(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while prices.get(&dedicated_url).is_some()
                || !matches!(engine.desks.cache.get(&url),
                Some((DeskReading::Shared(info), _)) if info.status == DeskStatus::Disabled)
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("first nonlive response withdraws the desk print");
        assert!(prices.get(&url).is_none());
        assert_eq!(prices.get("http://feed"), Some(canonical));
        assert_eq!(prices.get(DESK_URL), Some(unrelated));

        let desk = quoted(&mut engine, exact_input_request("paused"), &prices).await;
        assert_eq!(
            desk.buy_amount,
            plain_bid_at(200, "public").await.buy_amount
        );
        engine.reservations = Reservations::new();
        let other = QuoteRequestFrame {
            taker: OTHER.into(),
            ..exact_input_request("other")
        };
        let other = quoted(&mut engine, other, &prices).await;
        assert_eq!(other.buy_amount, desk.buy_amount);

        engine.reservations = Reservations::new();
        paused.store(false, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(9), async {
            while prices.get(&url).is_none()
                || prices.get(&dedicated_url).is_none()
                || !matches!(
                    engine.desks.cache.get(&url),
                    Some((DeskReading::Shared(info), _)) if info.status == DeskStatus::Live
                )
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("desk price returns after polling a fresh live response");
        // The wait above can outlast the inventory reading taken when the
        // engine was built (`INVENTORY_TTL_SECS`): a poll that still sees the
        // desk disabled puts the next one 3-4 s out. Read it again, as the
        // running bot's refresh loop would have.
        let ten_k = U256::from(10_000_000_000u64);
        for token in [DEBT, COLLATERAL] {
            engine
                .inventory
                .set(token.parse().unwrap(), ten_k, ten_k, unix_now());
        }
        let recovered = quoted(&mut engine, exact_input_request("recovered"), &prices).await;
        assert!(atoms(&recovered.buy_amount) > atoms(&desk.buy_amount));
        task.abort();
        dedicated.abort();
        server.abort();
    }

    /// `fresh_prices`, but the feed also publishes the reference book the
    /// quote curve anchors on, as the cNGN `/price` endpoint now serves it.
    fn fresh_prices_with_reference() -> PriceCache {
        let prices = PriceCache::default();
        prices.set(
            "http://feed".into(),
            Quote {
                price: 1.0,
                timestamp: unix_now(),
                degraded: false,
                spread: Default::default(),
                reference: Some(crate::pricing::feed::ReferenceBook {
                    mid: 1.0,
                    half_range_bps: 9.4,
                }),
                bid: None,
                ask: None,
                session: Default::default(),
                market_at: None,
                market_source: None,
                degraded_reason: Default::default(),
                clamp_gap_bps: None,
            },
        );
        prices
    }

    fn curve_engine(mode: crate::modules::Mode) -> Engine {
        let mut engine = test_engine();
        engine.books[0].curve =
            (mode != crate::modules::Mode::Off).then_some(responder::BookCurve {
                live: mode == crate::modules::Mode::Live,
                params: crate::pricing::curve::CurveParams::default(),
            });
        engine
    }

    /// End to end through `respond`: feed parse -> reference book -> curve ->
    /// amounts -> signature -> reservation. Shadow must be invisible in the
    /// wire frame — byte-identical amounts to a curve-off engine — because
    /// shadow is what runs against production flow for days before anything
    /// is decided.
    #[tokio::test]
    async fn shadow_is_invisible_on_the_wire_end_to_end() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let MakerFrame::QuoteResponse(off) = curve_engine(Mode::Off)
            .respond(exact_input_request("rfq_off"), &prices)
            .await
        else {
            panic!("off engine must quote");
        };
        let MakerFrame::QuoteResponse(shadow) = curve_engine(Mode::Shadow)
            .respond(exact_input_request("rfq_shadow"), &prices)
            .await
        else {
            panic!("shadow engine must quote");
        };
        assert_eq!(off.sell_amount, shadow.sell_amount);
        assert_eq!(off.buy_amount, shadow.buy_amount);
        assert_eq!(off.fee_amount, shadow.fee_amount);
    }

    /// Live mode must actually change the wire frame, still sign, and still
    /// reserve — the whole path, not just `decide_quote_curved` in isolation.
    #[tokio::test]
    async fn live_curve_reprices_the_wire_frame_and_still_reserves() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let MakerFrame::QuoteResponse(flat) = curve_engine(Mode::Off)
            .respond(exact_input_request("rfq_flat"), &prices)
            .await
        else {
            panic!("off engine must quote");
        };
        let mut engine = curve_engine(Mode::Live);
        let MakerFrame::QuoteResponse(live) = engine
            .respond(exact_input_request("rfq_live"), &prices)
            .await
        else {
            panic!("live engine must quote");
        };
        // Exact-input: the taker's gross is echoed either way; the maker's
        // own leg is where the curve shows up.
        assert_eq!(flat.sell_amount, live.sell_amount);
        assert_ne!(
            flat.buy_amount, live.buy_amount,
            "live curve must reprice the maker leg"
        );
        assert!(!live.signature.is_empty());
        assert!(
            !engine.reservations.is_empty(),
            "a live curve quote must still reserve its claim"
        );
        // And with no reference on the feed, live falls back to the flat
        // answer rather than going dark.
        let MakerFrame::QuoteResponse(fallback) = curve_engine(Mode::Live)
            .respond(exact_input_request("rfq_fb"), &fresh_prices())
            .await
        else {
            panic!("live engine without a reference must still quote");
        };
        assert_eq!(flat.buy_amount, fallback.buy_amount);
    }

    fn unwind_params(cap_ngn: f64) -> crate::pricing::unwind::UnwindParams {
        crate::pricing::unwind::UnwindParams {
            share: 0.5,
            cap_ngn,
            min_gain_ngn: 0.0,
            start_pct: 0.0,
            refresh_secs: 900,
        }
    }

    /// A tracker for someone else's naira at `cost_ngn`, frozen now.
    fn foreign_unwind_tracker(cost_ngn: f64) -> crate::pricing::unwind::Tracker {
        crate::pricing::unwind::Tracker {
            holder: crate::pricing::unwind::Holder {
                chain_id: 8453,
                address: "0x00000000000000000000000000000000000000a1".into(),
                collateral: "0x00000000000000000000000000000000000000c0".into(),
                debt: "0x00000000000000000000000000000000000000d0".into(),
                price: "unadjusted".into(),
            },
            basis: crate::pricing::unwind::Basis {
                naira: cost_ngn,
                dollars: 1.0,
            },
            snapshot: Some(crate::pricing::unwind::Snapshot {
                cost_ngn,
                at: unix_now(),
            }),
        }
    }

    /// The engine's own tracker: the naira its wallet holds now, carried at
    /// `cost_ngn` and frozen now, so a firm quote's refresh keeps it.
    fn unwind_tracker(engine: &Engine, cost_ngn: f64) -> crate::pricing::unwind::Tracker {
        let book = &engine.books[0];
        let held = engine
            .inventory
            .view(unix_now())
            .balance(book.collateral)
            .unwrap();
        let naira = responder::normalized(held, book.collateral_decimals);
        crate::pricing::unwind::Tracker {
            holder: engine.unwind_holder(book, "unadjusted"),
            basis: crate::pricing::unwind::Basis {
                naira,
                dollars: naira / cost_ngn,
            },
            snapshot: Some(crate::pricing::unwind::Snapshot {
                cost_ngn,
                at: unix_now(),
            }),
        }
    }

    async fn buy_amount(engine: &mut Engine, rfq: &str, prices: &PriceCache) -> f64 {
        let MakerFrame::QuoteResponse(r) = engine.respond(exact_input_request(rfq), prices).await
        else {
            panic!("live engine must quote");
        };
        r.buy_amount.parse().unwrap()
    }

    /// Profit unwind end to end through `respond`: with a frozen gain, a Live
    /// curve quote moves by the lift averaged over the stretch it walks,
    /// against the same curve without it. The taker sells cNGN here, so the
    /// bot pays more naira per dollar: fewer dollars for the same cNGN.
    #[tokio::test]
    async fn profit_unwind_moves_a_live_curve_quote_by_its_lift() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let plain = buy_amount(&mut curve_engine(Mode::Live), "rfq_plain", &prices).await;
        // Feed at 1 NGN per USDT (the fixture's toy units), naira held at a
        // 1.01 cost: a 100 bps gain. Half of it is 50 bps and the cap is 20,
        // so the full lift is 20 bps, weighted by the share across the quote.
        let mut engine = curve_engine(Mode::Live);
        engine.unwind = Some(modules::Unwind::with_tracker(
            unwind_params(0.002),
            true,
            "cngn-usdc",
            unwind_tracker(&engine, 1.01),
        ));
        let book = engine.books[0].clone();
        let quote = prices.get("http://feed").unwrap();
        let inputs = engine.curve_inputs(&book, &quote, unix_now());
        let (f0, total) =
            responder::holdings_share(&book, inputs.holdings, inputs.reference.unwrap().0).unwrap();
        let lifted = buy_amount(&mut engine, "rfq_lifted", &prices).await;
        // 1,000 cNGN at about 1 USDC walks the share up by 1,000 / total.
        let f1 = (f0 + 1_000.0 / total).min(1.0);
        let want = 20.0 * crate::pricing::unwind::average_weight(f0, f1, 0.0);
        let moved_bps = (plain / lifted - 1.0) * 10_000.0;
        assert!(
            want > 1.0 && (moved_bps - want).abs() < 0.5,
            "moved {moved_bps} bps, want {want}"
        );
        // A loss gives nothing back: the quote is the plain curve's.
        let mut engine = curve_engine(Mode::Live);
        engine.unwind = Some(modules::Unwind::with_tracker(
            unwind_params(0.002),
            true,
            "cngn-usdc",
            unwind_tracker(&engine, 0.99),
        ));
        assert_eq!(buy_amount(&mut engine, "rfq_loss", &prices).await, plain);
    }

    /// Profit unwind on its own, with no curve: the flat quote moves by the
    /// same lift, averaged over the stretch of share it walks (valued at the
    /// feed).
    #[tokio::test]
    async fn profit_unwind_moves_a_flat_quote_by_its_lift() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let plain = buy_amount(&mut curve_engine(Mode::Off), "rfq_plain", &prices).await;
        let mut engine = curve_engine(Mode::Off);
        engine.unwind = Some(modules::Unwind::with_tracker(
            unwind_params(0.002),
            true,
            "cngn-usdc",
            unwind_tracker(&engine, 1.01),
        ));
        let book = engine.books[0].clone();
        let quote = prices.get("http://feed").unwrap();
        let inputs = engine.curve_inputs(&book, &quote, unix_now());
        let (f0, total) = responder::holdings_share(&book, inputs.holdings, quote.price).unwrap();
        let lifted = buy_amount(&mut engine, "rfq_lifted", &prices).await;
        let f1 = (f0 + 1_000.0 * quote.price / total).min(1.0);
        let want = 20.0 * crate::pricing::unwind::average_weight(f0, f1, 0.0);
        let moved_bps = (plain / lifted - 1.0) * 10_000.0;
        assert!(
            want > 1.0 && (moved_bps - want).abs() < 0.5,
            "moved {moved_bps} bps, want {want}"
        );
    }

    /// Profit unwind's own preview on a Live curve: the same gain, computed
    /// and logged, and the plain curve's price on the wire.
    #[tokio::test]
    async fn profit_unwind_preview_quotes_the_plain_curve() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let plain = buy_amount(&mut curve_engine(Mode::Live), "rfq_plain", &prices).await;
        let mut engine = curve_engine(Mode::Live);
        engine.unwind = Some(modules::Unwind::with_tracker(
            unwind_params(0.002),
            false,
            "cngn-usdc",
            unwind_tracker(&engine, 1.01),
        ));
        let book = engine.books[0].clone();
        let quote = prices.get("http://feed").unwrap();
        let input = engine
            .curve_inputs(&book, &quote, unix_now())
            .unwind
            .unwrap();
        assert!(!input.live && (input.lift.full_ngn - 0.002).abs() < 1e-12);
        assert_eq!(buy_amount(&mut engine, "rfq_preview", &prices).await, plain);
    }

    /// A remote signer can take its time. Naira that lands in the balance
    /// cache meanwhile pulls profit unwind's cost down, and an ask priced on
    /// the old, higher cost is withheld; a bid, or nothing landing, holds.
    #[test]
    fn an_unwound_ask_is_withheld_when_naira_lands_while_signing() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let quote = prices.get("http://feed").unwrap();
        let mut engine = curve_engine(Mode::Live);
        let book = engine.books[0].clone();
        let now = unix_now();
        let naira_atomic = engine.inventory.view(now).balance(book.collateral).unwrap();
        let naira = responder::normalized(naira_atomic, book.collateral_decimals);
        // Naira held at a 1.01 cost against a feed of 1: the lift is on.
        let tracker = crate::pricing::unwind::Tracker {
            holder: engine.unwind_holder(&book, "unadjusted"),
            basis: crate::pricing::unwind::Basis {
                naira,
                dollars: naira / 1.01,
            },
            snapshot: Some(crate::pricing::unwind::Snapshot {
                cost_ngn: 1.01,
                at: now,
            }),
        };
        engine.unwind = Some(modules::Unwind::with_tracker(
            unwind_params(0.002),
            true,
            "cngn-usdc",
            tracker,
        ));
        engine.observe_unwind(&book, &quote, now);
        let priced = engine.curve_inputs(&book, &quote, now).unwind;
        assert!(priced.is_some_and(|u| u.live && u.lift.full_ngn > 0.0));
        // Nothing landed: the ask holds.
        assert!(engine.unwind_holds_after_signing(&book, priced, false, &prices));
        // As much naira again lands at the feed while the signer works.
        let doubled = naira_atomic * U256::from(2u8);
        engine
            .inventory
            .set(book.collateral, doubled, doubled, unix_now());
        assert!(engine.unwind_holds_after_signing(&book, priced, true, &prices));
        assert!(!engine.unwind_holds_after_signing(&book, priced, false, &prices));
    }

    /// The tick folds the wallet into profit unwind's basis: a first read
    /// starts at the feed, so there is no gain and nothing moves yet. A
    /// tracker built for another holder starts over the same way.
    #[test]
    fn the_first_read_starts_the_basis_at_the_feed() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let quote = prices.get("http://feed").unwrap();
        let mut engine = curve_engine(Mode::Live);
        let book = engine.books[0].clone();
        let now = unix_now();
        // Someone else's tracker, at a cost far above the feed.
        let foreign = foreign_unwind_tracker(9.0);
        engine.unwind = Some(modules::Unwind::with_tracker(
            unwind_params(2.0),
            true,
            "cngn-usdc",
            foreign.clone(),
        ));
        engine.observe_unwind(&book, &quote, now);
        let t = engine
            .unwind
            .as_ref()
            .unwrap()
            .tracker("cngn-usdc")
            .unwrap();
        assert_ne!(t.holder, foreign.holder);
        assert_eq!(t.holder.chain_id, engine.chain_id);
        let snap = t.snapshot.unwrap();
        assert!((snap.cost_ngn - 1.0).abs() < 1e-12, "{}", snap.cost_ngn);
        assert_eq!(
            engine.unwind_shift(&book, &quote, now).unwrap().1.full_ngn,
            0.0
        );
        // The next read, same holder, carries the basis on.
        engine.observe_unwind(&book, &quote, now + 1);
        assert_eq!(
            engine
                .unwind
                .as_ref()
                .unwrap()
                .tracker("cngn-usdc")
                .unwrap(),
            t
        );
    }

    /// A move-clamped print is quoted, wider, but profit unwind never marks
    /// its basis at it: the first mark waits for a live print.
    #[test]
    fn a_clamped_print_never_marks_the_unwind_basis() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let live = prices.get("http://feed").unwrap();
        let clamped = Quote {
            degraded: true,
            degraded_reason: crate::pricing::clamped::DegradedReason::Clamped,
            clamp_gap_bps: Some(4.0),
            ..live.clone()
        };
        let mut engine = curve_engine(Mode::Live);
        let book = engine.books[0].clone();
        let now = unix_now();
        engine.unwind = Some(modules::Unwind::with_tracker(
            unwind_params(2.0),
            true,
            "cngn-usdc",
            foreign_unwind_tracker(9.0),
        ));
        let before = engine.unwind.as_ref().unwrap().tracker("cngn-usdc");
        engine.observe_unwind(&book, &clamped, now);
        assert_eq!(engine.unwind.as_ref().unwrap().tracker("cngn-usdc"), before);
        engine.observe_unwind(&book, &live, now);
        assert_ne!(engine.unwind.as_ref().unwrap().tracker("cngn-usdc"), before);
    }

    /// The levels a Live curve publishes come off the same curve as its firm
    /// quotes, through `level_frames`, with the venue fee the last request
    /// carried. Off and Shadow keep the one flat row per side.
    #[tokio::test]
    async fn a_live_curve_publishes_its_levels_off_the_curve() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let levels = |engine: &mut Engine| {
            let frames = engine.level_frames(&prices, unix_now_ms());
            let MakerFrame::Levels(frame) = frames[0].clone() else {
                panic!("expected levels, got {frames:?}");
            };
            frame
        };
        for mode in [Mode::Off, Mode::Shadow] {
            let frame = levels(&mut curve_engine(mode));
            assert_eq!((frame.bids.len(), frame.asks.len()), (1, 1), "{mode:?}");
        }
        let mut live = curve_engine(Mode::Live);
        let frame = levels(&mut live);
        let rows = usize::try_from(responder::CURVE_LEVEL_ROWS).unwrap();
        assert_eq!((frame.bids.len(), frame.asks.len()), (rows, rows));
        // The fee the levels are sized with follows the requests.
        assert_eq!(live.venue_fee_bps, 0);
        let mut req = exact_input_request("rfq_fee");
        req.fee_bps = 3;
        let _ = live.respond(req, &prices).await;
        assert_eq!(live.venue_fee_bps, 3);
    }

    /// A large same-side quote between two level publishes moves the next
    /// curved quote past the levels the venue routed it on. Replying would be
    /// a `level_slack` strike, so the bot declines until its levels catch up.
    #[tokio::test]
    async fn a_live_curve_declines_rather_than_reply_past_its_levels() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let mut engine = curve_engine(Mode::Live);
        engine.books[0].buy_spread = Some(Spread::Bps(1.0));
        engine.books[0].sell_spread = Some(Spread::Bps(1.0));
        engine.books[0].buy_capacity_debt = Some(RfqCapacity::Exact(U256::from(12_000_000_000u64)));
        let publish = |engine: &mut Engine| {
            let frames = engine.level_frames(&prices, unix_now_ms());
            let MakerFrame::Levels(frame) = frames[0].clone() else {
                panic!("expected levels, got {frames:?}");
            };
            engine
                .published_levels
                .insert(frame.corridor_id.clone(), frame);
        };
        publish(&mut engine);
        let MakerFrame::QuoteResponse(_) =
            engine.respond(exact_input_request("rfq_a"), &prices).await
        else {
            panic!("a quote in line with its levels goes out");
        };
        // 7k of a 20k wallet promised on the bid before the next publish: the
        // next bid starts at f = 0.9 against levels published at f = 0.5.
        engine.reservations.reserve(
            "rfq_big",
            "cngn-usdc",
            true,
            U256::from(7_000_000_000u64),
            unix_now() + 60,
        );
        let MakerFrame::QuoteReject(rej) =
            engine.respond(exact_input_request("rfq_b"), &prices).await
        else {
            panic!("must decline, not reply into a strike");
        };
        assert_eq!(rej.reason, RejectReason::Busy);
        publish(&mut engine);
        let MakerFrame::QuoteResponse(_) =
            engine.respond(exact_input_request("rfq_c"), &prices).await
        else {
            panic!("quotes again once its levels caught up");
        };
    }

    /// The venue judges a reply against the levels it routed on, whatever
    /// priced the reply. Levels published off the curve and a request the
    /// curve can't price (here the reference book has dropped off the feed)
    /// make a flat reply tens of bps worse than those levels: declined, then
    /// answered once the flat levels are out.
    #[tokio::test]
    async fn a_live_curve_declines_a_flat_fallback_past_its_curved_levels() {
        use crate::modules::Mode;
        let mut engine = curve_engine(Mode::Live);
        // A wide spread opens the gap: half way through its holdings the
        // curve answers near the mid, flat answers a full spread off it.
        engine.books[0].buy_spread = Some(Spread::Bps(50.0));
        engine.books[0].sell_spread = Some(Spread::Bps(50.0));
        let publish = |engine: &mut Engine, prices: &PriceCache| {
            let frames = engine.level_frames(prices, unix_now_ms());
            let MakerFrame::Levels(frame) = frames[0].clone() else {
                panic!("expected levels, got {frames:?}");
            };
            engine
                .published_levels
                .insert(frame.corridor_id.clone(), frame);
        };
        publish(&mut engine, &fresh_prices_with_reference());

        let without_reference = fresh_prices();
        let MakerFrame::QuoteReject(rej) = engine
            .respond(exact_input_request("rfq_flat"), &without_reference)
            .await
        else {
            panic!("a flat reply past the curved levels must be declined");
        };
        assert_eq!(rej.reason, RejectReason::Busy);

        publish(&mut engine, &without_reference);
        let MakerFrame::QuoteResponse(_) = engine
            .respond(exact_input_request("rfq_flat_again"), &without_reference)
            .await
        else {
            panic!("answers flat once the levels are flat too");
        };
    }

    #[tokio::test]
    async fn a_live_curve_judges_its_reply_by_the_corridors_own_slack() {
        use crate::modules::Mode;
        let prices = fresh_prices_with_reference();
        let mut engine = curve_engine(Mode::Live);
        engine.books[0].buy_spread = Some(Spread::Bps(1.0));
        engine.books[0].sell_spread = Some(Spread::Bps(1.0));
        engine.books[0].buy_capacity_debt = Some(RfqCapacity::Exact(U256::from(12_000_000_000u64)));
        let frames = engine.level_frames(&prices, unix_now_ms());
        let MakerFrame::Levels(frame) = frames[0].clone() else {
            panic!("expected levels, got {frames:?}");
        };
        engine
            .published_levels
            .insert(frame.corridor_id.clone(), frame);
        engine.reservations.reserve(
            "rfq_big",
            "cngn-usdc",
            true,
            U256::from(7_000_000_000u64),
            unix_now() + 60,
        );
        // The same reply the default slack declines in the test above goes
        // out on a corridor whose handshake allows that much room.
        let accepted = accepted(
            &[],
            vec![wire::CorridorPairFrame {
                slug: engine.books[0].slug.clone(),
                level_slack_bps: Some(500),
                ..Default::default()
            }],
        );
        engine.level_slack_bps = level_slack_by_slug(&accepted);
        let MakerFrame::QuoteResponse(_) =
            engine.respond(exact_input_request("rfq_b"), &prices).await
        else {
            panic!("inside the corridor's slack, so it replies");
        };
    }

    #[test]
    fn level_slack_comes_from_the_handshake_and_defaults_without_it() {
        let accepted = accepted(
            &[],
            vec![
                wire::CorridorPairFrame {
                    slug: "tight".into(),
                    level_slack_bps: Some(2),
                    ..Default::default()
                },
                wire::CorridorPairFrame {
                    slug: "older-venue".into(),
                    level_slack_bps: None,
                    ..Default::default()
                },
            ],
        );
        let mut engine = test_engine();
        engine.level_slack_bps = level_slack_by_slug(&accepted);
        assert_eq!(engine.level_slack_bps("tight"), 2.0);
        assert_eq!(
            engine.level_slack_bps("older-venue"),
            responder::DEFAULT_LEVEL_SLACK_BPS
        );
        assert_eq!(
            engine.level_slack_bps("unassigned"),
            responder::DEFAULT_LEVEL_SLACK_BPS
        );
    }

    #[tokio::test]
    async fn a_firm_quote_signs_a_taker_bound_order_and_reserves_inventory() {
        let mut engine = test_engine();
        let prices = fresh_prices();

        let reply = engine.respond(exact_input_request("rfq_1"), &prices).await;
        let MakerFrame::QuoteResponse(resp) = reply else {
            panic!("expected a firm quote, got {reply:?}");
        };
        // Exact-input contract: the cap echoes, the fee is the golden 1 bps fit.
        assert_eq!(resp.sell_amount, "1000000000");
        assert_eq!(resp.fee_amount, "99990");
        assert_eq!(resp.buy_amount, "979902009");
        assert_eq!(
            resp.signer,
            engine.signer.address().to_string(),
            "EOA maker: signer field is the funding wallet"
        );

        // The signature is a real Permit2 witness sig by the funding wallet
        // over an order whose bytes we can decode enough to check the nonce
        // namespace (word 4 of the tuple head area holds the nonce).
        let sig: [u8; 65] = alloy_primitives::hex::decode(&resp.signature)
            .unwrap()
            .try_into()
            .unwrap();
        let order_bytes = alloy_primitives::hex::decode(&resp.encoded_order).unwrap();
        // abi.encode(LimitOrder): [0]=tuple offset, [1]=info offset, then the
        // OrderInfo block starts at word 6: reactor, swapper, nonce, deadline…
        let nonce_word: [u8; 32] = order_bytes[8 * 32..9 * 32].try_into().unwrap();
        let nonce = U256::from_be_bytes::<32>(nonce_word);
        assert_ne!(
            nonce & (U256::from(1u8) << nonce::RFQ_NONCE_BIT),
            U256::ZERO,
            "RFQ orders mint namespaced nonces"
        );
        let _ = sig;

        // The quote's input is reserved: a second identical request used to
        // inventory-reject (2 × 979902009 > 1.5e9). It now quotes the leftover
        // so the venue can bundle this slice with other makers.
        let reply = engine.respond(exact_input_request("rfq_2"), &prices).await;
        let MakerFrame::QuoteResponse(resp) = reply else {
            panic!("expected a leftover quote, got {reply:?}");
        };
        assert_eq!(resp.buy_amount, "520097991");
        assert_eq!(engine.reservations.len(), 2);
    }

    #[tokio::test]
    async fn a_vault_quote_funds_from_the_vault_and_signs_as_strategy() {
        let vault: Address = "0x00000000000000000000000000000000000000aa"
            .parse()
            .unwrap();
        let mut engine = test_engine();
        engine.vault = Some(vault);
        *engine.trading_epoch.write().unwrap() = 3;
        *engine.vault_policy.write().unwrap() = Some(VaultQuotePolicy {
            settlement: DEBT.parse().unwrap(),
            corridor: COLLATERAL.parse().unwrap(),
            max_input_settlement: U256::MAX,
            max_input_corridor: U256::MAX,
            max_lifetime_secs: 120,
        });
        let prices = fresh_prices();

        let reply = engine
            .respond(exact_input_request("rfq_vault"), &prices)
            .await;
        let MakerFrame::QuoteResponse(resp) = reply else {
            panic!("expected a firm quote, got {reply:?}");
        };
        assert_eq!(
            resp.signer,
            engine.signer.address().to_string(),
            "frame.signer is the strategy EOA, not the vault"
        );
        let order_bytes = alloy_primitives::hex::decode(&resp.encoded_order).unwrap();
        let swapper_word: [u8; 32] = order_bytes[7 * 32..8 * 32].try_into().unwrap();
        let swapper = Address::from_slice(&swapper_word[12..]);
        assert_eq!(swapper, vault, "swapper is the vault");
        let nonce_word: [u8; 32] = order_bytes[8 * 32..9 * 32].try_into().unwrap();
        let nonce = U256::from_be_bytes::<32>(nonce_word);
        assert_eq!(nonce >> 128, U256::from(3u64), "nonce embeds tradingEpoch");
        assert_eq!(
            nonce & (U256::from(1u8) << nonce::RFQ_NONCE_BIT),
            U256::ZERO,
            "vault nonces do not use the EOA RFQ namespace bit"
        );
    }

    #[test]
    fn an_uninitialized_vault_epoch_does_not_clear_loaded_reservations() {
        let mut engine = test_engine();
        engine.vault = Some(
            "0x00000000000000000000000000000000000000aa"
                .parse()
                .unwrap(),
        );
        engine
            .reservations
            .reserve("rfq_disk", "cngn-usdc", true, U256::from(100u64), 9_999_999);
        engine.sync_vault_epoch();
        assert_eq!(
            engine.reservations.len(),
            1,
            "epoch 0 is the pre-RPC sentinel, not a transition"
        );
        assert!(engine.reservations.vault_epoch().is_none());
        *engine.trading_epoch.write().unwrap() = 1;
        engine.sync_vault_epoch();
        assert_eq!(
            engine.reservations.len(),
            1,
            "first real epoch must keep the loaded ledger"
        );
        assert_eq!(engine.reservations.vault_epoch(), Some(1));
    }

    #[test]
    fn a_vault_epoch_bump_drops_live_reservations() {
        let mut engine = test_engine();
        engine.vault = Some(
            "0x00000000000000000000000000000000000000aa"
                .parse()
                .unwrap(),
        );
        *engine.trading_epoch.write().unwrap() = 1;
        engine.sync_vault_epoch();
        engine
            .reservations
            .reserve("rfq_old", "cngn-usdc", true, U256::from(100u64), 9_999_999);
        assert_eq!(engine.reservations.len(), 1);
        *engine.trading_epoch.write().unwrap() = 2;
        engine.sync_vault_epoch();
        assert!(
            engine.reservations.is_empty(),
            "a new tradingEpoch must drop quotes signed under the last one"
        );
    }

    #[test]
    fn vault_level_caps_survive_an_open_reservation() {
        let mut engine = test_engine();
        engine.vault = Some(
            "0x00000000000000000000000000000000000000aa"
                .parse()
                .unwrap(),
        );
        *engine.vault_policy.write().unwrap() = Some(VaultQuotePolicy {
            settlement: DEBT.parse().unwrap(),
            corridor: COLLATERAL.parse().unwrap(),
            max_input_settlement: U256::MAX,
            max_input_corridor: U256::from(1_000_000_000u64),
            max_lifetime_secs: 120,
        });
        engine.reservations.reserve(
            "rfq_open",
            "cngn-usdc",
            false,
            U256::from(400_000_000u64),
            unix_now() + 60,
        );
        let prices = fresh_prices();
        let MakerFrame::Levels(frame) = engine.level_frames(&prices, unix_now_ms())[0].clone()
        else {
            panic!("expected levels");
        };
        assert_eq!(
            frame.asks[0].size, "1000000000",
            "per-order cap applies after the reservation, not to the wallet first"
        );
    }

    const OTHER: &str = "0x0000000000000000000000000000000000000004";

    fn off_pair_book() -> CorridorBook {
        CorridorBook {
            clamped_extra_bps: crate::pricing::clamped::DEFAULT_EXTRA_BPS,
            slug: "other-usdc".into(),
            collateral: OTHER.parse().unwrap(),
            debt: DEBT.parse().unwrap(),
            collateral_decimals: 6,
            debt_decimals: 6,
            buy_spread: Some(Spread::Bps(200.0)),
            sell_spread: Some(Spread::Bps(200.0)),
            buy_capacity_debt: Some(RfqCapacity::Exact(U256::from(1_500_000_000u64))),
            sell_capacity_collateral: Some(RfqCapacity::Exact(U256::from(1_500_000_000u64))),
            feed_url: "http://feed".into(),
            staleness_secs: 240,
            curve: None,
            feed_sides: false,
            off_hours: None,
            issuer_spread: None,
        }
    }

    #[test]
    fn vault_levels_skip_books_outside_the_pair() {
        let mut engine = test_engine();
        engine.vault = Some(
            "0x00000000000000000000000000000000000000aa"
                .parse()
                .unwrap(),
        );
        engine.books.push(off_pair_book());
        let prices = fresh_prices();
        assert!(
            engine.level_frames(&prices, unix_now_ms()).is_empty(),
            "no policy yet → publish nothing"
        );
        *engine.vault_policy.write().unwrap() = Some(VaultQuotePolicy {
            settlement: DEBT.parse().unwrap(),
            corridor: COLLATERAL.parse().unwrap(),
            max_input_settlement: U256::MAX,
            max_input_corridor: U256::MAX,
            max_lifetime_secs: 120,
        });
        let frames = engine.level_frames(&prices, unix_now_ms());
        assert_eq!(frames.len(), 1, "off-pair book must stay unpublished");
        let MakerFrame::Levels(frame) = &frames[0] else {
            panic!("expected levels, got {frames:?}");
        };
        assert_eq!(frame.corridor_id, "cngn-usdc");
    }

    #[tokio::test]
    async fn vault_quote_rejects_a_book_that_shares_only_one_asset() {
        let mut engine = test_engine();
        engine.vault = Some(
            "0x00000000000000000000000000000000000000aa"
                .parse()
                .unwrap(),
        );
        *engine.trading_epoch.write().unwrap() = 3;
        *engine.vault_policy.write().unwrap() = Some(VaultQuotePolicy {
            settlement: DEBT.parse().unwrap(),
            corridor: COLLATERAL.parse().unwrap(),
            max_input_settlement: U256::MAX,
            max_input_corridor: U256::MAX,
            max_lifetime_secs: 120,
        });
        engine.books.push(off_pair_book());
        engine.inventory.set(
            OTHER.parse().unwrap(),
            U256::from(10_000_000_000u64),
            U256::from(10_000_000_000u64),
            unix_now(),
        );
        let mut req = exact_input_request("rfq_off");
        req.corridor_id = "other-usdc".into();
        req.sell_token = OTHER.into();
        req.buy_token = DEBT.into();
        let reply = engine.respond(req, &fresh_prices()).await;
        let MakerFrame::QuoteReject(rej) = reply else {
            panic!("expected reject, got {reply:?}");
        };
        assert_eq!(rej.reason, RejectReason::Busy);
    }

    #[test]
    fn a_failed_fetch_invalidates_the_rfq_cache() {
        let cache = PriceCache::default();
        cache.set(
            "http://feed".into(),
            Quote {
                price: 1.0,
                timestamp: unix_now(),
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
            },
        );
        assert!(cache.get("http://feed").is_some());

        for ago in [2, 1] {
            cache.admit(
                tokio::time::Instant::now() - std::time::Duration::from_secs(ago),
                "http://feed",
                Quote {
                    price: 2.0,
                    timestamp: unix_now() - 1,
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
                },
                unix_now(),
            );
        }
        on_feed_fetch(
            tokio::time::Instant::now(),
            &cache,
            "http://feed",
            Err(anyhow::anyhow!("feed host down")),
        );
        assert!(
            cache.get("http://feed").is_none(),
            "a failed fetch must drop the last print, not hold it"
        );

        on_feed_fetch(
            tokio::time::Instant::now(),
            &cache,
            "http://feed",
            Ok(Quote {
                price: 2.0,
                timestamp: unix_now(),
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
            }),
        );
        assert_eq!(cache.get("http://feed").unwrap().price, 2.0);
    }

    fn test_book() -> CorridorBook {
        CorridorBook {
            clamped_extra_bps: crate::pricing::clamped::DEFAULT_EXTRA_BPS,
            slug: String::new(),
            collateral: COLLATERAL.parse().unwrap(),
            debt: DEBT.parse().unwrap(),
            collateral_decimals: 6,
            debt_decimals: 6,
            buy_spread: Some(Spread::Bps(200.0)),
            sell_spread: Some(Spread::Bps(200.0)),
            buy_capacity_debt: Some(RfqCapacity::Exact(U256::from(1u64))),
            sell_capacity_collateral: Some(RfqCapacity::Exact(U256::from(1u64))),
            feed_url: "http://feed".into(),
            staleness_secs: 240,
            curve: None,
            feed_sides: false,
            off_hours: None,
            issuer_spread: None,
        }
    }

    fn accepted(
        corridors: &[&str],
        pairs: Vec<wire::CorridorPairFrame>,
    ) -> wire::SessionAcceptedFrame {
        wire::SessionAcceptedFrame {
            maker_id: "mk".into(),
            signing_address: "0x00".into(),
            heartbeat_interval_ms: 1_000,
            heartbeat_timeout_ms: 5_000,
            corridors: corridors.iter().map(|s| (*s).to_string()).collect(),
            corridor_pairs: pairs,
            funding_wallets: Vec::new(),
        }
    }

    const A_VAULT: Address = address!("f23712874ab6f973c2761cbfc608529da81d7ae2");
    const ANOTHER_VAULT: Address = address!("4eae04aa25157d35684e958ed0fc22790729be60");

    /// One slot on `chain_id`, naming no signer — the shape an older venue sends.
    fn accepted_funding(chain_id: u64, wallet: &str) -> wire::SessionAcceptedFrame {
        let mut a = accepted(&[], Vec::new());
        a.funding_wallets = vec![wire::MakerWalletFrame {
            chain_id,
            funding_wallet: wallet.into(),
            signing_address: None,
        }];
        a
    }

    /// Several slots on one chain, each naming the signer bound to it, and a
    /// session authenticated as `signer`.
    fn accepted_slots(signer: &str, slots: &[(u64, &str, &str)]) -> wire::SessionAcceptedFrame {
        let mut a = accepted(&[], Vec::new());
        a.signing_address = signer.into();
        a.funding_wallets = slots
            .iter()
            .map(|(chain_id, funding, signing)| wire::MakerWalletFrame {
                chain_id: *chain_id,
                funding_wallet: (*funding).into(),
                signing_address: Some((*signing).to_string()),
            })
            .collect();
        a
    }

    #[test]
    fn a_vault_session_on_the_matching_funding_wallet_quotes() {
        let a = accepted_funding(56, "0xf23712874ab6f973C2761cbFc608529da81D7ae2");
        assert!(vault_session_mismatch(&a, 56, Some(A_VAULT)).is_none());
    }

    #[test]
    fn a_vault_repointed_without_re_enrolling_refuses_the_session() {
        // stitch.toml moved to the new vault; the maker id still funds from
        // the old one, so every level would be published as the old vault's.
        let a = accepted_funding(56, "0x4Eae04Aa25157D35684e958Ed0fC22790729bE60");
        let issue = vault_session_mismatch(&a, 56, Some(A_VAULT)).expect("mismatch");
        assert!(issue.contains("Re-enroll"));
        assert!(issue.to_lowercase().contains("4eae04aa"));
    }

    #[test]
    fn an_eoa_maker_has_nothing_to_compare() {
        let a = accepted_funding(56, "0x4Eae04Aa25157D35684e958Ed0fC22790729bE60");
        assert!(vault_session_mismatch(&a, 56, None).is_none());
    }

    #[test]
    fn a_venue_that_sends_no_binding_leaves_the_check_unarmed() {
        // Older venue: absent is "cannot check", not "mismatch" — refusing
        // would take every vault maker off the market on a rollback.
        let a = accepted(&[], Vec::new());
        assert!(vault_session_mismatch(&a, 56, Some(A_VAULT)).is_none());
        // Same for a binding that covers other chains only.
        let other = accepted_funding(8453, "0xf23712874ab6f973C2761cbFc608529da81D7ae2");
        assert!(vault_session_mismatch(&other, 56, Some(ANOTHER_VAULT)).is_none());
    }

    const SIGNER_A: &str = "0x1b67b8a0fADdE796fFdA75c7932AcBd0a54ca0d3";
    const SIGNER_B: &str = "0x000000000000000000000000000000000000BbBb";

    #[test]
    fn a_second_slot_on_the_chain_does_not_refuse_the_bot_bound_to_the_other() {
        // The venue only holds (chainId, fundingWallet) unique, so one maker
        // can carry both vaults on one chain. Taking the first slot for the
        // chain refused whichever bot happened to sort second.
        let a = accepted_slots(
            SIGNER_A,
            &[
                (56, "0x4Eae04Aa25157D35684e958Ed0fC22790729bE60", SIGNER_B),
                (56, "0xf23712874ab6f973C2761cbFc608529da81D7ae2", SIGNER_A),
            ],
        );
        assert!(vault_session_mismatch(&a, 56, Some(A_VAULT)).is_none());
    }

    #[test]
    fn the_mismatch_names_the_slot_this_signer_is_bound_to() {
        // Signer B funds from the old vault, so pointing its stitch.toml at
        // the new one is still a mismatch — and the message must name B's
        // wallet, not whichever slot came first.
        let a = accepted_slots(
            SIGNER_B,
            &[
                (56, "0xf23712874ab6f973C2761cbFc608529da81D7ae2", SIGNER_A),
                (56, "0x4Eae04Aa25157D35684e958Ed0fC22790729bE60", SIGNER_B),
            ],
        );
        let issue = vault_session_mismatch(&a, 56, Some(A_VAULT)).expect("mismatch");
        assert!(issue.to_lowercase().contains("4eae04aa"));
    }

    #[test]
    fn several_slots_and_no_signer_match_leaves_the_check_unarmed() {
        // Nothing says which slot is ours; refusing would take a maker the
        // venue already authenticated off the market.
        let mut a = accepted_slots(
            SIGNER_A,
            &[
                (56, "0x4Eae04Aa25157D35684e958Ed0fC22790729bE60", SIGNER_B),
                (56, "0x000000000000000000000000000000000000cCcC", SIGNER_B),
            ],
        );
        assert!(vault_session_mismatch(&a, 56, Some(A_VAULT)).is_none());
        // Same when the venue predates the per-slot signer entirely.
        for w in &mut a.funding_wallets {
            w.signing_address = None;
        }
        assert!(vault_session_mismatch(&a, 56, Some(A_VAULT)).is_none());
    }

    #[test]
    fn bind_requires_pair_and_chain_not_list_cardinality() {
        let book = test_book();
        let one_unrelated = accepted(
            &["nvda-usdg-robinhood"],
            vec![wire::CorridorPairFrame {
                slug: "nvda-usdg-robinhood".into(),
                chain_id: 4663,
                collateral_token: "0x0000000000000000000000000000000000000099".into(),
                debt_token: "0x0000000000000000000000000000000000000098".into(),
                level_slack_bps: None,
            }],
        );
        assert!(
            bind_assigned_book(&book, &one_unrelated, 8453).is_none(),
            "one assigned corridor is not a pair match"
        );

        let tokens_wrong_chain = accepted(
            &["cngn-usdc-base"],
            vec![wire::CorridorPairFrame {
                slug: "cngn-usdc-base".into(),
                chain_id: 56,
                collateral_token: COLLATERAL.into(),
                debt_token: DEBT.into(),
                level_slack_bps: None,
            }],
        );
        assert!(bind_assigned_book(&book, &tokens_wrong_chain, 8453).is_none());

        let tokens_ok = accepted(
            &["cngn-usdc-base"],
            vec![wire::CorridorPairFrame {
                slug: "cngn-usdc-base".into(),
                chain_id: 8453,
                collateral_token: COLLATERAL.into(),
                debt_token: DEBT.into(),
                level_slack_bps: None,
            }],
        );
        let bound = bind_assigned_book(&book, &tokens_ok, 8453).unwrap();
        assert_eq!(bound.slug, "cngn-usdc-base");
    }

    #[tokio::test]
    async fn quote_expired_retains_inventory_for_the_signed_authorization() {
        let mut engine = test_engine();
        let prices = fresh_prices();
        let first = engine.respond(exact_input_request("rfq_1"), &prices).await;
        assert!(matches!(first, MakerFrame::QuoteResponse(_)));
        assert_eq!(engine.reservations.len(), 1);

        let none = engine
            .dispatch(
                VenueFrame::QuoteExpired(QuoteExpiredFrame {
                    rfq_id: "rfq_1".into(),
                }),
                &prices,
            )
            .await;
        assert!(none.is_none());
        assert_eq!(engine.reservations.len(), 1);

        let second = engine.respond(exact_input_request("rfq_2"), &prices).await;
        let MakerFrame::QuoteResponse(resp) = second else {
            panic!("expected only the unreserved remainder after cancellation, got {second:?}");
        };
        assert_eq!(resp.buy_amount, "520097991");
        assert_eq!(engine.reservations.len(), 2);
    }

    #[tokio::test]
    async fn cancellation_replay_and_stale_results_cannot_release_an_exposed_quote() {
        let dir = temp_dir("st01-replay");
        let path = dir.join(RESERVATIONS_FILE);
        let mut engine = test_engine();
        engine.reservations = Reservations::with_persist_path(&path);
        let prices = fresh_prices();
        let MakerFrame::QuoteResponse(quote) = engine
            .dispatch(
                VenueFrame::QuoteRequest(exact_input_request("old")),
                &prices,
            )
            .await
            .unwrap()
        else {
            panic!("expected a real signed quote");
        };
        let encoded = alloy_primitives::hex::decode(&quote.encoded_order).unwrap();
        let deadline = U256::from_be_slice(&encoded[9 * 32..10 * 32]).to::<u64>();
        let input: U256 = quote.buy_amount.parse().unwrap();

        // Replay can deliver the cancellation before selection. Later stale
        // losing results and duplicate cancellations must not erase the claim.
        for json in [
            r#"{"type":"quoteExpired","rfqId":"old"}"#,
            r#"{"type":"quoteResult","rfqId":"old","result":"selected"}"#,
            r#"{"type":"quoteResult","rfqId":"old","result":"late"}"#,
            r#"{"type":"quoteResult","rfqId":"old","result":"lost_price"}"#,
            r#"{"type":"quoteExpired","rfqId":"old"}"#,
        ] {
            engine
                .dispatch(serde_json::from_str(json).unwrap(), &prices)
                .await;
            assert_eq!(
                engine.reservations.reserved("cngn-usdc", true, unix_now()),
                input
            );
        }
        let counter = engine.counter;
        assert!(matches!(
            engine.respond(exact_input_request("old"), &prices).await,
            MakerFrame::QuoteReject(_)
        ));
        assert_eq!(
            engine.counter, counter,
            "a duplicate must not sign another nonce"
        );

        // New Engine simulates process restart, not just a socket reconnect.
        let mut restarted = test_engine();
        restarted.reservations = Reservations::load(&path, unix_now()).unwrap();
        restarted
            .dispatch(
                serde_json::from_str(r#"{"type":"quoteResult","rfqId":"old","result":"invalid"}"#)
                    .unwrap(),
                &prices,
            )
            .await;
        assert_eq!(
            restarted.reservations.reserved("cngn-usdc", true, deadline),
            input
        );
        assert_eq!(
            restarted
                .reservations
                .reserved("cngn-usdc", true, deadline + 29),
            input
        );
        assert_eq!(
            restarted
                .reservations
                .reserved("cngn-usdc", true, deadline + 30),
            U256::ZERO
        );
        restarted.reservations.prune(deadline + 30);
        assert!(Reservations::load(&path, deadline + 30).unwrap().is_empty());
        assert!(matches!(
            restarted.respond(exact_input_request("new"), &prices).await,
            MakerFrame::QuoteResponse(_)
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn selected_quote_ignores_every_losing_result() {
        let mut engine = test_engine();
        let prices = fresh_prices();
        assert!(matches!(
            engine
                .respond(exact_input_request("selected"), &prices)
                .await,
            MakerFrame::QuoteResponse(_)
        ));
        for result in [
            "selected",
            "selected",
            "no_quote",
            "invalid",
            "late",
            "lost_price",
        ] {
            engine
                .dispatch(
                    VenueFrame::QuoteResult(QuoteResultFrame {
                        rfq_id: "selected".into(),
                        result: result.into(),
                    }),
                    &prices,
                )
                .await;
            assert_eq!(engine.reservations.len(), 1);
        }
    }

    #[test]
    fn interval_levels_emit_before_any_flush() {
        assert!(
            should_emit_interval_levels(None, false),
            "a new session must publish on the first interval tick"
        );
    }

    #[test]
    fn trailing_due_only_after_the_deadline() {
        assert!(!trailing_due(None), "no timer is not due");
        let later = tokio::time::Instant::now() + LEVELS_INTERVAL;
        assert!(!trailing_due(Some(later)), "a future deadline must wait");
        let past = tokio::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(1))
            .expect("tokio clock allows a 1ms rewind");
        assert!(trailing_due(Some(past)));
    }

    #[test]
    fn empty_levels_send_does_not_suppress_interval() {
        assert!(
            should_emit_interval_levels(recorded_levels_flush(&[]), false),
            "sending no frames is not a flush; the next tick must still try"
        );
        assert!(
            !should_emit_interval_levels(recorded_levels_flush(&["cngn-usdc".into()]), false),
            "an actual send suppresses the immediate interval tick"
        );
    }

    #[test]
    fn partial_expiry_flush_still_suppresses_the_interval() {
        let mut pending = HashSet::from(["sent".to_string(), "dark".to_string()]);
        drop_emitted_pending(&mut pending, &["sent".into()]);
        assert_eq!(pending, HashSet::from(["dark".to_string()]));
        assert!(
            recorded_levels_flush(&["sent".into()]).is_some(),
            "21 published books plus a dark sibling must still stamp the rate budget"
        );
    }

    #[test]
    fn interval_reschedules_to_the_end_of_the_expiry_window() {
        assert!(
            interval_delay_after_expiry_flush(None).is_none(),
            "no expiry flush means the interval keeps its phase"
        );
        let just_now = tokio::time::Instant::now();
        let delay = interval_delay_after_expiry_flush(Some(just_now))
            .expect("a fresh expiry flush must delay the next tick");
        assert!(delay <= LEVELS_INTERVAL);
        assert!(delay > std::time::Duration::ZERO);
        let aged = tokio::time::Instant::now()
            .checked_sub(LEVELS_INTERVAL + std::time::Duration::from_millis(1))
            .expect("tokio clock allows a 1s rewind");
        assert!(interval_delay_after_expiry_flush(Some(aged)).is_none());
    }

    fn window_with(batches: &[OutboundBatch]) -> RateWindow {
        RateWindow {
            batches: batches.to_vec(),
        }
    }

    fn batch(at: tokio::time::Instant, frames: usize) -> OutboundBatch {
        OutboundBatch { at, frames }
    }

    #[test]
    fn trailing_skips_only_when_the_window_would_trip_the_cap() {
        assert!(
            !should_skip_trailing_for_rate_budget(&RateWindow::default(), 21),
            "reconnect replay with no prior send must still flush"
        );
        let now = tokio::time::Instant::now();
        let interval = window_with(&[batch(now, 21)]);
        assert!(
            !should_skip_trailing_for_rate_budget(&interval, 1),
            "one corrected corridor after a 21-book interval must still fit"
        );
        assert!(
            should_skip_trailing_for_rate_budget(&interval, 21),
            "a second full book in the same second trips the 40/s cap"
        );
        let aged = tokio::time::Instant::now()
            .checked_sub(LEVELS_INTERVAL + std::time::Duration::from_millis(1))
            .expect("tokio clock allows a 1s rewind");
        assert!(!should_skip_trailing_for_rate_budget(
            &window_with(&[batch(aged, 21), batch(aged, 21)]),
            21
        ));
    }

    #[test]
    fn rate_window_keeps_every_expiry_batch() {
        let now = tokio::time::Instant::now();
        let two = window_with(&[batch(now, 14), batch(now, 14)]);
        assert!(
            should_skip_trailing_for_rate_budget(&two, 14),
            "14 + 14 + 14 is 42 and must wait"
        );
        let last_only = window_with(&[batch(now, 14)]);
        assert!(
            !should_skip_trailing_for_rate_budget(&last_only, 14),
            "a last-batch snapshot would wrongly allow the third 14"
        );
    }

    #[test]
    fn rate_budget_counts_only_corridors_that_can_emit() {
        let mut engine = test_engine();
        let prices = fresh_prices();
        let pending = HashSet::from(["cngn-usdc".to_string(), "dark".to_string()]);
        let ready = ready_level_slugs(&mut engine, &prices, Some(&pending));
        assert_eq!(ready, vec!["cngn-usdc".to_string()]);
        let now = tokio::time::Instant::now();
        let almost_full = window_with(&[batch(now, 39)]);
        assert!(
            should_skip_trailing_for_rate_budget(&almost_full, pending.len()),
            "counting dark slugs would wrongly defer"
        );
        assert!(
            !should_skip_trailing_for_rate_budget(&almost_full, ready.len()),
            "one healthy corridor plus 39 must still fit"
        );
    }

    #[test]
    fn dark_pending_keeps_trailing_armed() {
        assert!(
            next_trailing_for_dark_pending(&HashSet::from(["cngn-usdc".into()]), &[]).is_some(),
            "a dark expiry must retry, not wait for the next interval"
        );
        assert!(next_trailing_for_dark_pending(&HashSet::new(), &[]).is_none());
        assert!(next_trailing_for_dark_pending(
            &HashSet::from(["cngn-usdc".into()]),
            &["cngn-usdc".into()]
        )
        .is_none());
    }

    #[test]
    fn no_op_quote_expired_does_not_arm_trailing() {
        let mut pending = HashSet::new();
        assert!(
            trailing_after_quote_expired(&mut pending, None).is_none(),
            "a replay notice with no local reservation must not block the first interval tick"
        );
        assert!(pending.is_empty());
        assert!(trailing_after_quote_expired(&mut pending, Some("cngn-usdc".into())).is_some());
        assert_eq!(pending, HashSet::from(["cngn-usdc".to_string()]));
    }

    #[test]
    fn rate_window_includes_quote_replies() {
        let now = tokio::time::Instant::now();
        let window = window_with(&[batch(now, 20), batch(now, 1)]);
        assert!(
            should_skip_trailing_for_rate_budget(&window, 20),
            "20 levels + 1 quote + 20 expiry is 41 and trips admitMessage"
        );
    }

    #[test]
    fn deferred_trailing_waits_until_enough_batches_age_out() {
        assert!(next_trailing_after_budget(&RateWindow::default(), 21).is_none());
        let now = tokio::time::Instant::now();
        let later = now + std::time::Duration::from_millis(10);
        let window = window_with(&[batch(now, 21), batch(later, 1)]);
        let due = next_trailing_after_budget(&window, 21).expect("21 + 21 needs room");
        assert_eq!(due, now + LEVELS_INTERVAL);
        let three = window_with(&[batch(now, 14), batch(later, 14)]);
        let due = next_trailing_after_budget(&three, 14).expect("42 needs the first 14 to age out");
        assert_eq!(due, now + LEVELS_INTERVAL);
    }

    #[test]
    fn interval_levels_skip_when_trailing_flush_pending() {
        let aged = tokio::time::Instant::now()
            .checked_sub(LEVELS_INTERVAL + std::time::Duration::from_millis(1))
            .expect("tokio clock allows a 1s rewind");
        assert!(
            !should_emit_interval_levels(Some(aged), true),
            "a pending expiry debounce must win over the interval tick"
        );
    }

    #[test]
    fn interval_levels_skip_when_quote_expired_just_flushed() {
        let just_now = tokio::time::Instant::now();
        assert!(
            !should_emit_interval_levels(Some(just_now), false),
            "an immediate interval tick must not double the quoteExpired book"
        );
        let aged = tokio::time::Instant::now()
            .checked_sub(LEVELS_INTERVAL + std::time::Duration::from_millis(1))
            .expect("tokio clock allows a 1s rewind");
        assert!(should_emit_interval_levels(Some(aged), false));
    }

    #[tokio::test]
    async fn quote_expired_preserves_reserved_published_level_depth() {
        let mut engine = test_engine();
        let prices = fresh_prices();
        let now_ms = unix_now_ms();

        let MakerFrame::Levels(full) = engine.level_frames(&prices, now_ms)[0].clone() else {
            panic!("expected a levels frame before any quote");
        };
        let full_bid: u128 = full.bids[0].size.parse().unwrap();

        let _ = engine.respond(exact_input_request("rfq_1"), &prices).await;
        let MakerFrame::Levels(reserved) = engine.level_frames(&prices, now_ms)[0].clone() else {
            panic!("expected a levels frame while reserved");
        };
        let reserved_bid: u128 = reserved.bids[0].size.parse().unwrap();
        assert!(
            reserved_bid < full_bid,
            "an open quote must shrink published bid depth"
        );

        let _ = engine
            .dispatch(
                VenueFrame::QuoteExpired(QuoteExpiredFrame {
                    rfq_id: "rfq_1".into(),
                }),
                &prices,
            )
            .await;
        let MakerFrame::Levels(restored) = engine.level_frames(&prices, now_ms)[0].clone() else {
            panic!("expected a levels frame after quoteExpired");
        };
        assert_eq!(
            restored.bids[0].size.parse::<u128>().unwrap(),
            reserved_bid,
            "closing the accept window cannot restore executable inventory"
        );
    }

    #[tokio::test]
    async fn a_live_curve_keeps_recall_levels_and_quotes_separate_from_liquid_inventory() {
        let mut engine = curve_engine(crate::modules::Mode::Live);
        let dir = temp_dir("curve-recall");
        // Price first, clock second: a print stamped after `now_ms` reads as
        // dated ahead of the bot and publishes no levels, which a second
        // boundary between the two reads used to trigger.
        let prices = fresh_prices_with_reference();
        let now = unix_now();
        let now_ms = unix_now_ms();
        let config = crate::perps::PerpsConfig {
            enabled: true,
            recall_enabled: true,
            assignment_id: "celo-idrx".into(),
            bot_id: "stitch-celo-2".into(),
            revision: "one".into(),
            ..Default::default()
        };
        let book = &mut engine.books[0];
        book.slug = "idrx-usdt".into();
        book.collateral_decimals = 2;
        book.sell_capacity_collateral = Some(RfqCapacity::Exact(U256::from(150_000)));
        engine.chain_id = 42220;
        // A collateral-heavy wallet prices liquid asks below the flat recall ask.
        engine.inventory.set(
            book.collateral,
            U256::from(800_000),
            U256::from(800_000),
            now,
        );
        engine.inventory.set(
            book.debt,
            U256::from(2_000_000_000u64),
            U256::from(2_000_000_000u64),
            now,
        );
        let book = book.clone();
        let executor = "0x00000000000000000000000000000000000000aa";
        let price_limit = "500500000000000000000000";
        crate::perps::recall::cache(
            &dir,
            serde_json::json!({
                "control": {"revision": config.revision}, "effectiveMode": "live",
                "assignment": {"id": config.assignment_id, "botId": config.bot_id},
                "recall": {
                    "enabled": true, "reservedCollateralAtoms": "0", "operations": [],
                    "position": {"pauseReason": null, "observedAt": format_iso_ms(now_ms),
                        "recallableAtoms": "150000", "recallMaxPrice30": price_limit},
                    "manifest": {"version": 2, "chainId": engine.chain_id,
                        "assignment": {"fundingWallet": format!("{:#x}", engine.signer.address())},
                        "assets": {"collateral": {"address": format!("{:#x}", book.collateral)},
                            "payment": {"address": format!("{:#x}", book.debt)}},
                        "limits": {"quoteAtoms": "150000"},
                        "contracts": {"executor": {"address": executor}}}
                }
            }),
            now_ms,
        )
        .unwrap();
        engine.recall = Some(crate::perps::recall::Runtime::load(&config, &dir, now).unwrap());
        let MakerFrame::Levels(levels) = engine.level_frames(&prices, now_ms)[0].clone() else {
            panic!("expected levels");
        };
        assert_eq!(levels.recall_asks.len(), 1);
        assert_eq!(levels.asks.len(), responder::CURVE_LEVEL_ROWS as usize);
        engine
            .published_levels
            .insert(book.slug.clone(), levels.clone());

        // After liquid inventory leaves the wallet, only the separate recall
        // levels remain. The last liquid curve must not price this response.
        engine
            .inventory
            .set(book.collateral, U256::ZERO, U256::ZERO, now);
        let MakerFrame::Levels(recall_only) = engine.level_frames(&prices, now_ms)[0].clone()
        else {
            panic!("expected recall levels");
        };
        assert!(recall_only.asks.is_empty());
        assert_eq!(recall_only.recall_asks.len(), 1);
        assert_eq!(recall_only.recall_asks[0].size, levels.recall_asks[0].size);
        assert_eq!(
            recall_only.recall_asks[0].rate_ray,
            levels.recall_asks[0].rate_ray
        );
        let mut req = exact_input_request("curve-recall");
        req.chain_id = engine.chain_id;
        req.corridor_id = book.slug.clone();
        req.sell_token = format!("{:#x}", book.debt);
        req.buy_token = format!("{:#x}", book.collateral);
        req.sell_amount = None;
        req.buy_amount = Some("100000".into());
        req.recall = Some(wire::RecallOffer {
            route: "gmx-recall-v1".into(),
            assignment_id: config.assignment_id.clone(),
            executor: executor.into(),
            created_at: now,
            accept_by: format_iso_ms((now + 60) * 1000),
            settle_by: format_iso_ms((now + 90) * 1000),
            capacity_atoms: "150000".into(),
            max_recall_price: price_limit.into(),
            revision: 1,
        });
        let expected = decide_quote(
            &book,
            &req,
            1.0,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            &crate::perps::recall::inventory(book.collateral, U256::from(150_000)),
        )
        .unwrap();
        assert!(
            responder::worse_than_levels_bps(
                &expected,
                &levels,
                book.debt_decimals,
                book.collateral_decimals
            )
            .unwrap()
                > engine.level_slack_bps(&book.slug)
        );
        let reply = engine.respond(req, &prices).await;
        let MakerFrame::QuoteResponse(reply) = reply else {
            panic!("recall must not be rejected against liquid curve levels: {reply:?}");
        };
        assert_eq!(reply.sell_amount, expected.sell_amount.to_string());
        assert_eq!(reply.buy_amount, expected.buy_amount.to_string());
        assert_eq!(reply.expires_at, format_iso_ms((now + 60) * 1000));
        assert!(reply.recall.is_some());
        assert!(engine
            .recall
            .as_ref()
            .unwrap()
            .has_reservation("curve-recall"));
        assert!(engine.reservations.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn recall_results_update_the_separate_ledger_without_releasing_exposed_quotes() {
        for result in ["lost_price", "invalid", "no_quote", "late"] {
            for exposure in ["unselected", "selected", "expired"] {
                let mut engine = test_engine();
                let dir = temp_dir(&format!("recall-{result}-{exposure}"));
                let config = crate::perps::PerpsConfig {
                    enabled: true,
                    recall_enabled: true,
                    ..Default::default()
                };
                let mut recall =
                    crate::perps::recall::Runtime::load(&config, &dir, unix_now()).unwrap();
                recall
                    .reserve(
                        "recall",
                        "idrx",
                        engine.books[0].collateral,
                        U256::from(400),
                        unix_now() + 90,
                    )
                    .unwrap();
                engine.recall = Some(recall);
                let prices = fresh_prices();
                // A replay cannot substitute a liquid quote for this signed recall.
                assert!(matches!(
                    engine.respond(exact_input_request("recall"), &prices).await,
                    MakerFrame::QuoteReject(QuoteRejectFrame {
                        reason: RejectReason::Busy,
                        ..
                    })
                ));
                if exposure == "selected" {
                    engine
                        .dispatch(
                            VenueFrame::QuoteResult(QuoteResultFrame {
                                rfq_id: "recall".into(),
                                result: "selected".into(),
                            }),
                            &prices,
                        )
                        .await;
                } else if exposure == "expired" {
                    engine
                        .dispatch(
                            VenueFrame::QuoteExpired(QuoteExpiredFrame {
                                rfq_id: "recall".into(),
                            }),
                            &prices,
                        )
                        .await;
                }
                // Only ordinary orders enter Permit2 fill tracking. Releasing
                // a confirmed liquid fill must leave the recall hold intact.
                let nonce = U256::from(7);
                engine.reservations.reserve_order(
                    "liquid",
                    "idrx",
                    false,
                    U256::from(100),
                    unix_now() + 90,
                    COLLATERAL,
                    nonce,
                );
                engine.reservations.mark_exposed("liquid");
                engine.publish_fill_watch(unix_now());
                assert_eq!(engine.fills.watched(), vec![nonce]);
                engine.fills.saw_spent(vec![nonce]);
                engine.release_fills(unix_now());
                assert!(engine.reservations.is_empty());
                assert!(engine.recall.as_ref().unwrap().has_reservation("recall"));
                for _ in 0..2 {
                    engine
                        .dispatch(
                            VenueFrame::QuoteResult(QuoteResultFrame {
                                rfq_id: "recall".into(),
                                result: result.into(),
                            }),
                            &prices,
                        )
                        .await;
                }
                assert_eq!(
                    engine.recall.as_ref().unwrap().has_reservation("recall"),
                    exposure != "unselected"
                );
                assert!(engine.reservations.is_empty());
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn quote_result_releases_inventory_except_selected() {
        let mut engine = test_engine();
        let prices = fresh_prices();

        let _ = engine.respond(exact_input_request("rfq_1"), &prices).await;
        assert_eq!(engine.reservations.len(), 1);
        let none = engine
            .dispatch(
                VenueFrame::QuoteResult(QuoteResultFrame {
                    rfq_id: "rfq_1".into(),
                    result: "lost_price".into(),
                }),
                &prices,
            )
            .await;
        assert!(none.is_none());
        assert!(
            engine.reservations.is_empty(),
            "lost_price must drop the reservation"
        );

        let _ = engine.respond(exact_input_request("rfq_2"), &prices).await;
        let _ = engine
            .dispatch(
                VenueFrame::QuoteResult(QuoteResultFrame {
                    rfq_id: "rfq_2".into(),
                    result: "no_quote".into(),
                }),
                &prices,
            )
            .await;
        assert!(engine.reservations.is_empty());

        let _ = engine.respond(exact_input_request("rfq_3"), &prices).await;
        let _ = engine
            .dispatch(
                VenueFrame::QuoteResult(QuoteResultFrame {
                    rfq_id: "rfq_3".into(),
                    result: "selected".into(),
                }),
                &prices,
            )
            .await;
        assert_eq!(
            engine.reservations.len(),
            1,
            "selected stays reserved until signed deadline plus skew"
        );
    }

    #[tokio::test]
    async fn stale_or_missing_feeds_reject_and_publish_no_levels() {
        let mut engine = test_engine();

        // No price at all yet.
        let empty = PriceCache::default();
        let reply = engine.respond(exact_input_request("rfq_1"), &empty).await;
        let MakerFrame::QuoteReject(rej) = reply else {
            panic!("expected reject, got {reply:?}");
        };
        assert_eq!(rej.reason, RejectReason::StaleFeed);
        assert!(engine.level_frames(&empty, unix_now_ms()).is_empty());

        // A price far older than the staleness window.
        let stale = PriceCache::default();
        stale.set(
            "http://feed".into(),
            Quote {
                price: 1.0,
                timestamp: unix_now().saturating_sub(3_600),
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
            },
        );
        let reply = engine.respond(exact_input_request("rfq_2"), &stale).await;
        let MakerFrame::QuoteReject(rej) = reply else {
            panic!("expected reject, got {reply:?}");
        };
        assert_eq!(rej.reason, RejectReason::StaleFeed);
        assert!(engine.level_frames(&stale, unix_now_ms()).is_empty());
        assert!(engine.reservations.is_empty(), "rejects reserve nothing");
    }

    #[tokio::test]
    async fn wrong_chain_or_corridor_rejects_busy() {
        let mut engine = test_engine();
        let prices = fresh_prices();

        let mut req = exact_input_request("rfq_1");
        req.chain_id = 1;
        let MakerFrame::QuoteReject(rej) = engine.respond(req, &prices).await else {
            panic!("expected reject");
        };
        assert_eq!(rej.reason, RejectReason::Busy);

        let mut req = exact_input_request("rfq_2");
        req.sell_token = "0x0000000000000000000000000000000000000099".into();
        req.buy_token = "0x0000000000000000000000000000000000000098".into();
        req.corridor_id = "kes-usdt".into();
        let MakerFrame::QuoteReject(rej) = engine.respond(req, &prices).await else {
            panic!("expected reject");
        };
        assert_eq!(rej.reason, RejectReason::Busy);

        // A mistyped slug still quotes when the tokens match the book.
        let mut req = exact_input_request("rfq_3");
        req.corridor_id = "kes-usdt".into();
        let MakerFrame::QuoteResponse(_) = engine.respond(req, &prices).await else {
            panic!("tokens should bind the book");
        };
    }

    #[tokio::test]
    async fn deadlines_never_exceed_max_expires_at() {
        let mut engine = test_engine();
        let prices = fresh_prices();

        // Sub-second maxExpiresAt on purpose: the signed deadline floors to
        // whole seconds, and the quote expiry must stay within *that*, not
        // the raw millisecond bound (quote_outlives_order otherwise).
        let mut req = exact_input_request("rfq_1");
        req.max_expires_at = format_iso_ms(unix_now_ms() + 4_500);
        let max_expires_ms = parse_iso_ms(&req.max_expires_at).unwrap();
        let MakerFrame::QuoteResponse(resp) = engine.respond(req, &prices).await else {
            panic!("expected a firm quote");
        };
        let expires_ms = parse_iso_ms(&resp.expires_at).unwrap();
        assert!(
            expires_ms <= max_expires_ms,
            "quote expiry within the bound"
        );

        // Decode the signed deadline (OrderInfo word 9: reactor, swapper,
        // nonce, deadline) and pin the validator's invariant directly.
        let order_bytes = alloy_primitives::hex::decode(&resp.encoded_order).unwrap();
        let deadline_word: [u8; 32] = order_bytes[9 * 32..10 * 32].try_into().unwrap();
        let deadline_secs = U256::from_be_bytes::<32>(deadline_word).to::<u64>();
        assert!(
            expires_ms <= deadline_secs * 1_000,
            "quote expiry ({expires_ms}) must not outlive the signed deadline ({deadline_secs}s)"
        );

        // An already-expired maxExpiresAt is unquotable.
        let mut req = exact_input_request("rfq_2");
        req.max_expires_at = "2020-01-01T00:00:00.000Z".into();
        let MakerFrame::QuoteReject(rej) = engine.respond(req, &prices).await else {
            panic!("expected reject");
        };
        assert_eq!(rej.reason, RejectReason::Busy);

        // A request delivered past its replyBy (stalled socket) can only be
        // classified late by the venue — never sign or reserve for it.
        let reservations_before = engine.reservations.len();
        let mut req = exact_input_request("rfq_3");
        req.reply_by = format_iso_ms(unix_now_ms() - 1_000);
        let MakerFrame::QuoteReject(rej) = engine.respond(req, &prices).await else {
            panic!("expected reject");
        };
        assert_eq!(rej.reason, RejectReason::Busy);
        assert_eq!(
            engine.reservations.len(),
            reservations_before,
            "late requests reserve nothing"
        );
    }

    #[test]
    fn the_signature_recovers_to_the_funding_wallet() {
        // Sanity-tie the engine's signer to the recover path used on-chain.
        let engine = test_engine();
        let digest = alloy_primitives::keccak256(b"probe");
        let sig = futures_executor_block_on_sign(&engine.signer, digest);
        assert_eq!(
            recover_address(digest, &sig).unwrap(),
            engine.signer.address()
        );
    }

    /// Tiny helper: LocalSigner's sign is synchronous under the hood, so a
    /// current-thread block_on is enough for a unit test.
    fn futures_executor_block_on_sign(
        signer: &DynSigner,
        digest: alloy_primitives::B256,
    ) -> [u8; 65] {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(signer.sign_digest(digest))
            .unwrap()
    }

    #[test]
    fn inventory_cache_drops_stale_readings() {
        let cache = InventoryCache::default();
        let token: Address = "0x0000000000000000000000000000000000000001"
            .parse()
            .unwrap();
        cache.set(token, U256::from(100u64), U256::from(100u64), 1_000);

        assert_eq!(
            cache.view(1_000 + INVENTORY_TTL_SECS).funded(token),
            Some(U256::from(100u64)),
            "a reading at the TTL edge is still usable"
        );
        assert_eq!(
            cache.view(1_000 + INVENTORY_TTL_SECS + 1).funded(token),
            None,
            "one second past the TTL fails closed"
        );
        assert_eq!(
            cache.view(1_000).funded(
                "0x0000000000000000000000000000000000000002"
                    .parse()
                    .unwrap()
            ),
            None,
            "an unread token is not inventable"
        );
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stitch-instance-{}-{}-{tag}",
            std::process::id(),
            unix_now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_configured_name_is_the_instance_id() {
        let dir = temp_dir("configured");
        assert_eq!(
            resolve_instance_id(Some("  bsc-cngn  "), Some(&dir)).as_deref(),
            Some("bsc-cngn"),
            "trimmed, so a stray space in stitch.toml is not a different bot"
        );
        assert!(
            !dir.join(INSTANCE_ID_FILE).exists(),
            "a configured name needs nothing persisted"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_generated_instance_id_survives_a_restart() {
        // The property that matters: the same bot reconnecting reclaims its own
        // venue session. A fresh id per process would leave the old socket to
        // time out and let restarts pile sockets up.
        let dir = temp_dir("generated");
        let first = resolve_instance_id(None, Some(&dir)).expect("generated");
        let second = resolve_instance_id(None, Some(&dir)).expect("reused");
        assert_eq!(first, second);
        assert_eq!(
            std::fs::read_to_string(dir.join(INSTANCE_ID_FILE))
                .unwrap()
                .trim(),
            first
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn two_bots_generate_different_instance_ids() {
        // Separate config directories are separate bots, which is the whole
        // point: they must not collide and evict each other at the venue.
        let a = temp_dir("bot-a");
        let b = temp_dir("bot-b");
        assert_ne!(
            resolve_instance_id(None, Some(&a)),
            resolve_instance_id(None, Some(&b))
        );
        std::fs::remove_dir_all(&a).ok();
        std::fs::remove_dir_all(&b).ok();
    }

    #[test]
    fn an_empty_or_absent_source_falls_back_to_no_instance_id() {
        // No config dir and nothing configured: the venue's own fallback (one
        // session per credential chain) beats an id that changes every restart.
        assert_eq!(resolve_instance_id(None, None), None);
        assert_eq!(resolve_instance_id(Some("   "), None), None);

        // An empty file is treated as absent, and replaced.
        let dir = temp_dir("empty-file");
        std::fs::write(dir.join(INSTANCE_ID_FILE), "\n").unwrap();
        assert!(resolve_instance_id(None, Some(&dir)).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rfq_api_key_falls_back_to_the_sibling_file() {
        let dir = std::env::temp_dir().join(format!(
            "stitch-rfq-key-{}-{}",
            std::process::id(),
            "sibling"
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("rfq-api.key"), "  tx_live_from_file  \n").unwrap();
        let key = load_rfq_api_key_from("STITCH_RFQ_API_KEY_UNSET_FOR_TEST", Some(&dir)).unwrap();
        assert_eq!(key, "tx_live_from_file");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unstaged_credential_is_no_key_rather_than_a_hard_error() {
        // `deploy/stitch.service` picks the maker key up with `ImportCredential=`,
        // which stages nothing when the credential store has no match — so
        // `STITCH_RFQ_API_KEY_FILE` points at a path that does not exist. The
        // loader has to read that as "no key" so `maybe_spawn` logs, skips the
        // responder, and leaves the bot's other legs running. A bot still
        // waiting on `stitch connect`, or a limit-taker-only one, lands here.
        let dir = std::env::temp_dir().join(format!(
            "stitch-rfq-key-{}-{}",
            std::process::id(),
            "unstaged"
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let var = "STITCH_RFQ_API_KEY_UNSTAGED_CRED_TEST";
        // No sibling `rfq-api.key` either, which is the systemd layout.
        std::env::set_var(format!("{var}_FILE"), dir.join("never-staged"));
        let err = load_rfq_api_key_from(var, Some(&dir))
            .expect_err("an unstaged credential is not a usable key");
        assert!(err.to_string().contains(var), "{err}");

        // An empty staged file reads the same way, so a hand-rolled unit that
        // provisions a blank source degrades identically.
        let blank = dir.join("blank-credential");
        std::fs::write(&blank, "").unwrap();
        std::env::set_var(format!("{var}_FILE"), &blank);
        assert!(load_rfq_api_key_from(var, Some(&dir)).is_err());

        std::env::remove_var(format!("{var}_FILE"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn api_key_configured_matches_what_the_loader_would_accept() {
        let dir = std::env::temp_dir().join(format!("stitch-rfq-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("maker.key");
        std::fs::write(&good, "tx_live_secret\n").unwrap();
        let blank = dir.join("blank.key");
        std::fs::write(&blank, "   \n").unwrap();
        let missing = dir.join("gone.key");
        let none = |_: &str| None;
        let only =
            |name: &'static str, value: String| move |n: &str| (n == name).then(|| value.clone());

        // Nothing anywhere.
        assert!(!api_key_configured("K", Some(&dir), none));

        // A readable, non-blank file the variable points at.
        assert!(api_key_configured(
            "K",
            None,
            only("K_FILE", good.display().to_string())
        ));

        // A path that doesn't resolve is not a credential: `read_env_secret`
        // errors and the loader falls past it, so accepting it here would let a
        // bot start and then decline to spawn its responder.
        assert!(!api_key_configured(
            "K",
            None,
            only("K_FILE", missing.display().to_string())
        ));
        assert!(!api_key_configured(
            "K",
            None,
            only("K_FILE", blank.display().to_string())
        ));

        // A set _FILE is the whole env answer: `read_env_secret` returns out of
        // that branch either way, so a broken path does NOT fall back to the raw
        // variable — only onward to the sibling file.
        let broken_plus_raw = |missing: String| {
            move |n: &str| match n {
                "K_FILE" => Some(missing.clone()),
                "K" => Some("tx_live_secret".to_string()),
                _ => None,
            }
        };
        assert!(!api_key_configured(
            "K",
            None,
            broken_plus_raw(missing.display().to_string())
        ));
        // ...and with a sibling present it resolves there, as the loader does.
        let sibling_dir = dir.join("with-sibling");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        std::fs::write(
            sibling_dir.join(crate::setup::RFQ_API_KEY_FILE),
            "tx_live_sib\n",
        )
        .unwrap();
        assert!(api_key_configured(
            "K",
            Some(&sibling_dir),
            broken_plus_raw(missing.display().to_string())
        ));

        // A blank _FILE is not "set" at all — `read_env_secret` trims it and
        // does fall through to the raw variable there.
        let blank_file_plus_raw = |n: &str| match n {
            "K_FILE" => Some("   ".to_string()),
            "K" => Some("tx_live_secret".to_string()),
            _ => None,
        };
        assert!(api_key_configured("K", None, blank_file_plus_raw));

        // A relative path resolves against the bot directory, because that is
        // the child's working directory. Without a config dir there is nothing
        // to resolve against and it stays relative to the caller.
        let relative = only("K_FILE", "maker.key".to_string());
        assert!(api_key_configured("K", Some(&dir), relative));
        let elsewhere = dir.join("no-key-here");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert!(!api_key_configured(
            "K",
            Some(&elsewhere),
            only("K_FILE", "maker.key".to_string())
        ));

        // The raw variable alone, and blank values that don't count.
        assert!(api_key_configured("K", None, only("K", "tx_live".into())));
        assert!(!api_key_configured("K", None, only("K", "   ".into())));

        // The panel-written sibling, which must also be non-blank.
        std::fs::write(dir.join(crate::setup::RFQ_API_KEY_FILE), "tx_live_sib\n").unwrap();
        assert!(api_key_configured("K", Some(&dir), none));
        std::fs::write(dir.join(crate::setup::RFQ_API_KEY_FILE), "\n").unwrap();
        assert!(!api_key_configured("K", Some(&dir), none));

        std::fs::remove_dir_all(&dir).ok();
    }
    fn enable_modules(
        engine: &mut Engine,
        mode: crate::modules::Mode,
        settlement: u64,
        corridor: u64,
    ) -> std::path::PathBuf {
        use crate::modules::{
            runtime::{Balances, Runtime},
            ModulesConfig,
        };
        let dir = std::env::temp_dir().join(format!("stitch-rfq-module-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = ModulesConfig::default();
        cfg.mode = mode;
        cfg.spreads.enabled = false;
        let runtime = Runtime::new(cfg, &dir, "http://localhost/price").unwrap();
        *runtime.balances.write().unwrap() = Some(Balances {
            settlement: U256::from(settlement),
            corridor: U256::from(corridor),
            liquid: None,
            at: unix_now(),
        });
        engine.modules = Some(runtime);
        engine.vault = Some(
            "0x00000000000000000000000000000000000000aa"
                .parse()
                .unwrap(),
        );
        engine.reservations = Reservations::with_persist_path(dir.join(RESERVATIONS_FILE));
        *engine.trading_epoch.write().unwrap() = 3;
        *engine.vault_policy.write().unwrap() = Some(VaultQuotePolicy {
            settlement: DEBT.parse().unwrap(),
            corridor: COLLATERAL.parse().unwrap(),
            max_input_settlement: U256::MAX,
            max_input_corridor: U256::MAX,
            max_lifetime_secs: 120,
        });
        dir
    }
    /// On a vault the curve's share is the vault's free balances, the
    /// reading inventory balancing uses, and only while it is fresh and the
    /// book is the vault's pair the right way round. The bot wallet's own
    /// balances never stand in for it.
    #[tokio::test]
    async fn a_vault_curve_reads_the_vaults_free_balances() {
        use crate::modules::Mode;
        use responder::Holdings;
        let mut engine = test_engine();
        let _dir = enable_modules(&mut engine, Mode::Shadow, 2_000_000_000, 8_000_000_000);
        let book = engine.books[0].clone();
        let quote = fresh_prices_with_reference().get("http://feed").unwrap();
        let now = unix_now();
        assert_eq!(
            engine.curve_inputs(&book, &quote, now).holdings,
            Some(Holdings {
                collateral: U256::from(8_000_000_000u64),
                debt: U256::from(2_000_000_000u64),
            })
        );
        let modules = engine.modules.clone().unwrap();
        modules.balances.write().unwrap().as_mut().unwrap().at =
            now - crate::modules::BALANCES_MAX_AGE_SECS - 1;
        assert_eq!(
            engine.curve_inputs(&book, &quote, now).holdings,
            None,
            "stale"
        );
        modules.balances.write().unwrap().as_mut().unwrap().at = now;
        let mut reversed = book.clone();
        std::mem::swap(&mut reversed.collateral, &mut reversed.debt);
        assert_eq!(
            engine.curve_inputs(&reversed, &quote, now).holdings,
            None,
            "reversed"
        );
    }

    /// A wallet bot runs the module runtime for the curve alone: its
    /// vault-only modules are off (`runnable`), so nothing waits on a vault,
    /// quotes go out curved in Live, and the status records them.
    #[tokio::test]
    async fn a_wallet_bot_runs_the_curve_through_the_module_runtime() {
        use crate::modules::{runtime::Runtime, Mode, ModulesConfig};
        let mut engine = curve_engine(Mode::Live);
        let dir =
            std::env::temp_dir().join(format!("stitch-curve-wallet-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = ModulesConfig {
            mode: Mode::Live,
            ..Default::default()
        };
        cfg.curve.enabled = true;
        engine.modules = Some(Runtime::new(cfg.runnable(false), &dir, "http://feed").unwrap());
        engine.reservations = Reservations::with_persist_path(dir.join(RESERVATIONS_FILE));
        let prices = fresh_prices_with_reference();
        let reply = engine
            .respond(exact_input_request("rfq_wallet"), &prices)
            .await;
        let MakerFrame::QuoteResponse(_) = reply else {
            panic!("vault-only modules must not hold a wallet bot's quotes: {reply:?}");
        };
        let _ = engine.level_frames(&prices, unix_now_ms());
        let curve = engine
            .modules
            .as_ref()
            .unwrap()
            .status_snapshot()
            .curve
            .unwrap();
        assert_eq!(curve.quotes.len(), 1);
        assert!(curve.quotes[0].live && curve.quotes[0].lean_bps.is_some());
        let reading = curve.reading.expect("the level tick records a reading");
        assert!(
            (reading.share - 0.5).abs() < 1e-9,
            "10k each side at a price of 1"
        );
        assert!((reading.reference_mid - 1.0).abs() < 1e-12);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The level tick records the feed price it read, apart from the
    /// reference mid. The two differ here, so a call site that recorded the
    /// mid instead fails.
    #[tokio::test]
    async fn the_level_tick_records_the_feed_price_apart_from_the_reference_mid() {
        use crate::modules::{runtime::Runtime, Mode, ModulesConfig};
        let mut engine = curve_engine(Mode::Live);
        let dir = std::env::temp_dir().join(format!("stitch-curve-feed-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = ModulesConfig {
            mode: Mode::Live,
            ..Default::default()
        };
        cfg.curve.enabled = true;
        engine.modules = Some(Runtime::new(cfg.runnable(false), &dir, "http://feed").unwrap());
        engine.reservations = Reservations::with_persist_path(dir.join(RESERVATIONS_FILE));
        let prices = PriceCache::default();
        prices.set(
            "http://feed".into(),
            Quote {
                price: 1.0,
                timestamp: unix_now(),
                degraded: false,
                spread: Default::default(),
                reference: Some(crate::pricing::feed::ReferenceBook {
                    mid: 1.001,
                    half_range_bps: 9.4,
                }),
                bid: None,
                ask: None,
                session: Default::default(),
                market_at: None,
                market_source: None,
                degraded_reason: Default::default(),
                clamp_gap_bps: None,
            },
        );
        let _ = engine.level_frames(&prices, unix_now_ms());
        let reading = engine
            .modules
            .as_ref()
            .unwrap()
            .status_snapshot()
            .curve
            .and_then(|curve| curve.reading)
            .expect("the level tick records a reading");
        assert!((reading.reference_mid - 1.0 / 1.001).abs() < 1e-12);
        assert_eq!(reading.feed_price, Some(1.0));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The reading carries the price the flat quote is built from, apart
    /// from the reference mid: on cNGN the feed price sits bps above the mid,
    /// so a panel comparing against the mid overstates the curve's lean.
    #[test]
    fn the_curve_reading_records_the_feed_price_apart_from_the_reference_mid() {
        let engine = test_engine();
        let book = &engine.books[0];
        let inputs = responder::CurveInputs {
            reference: Some((1.0 / 1380.78, 5.9)),
            holdings: Some(responder::Holdings {
                collateral: U256::from(10u64).pow(U256::from(book.collateral_decimals)),
                debt: U256::from(10u64).pow(U256::from(book.debt_decimals)),
            }),
            unwind: None,
        };
        let reading = curve_reading_status(book, 1.0 / 1381.40, &inputs, 1, 7).unwrap();
        assert!((reading.reference_mid - 1380.78).abs() < 1e-9);
        assert!((reading.feed_price.unwrap() - 1381.40).abs() < 1e-9);
        for unusable in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let reading = curve_reading_status(book, unusable, &inputs, 1, 7).unwrap();
            assert_eq!(reading.feed_price, None, "{unusable}");
        }
    }

    /// Status written before the reading carried a feed price still loads.
    #[test]
    fn a_curve_reading_without_a_feed_price_still_loads() {
        let reading: crate::modules::runtime::CurveReading = serde_json::from_str(
            r#"{"at":1,"share":0.5,"value":100.0,"reference_mid":1380.78,"half_range_bps":5.9,"fee_bps":1}"#,
        )
        .unwrap();
        assert_eq!(reading.feed_price, None);
    }

    /// `[modules.curve]` reaches every book only while modules run with it on
    /// and the mode isn't Off; Preview records, Live quotes.
    #[test]
    fn the_curve_reaches_the_books_from_modules_config() {
        use crate::modules::Mode;
        let mut cfg: crate::config::Config = toml::from_str(
            crate::setup::find_corridor("cngn-usdt-bsc")
                .unwrap()
                .toml_template,
        )
        .unwrap();
        assert_eq!(modules::book_curve(&cfg), None, "off by default");
        cfg.modules.curve.enabled = true;
        assert_eq!(modules::book_curve(&cfg), None, "needs modules_enabled");
        cfg.modules_enabled = true;
        cfg.modules.curve.end_above_buy = 1.0;
        let preview = modules::book_curve(&cfg).unwrap();
        assert!(!preview.live && preview.params.end_above_buy == 1.0);
        cfg.modules.mode = Mode::Live;
        assert!(modules::book_curve(&cfg).unwrap().live);
        cfg.modules.mode = Mode::Off;
        assert_eq!(modules::book_curve(&cfg), None);
    }

    /// While the liquidity schedule lowers the floor, quotes that pay the
    /// vault's settlement stay inside the cap, and the engine reports what is
    /// committed under it so the loop knows when the lower is safe.
    #[tokio::test]
    async fn a_liquidity_cap_bounds_settlement_quotes_and_is_reported_with_commitments() {
        use crate::modules::Mode;
        let mut engine = test_engine();
        let _dir = enable_modules(&mut engine, Mode::Live, 4_000_000_000, 6_000_000_000);
        engine.configured = engine.books.clone();
        {
            let modules = engine.modules.as_mut().unwrap();
            modules.config.inventory.enabled = false;
            modules.config.liquidity.enabled = true;
        }
        let prices = fresh_prices();
        let now = unix_now();
        let modules = engine.modules.clone().unwrap();
        // A fresh read with liquid covering the floor: no shortfall cap.
        modules.balances.write().unwrap().as_mut().unwrap().liquid =
            Some(crate::modules::runtime::LiquidReading {
                liquid: U256::ZERO,
                floor: U256::ZERO,
            });

        // No cap: the vault quotes, and the reservation pays settlement.
        let reply = engine
            .respond(exact_input_request("rfq_uncapped"), &prices)
            .await;
        let MakerFrame::QuoteResponse(first) = reply else {
            panic!("expected a firm quote, got {reply:?}");
        };
        let paid: U256 = first.buy_amount.parse::<U256>().unwrap();
        engine.publish_liquidity_commitments(now);
        let measured = modules.liquidity_commitments(now, 10).unwrap();
        assert!(measured.committed >= paid);
        assert_eq!(measured.cap_in_effect, None);

        // A cap at what is already promised leaves nothing for a new quote.
        modules.set_liquidity_cap(Some(measured.committed), now + 60);
        let reply = engine
            .respond(exact_input_request("rfq_capped"), &prices)
            .await;
        let MakerFrame::QuoteReject(rejected) = reply else {
            panic!("expected the cap to refuse settlement, got {reply:?}");
        };
        assert_eq!(rejected.reason, RejectReason::Inventory);
        engine.publish_liquidity_commitments(now);
        assert_eq!(
            modules
                .liquidity_commitments(now, 10)
                .unwrap()
                .cap_in_effect,
            Some(measured.committed)
        );

        // A lapsed cap stops applying.
        modules.set_liquidity_cap(Some(U256::ZERO), now.saturating_sub(1));
        let reply = engine
            .respond(exact_input_request("rfq_lapsed"), &prices)
            .await;
        assert!(matches!(reply, MakerFrame::QuoteResponse(_)), "{reply:?}");
    }

    /// A cap that tightens while a remote signer works (a fill drained
    /// liquid, or the loop capped for a lower) withholds the signature.
    #[tokio::test]
    async fn a_cap_that_tightens_while_signing_withholds_the_quote() {
        use crate::modules::Mode;
        let mut engine = test_engine();
        let _dir = enable_modules(&mut engine, Mode::Live, 4_000_000_000, 6_000_000_000);
        engine.configured = engine.books.clone();
        {
            let modules = engine.modules.as_mut().unwrap();
            modules.config.inventory.enabled = false;
            modules.config.liquidity.enabled = true;
        }
        let modules = engine.modules.clone().unwrap();
        modules.balances.write().unwrap().as_mut().unwrap().liquid =
            Some(crate::modules::runtime::LiquidReading {
                liquid: U256::ZERO,
                floor: U256::ZERO,
            });
        let prices = fresh_prices();
        let custody = Arc::new(GatedSigner {
            inner: engine.signer.clone(),
            started: tokio::sync::Notify::new(),
            resume: tokio::sync::Semaphore::new(0),
        });
        engine.signer = custody.clone();
        let tighten = async {
            custody.started.notified().await;
            modules.set_liquidity_cap(Some(U256::ZERO), unix_now() + 60);
            custody.resume.add_permits(1);
        };
        let (reply, ()) = tokio::join!(
            engine.respond(exact_input_request("rfq_tightened"), &prices),
            tighten
        );
        let MakerFrame::QuoteReject(rejected) = reply else {
            panic!("expected the tightened cap to withhold the quote, got {reply:?}");
        };
        assert_eq!(rejected.reason, RejectReason::Inventory);
        assert_eq!(
            engine.reservations.len(),
            0,
            "a withheld signature reserves nothing"
        );
    }

    #[tokio::test]
    async fn manual_sale_requires_local_authorization_and_survives_restart() {
        use crate::modules::{manual, Mode};
        let mut engine = test_engine();
        let dir = enable_modules(&mut engine, Mode::Live, 4_000_000_000, 6_000_000_000);
        engine.modules.as_mut().unwrap().config.rebalance.enabled = true;
        let sale = manual::Sale {
            id: "a".repeat(64),
            chain_id: 8453,
            vault: engine.vault.unwrap(),
            taker: "0x0000000000000000000000000000000000000003"
                .parse()
                .unwrap(),
            corridor_token: COLLATERAL.parse().unwrap(),
            settlement_token: DEBT.parse().unwrap(),
            corridor_amount: U256::from(100_000_000u64),
            min_settlement: U256::from(99_500_000u64),
            expires_at: unix_now() + 3600,
            closed: false,
        };
        let mut req = exact_input_request(&format!("{}{}:rfq_1", manual::PREFIX, sale.id));
        req.sell_token = DEBT.into();
        req.buy_token = COLLATERAL.into();
        req.sell_amount = None;
        req.buy_amount = Some(sale.corridor_amount.to_string());
        let prices = fresh_prices();
        assert!(matches!(
            engine.respond(req.clone(), &prices).await,
            MakerFrame::QuoteReject(_)
        ));
        manual::write(&dir, &sale).unwrap();
        let mut wrong_buyer = req.clone();
        wrong_buyer.taker = Address::repeat_byte(5).to_string();
        assert!(matches!(
            engine.respond(wrong_buyer, &prices).await,
            MakerFrame::QuoteReject(_)
        ));
        let mut wrong_size = req.clone();
        wrong_size.buy_amount = Some("99999999".into());
        assert!(matches!(
            engine.respond(wrong_size, &prices).await,
            MakerFrame::QuoteReject(_)
        ));
        let reply = engine.respond(req.clone(), &prices).await;
        let MakerFrame::QuoteResponse(first) = reply else {
            panic!("{reply:?}")
        };
        let bytes = alloy_primitives::hex::decode(&first.encoded_order).unwrap();
        let nonce = U256::from_be_slice(&bytes[8 * 32..9 * 32]);
        assert_eq!(nonce, manual::nonce(&dir, &sale.id, 3).unwrap());
        assert!(matches!(
            engine.respond(req.clone(), &prices).await,
            MakerFrame::QuoteReject(_)
        ));
        // Simulate the reservation expiring; the same persisted nonce is reused.
        engine.reservations = Reservations::with_persist_path(dir.join("fresh-reservations.json"));
        req.rfq_id = format!("{}{}:rfq_2", manual::PREFIX, sale.id);
        let reply = engine.respond(req.clone(), &prices).await;
        let MakerFrame::QuoteResponse(next) = reply else {
            panic!("{reply:?}")
        };
        let next_bytes = alloy_primitives::hex::decode(&next.encoded_order).unwrap();
        assert_eq!(&bytes[8 * 32..9 * 32], &next_bytes[8 * 32..9 * 32]);
        manual::write(
            &dir,
            &manual::Sale {
                closed: true,
                ..sale
            },
        )
        .unwrap();
        engine.reservations = Reservations::new();
        assert!(matches!(
            engine.respond(req, &prices).await,
            MakerFrame::QuoteReject(_)
        ));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_manual_sale_is_quoted_to_its_dealer_even_off_the_allowlist() {
        use crate::modules::{manual, Mode};
        let mut engine = test_engine();
        let dir = enable_modules(&mut engine, Mode::Live, 4_000_000_000, 6_000_000_000);
        engine.modules.as_mut().unwrap().config.rebalance.enabled = true;
        engine.allowed_takers = allowlist(&["0x00000000000000000000000000000000000000ab"]);
        let sale = manual::Sale {
            id: "c".repeat(64),
            chain_id: 8453,
            vault: engine.vault.unwrap(),
            taker: "0x0000000000000000000000000000000000000003"
                .parse()
                .unwrap(),
            corridor_token: COLLATERAL.parse().unwrap(),
            settlement_token: DEBT.parse().unwrap(),
            corridor_amount: U256::from(100_000_000u64),
            min_settlement: U256::from(99_500_000u64),
            expires_at: unix_now() + 3600,
            closed: false,
        };
        manual::write(&dir, &sale).unwrap();
        let mut req = exact_input_request(&format!("{}{}:rfq_1", manual::PREFIX, sale.id));
        req.sell_token = DEBT.into();
        req.buy_token = COLLATERAL.into();
        req.sell_amount = None;
        req.buy_amount = Some(sale.corridor_amount.to_string());
        let prices = fresh_prices();
        let reply = engine.respond(req.clone(), &prices).await;
        assert!(
            matches!(reply, MakerFrame::QuoteResponse(_)),
            "the sale's dealer is pinned by the sale record: {reply:?}"
        );
        // The same taker on an ordinary request is still off the list.
        let reply = engine
            .respond(exact_input_request("rfq_plain"), &prices)
            .await;
        assert!(
            matches!(&reply, MakerFrame::QuoteReject(r) if r.reason == RejectReason::TakerNotAllowed),
            "{reply:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_manual_sale_withheld_after_signing_is_not_reported_as_quoted() {
        use crate::modules::{manual, Mode};
        const QUOTED: &str = "Manual sale quoted; awaiting buyer settlement";
        let mut engine = test_engine();
        let dir = enable_modules(&mut engine, Mode::Live, 4_000_000_000, 6_000_000_000);
        engine.modules.as_mut().unwrap().config.rebalance.enabled = true;
        let sale = manual::Sale {
            id: "b".repeat(64),
            chain_id: 8453,
            vault: engine.vault.unwrap(),
            taker: "0x0000000000000000000000000000000000000003"
                .parse()
                .unwrap(),
            corridor_token: COLLATERAL.parse().unwrap(),
            settlement_token: DEBT.parse().unwrap(),
            corridor_amount: U256::from(100_000_000u64),
            min_settlement: U256::from(99_500_000u64),
            expires_at: unix_now() + 3600,
            closed: false,
        };
        manual::write(&dir, &sale).unwrap();
        let mut req = exact_input_request(&format!("{}{}:rfq_1", manual::PREFIX, sale.id));
        req.sell_token = DEBT.into();
        req.buy_token = COLLATERAL.into();
        req.sell_amount = None;
        req.buy_amount = Some(sale.corridor_amount.to_string());
        let custody = Arc::new(GatedSigner {
            inner: engine.signer.clone(),
            started: tokio::sync::Notify::new(),
            resume: tokio::sync::Semaphore::new(0),
        });
        engine.signer = custody.clone();
        let prices = fresh_prices();
        let status = |engine: &Engine| engine.modules.as_ref().unwrap().rebalance_status_for_test();

        // The reference goes away while the signer works.
        let feed = prices.clone();
        let (reply, ()) = tokio::join!(engine.respond(req.clone(), &prices), async {
            custody.started.notified().await;
            feed.invalidate("http://feed");
            custody.resume.add_permits(1);
        });
        assert!(matches!(reply, MakerFrame::QuoteReject(_)), "{reply:?}");
        assert_ne!(status(&engine), QUOTED);

        // With the reference intact, the same sale is quoted and says so.
        let prices = fresh_prices();
        custody.resume.add_permits(1);
        req.rfq_id = format!("{}{}:rfq_2", manual::PREFIX, sale.id);
        let reply = engine.respond(req, &prices).await;
        assert!(matches!(reply, MakerFrame::QuoteResponse(_)), "{reply:?}");
        assert_eq!(status(&engine), QUOTED);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn modules_shadow_preserves_firm_price_while_live_enforces_exposure() {
        let prices = fresh_prices();
        let mut shadow = test_engine();
        let _dir = enable_modules(
            &mut shadow,
            crate::modules::Mode::Shadow,
            1_000_000_000,
            9_000_000_000,
        );
        let MakerFrame::QuoteResponse(quote) =
            shadow.respond(exact_input_request("shadow"), &prices).await
        else {
            panic!("shadow must preserve base quotes");
        };
        assert_eq!(quote.buy_amount, "979902009");
        let mut live = test_engine();
        let _dir = enable_modules(
            &mut live,
            crate::modules::Mode::Live,
            1_000_000_000,
            9_000_000_000,
        );
        assert!(matches!(
            live.respond(exact_input_request("live"), &prices).await,
            MakerFrame::QuoteReject(_)
        ));
        let levels = live.level_frames(&prices, unix_now_ms());
        let MakerFrame::Levels(levels) = &levels[0] else {
            panic!("expected levels");
        };
        assert!(
            levels.bids.is_empty(),
            "indicative levels must agree with firm quote veto"
        );
    }
    #[tokio::test]
    async fn modules_outstanding_buy_prevents_two_quotes_crossing_the_inventory_cap() {
        let mut engine = test_engine();
        let _dir = enable_modules(
            &mut engine,
            crate::modules::Mode::Live,
            7_000_000_000,
            3_000_000_000,
        );
        let prices = fresh_prices();
        assert!(matches!(
            engine.respond(exact_input_request("first"), &prices).await,
            MakerFrame::QuoteResponse(_)
        ));
        assert!(matches!(
            engine.respond(exact_input_request("second"), &prices).await,
            MakerFrame::QuoteReject(_)
        ));
    }

    fn rebalance_only_without_fresh_balances(stale: bool) -> (Engine, std::path::PathBuf) {
        let mut engine = test_engine();
        let dir = enable_modules(
            &mut engine,
            crate::modules::Mode::Live,
            2_000_000_000,
            8_000_000_000,
        );
        let modules = engine.modules.as_mut().unwrap();
        modules.config.inventory.enabled = false;
        modules.config.spreads.enabled = false;
        modules.config.rebalance.enabled = true;
        modules.config.rebalance.dealer = Some(crate::modules::config::DealerConfig {
            url: "http://127.0.0.1:1".into(),
            taker: "0x0000000000000000000000000000000000000003".into(),
            api_key_env: None,
        });
        if stale {
            modules.balances.write().unwrap().as_mut().unwrap().at = 0;
        } else {
            *modules.balances.write().unwrap() = None;
        }
        (engine, dir)
    }

    #[tokio::test]
    async fn rebalance_only_preserves_levels_without_fresh_module_balances() {
        for stale in [false, true] {
            let (mut engine, dir) = rebalance_only_without_fresh_balances(stale);
            let (mut baseline, _) = rebalance_only_without_fresh_balances(stale);
            baseline.modules = None;
            let prices = fresh_prices();
            let now_ms = unix_now_ms();
            let expected = baseline.level_frames(&prices, now_ms);
            assert!(!expected.is_empty());
            assert_eq!(
                serde_json::to_value(engine.level_frames(&prices, now_ms)).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "rebalance-only must preserve both quote sides (stale={stale})"
            );
            assert!(engine.pending_rebalance.is_none());
            assert!(engine.reservations.is_empty());
            assert!(
                !dir.join("modules-attempt.json").exists(),
                "rebalancing must still wait for fresh economic balances"
            );
        }
    }

    #[tokio::test]
    async fn rebalance_only_preserves_firm_quotes_without_fresh_module_balances() {
        for stale in [false, true] {
            for bid in [true, false] {
                let (mut engine, _) = rebalance_only_without_fresh_balances(stale);
                let (mut baseline, _) = rebalance_only_without_fresh_balances(stale);
                baseline.modules = None;
                let prices = fresh_prices();
                let mut request = exact_input_request("rebalance-only-customer");
                if !bid {
                    std::mem::swap(&mut request.sell_token, &mut request.buy_token);
                }
                let MakerFrame::QuoteResponse(expected) =
                    baseline.respond(request.clone(), &prices).await
                else {
                    panic!("baseline should quote both directions");
                };
                let reply = engine.respond(request, &prices).await;
                let MakerFrame::QuoteResponse(actual) = reply else {
                    panic!("rebalance-only should quote (stale={stale}, bid={bid}): {reply:?}");
                };
                assert_eq!(actual.sell_amount, expected.sell_amount);
                assert_eq!(actual.buy_amount, expected.buy_amount);
                assert_eq!(actual.fee_amount, expected.fee_amount);
            }
        }
    }

    #[tokio::test]
    async fn enabled_quote_strategies_still_require_module_balances() {
        for inventory in [true, false] {
            let (mut engine, _) = rebalance_only_without_fresh_balances(false);
            let cfg = &mut engine.modules.as_mut().unwrap().config;
            cfg.inventory.enabled = inventory;
            cfg.spreads.enabled = !inventory;
            let prices = fresh_prices();
            assert!(engine.level_frames(&prices, unix_now_ms()).is_empty());
            assert!(matches!(
                engine
                    .respond(exact_input_request("missing-balances"), &prices)
                    .await,
                MakerFrame::QuoteReject(_)
            ));
        }
    }

    #[tokio::test]
    async fn modules_stale_economic_balances_and_reversed_pair_stop_live_quotes() {
        let mut engine = test_engine();
        let _dir = enable_modules(
            &mut engine,
            crate::modules::Mode::Live,
            7_000_000_000,
            3_000_000_000,
        );
        let prices = fresh_prices();
        engine
            .modules
            .as_ref()
            .unwrap()
            .balances
            .write()
            .unwrap()
            .as_mut()
            .unwrap()
            .at = unix_now() - 10;
        assert!(matches!(
            engine.respond(exact_input_request("stale"), &prices).await,
            MakerFrame::QuoteReject(_)
        ));
        engine
            .modules
            .as_ref()
            .unwrap()
            .balances
            .write()
            .unwrap()
            .as_mut()
            .unwrap()
            .at = unix_now();
        let mut limits = engine.vault_policy.write().unwrap();
        let p = limits.as_mut().unwrap();
        std::mem::swap(&mut p.settlement, &mut p.corridor);
        drop(limits);
        assert!(matches!(
            engine
                .respond(exact_input_request("reversed"), &prices)
                .await,
            MakerFrame::QuoteReject(_)
        ));
    }
    #[tokio::test]
    async fn module_rebalance_reservations_survive_venue_release_frames_and_reload() {
        let mut engine = test_engine();
        let dir = enable_modules(
            &mut engine,
            crate::modules::Mode::Live,
            7_000_000_000,
            3_000_000_000,
        );
        let key = "module-rebalance:pending";
        engine.reservations.reserve_paying(
            key,
            "cngn-usdc",
            false,
            U256::from(100),
            unix_now() + 60,
            Some(COLLATERAL),
        );
        engine
            .dispatch(
                VenueFrame::QuoteExpired(QuoteExpiredFrame { rfq_id: key.into() }),
                &fresh_prices(),
            )
            .await;
        assert_eq!(engine.reservations.len(), 1);
        let loaded = Reservations::load(dir.join(RESERVATIONS_FILE), unix_now()).unwrap();
        assert_eq!(
            loaded.reserved("cngn-usdc", false, unix_now()),
            U256::from(100)
        );
    }

    struct RebalanceFixture {
        engine: Engine,
        prices: PriceCache,
        dir: std::path::PathBuf,
        received: Arc<Mutex<Option<serde_json::Value>>>,
        server: tokio::task::JoinHandle<()>,
    }

    async fn rebalance_fixture() -> RebalanceFixture {
        use crate::modules::{config::DealerConfig, dealer, runtime::Runtime, Mode};
        use axum::{routing::post, Json, Router};
        let received = Arc::new(Mutex::new(None::<serde_json::Value>));
        let seen = received.clone();
        let app = Router::new()
            .route(
                "/quote",
                post(|Json(r): Json<dealer::QuoteRequest>| async move {
                    Json(dealer::Quote {
                        request_id: r.request_id,
                        taker: "0x0000000000000000000000000000000000000003".into(),
                        sell_amount: r.sell_amount,
                        buy_amount: r.min_buy_amount,
                        expires_at: r.deadline,
                    })
                }),
            )
            .route(
                "/execute",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = Some(body);
                        axum::http::StatusCode::ACCEPTED
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut engine = test_engine();
        let dir = enable_modules(&mut engine, Mode::Live, 2_000_000_000, 8_000_000_000);
        let previous = engine.modules.take().unwrap();
        let mut cfg = previous.config.clone();
        cfg.rebalance.enabled = true;
        cfg.rebalance.method = crate::modules::config::RebalanceMethod::Dealer;
        cfg.rebalance.dealer = Some(DealerConfig {
            url: format!("http://{addr}"),
            taker: "0x0000000000000000000000000000000000000003".into(),
            api_key_env: None,
        });
        let runtime = Runtime::new(cfg, &dir, "http://localhost/price").unwrap();
        *runtime.balances.write().unwrap() = *previous.balances.read().unwrap();
        engine.modules = Some(runtime);
        RebalanceFixture {
            engine,
            prices: fresh_prices(),
            dir,
            received,
            server,
        }
    }

    #[tokio::test]
    async fn module_spot_rebalance_signs_only_after_reserving_and_never_counts_submission_as_fill()
    {
        let RebalanceFixture {
            mut engine,
            prices,
            dir,
            received,
            server,
        } = rebalance_fixture().await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                engine.module_tick(&prices, unix_now());
                if received.lock().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dealer should receive one locally constructed order");
        let body = received.lock().unwrap().clone().unwrap();
        assert_eq!(body["chainId"], 8453);
        assert_eq!(body["strategySignature"].as_str().unwrap().len(), 132);
        let bytes = alloy_primitives::hex::decode(body["encodedOrder"].as_str().unwrap()).unwrap();
        assert_eq!(
            Address::from_slice(&bytes[7 * 32 + 12..8 * 32]),
            engine.vault.unwrap()
        );
        let loaded = Reservations::load(dir.join(RESERVATIONS_FILE), unix_now()).unwrap();
        assert_eq!(
            loaded.reserved("cngn-usdc", false, unix_now()),
            U256::from(200_000_000u64)
        );
        assert_eq!(
            engine
                .modules
                .as_ref()
                .unwrap()
                .balances
                .read()
                .unwrap()
                .unwrap()
                .corridor,
            U256::from(8_000_000_000u64),
            "submission must not manufacture a fill"
        );
        engine.module_tick(&prices, unix_now());
        assert_eq!(
            engine.reservations.len(),
            1,
            "no duplicate while the first order can still fill"
        );
        server.abort();
    }

    struct GatedSigner {
        inner: DynSigner,
        started: tokio::sync::Notify,
        resume: tokio::sync::Semaphore,
    }

    #[async_trait::async_trait]
    impl crate::signer::Signer for GatedSigner {
        async fn sign_digest(&self, digest: alloy_primitives::B256) -> anyhow::Result<[u8; 65]> {
            self.started.notify_one();
            self.resume.acquire().await.unwrap().forget();
            self.inner.sign_digest(digest).await
        }

        fn address(&self) -> Address {
            self.inner.address()
        }
    }

    async fn pending_rebalance_signer(
        engine: &mut Engine,
        prices: &PriceCache,
    ) -> Arc<GatedSigner> {
        let local = engine.signer.clone();
        let custody = Arc::new(GatedSigner {
            inner: local.clone(),
            started: tokio::sync::Notify::new(),
            resume: tokio::sync::Semaphore::new(0),
        });
        engine.signer = custody.clone();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while engine.pending_rebalance.is_none() {
                engine.module_tick(&prices, unix_now());
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            custody.started.notified().await;
        })
        .await
        .expect("rebalance must reach the custody signer");
        engine.signer = local;
        custody
    }
    #[tokio::test]
    async fn module_signature_is_withheld_when_customer_quote_arrives_during_signing() {
        let RebalanceFixture {
            mut engine,
            prices,
            dir,
            received,
            server,
        } = rebalance_fixture().await;
        let custody = pending_rebalance_signer(&mut engine, &prices).await;
        assert_eq!(
            engine.reservations.len(),
            1,
            "reserve before custody signing"
        );

        // The engine can quote a customer while custody approves the module order.
        let mut customer = exact_input_request("customer-during-rebalance-signing");
        customer.sell_token = DEBT.into();
        customer.buy_token = COLLATERAL.into();
        assert!(matches!(
            engine.respond(customer, &prices).await,
            MakerFrame::QuoteResponse(_)
        ));
        assert_eq!(engine.reservations.len(), 2);
        finish_rebalance_signing(&mut engine, &prices, &custody).await;
        assert!(
            received.lock().unwrap().is_none(),
            "dealer must not receive the overlapping order"
        );
        let loaded = Reservations::load(dir.join(RESERVATIONS_FILE), unix_now()).unwrap();
        assert_eq!(
            loaded.len(),
            2,
            "withholding a signature does not release durable claims"
        );
        server.abort();
    }

    async fn finish_rebalance_signing(
        engine: &mut Engine,
        prices: &PriceCache,
        custody: &GatedSigner,
    ) {
        custody.resume.add_permits(1);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while engine.pending_rebalance.is_some() {
                engine.module_tick(&prices, unix_now());
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("completed signature must return to the ledger owner");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn module_signature_is_rechecked_against_current_vault_state() {
        for changed in [
            "epoch",
            "order cap",
            "stale balances",
            "missing reservation",
        ] {
            let RebalanceFixture {
                mut engine,
                prices,
                received,
                server,
                ..
            } = rebalance_fixture().await;
            let custody = pending_rebalance_signer(&mut engine, &prices).await;
            match changed {
                "epoch" => *engine.trading_epoch.write().unwrap() += 1,
                "order cap" => {
                    engine
                        .vault_policy
                        .write()
                        .unwrap()
                        .as_mut()
                        .unwrap()
                        .max_input_corridor = U256::from(1);
                }
                "stale balances" => {
                    engine
                        .modules
                        .as_ref()
                        .unwrap()
                        .balances
                        .write()
                        .unwrap()
                        .as_mut()
                        .unwrap()
                        .at = 0;
                }
                "missing reservation" => engine.reservations = Reservations::new(),
                _ => unreachable!(),
            }
            finish_rebalance_signing(&mut engine, &prices, &custody).await;
            assert!(
                received.lock().unwrap().is_none(),
                "changed {changed} must withhold the signature"
            );
            server.abort();
        }
    }
}
