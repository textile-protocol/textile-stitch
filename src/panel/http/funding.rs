// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! What the bot's wallet holds, in the bot's own terms: is there enough to start?
//!
//! The wizard's Fund screen polls this every few seconds while an operator
//! sends money in. One read answers every question that screen has — how much
//! of each corridor token is in the wallet, what that is worth in dollars,
//! whether there is gas, and whether Permit2 is approved — so the screen can
//! never show two snapshots that disagree with each other.
//!
//! The rule it applies, agreed with the product owner (2026-09-14): the bot
//! may be approved and started as soon as the wallet holds enough of the
//! chain's gas token to pay for the approvals still outstanding. Nothing else.
//! Approval is permission, not money, and needs no token balance; the trading
//! money arrives afterwards, on the Live screen, and the bot quotes the moment
//! one side holds [`FUND_MIN_TOKEN_USD`]. The token rows and `fundedTokens`
//! are still reported for that screen; they just no longer hold the gate. Gas
//! is priced by [`crate::panel::native_price`].
//!
//! Being a dollar is checked, not assumed. Textile lists corridors whose debt
//! token is not a dollar at all — `cNGN ↔ GD` on Celo prices in GoodDollar,
//! worth about $0.00006 — and corridors whose dollar is the COLLATERAL
//! (`USDT ↔ cNGN` on Ethereum quotes in cNGN). So a token counts at a dollar
//! only when it is on [`DOLLAR_TOKENS`], on whichever side of its pool it
//! sits, and the other side is valued off the pool's feed (DEBT per
//! collateral): as read when the debt is the dollar, inverted when the
//! collateral is (see [`PriceRule`]). On a pool with no dollar on either side
//! both rows come back unpriced, `funded` is unknown, and the gate refuses —
//! rather than certify a wallet holding a tenth of a cent and start a bot with
//! nothing to quote.
//!
//! Approvals are NOT limited to the side that holds money, and the gas figure
//! is sized accordingly. The bot's own preflight (`src/main.rs`) refuses to
//! start a live bot while any ENABLED side is unapproved, so approving only
//! the funded token would produce a bot that can never start. Both sides are
//! approved, and [`min_gas_usd`] asks for one transaction's worth of gas per
//! approval still outstanding — otherwise the gate would certify a wallet with
//! a dollar of ETH on it and the second approve would die for gas.
//!
//! A corridor that trades the chain's gas coin as an ERC-20 (CELO on Celo)
//! reads the same coins twice: once as its token row, once as gas. Those
//! coins are split, not counted twice. The signer wallet's row for that token
//! shows what the bot can quote, the balance less the gas reserve
//! ([`crate::chain::gas_reserve`]), and the gas row shows the rest: the
//! reserve, or the whole balance when it holds less. So the gas check weighs
//! only the coins the bot will keep for gas, and the remove gate counts each
//! coin once.
//!
//! Everything after the config parse is a 200. A chain that won't answer, a
//! feed that is down, a price nobody can find — each of those degrades its own
//! row to "unknown" with a reason, never the whole request, because the screen
//! has to keep rendering and keep polling. The chain reads go out as one
//! Multicall3 batch in which a revert costs only its own row (see
//! [`super::chain_reads`]), beside the price lookups, each bounded on its own,
//! so the handler answers in about six seconds even with a dead RPC and dead
//! price sources.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy_primitives::{keccak256, Address, U256};
use axum::extract::{Path as UrlPath, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use super::allowances::{allowance_ask, short_token, token_symbols};
use super::chain_reads::{
    read_cached, timed_out, token_uint, word, Answer, Ask, ChainConstants, Read, CHAIN_BUDGET,
};
use super::settings::config_path;
use super::{ApiError, AppState};
use crate::chain::approve::{approval_action, required_approvals, ApprovalAction, ApprovalMode};
use crate::chain::gas_reserve::GasReserve;
use crate::chain::snapshot::ChainReads as ChainReadsSnapshot;
use crate::closer::executor::encode_balance_of;
use crate::config::Config;
use crate::panel::inventory::Bot;
use crate::panel::native_price::{gas_symbol, gas_token, http_origin, GasToken, PriceSource};
use crate::pricing::feed::{HttpFeed, PriceFeed};
use crate::pricing::tick::is_price_usable;
use crate::protocol::vault::{
    address_from_word, encode_corridor_asset, encode_decimals, encode_fee_recipient,
    encode_last_settled_nav, encode_liquid_settlement, encode_operator_admin,
    encode_quotable_corridor, encode_quotable_settlement, encode_settlement_asset,
    encode_total_supply, quotable_settlement_for_route,
};
use crate::setup;

/// A side counts as funded when its balance is worth at least this many dollars.
pub const FUND_MIN_TOKEN_USD: f64 = 20.0;

/// Dollars of gas to ask for per transaction on a chain the panel can't name.
/// Known chains carry their own figure in [`GasToken::tx_gas_usd`].
pub const FUND_MIN_GAS_USD: f64 = 1.0;

/// US dollar stablecoins, by `(chain id, lowercase address)`.
///
/// The only tokens the panel values at exactly one dollar. Nothing infers this
/// from a ticker or from a token's position in the pool: a corridor's debt
/// side is simply what it quotes against, and the live registry has corridors
/// that quote against tokens worth a fraction of a cent.
///
/// Add a row when Textile lists a corridor against another dollar stable. A
/// missing row is safe (that pool's rows read "unknown" and the gate waits); a
/// wrong row is not, so only addresses verified on the chain belong here.
const DOLLAR_TOKENS: &[(u64, &str)] = &[
    // Ethereum
    (1, "0xdac17f958d2ee523a2206206994597c13d831ec7"), // USDT
    (1, "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"), // USDC
    // BNB Smart Chain, and its testnet faucet token
    (56, "0x55d398326f99059ff775485246999027b3197955"), // USDT
    (56, "0x8ac76a51cc950d9822d68b83fe1ad97b32cd580d"), // USDC
    (97, "0x337610d27c682e347c9cd60bd4b3b107c9d34ddd"), // USDT (testnet)
    // Base
    (8453, "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913"), // USDC
    (8453, "0xfde4c96c8593536e31f229ea8f37b2ada2699bb2"), // USDT
    // Base Sepolia, Circle's faucet token
    (84532, "0x036cbd53842c5426634e7929541ec2318f3dcf7e"), // USDC (testnet)
    // Arbitrum One
    (42161, "0xaf88d065e77c8cc2239327c5edb3a432268e5831"), // USDC
    (42161, "0xfd086bc7cd5c481dcc9c85ebe478a1c0b69fcbb9"), // USDT
    // Celo
    (42220, "0x48065fbbe25f71c9282ddf5e1cd6d6a887483d5e"), // USDT
    (42220, "0xceba9300f2b948710d2653dd7b07f33a8b32118c"), // USDC
    // Polygon PoS
    (137, "0xc2132d05d31c914a87c6611c10748aeb04b58e8f"), // USDT0
    (137, "0x3c499c542cef5e3811e1192ce70d8cc03d5c3359"), // USDC
    // Robinhood Chain
    (4663, "0x5fc5360d0400a0fd4f2af552add042d716f1d168"), // USDG
];

/// Whether this token is a dollar the panel will value at 1.0.
///
/// `key` is the token's lowercase `0x…` form, the same shape [`TokenPlan::key`]
/// carries.
fn is_dollar_token(chain_id: u64, key: &str) -> bool {
    DOLLAR_TOKENS
        .iter()
        .any(|(chain, address)| *chain == chain_id && *address == key)
}

/// Why both rows of a pool that quotes against something else read "unknown".
const NOT_A_DOLLAR_PAIR: &str = "the panel can't price this token in dollars";

/// Each price lookup gets this long. They run beside the chain reads, so they
/// never extend the response past the chain budget.
const PRICE_BUDGET: Duration = Duration::from_secs(4);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingTokenBody {
    /// `"stable"` for a pool's debt token (USDT, USDC…), `"soft"` for its
    /// collateral (cNGN, wBRL…). `"share"` for the vault's own share token on
    /// the signer wallet, only ever in `walletTokens` (see [`share_row`]).
    pub role: &'static str,
    /// Ticker from the corridor's display name, else the token's own
    /// `symbol()`, else a shortened address.
    pub symbol: String,
    /// Lowercase `0x…` address.
    pub token: String,
    pub decimals: u8,
    /// Balance in atomic units, decimal. `null` when the read failed. On a
    /// vault maker this is what the vault can quote, not what its address
    /// holds — see [`read_inventory`].
    pub balance: Option<String>,
    /// The same balance in whole tokens, e.g. `"25"` or `"0.5"`.
    pub balance_text: Option<String>,
    /// Dollars per whole token. `1.0` for a token on [`DOLLAR_TOKENS`].
    pub price: Option<f64>,
    /// `"fixed"` for a dollar token, `"feed"` when the pool's feed answered,
    /// `"nav"` for vault shares valued at the vault's last settled NAV.
    pub price_source: Option<&'static str>,
    /// Why `price` is null, in operator words.
    pub price_error: Option<String>,
    /// This token can never be valued in dollars on this bot, because the pool
    /// it came from has a dollar stable on neither side.
    ///
    /// The per-row twin of [`FundingGateBody::unpriceable`], which can only
    /// speak for the whole bot. A bot with one dollar pool and one that is not
    /// leaves the gate's flag false while this corridor's own rows stay
    /// permanently unvalued, and a caller adding that second corridor needs to
    /// know the difference between "the feed is down" and "no feed can answer
    /// this". Rows are deduplicated by token, so a token shared with an earlier
    /// pool carries that pool's answer.
    pub unpriceable: bool,
    pub usd: Option<f64>,
    /// `usd >= minTokenUsd`. `null` when the value is unknown.
    pub funded: Option<bool>,
    /// The bot's own preflight requires a Permit2 approval on this token.
    pub approval_needed: bool,
    /// Current Permit2 allowance, decimal. `null` when the read failed.
    pub permit2_allowance: Option<String>,
    /// What the config commits for this token, decimal: the least allowance
    /// the bot starts with. `null` when no enabled side spends the token, or
    /// when a side quotes the whole balance (`uses_max_liquidity`).
    pub permit2_required: Option<String>,
    /// A side quotes the whole balance (`"max"`), which only an effectively
    /// unlimited allowance covers.
    pub uses_max_liquidity: bool,
    /// Whether that allowance satisfies the config — the same test the bot's
    /// live-start preflight applies. `null` when unknown.
    pub approved: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingGasBody {
    /// `CELO`, `BNB`, `ETH`, `POL`, or the plain word `gas` on a chain the
    /// panel doesn't know.
    pub symbol: &'static str,
    /// Wei, decimal. `null` when the read failed. When a wallet token row is
    /// the gas coin's ERC-20, only the part kept for gas (see the module
    /// docs); the rest is on that row.
    pub balance: Option<String>,
    pub balance_text: Option<String>,
    pub price: Option<f64>,
    pub price_source: Option<PriceSource>,
    pub usd: Option<f64>,
    /// `usd >= minGasUsd`; on a chain with no price at all, any non-zero
    /// balance. `null` when the balance is unknown.
    pub ok: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingGateBody {
    /// The bot may be approved and started: gas covers the approvals still
    /// outstanding. Says nothing about the token sides (see `needs_side`).
    pub passes: bool,
    pub min_token_usd: f64,
    pub min_gas_usd: f64,
    /// Symbols of the tokens that clear `minTokenUsd`.
    pub funded_tokens: Vec<String>,
    /// Symbols the bot still needs a Permit2 approval for. An unknown allowance
    /// counts as missing: approving is idempotent, so erring this way costs at
    /// most a skipped transaction.
    pub approvals_missing: Vec<String>,
    /// No side is funded yet.
    pub needs_side: bool,
    /// Gas is short (or unknown).
    pub needs_gas: bool,
    /// Nothing this bot holds can ever be valued in dollars.
    ///
    /// True when no pool quotes against a token on [`DOLLAR_TOKENS`]: both rows
    /// of every pool come back unpriced, `funded` stays unknown and `needs_side`
    /// stays true whatever arrives in the wallet. It is a property of the
    /// corridor and of this build's allowlist, not of the wallet or of a feed,
    /// so it never clears by waiting.
    ///
    /// It has no say in `passes`, which is gas alone. Both wizard lanes wait on
    /// gas and leave the trading money to the bot page, so a pair nobody can
    /// value no longer stops a setup; the flag is reported for callers that
    /// want to explain a blank dollar figure.
    pub unpriceable: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingBody {
    /// The wallet to fund. `null` when the panel has no key or `[signer]`
    /// address to derive it from; `readError` then says so.
    pub operator_address: Option<String>,
    /// The address the token rows were read at: the OperatorVault when
    /// `[vault]` is set, else the operator wallet.
    pub capital_address: Option<String>,
    /// Which of the two `capital_address` is: `"vault"` or `"wallet"`.
    pub capital_source: &'static str,
    /// Explorer page for `capital_address`, when the chain has one. Always
    /// real for a vault: it is a contract on this chain.
    pub capital_explorer_url: Option<String>,
    pub chain_id: u64,
    /// `Celo`, `BNB Smart Chain`… from the pool's corridor identity. `null`
    /// for a custom pool.
    pub network_label: Option<String>,
    /// The wallet on the chain's explorer, when the chain has one.
    pub explorer_url: Option<String>,
    pub permit2: String,
    /// What the bot quotes against — the vault's balances when there is one.
    pub tokens: Vec<FundingTokenBody>,
    /// What the signer wallet itself holds, when the capital is somewhere
    /// else. `null` without a vault, where `tokens` is already the wallet.
    ///
    /// Gas, dust, a mistaken transfer: the balances that die with the key, so
    /// this is what the remove gate weighs and what a withdraw can move.
    /// Never priced differently from `tokens` — same plans, same feeds, other
    /// address — and never carries approvals: a vault maker has none.
    pub wallet_tokens: Option<Vec<FundingTokenBody>>,
    /// The vault's operator admin, the usual place to send fee shares to.
    /// `null` without a vault or when the read failed.
    pub vault_owner: Option<String>,
    /// Where the vault mints the operator's fees, as shares. When this is the
    /// operator address, fees pile up on the signing key and the share row in
    /// `walletTokens` is where they show. `null` without a vault or when the
    /// read failed.
    pub vault_fee_recipient: Option<String>,
    pub gas: FundingGasBody,
    pub gate: FundingGateBody,
    /// The first chain error, if any. Set once for the whole request: every
    /// read hits the same node, so per-row copies would just repeat it.
    pub read_error: Option<String>,
    /// Why deleting this bot's key would lose money, in operator words, or
    /// `null` when the wallet is empty enough that removal is only cleanup.
    /// The page shows it next to Remove; the remove route enforces it.
    pub remove_blocked_by: Option<String>,
    pub checked_at_unix: u64,
}

/// Removing a bot below this much is cleanup; above it is losing money. Ten
/// dollars covers dust and leftover gas without covering anything an operator
/// would miss.
pub const REMOVE_MAX_USD: f64 = 10.0;

/// Dollars in the wallet, or `None` when nothing could be priced.
fn total_usd(tokens: &[FundingTokenBody], gas: &FundingGasBody) -> Option<f64> {
    let priced: Vec<f64> = tokens
        .iter()
        .map(|t| t.usd)
        .chain(std::iter::once(gas.usd))
        .flatten()
        .collect();
    (!priced.is_empty()).then(|| priced.iter().sum())
}

/// Why deleting the key behind this wallet would lose money, or `None` when it
/// would not. Refuses while the wallet holds more than [`REMOVE_MAX_USD`],
/// while any side with a balance is unpriced (it could be worth anything), and
/// while the wallet cannot be read at all (it could hold anything). Withdraw
/// first is the way through in every case. A bot with no readable address has
/// no key to lose.
///
/// The rows are the tokens the bot's corridors trade plus the gas coin: an RPC
/// cannot list every ERC-20 an address holds, so a token sent here by mistake
/// is outside the gate. The confirm dialog says so.
fn remove_refusal(
    operator_address: Option<&str>,
    tokens: &[FundingTokenBody],
    gas: &FundingGasBody,
    read_error: Option<&str>,
) -> Option<String> {
    operator_address?;
    if let Some(why) = read_error {
        return Some(format!(
            "The panel cannot read this wallet right now, so it cannot tell whether it is \
             empty: {why} Try again when it can."
        ));
    }
    let held_unpriced = |usd: Option<f64>, balance: Option<&str>| {
        usd.is_none() && balance.is_some_and(|b| b != "0")
    };
    let unpriced: Vec<&str> = tokens
        .iter()
        .filter(|t| held_unpriced(t.usd, t.balance.as_deref()))
        .map(|t| t.symbol.as_str())
        .chain(held_unpriced(gas.usd, gas.balance.as_deref()).then_some(&*gas.symbol))
        .collect();
    if !unpriced.is_empty() {
        return Some(format!(
            "The wallet holds {} the panel cannot price. Withdraw it first (Funds tab).",
            unpriced.join(" and ")
        ));
    }
    let total = total_usd(tokens, gas)?;
    (total > REMOVE_MAX_USD).then(|| {
        format!(
            "The wallet holds ${total:.2}. Removing the bot deletes its key, and the key is the \
             only way to that money. Withdraw first (Funds tab); removal unlocks under \
             ${REMOVE_MAX_USD:.0}."
        )
    })
}

/// One corridor token the wallet may hold.
struct TokenPlan {
    address: Address,
    key: String,
    role: &'static str,
    decimals: u8,
    /// How its dollar price is found, from the pool that planned it.
    price_rule: PriceRule,
    /// The ticker the corridor gives it, when it has one.
    ticker: Option<String>,
    approval_needed: bool,
    required: U256,
    uses_max_liquidity: bool,
}

/// How a token's dollar price is found.
///
/// A pool's feed reads debt per collateral. That is a dollar price for the
/// collateral when the debt token is a dollar, and the inverse of one for the
/// debt token when the collateral is a dollar (`USDT ↔ cNGN` on Ethereum
/// quotes cNGN per USDT). A pool with no dollar on either side has no dollar
/// price at all.
#[derive(Debug, Clone, PartialEq)]
enum PriceRule {
    /// On [`DOLLAR_TOKENS`]: 1.0, whichever side of its pool it sits on.
    Dollar,
    /// The collateral of a pool quoted in a dollar: the feed, as read.
    Feed(String),
    /// The debt of a pool whose collateral is a dollar: one over the feed.
    InverseFeed(String),
    /// Neither side of its pool is a dollar.
    NotADollarPair,
}

impl PriceRule {
    fn feed_url(&self) -> Option<&str> {
        match self {
            PriceRule::Feed(url) | PriceRule::InverseFeed(url) => Some(url),
            PriceRule::Dollar | PriceRule::NotADollarPair => None,
        }
    }
}

impl TokenPlan {
    /// Its pool has a dollar on one side, so this row can be valued in
    /// dollars once the feed answers.
    fn priced_in_usd(&self) -> bool {
        self.price_rule != PriceRule::NotADollarPair
    }
}

/// What came back from the chain for one token.
struct TokenRead {
    /// `None` when it wasn't asked: a vault's own asset is read through its
    /// inventory views instead.
    balance: Option<anyhow::Result<U256>>,
    allowance: Option<anyhow::Result<U256>>,
    symbol: Option<String>,
}

/// How old the bot's own reads may be and still answer this screen. The bot
/// refreshes every couple of seconds, so a file older than this is a bot that
/// has stopped reading, and the chain is asked instead.
const SNAPSHOT_MAX_AGE_SECS: u64 = 10;

/// Where [`read_funding`] may take its answers from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FundingSource {
    /// The running bot's own recent reads where it has them, the chain for
    /// the rest. What a screen that polls should use.
    PreferBot,
    /// The chain, every read. For a decision that can't be undone.
    Chain,
}

/// `GET /api/bots/{name}/funding`
pub async fn funding(
    State(state): State<AppState>,
    UrlPath(name): UrlPath<String>,
) -> Result<Response, ApiError> {
    let bot = state.bot(&name).await?;
    Ok(Json(read_funding(&state, &bot, FundingSource::PreferBot).await?).into_response())
}

/// The bot's recent reads, when `source` allows them and the bot is running.
fn bot_snapshot(
    source: FundingSource,
    bot: &Bot,
    config: &std::path::Path,
    chain_id: u64,
) -> Option<ChainReadsSnapshot> {
    if source != FundingSource::PreferBot || !bot.state.is_running() {
        return None;
    }
    crate::chain::snapshot::load(config.parent()?)
        .filter(|s| s.is_fresh(chain_id, now_unix(), SNAPSHOT_MAX_AGE_SECS))
}

/// One read of everything the bot's money sits in. Shared with the remove
/// route, which asks the same question before it deletes the key.
///
/// Two addresses when `[vault]` is set, not one. The token rows report the
/// OperatorVault — through its own inventory views, not `balanceOf`, see
/// [`read_inventory`] — because that is the balance the bot's quotes draw on;
/// the operator key only signs for it. Gas stays on the signer wallet, which
/// is what pays for the transactions. And the signer wallet's own token
/// balances are read as well, into `walletTokens`: removing a bot deletes that
/// key, and what the key can reach is what the remove gate has to weigh.
///
/// Which is why the read failures are kept apart by the address they came
/// from. A vault view that timed out must not refuse a delete: the vault
/// outlives the key, so the gate only cares whether the wallet's own balances
/// were read.
///
/// With [`FundingSource::PreferBot`], a running bot's own reads stand in for
/// the chain where it made them (see [`crate::chain::snapshot`]).
pub async fn read_funding(
    state: &AppState,
    bot: &Bot,
    source: FundingSource,
) -> Result<FundingBody, ApiError> {
    let path = config_path(bot)?;
    let toml = std::fs::read_to_string(&path).map_err(|e| {
        ApiError::internal(&anyhow::anyhow!(e).context(format!("reading {}", path.display())))
    })?;
    let cfg = Config::from_toml(&toml).map_err(ApiError::bad_request)?;

    let operator_address = bot.config.as_ref().and_then(|c| c.operator_address.clone());
    let vault_address = bot.config.as_ref().and_then(|c| c.vault_address.clone());
    let plans = plan_tokens(&cfg, vault_address.is_some())?;

    let parse = |a: &Option<String>| a.as_deref().and_then(|a| a.parse::<Address>().ok());
    let wallet = parse(&operator_address);
    let vault = parse(&vault_address);
    // Where the money the bot quotes against sits.
    let capital = vault.or(wallet);
    // The second read, and only when there is a second address to read.
    let dust_owner = vault.and(wallet);
    let permit2 = cfg.permit2.parse::<Address>();

    // Kept apart by address: `capital_errors` are the vault's (or, with no
    // vault, the wallet's own, which is the same address), `wallet_errors` are
    // the signing key's. Only the second kind can block a removal.
    let mut capital_errors: Vec<String> = Vec::new();
    let mut wallet_errors: Vec<String> = Vec::new();
    if capital.is_none() {
        capital_errors.push(
            "this bot has no operator address the panel can read, so balances can't be checked."
                .to_string(),
        );
    } else if vault.is_none() {
        // Only where an allowance is actually read: a vault maker asks the
        // chain for none, so a bad permit2 address costs it nothing.
        if let Err(e) = &permit2 {
            capital_errors.push(format!("the config's permit2 address is not valid: {e}"));
        }
    }
    // A vault holds its own Permit2 approvals — granted in its constructor —
    // and the operator key only signs, so there is no allowance to read.
    let permit2_owner = match vault {
        Some(_) => None,
        None => permit2.as_ref().ok().copied(),
    };

    // Chain reads and price lookups side by side: neither waits for the other,
    // and each is bounded on its own, so a dead node and a dead feed together
    // still cost about six seconds, not their sum.
    let api_origin = http_origin(&cfg.indexer_url);
    let executor_routed = cfg
        .vault
        .as_ref()
        .and_then(|v| v.order_executor.as_deref())
        .is_some();
    let snapshot = bot_snapshot(source, bot, &path, cfg.chain_id);
    let owners = Owners {
        capital,
        permit2: permit2_owner,
        vault,
        vault_assets: vault
            .map(|v| known_vault_assets(&state.chain_constants, cfg.chain_id, v))
            .unwrap_or_default(),
        dust: dust_owner,
        gas: wallet,
    };
    let (asks, slots) = funding_asks(&owners, &plans);
    let (answers, feed_prices, native) = tokio::join!(
        read_cached(
            cfg.rpc_endpoints(),
            cfg.chain_id,
            &state.chain_constants,
            snapshot.as_ref(),
            &asks
        ),
        fetch_feed_prices(&plans),
        tokio::time::timeout(
            PRICE_BUDGET,
            state.native_prices.get(cfg.chain_id, api_origin.as_deref()),
        ),
    );
    let ChainReads {
        tokens: reads,
        inventory,
        settlement,
        dust,
        shares,
        native: native_balance,
    } = chain_reads(&slots, &asks, &answers, vault, executor_routed);
    let native = native.ok().flatten();
    if let Some(Err(e)) = &inventory {
        capital_errors.push(format!("{e:#}"));
    }
    let quotable = inventory.as_ref().and_then(|r| r.as_ref().ok());
    let gas_reserve = cfg.gas_reserve();

    // One price per plan, shared by both sets of rows: the same token at two
    // addresses is worth the same, and a screen showing both must not imply
    // otherwise.
    let prices: Vec<PlanPrice> = plans.iter().map(|p| price_of(p, &feed_prices)).collect();

    let tokens: Vec<FundingTokenBody> = plans
        .iter()
        .enumerate()
        .map(|(i, plan)| {
            let read = reads.get(i);
            // The vault's own figure when it named this token. A token the
            // vault does not name is not one it can quote at all, so its raw
            // balance there is all there is to say about it; and when the
            // views themselves failed, nothing is.
            let balance = match (quotable.and_then(|q| q.get(&plan.key).copied()), &inventory) {
                (Some(q), _) => Some(q),
                (None, Some(Err(_))) => None,
                (None, _) => value_of(read.and_then(|r| r.balance.as_ref()), &mut capital_errors),
            };
            // Without a vault these rows are the signer wallet, gas included.
            let balance = match vault {
                Some(_) => balance,
                None => balance.map(|b| gas_reserve.spendable(plan.address, b)),
            };
            row_of(
                plan,
                read.and_then(|r| r.symbol.clone()),
                balance,
                value_of(read.and_then(|r| r.allowance.as_ref()), &mut capital_errors),
                &prices[i],
            )
        })
        .collect();

    // The shares are valued in the settlement asset, so they borrow its price.
    let settlement_price = settlement
        .and_then(|a| plans.iter().position(|p| p.address == a))
        .map(|i| (&plans[i], &prices[i]));
    let share_row = shares
        .as_ref()
        .map(|reads| share_row(reads, settlement_price, &mut capital_errors));
    let wallet_tokens = vault.map(|_| {
        plans
            .iter()
            .enumerate()
            .map(|(i, plan)| {
                row_of(
                    plan,
                    tokens.get(i).map(|t| t.symbol.clone()),
                    value_of(dust.get(i), &mut wallet_errors)
                        .map(|b| gas_reserve.spendable(plan.address, b)),
                    None,
                    &prices[i],
                )
            })
            .chain(share_row)
            .collect::<Vec<_>>()
    });
    let hex = |a: Option<Address>| a.filter(|a| !a.is_zero()).map(|a| format!("{a:#x}"));
    let vault_owner = hex(shares.as_ref().and_then(|s| s.owner));
    let vault_fee_recipient = hex(shares.as_ref().and_then(|s| s.fee_recipient));

    let gas_balance = value_of(native_balance.as_ref(), &mut wallet_errors)
        .map(|b| gas_share(b, &gas_reserve, &plans));
    let gas_usd = match (gas_balance, native) {
        (Some(b), Some(p)) => Some(units(b, 18) * p.usd),
        _ => None,
    };
    // How much gas to ask for depends on how many approvals are still to send,
    // so this is read off the token rows, not off a constant.
    let min_gas = min_gas_usd(cfg.chain_id, approvals_missing(&tokens).len());
    let gas = FundingGasBody {
        symbol: gas_symbol(cfg.chain_id),
        balance: gas_balance.map(|b| b.to_string()),
        balance_text: gas_balance.map(|b| format_units(b, 18)),
        price: native.map(|p| p.usd),
        price_source: native.map(|p| p.source),
        usd: gas_usd,
        ok: gas_ok(
            gas_balance,
            gas_usd,
            native.is_some() || gas_token(cfg.chain_id).is_some(),
            min_gas,
        ),
    };

    // Read off the plans, not off the rows: a row can also be unpriced because
    // a feed is down, which does clear by waiting. This one does not.
    let unpriceable = !plans.is_empty() && plans.iter().all(|p| !p.priced_in_usd());
    let gate = gate_of(&tokens, &gas, min_gas, unpriceable);
    let network_label = cfg
        .pools
        .iter()
        .find_map(|pool| setup::pool_identity(cfg.chain_id, pool))
        .map(|c| c.network_label)
        .or_else(|| setup::network_label(cfg.chain_id).map(str::to_string));
    let explorer = |address: &Option<String>| {
        address
            .as_deref()
            .and_then(|a| setup::address_explorer_url(cfg.chain_id, a))
    };
    let capital_address = vault_address.clone().or_else(|| operator_address.clone());

    // Every read is in; the first failure speaks for the request.
    let read_error = capital_errors
        .iter()
        .chain(wallet_errors.iter())
        .next()
        .cloned();
    // What the key can reach. The vault outlives the key — its money is not
    // lost with the bot — so with a vault only the signer wallet's own
    // balances, and only the failures reading them, stand in the way of
    // removing it. With no vault the capital is that wallet, so both count.
    let own_tokens = wallet_tokens.as_deref().unwrap_or(&tokens);
    let key_error = match vault {
        Some(_) => wallet_errors.first(),
        None => capital_errors.first().or_else(|| wallet_errors.first()),
    };
    let remove_blocked_by = remove_refusal(
        operator_address.as_deref(),
        own_tokens,
        &gas,
        key_error.map(String::as_str),
    );
    Ok(FundingBody {
        capital_explorer_url: explorer(&capital_address),
        capital_source: if vault.is_some() { "vault" } else { "wallet" },
        capital_address,
        explorer_url: explorer(&operator_address),
        operator_address,
        chain_id: cfg.chain_id,
        network_label,
        permit2: cfg.permit2.clone(),
        tokens,
        wallet_tokens,
        vault_owner,
        vault_fee_recipient,
        gas,
        gate,
        read_error,
        remove_blocked_by,
        checked_at_unix: now_unix(),
    })
}

/// The part of the signer wallet's native balance its gas row reports. When a
/// token row is the gas coin's ERC-20 those rows read the same coins, so gas
/// keeps the reserve (or all of a smaller balance) and the row keeps the rest
/// ([`GasReserve::spendable`]); the two always add back up to `native`.
/// Otherwise gas is the whole balance.
fn gas_share(native: U256, gas_reserve: &GasReserve, plans: &[TokenPlan]) -> U256 {
    if plans.iter().any(|p| gas_reserve.covers(p.address)) {
        native.min(gas_reserve.amount())
    } else {
        native
    }
}

/// A read's value, keeping its failure for `readError` instead of dropping it.
fn value_of<T: Copy>(read: Option<&anyhow::Result<T>>, errors: &mut Vec<String>) -> Option<T> {
    match read {
        Some(Ok(v)) => Some(*v),
        Some(Err(e)) => {
            errors.push(format!("{e:#}"));
            None
        }
        None => None,
    }
}

/// What a token is worth in dollars, and why it isn't when it isn't.
struct PlanPrice {
    price: Option<f64>,
    source: Option<&'static str>,
    error: Option<String>,
}

/// Price one plan off the feeds already fetched, by its [`PriceRule`].
fn price_of(plan: &TokenPlan, feed_prices: &HashMap<String, Result<f64, String>>) -> PlanPrice {
    let unpriced = |why: String| PlanPrice {
        price: None,
        source: None,
        error: Some(why),
    };
    let fed = |url: &str| match feed_prices.get(url) {
        Some(Ok(p)) => Ok(*p),
        Some(Err(e)) => Err(e.clone()),
        None => Err("this pool has no price feed".to_string()),
    };
    let from_feed = |price: f64| PlanPrice {
        price: Some(price),
        source: Some("feed"),
        error: None,
    };
    match &plan.price_rule {
        PriceRule::NotADollarPair => unpriced(NOT_A_DOLLAR_PAIR.to_string()),
        PriceRule::Dollar => PlanPrice {
            price: Some(1.0),
            source: Some("fixed"),
            error: None,
        },
        PriceRule::Feed(url) => fed(url).map_or_else(unpriced, from_feed),
        // `is_price_usable` already refused a zero or negative feed price.
        PriceRule::InverseFeed(url) => fed(url).map_or_else(unpriced, |p| from_feed(1.0 / p)),
    }
}

/// One token row: what this address holds of it, and what that is worth.
fn row_of(
    plan: &TokenPlan,
    symbol: Option<String>,
    balance: Option<U256>,
    allowance: Option<U256>,
    price: &PlanPrice,
) -> FundingTokenBody {
    let usd = match (balance, price.price) {
        (Some(b), Some(p)) => Some(units(b, plan.decimals) * p),
        _ => None,
    };
    FundingTokenBody {
        role: plan.role,
        symbol: plan
            .ticker
            .clone()
            .or(symbol)
            .unwrap_or_else(|| short_token(&plan.key)),
        token: plan.key.clone(),
        decimals: plan.decimals,
        balance: balance.map(|b| b.to_string()),
        balance_text: balance.map(|b| format_units(b, plan.decimals)),
        price: price.price,
        price_source: price.source,
        price_error: price.error.clone(),
        unpriceable: !plan.priced_in_usd(),
        usd,
        funded: usd.map(|u| u >= FUND_MIN_TOKEN_USD),
        approval_needed: plan.approval_needed,
        permit2_allowance: allowance.map(|a| a.to_string()),
        permit2_required: (plan.approval_needed && !plan.uses_max_liquidity)
            .then(|| plan.required.to_string()),
        uses_max_liquidity: plan.uses_max_liquidity,
        approved: if plan.approval_needed {
            allowance.map(|a| {
                approval_action(a, plan.required, plan.uses_max_liquidity, ApprovalMode::Max)
                    == ApprovalAction::AlreadyApproved
            })
        } else {
            None
        },
    }
}

/// The signer wallet's vault shares as a token row.
///
/// The key holds shares when it is the vault's fee recipient: fees are minted
/// as shares, not paid out. They are money the key controls, so they count for
/// the remove gate and show beside the wallet's other balances, and a withdraw
/// can send them on (see [`crate::chain::withdraw`]).
///
/// Every read here is a call on the vault, so a failure lands in
/// `vault_errors` and, like the vault's other views, doesn't refuse a delete:
/// a vault address that isn't one would otherwise trap the bot forever. The
/// row then has no balance. The vault's other views only cost it its price.
fn share_row(
    reads: &ShareReads,
    settlement: Option<(&TokenPlan, &PlanPrice)>,
    vault_errors: &mut Vec<String>,
) -> FundingTokenBody {
    let decimals = value_of(Some(&reads.decimals), vault_errors)
        .and_then(|d| u8::try_from(d).ok())
        .filter(|d| *d <= 36);
    let balance = value_of(Some(&reads.balance), vault_errors).filter(|_| decimals.is_some());
    let decimals = decimals.unwrap_or(0);
    let price = share_price(reads.supply, reads.nav, settlement.map(|(_, p)| p));
    let usd = match (balance, price.price) {
        (Some(b), Some(p)) => Some(units(b, decimals) * p),
        _ => None,
    };
    FundingTokenBody {
        role: "share",
        symbol: reads
            .symbol
            .clone()
            .unwrap_or_else(|| "vault shares".to_string()),
        token: format!("{:#x}", reads.vault),
        decimals,
        balance: balance.map(|b| b.to_string()),
        balance_text: balance.map(|b| format_units(b, decimals)),
        price: price.price,
        price_source: price.source,
        price_error: price.error,
        unpriceable: settlement.is_some_and(|(plan, _)| !plan.priced_in_usd()),
        usd,
        funded: None,
        approval_needed: false,
        permit2_allowance: None,
        permit2_required: None,
        uses_max_liquidity: false,
        approved: None,
    }
}

/// Dollars per share: the vault's last settled NAV over its supply, times the
/// settlement asset's dollar price. Shares and NAV share the settlement asset's
/// decimals, so the ratio of atomic counts is settlement tokens per share.
///
/// The last settled NAV, not a live one: the vault only prices its inventory
/// when an epoch settles. Close enough for a balance sheet; the redeem pays
/// whatever the inventory is worth when it settles.
fn share_price(
    supply: Option<U256>,
    nav: Option<U256>,
    settlement: Option<&PlanPrice>,
) -> PlanPrice {
    let unpriced = |why: &str| PlanPrice {
        price: None,
        source: None,
        error: Some(why.to_string()),
    };
    let Some(settlement) = settlement else {
        return unpriced("the panel couldn't tell which of this bot's tokens the vault settles in");
    };
    let Some(per_settlement) = settlement.price else {
        return PlanPrice {
            price: None,
            source: None,
            error: settlement.error.clone(),
        };
    };
    let (Some(supply), Some(nav)) = (supply, nav) else {
        return unpriced("the vault's NAV couldn't be read");
    };
    if supply.is_zero() || nav.is_zero() {
        return unpriced("the vault hasn't settled a NAV yet");
    }
    let per_share = units(nav, 0) / units(supply, 0);
    PlanPrice {
        price: Some(per_share * per_settlement),
        source: Some("nav"),
        error: None,
    }
}

/// Every distinct token across the pools, stable side first per pool, with
/// what the approval preflight commits to it.
///
/// A vault maker commits nothing: the vault granted Permit2 on both legs in
/// its constructor and the operator key only signs, so every row comes back
/// with `approvalNeeded` false and the panel asks the chain for no allowances.
fn plan_tokens(cfg: &Config, vaulted: bool) -> Result<Vec<TokenPlan>, ApiError> {
    let required = match vaulted {
        true => Vec::new(),
        false => required_approvals(cfg).map_err(|e| ApiError::bad_request(format!("{e:#}")))?,
    };
    let tickers = token_symbols(cfg);
    let mut plans: Vec<TokenPlan> = Vec::new();
    for pool in &cfg.pools {
        let feed_url = pool
            .feed_url
            .clone()
            .unwrap_or_else(|| cfg.feed.url.clone());
        let debt = parse_token(&pool.debt, "stable")?;
        let collateral = parse_token(&pool.collateral, "soft")?;
        let rules = pool_price_rules(cfg.chain_id, collateral, debt, &feed_url);
        for (address, role, decimals, price_rule) in [
            (debt, "stable", pool.debt_decimals, rules.debt),
            (
                collateral,
                "soft",
                pool.collateral_decimals,
                rules.collateral,
            ),
        ] {
            let key = format!("{address:#x}");
            if plans.iter().any(|p| p.key == key) {
                continue;
            }
            let req = required.iter().find(|r| r.token == address);
            plans.push(TokenPlan {
                address,
                ticker: tickers.get(&key).cloned(),
                key,
                role,
                decimals,
                price_rule,
                approval_needed: req.is_some(),
                required: req.map(|r| r.required).unwrap_or(U256::ZERO),
                uses_max_liquidity: req.map(|r| r.uses_max_liquidity).unwrap_or(false),
            });
        }
    }
    Ok(plans)
}

/// How each side of one pool is priced. The dollar is fixed at 1.0 on
/// whichever side it sits, and the other side takes the feed (debt per
/// collateral) the right way up. Both sides a dollar (USDC/USDT) needs no feed.
struct PoolPriceRules {
    collateral: PriceRule,
    debt: PriceRule,
}

fn pool_price_rules(
    chain_id: u64,
    collateral: Address,
    debt: Address,
    feed_url: &str,
) -> PoolPriceRules {
    let is_dollar = |a: Address| is_dollar_token(chain_id, &format!("{a:#x}"));
    match (is_dollar(collateral), is_dollar(debt)) {
        (true, true) => PoolPriceRules {
            collateral: PriceRule::Dollar,
            debt: PriceRule::Dollar,
        },
        (false, true) => PoolPriceRules {
            collateral: PriceRule::Feed(feed_url.to_string()),
            debt: PriceRule::Dollar,
        },
        (true, false) => PoolPriceRules {
            collateral: PriceRule::Dollar,
            debt: PriceRule::InverseFeed(feed_url.to_string()),
        },
        (false, false) => PoolPriceRules {
            collateral: PriceRule::NotADollarPair,
            debt: PriceRule::NotADollarPair,
        },
    }
}

/// One of a pool's token addresses, or a 400 naming the side that is wrong.
fn parse_token(raw: &str, role: &str) -> Result<Address, ApiError> {
    raw.trim().parse::<Address>().map_err(|e| {
        ApiError::bad_request(format!(
            "the pool's {role} token address {raw:?} is not valid: {e}"
        ))
    })
}

/// The addresses `/funding` reads at. Each is `None` when there is nothing
/// to read there.
struct Owners {
    /// Where the money the bot quotes against sits: the vault, else the wallet.
    capital: Option<Address>,
    /// Permit2, when the capital is a wallet whose allowances matter.
    permit2: Option<Address>,
    vault: Option<Address>,
    /// The vault's settlement and corridor assets, when an earlier poll has
    /// already read them. Their rows come from the inventory views, so their
    /// `balanceOf` at the vault is not asked.
    vault_assets: Vec<Address>,
    /// The signer wallet, when it is a second address beside the vault.
    dust: Option<Address>,
    /// The signer wallet, which pays the gas.
    gas: Option<Address>,
}

/// Where one token's reads sit in the batch.
struct TokenSlots {
    balance: Option<usize>,
    allowance: Option<usize>,
    symbol: Option<usize>,
}

/// Where each answer lands in the batch [`funding_asks`] builds.
struct Slots {
    /// Empty when there is no capital address to read.
    tokens: Vec<TokenSlots>,
    /// The five views [`vault_inventory`] reads, in its order.
    inventory: Option<[usize; 5]>,
    dust: Vec<usize>,
    /// The vault's share token as the signer wallet holds it, when both exist.
    shares: Option<ShareSlots>,
    native: Option<usize>,
}

/// Where the share row's reads sit in the batch.
struct ShareSlots {
    vault: Address,
    balance: usize,
    symbol: usize,
    decimals: usize,
    supply: usize,
    nav: usize,
    owner: usize,
    fee_recipient: usize,
}

/// Every chain question this screen has, as one list, and where each answer
/// will land.
fn funding_asks(owners: &Owners, plans: &[TokenPlan]) -> (Vec<Ask>, Slots) {
    let mut asks: Vec<Ask> = Vec::new();
    let mut push = |ask: Ask| {
        asks.push(ask);
        asks.len() - 1
    };
    let tokens = match owners.capital {
        None => Vec::new(),
        Some(owner) => plans
            .iter()
            .map(|plan| TokenSlots {
                balance: (!owners.vault_assets.contains(&plan.address))
                    .then(|| push(balance_ask(plan.address, owner))),
                allowance: owners
                    .permit2
                    .map(|permit2| push(allowance_ask(plan.address, owner, permit2))),
                symbol: plan
                    .ticker
                    .is_none()
                    .then(|| push(symbol_ask(plan.address))),
            })
            .collect(),
    };
    let inventory = owners.vault.map(|vault| {
        [
            (encode_settlement_asset(), "settlementAsset()", true),
            (encode_corridor_asset(), "corridorAsset()", true),
            (encode_quotable_settlement(), "quotableSettlement()", false),
            (encode_liquid_settlement(), "liquidSettlement()", false),
            (encode_quotable_corridor(), "quotableCorridor()", false),
        ]
        .map(|(data, view, fixed)| {
            let ask = Ask::call(vault, data, format!("{view} on {vault}"));
            push(if fixed { ask.constant() } else { ask })
        })
    });
    let dust = match owners.dust {
        None => Vec::new(),
        Some(owner) => plans
            .iter()
            .map(|plan| push(balance_ask(plan.address, owner)))
            .collect(),
    };
    let shares = owners.vault.zip(owners.dust).map(|(vault, owner)| {
        let view = |data: Vec<u8>, what: &str| Ask::call(vault, data, format!("{what} on {vault}"));
        ShareSlots {
            vault,
            balance: push(balance_ask(vault, owner)),
            symbol: push(symbol_ask(vault)),
            decimals: push(view(encode_decimals(), "decimals()").constant()),
            supply: push(view(encode_total_supply(), "totalSupply()")),
            nav: push(view(encode_last_settled_nav(), "lastSettledNav()")),
            owner: push(view(encode_operator_admin(), "operatorAdmin()")),
            fee_recipient: push(view(encode_fee_recipient(), "feeRecipient()")),
        }
    });
    let native = owners.gas.map(|owner| push(Ask::native(owner)));
    let slots = Slots {
        tokens,
        inventory,
        dust,
        shares,
        native,
    };
    (asks, slots)
}

fn balance_ask(token: Address, owner: Address) -> Ask {
    Ask::call(
        token,
        encode_balance_of(owner),
        format!("balanceOf() on {token}"),
    )
}

/// ERC-20 `symbol()`, for a token the corridor catalog can't name. Fixed at
/// deploy, so asked once.
pub(super) fn symbol_ask(token: Address) -> Ask {
    Ask::call(
        token,
        keccak256(b"symbol()")[..4].to_vec(),
        format!("symbol() on {token}"),
    )
    .constant()
}

/// The vault's two assets, if an earlier read already learned them. Fixed in
/// the vault's constructor.
fn known_vault_assets(constants: &ChainConstants, chain_id: u64, vault: Address) -> Vec<Address> {
    [encode_settlement_asset(), encode_corridor_asset()]
        .into_iter()
        .filter_map(|data| constants.get(chain_id, &Read::Call { to: vault, data }))
        .map(|out| word(&Ok(out), "vault asset").map(address_from_word))
        .filter_map(Result::ok)
        .collect()
}

/// The answers, decoded into what the rest of the handler weighs.
struct ChainReads {
    tokens: Vec<TokenRead>,
    inventory: Option<anyhow::Result<HashMap<String, U256>>>,
    /// The vault's settlement asset, when `settlementAsset()` answered.
    settlement: Option<Address>,
    dust: Vec<anyhow::Result<U256>>,
    shares: Option<ShareReads>,
    native: Option<anyhow::Result<U256>>,
}

/// What came back for the signer wallet's vault shares.
struct ShareReads {
    vault: Address,
    balance: anyhow::Result<U256>,
    symbol: Option<String>,
    decimals: anyhow::Result<U256>,
    supply: Option<U256>,
    nav: Option<U256>,
    owner: Option<Address>,
    fee_recipient: Option<Address>,
}

fn chain_reads(
    slots: &Slots,
    asks: &[Ask],
    answers: &[Answer],
    vault: Option<Address>,
    executor_routed: bool,
) -> ChainReads {
    let missing: Answer = Err("the RPC returned no answer for this read".to_string());
    let answer = |i: usize| answers.get(i).unwrap_or(&missing);
    let uint = |i: usize| token_uint(answer(i), &asks[i].what);
    let view = |i: usize| word(answer(i), &asks[i].what);
    ChainReads {
        tokens: slots
            .tokens
            .iter()
            .map(|t| TokenRead {
                balance: t.balance.map(uint),
                allowance: t.allowance.map(uint),
                symbol: t
                    .symbol
                    .and_then(|i| answer(i).as_ref().ok())
                    .and_then(|out| decode_string_return(out)),
            })
            .collect(),
        inventory: vault
            .zip(slots.inventory)
            .map(|(vault, slots)| vault_inventory(vault, slots.map(view), executor_routed)),
        settlement: slots
            .inventory
            .and_then(|[settlement, ..]| view(settlement).ok())
            .map(address_from_word)
            .filter(|a| !a.is_zero()),
        dust: slots.dust.iter().map(|i| uint(*i)).collect(),
        shares: slots.shares.as_ref().map(|s| ShareReads {
            vault: s.vault,
            balance: uint(s.balance),
            symbol: answer(s.symbol)
                .as_ref()
                .ok()
                .and_then(|out| decode_string_return(out)),
            decimals: view(s.decimals),
            supply: view(s.supply).ok(),
            nav: view(s.nav).ok(),
            owner: view(s.owner).ok().map(address_from_word),
            fee_recipient: view(s.fee_recipient).ok().map(address_from_word),
        }),
        native: slots.native.map(view),
    }
}

/// What the vault will actually quote, by lowercase token address, from
/// `settlementAsset`, `corridorAsset`, `quotableSettlement`,
/// `liquidSettlement` and `quotableCorridor`, in that order.
///
/// Not `balanceOf`. `allocateIdle` parks settlement above the liquid floor in
/// the yield adapter, so a working vault's raw balance reads low — one holding
/// 2 USDT with 1.99 in Aave shows 0.01 — and it reads high the other way,
/// counting deposits queued for the next epoch and redemptions already
/// reserved, neither of which the vault may trade. These are the same views
/// the bot sizes its quotes from (`read_vault_inventory` in `src/rfq`), so the
/// panel's answer to "what does this corridor have to work with" is the bot's.
///
/// Whether the yield position counts depends on the route: with a
/// `[vault].order_executor` listed, a fill recalls from the adapter before the
/// Permit2 pull, so the whole position is quotable; without one only the idle
/// part is. Same rule as the bot's, from the same function.
///
/// An error, the first view that failed, when the views don't answer — a
/// quiet fall back to `balanceOf` would be the wrong number with nothing
/// saying so.
fn vault_inventory(
    vault: Address,
    reads: [anyhow::Result<U256>; 5],
    executor_routed: bool,
) -> anyhow::Result<HashMap<String, U256>> {
    let [settlement, corridor, quotable, liquid, corridor_qty] = reads;
    let settlement = address_from_word(settlement?);
    let corridor = address_from_word(corridor?);
    anyhow::ensure!(
        !settlement.is_zero() && !corridor.is_zero(),
        "the vault at {vault} names no settlement or corridor asset — is that address an \
         OperatorVault on this chain?"
    );
    Ok(HashMap::from([
        (
            format!("{settlement:#x}"),
            quotable_settlement_for_route(quotable?, liquid?, executor_routed),
        ),
        (format!("{corridor:#x}"), corridor_qty?),
    ]))
}

/// One chain read under the screen's budget. A read that runs out of time
/// fails like any other read, with a message that says which node it was.
pub(super) async fn budgeted<T>(
    rpc_url: &str,
    read: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout(CHAIN_BUDGET, read).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(timed_out(rpc_url))),
    }
}

/// Decode an ABI `string` return, accepting the `bytes32` form some older
/// tokens use. `None` for anything else, including an empty string.
pub(super) fn decode_string_return(out: &[u8]) -> Option<String> {
    let text = if out.len() >= 64 {
        let offset = U256::from_be_slice(&out[..32]).try_into().ok()?;
        let len: usize = U256::from_be_slice(out.get(offset..offset + 32)?)
            .try_into()
            .ok()?;
        std::str::from_utf8(out.get(offset + 32..offset + 32 + len)?).ok()?
    } else if out.len() == 32 {
        let end = out.iter().position(|b| *b == 0).unwrap_or(32);
        std::str::from_utf8(&out[..end]).ok()?
    } else {
        return None;
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// One fetch per distinct feed URL, each under its own budget.
async fn fetch_feed_prices(plans: &[TokenPlan]) -> HashMap<String, Result<f64, String>> {
    let mut urls: Vec<&str> = Vec::new();
    for plan in plans {
        // Only a row priced off its pool's feed needs one: a dollar is fixed,
        // and a pool with no dollar side is unpriced whatever its feed says.
        if let Some(url) = plan.price_rule.feed_url() {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    let fetched = futures_util::future::join_all(urls.iter().map(|url| async move {
        let result = match tokio::time::timeout(PRICE_BUDGET, HttpFeed::new(*url).fetch()).await {
            Ok(Ok(quote)) if is_price_usable(quote.price) => Ok(quote.price),
            Ok(Ok(quote)) => Err(format!(
                "the feed returned an unusable price ({})",
                quote.price
            )),
            Ok(Err(e)) => Err(format!("{e:#}")),
            Err(_) => Err(format!(
                "the feed at {url} didn't answer within {} seconds",
                PRICE_BUDGET.as_secs()
            )),
        };
        (url.to_string(), result)
    }))
    .await;
    fetched.into_iter().collect()
}

/// Whether the gas balance clears the gate.
///
/// With a price: the dollar test, against the figure this chain and this many
/// pending approvals call for. Without one (a chain nobody prices): any
/// non-zero balance, because there is no threshold to hold it to.
pub(super) fn gas_ok(
    balance: Option<U256>,
    usd: Option<f64>,
    priced: bool,
    min_usd: f64,
) -> Option<bool> {
    let balance = balance?;
    if priced {
        return usd.map(|u| u >= min_usd);
    }
    Some(balance > U256::ZERO)
}

/// The dollars of gas the wallet needs before the wizard starts spending it.
///
/// One transaction's worth per approval still to send, and never less than one
/// transaction's worth: after the approvals the bot still has to start. A flat
/// figure across chains does not work. Two ERC-20 approves on Ethereum cost
/// several dollars, so a flat $1 would pass the gate and then die on the second
/// approve, with no way left in the wizard to end at either "live" or
/// "waiting"; on Celo the same $1 asks for a hundred times what is needed.
pub(super) fn min_gas_usd(chain_id: u64, approvals_pending: usize) -> f64 {
    let per_tx = gas_token(chain_id)
        .map(|g: GasToken| g.tx_gas_usd)
        .unwrap_or(FUND_MIN_GAS_USD);
    per_tx * approvals_pending.max(1) as f64
}

/// Symbols the bot still needs a Permit2 approval for.
///
/// Deliberately not filtered by balance. The bot's live-start preflight bails
/// while any enabled side is unapproved, so a bot approved only on the funded
/// side could never start. See the module docs.
fn approvals_missing(tokens: &[FundingTokenBody]) -> Vec<String> {
    tokens
        .iter()
        .filter(|t| t.approval_needed && t.approved != Some(true))
        .map(|t| t.symbol.clone())
        .collect()
}

/// The start decision, from the rows.
///
/// `unpriceable` says the rows could not be valued for a reason no wallet can
/// fix: see [`FundingGateBody::unpriceable`]. It does not change the decision
/// (an unvalued row is not funded either way), only what the screen may say
/// about it.
fn gate_of(
    tokens: &[FundingTokenBody],
    gas: &FundingGasBody,
    min_gas_usd: f64,
    unpriceable: bool,
) -> FundingGateBody {
    let funded_tokens: Vec<String> = tokens
        .iter()
        .filter(|t| t.funded == Some(true))
        .map(|t| t.symbol.clone())
        .collect();
    let needs_side = funded_tokens.is_empty();
    let needs_gas = gas.ok != Some(true);
    FundingGateBody {
        // Gas alone. `needs_side` is reported for Live, which waits for the
        // money, but an empty wallet with gas in it is ready to be approved.
        passes: !needs_gas,
        min_token_usd: FUND_MIN_TOKEN_USD,
        min_gas_usd,
        funded_tokens,
        approvals_missing: approvals_missing(tokens),
        needs_side,
        needs_gas,
        unpriceable,
    }
}

/// Whole tokens as a float, for dollar math. Precise enough for a threshold.
pub(super) fn units(atomic: U256, decimals: u8) -> f64 {
    let raw: f64 = atomic.to_string().parse().unwrap_or(f64::INFINITY);
    raw / 10f64.powi(i32::from(decimals))
}

pub(super) use crate::rfq::math::format_units;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panel::docker::ContainerState;
    use crate::panel::http::mock_chain::{mock_rpc, MockChain};
    use crate::panel::http::testkit::{harness, Harness, TEST_KEY};
    use crate::setup;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::Router;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    const CELO_CHAIN: u64 = 42220;
    const USDT: &str = "0x48065fbBE25f71C9282ddf5e1cD6D6A887483D5e";
    const CNGN: &str = "0xF6829D7393dAe24509eb1E52eE8e572e2E271a4f";
    const USDT_BSC: &str = "0x55d398326f99059fF775485246999027B3197955";
    const CNGN_BSC: &str = "0xa8AEA66B361a8d53e8865c62D142167Af28Af058";

    /// Textile's API as the funding check sees it: `/native-price` (counted)
    /// and the `/price` feed, each with a fixed status.
    struct MockApi {
        base: String,
        native_hits: Arc<AtomicUsize>,
        _server: tokio::task::JoinHandle<()>,
    }

    async fn mock_api(native_status: u16, feed_status: u16, feed_price: f64) -> MockApi {
        mock_api_native(native_status, feed_status, feed_price, 0.08).await
    }

    /// As [`mock_api`], with the gas token's dollar price chosen by the caller.
    /// A BSC test needs a BNB-shaped number, not Celo's eight cents.
    async fn mock_api_native(
        native_status: u16,
        feed_status: u16,
        feed_price: f64,
        native_usd: f64,
    ) -> MockApi {
        let native_hits = Arc::new(AtomicUsize::new(0));
        let counter = native_hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/native-price",
                get(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::from_u16(native_status).unwrap(),
                            Json(json!({ "symbol": "NATIVEUSDT", "priceUsd": native_usd, "timestamp": 1 })),
                        )
                    }
                }),
            )
            .route(
                "/price",
                get(move || async move {
                    (
                        StatusCode::from_u16(feed_status).unwrap(),
                        Json(json!({ "price": feed_price, "timestamp": 1 })),
                    )
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        MockApi {
            base: format!("http://{addr}"),
            native_hits,
            _server: server,
        }
    }

    /// A cNGN/USDT Celo bot whose chain, API and feed are all local mocks.
    fn seed(h: &Harness, name: &str, rpc_url: &str, api_base: &str, feed_url: &str) {
        let corridor = setup::find_corridor("cngn-usdt-celo").unwrap();
        setup::write_config(h.root.join(name), corridor, TEST_KEY).unwrap();
        let path = h.root.join(name).join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace("https://forno.celo.org", rpc_url)
            .replace(
                "https://api.textilecredit.com/price?chainId=42220&pair=cngn-usdt",
                feed_url,
            )
            .replace("https://api.textilecredit.com", api_base);
        std::fs::write(&path, toml).unwrap();
        add_container(h, name);
    }

    /// The same shape on BNB Smart Chain, where the gas figures are cents.
    fn seed_bsc(h: &Harness, name: &str, rpc_url: &str, api_base: &str, feed_url: &str) {
        let corridor = setup::find_corridor("cngn-usdt-bsc").unwrap();
        setup::write_config(h.root.join(name), corridor, TEST_KEY).unwrap();
        let path = h.root.join(name).join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace("https://bsc-dataseed.binance.org", rpc_url)
            .replace(
                "https://api.textilecredit.com/price?chainId=56&pair=cngn-usdt",
                feed_url,
            )
            .replace("https://api.textilecredit.com", api_base);
        std::fs::write(&path, toml).unwrap();
        add_container(h, name);
    }

    /// GoldToken: CELO's ERC-20 face on Celo, the same coins as gas.
    const CELO: &str = "0x471EcE3750Da237f93B8E339c536989b8978a438";
    const COIN: u128 = 1_000_000_000_000_000_000;

    /// The Celo bot with its soft side swapped for `soft` at 18 decimals: a
    /// CELO/USDT bot when `soft` is [`CELO`].
    fn seed_soft(h: &Harness, name: &str, soft: &str, rpc_url: &str, api: &MockApi) {
        seed(h, name, rpc_url, &api.base, &feed_of(api));
        let path = h.root.join(name).join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace(CNGN, soft)
            .replace("collateral_decimals = 6", "collateral_decimals = 18");
        std::fs::write(&path, toml).unwrap();
    }

    /// A vault address the seeded bot's key is not: the OperatorVault holds
    /// the trading capital, the key only signs for it.
    const VAULT: &str = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
    const WALLET: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
    /// The vault's operator admin, a Safe in practice.
    const WALLET_OWNER: &str = "0x90F79bf6EB2c4f870365E785982E1f101E93b906";

    /// The chain's VaultOrderExecutor. Listed on a bot's `[vault]`, it is what
    /// makes the yield-adapter position quotable.
    const EXECUTOR: &str = "0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC";

    /// The same bot, with `[vault]` set. A top-level table header appended to
    /// the config can't land inside another table, so this is a safe suffix.
    fn attach_vault(h: &Harness, name: &str, vault: &str, executor: Option<&str>) {
        let path = h.root.join(name).join("stitch.toml");
        let toml = std::fs::read_to_string(&path).unwrap();
        let executor = match executor {
            Some(e) => format!("order_executor = \"{e}\"\n"),
            None => String::new(),
        };
        std::fs::write(
            &path,
            format!("{toml}\n[vault]\naddress = \"{vault}\"\n{executor}"),
        )
        .unwrap();
    }

    /// A vault that names this corridor's pair and answers its inventory
    /// views. `quotable` is the whole settlement position, `liquid` only the
    /// idle part; the gap is what `allocateIdle` put in the yield adapter.
    fn vault_views(chain: MockChain, quotable: u128, liquid: u128, corridor: u128) -> MockChain {
        vault_share_views(
            chain
                .view_address(VAULT, "settlementAsset()", USDT)
                .view_address(VAULT, "corridorAsset()", CNGN)
                .view(VAULT, "quotableSettlement()", U256::from(quotable))
                .view(VAULT, "liquidSettlement()", U256::from(liquid))
                .view(VAULT, "quotableCorridor()", U256::from(corridor)),
            0,
            WALLET_OWNER,
        )
    }

    /// The share-token views: a vault with 1,000 shares at a NAV of 1,100
    /// USDT (1.10 a share), owned by `WALLET_OWNER`, paying fees to
    /// `fee_recipient`, with `held` shares on the signer wallet.
    fn vault_share_views(chain: MockChain, held: u128, fee_recipient: &str) -> MockChain {
        chain
            .balance_of(VAULT, WALLET, held)
            .symbol(VAULT, "tvUSDT")
            .view(VAULT, "decimals()", U256::from(6u8))
            .view(VAULT, "totalSupply()", U256::from(1_000_000_000u64))
            .view(VAULT, "lastSettledNav()", U256::from(1_100_000_000u64))
            .view_address(VAULT, "operatorAdmin()", WALLET_OWNER)
            .view_address(VAULT, "feeRecipient()", fee_recipient)
    }

    fn add_container(h: &Harness, name: &str) {
        add_container_in(h, name, ContainerState::Exited);
    }

    fn add_container_in(h: &Harness, name: &str, state: ContainerState) {
        let mut c = crate::panel::docker::fake::container(&format!("stitch-{name}"), state);
        c.image = h.state.cfg.bot_image.clone();
        c.labels.insert(
            crate::panel::naming::LABEL_BOT.to_string(),
            name.to_string(),
        );
        c.mounts =
            crate::panel::docker::fake::dir_layout_mounts(&h.root.join(name).display().to_string());
        h.docker.add_container(c);
    }

    fn feed_of(api: &MockApi) -> String {
        format!("{}/price?chainId=42220&pair=cngn-usdt", api.base)
    }

    fn token<'a>(v: &'a serde_json::Value, symbol: &str) -> &'a serde_json::Value {
        v["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["symbol"] == symbol)
            .unwrap_or_else(|| panic!("no {symbol} row: {v}"))
    }

    fn row(symbol: &str, balance: Option<&str>, usd: Option<f64>) -> FundingTokenBody {
        FundingTokenBody {
            role: "stable",
            symbol: symbol.into(),
            token: "0x00".into(),
            decimals: 6,
            balance: balance.map(str::to_string),
            balance_text: None,
            price: None,
            price_source: None,
            price_error: None,
            unpriceable: false,
            usd,
            funded: None,
            approval_needed: false,
            permit2_allowance: None,
            permit2_required: None,
            uses_max_liquidity: false,
            approved: None,
        }
    }

    fn gas(usd: Option<f64>) -> FundingGasBody {
        FundingGasBody {
            symbol: "BNB".into(),
            balance: Some("1".into()),
            balance_text: None,
            price: None,
            price_source: None,
            usd,
            ok: None,
        }
    }

    #[test]
    fn remove_is_refused_for_money_unpriced_holdings_and_unreadable_wallets() {
        let owner = Some("0xabc");
        // Dust and leftover gas are cleanup.
        assert_eq!(
            remove_refusal(
                owner,
                &[row("USDT", Some("1"), Some(0.5))],
                &gas(Some(2.0)),
                None
            ),
            None
        );
        // Over the floor is losing money.
        let why = remove_refusal(
            owner,
            &[row("USDT", Some("1"), Some(9.0))],
            &gas(Some(2.0)),
            None,
        )
        .unwrap();
        assert!(
            why.contains("$11.00") && why.contains("Withdraw first"),
            "{why}"
        );
        // A balance nobody could price could be worth anything.
        let why = remove_refusal(
            owner,
            &[row("cNGN", Some("5"), None)],
            &gas(Some(0.0)),
            None,
        )
        .unwrap();
        assert!(
            why.contains("cNGN") && why.contains("cannot price"),
            "{why}"
        );
        // A balance that could not be read is the read error's business, not
        // an unpriced holding.
        let why = remove_refusal(
            owner,
            &[row("cNGN", None, None)],
            &gas(None),
            Some("node down."),
        )
        .unwrap();
        assert!(
            why.contains("cannot read this wallet") && why.contains("node down."),
            "{why}"
        );
        // Gas the panel can't price is a holding too: a custom chain's coin
        // with no dollar price could be worth anything.
        let why = remove_refusal(owner, &[row("cNGN", Some("0"), None)], &gas(None), None).unwrap();
        assert!(why.contains("BNB") && why.contains("cannot price"), "{why}");
        // Nothing held, nothing priced, no read error: nothing to weigh.
        let empty = FundingGasBody {
            balance: Some("0".into()),
            ..gas(None)
        };
        assert_eq!(
            remove_refusal(owner, &[row("cNGN", Some("0"), None)], &empty, None),
            None
        );
        // No key, nothing to lose, whatever else is true.
        assert_eq!(
            remove_refusal(
                None,
                &[row("USDT", Some("1"), Some(900.0))],
                &gas(None),
                Some("x")
            ),
            None
        );
    }

    #[tokio::test]
    async fn a_capped_allowance_is_reported_against_what_the_bot_quotes() {
        let h = harness("funding-capped");
        let mut chain = MockChain::on(CELO_CHAIN)
            .balance(USDT, 25_000_000)
            .balance(CNGN, 0)
            .native(20_000_000_000_000_000_000);
        chain
            .allowances
            .insert(USDT.to_lowercase(), U256::from(400_000u64));
        chain
            .allowances
            .insert(CNGN.to_lowercase(), U256::from(5_000_000u64));
        let node = mock_rpc(chain).await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        // Fixed sizes, as a custody wallet with capped allowances runs.
        let path = h.root.join("bot-a").join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace(
                r#"buy_total_liquidity_debt = "max""#,
                r#"buy_total_liquidity_debt = "1000000""#,
            )
            .replace(
                r#"sell_total_liquidity_collateral = "max""#,
                r#"sell_total_liquidity_collateral = "5000000""#,
            );
        std::fs::write(&path, toml).unwrap();

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        let usdt = token(&v, "USDT");
        assert_eq!(usdt["permit2Allowance"], "400000");
        assert_eq!(usdt["permit2Required"], "1000000");
        assert_eq!(usdt["usesMaxLiquidity"], false);
        assert_eq!(usdt["approved"], false, "below what the bot quotes");
        let cngn = token(&v, "cNGN");
        assert_eq!(cngn["permit2Required"], "5000000");
        assert_eq!(cngn["approved"], true, "exactly what the bot quotes");
    }

    #[tokio::test]
    async fn funding_reports_balances_gate_and_approvals() {
        let h = harness("funding-ok");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 25_000_000)
                .balance(CNGN, 0)
                .native(20_000_000_000_000_000_000),
        )
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(v["readError"].is_null(), "{body}");
        // The inventory reports the wallet in lowercase hex; the wizard shows
        // it as-is and the explorer accepts either case.
        let operator = v["operatorAddress"].as_str().unwrap().to_string();
        assert_eq!(
            operator.to_lowercase(),
            "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
        );
        assert_eq!(v["chainId"], 42220);
        assert_eq!(v["networkLabel"], "Celo");
        assert_eq!(
            v["explorerUrl"],
            format!("https://celoscan.io/address/{operator}")
        );

        let tokens = v["tokens"].as_array().unwrap();
        assert_eq!(tokens.len(), 2, "{body}");
        assert_eq!(tokens[0]["role"], "stable");
        assert_eq!(tokens[0]["symbol"], "USDT");
        assert_eq!(tokens[0]["balance"], "25000000");
        assert_eq!(tokens[0]["balanceText"], "25");
        assert_eq!(tokens[0]["price"], 1.0);
        assert_eq!(tokens[0]["priceSource"], "fixed");
        assert_eq!(tokens[0]["usd"], 25.0);
        assert_eq!(tokens[0]["funded"], true);
        assert_eq!(tokens[0]["approvalNeeded"], true);
        assert_eq!(tokens[0]["permit2Allowance"], "0");
        assert_eq!(tokens[0]["approved"], false);
        // The preset quotes the whole balance, which no fixed amount covers.
        assert!(tokens[0]["permit2Required"].is_null(), "{body}");
        assert_eq!(tokens[0]["usesMaxLiquidity"], true);
        assert_eq!(tokens[1]["role"], "soft");
        assert_eq!(tokens[1]["symbol"], "cNGN");
        assert_eq!(tokens[1]["priceSource"], "feed");
        assert_eq!(tokens[1]["price"], 0.00073);
        assert_eq!(tokens[1]["usd"], 0.0);
        assert_eq!(tokens[1]["funded"], false);

        assert_eq!(v["gas"]["symbol"], "CELO");
        assert_eq!(v["gas"]["balanceText"], "20");
        assert_eq!(v["gas"]["priceSource"], "textile");
        let gas_usd = v["gas"]["usd"].as_f64().unwrap();
        assert!((gas_usd - 1.6).abs() < 1e-9, "{body}");
        assert_eq!(v["gas"]["ok"], true);

        assert_eq!(v["gate"]["passes"], true, "{body}");
        assert_eq!(v["gate"]["minTokenUsd"], 20.0);
        assert_eq!(v["gate"]["minGasUsd"], 0.12);
        assert_eq!(v["gate"]["fundedTokens"], json!(["USDT"]));
        assert_eq!(v["gate"]["approvalsMissing"], json!(["USDT", "cNGN"]));
        assert_eq!(v["gate"]["needsSide"], false);
        assert_eq!(v["gate"]["needsGas"], false);
        assert!(v["checkedAtUnix"].as_u64().unwrap() > 1_700_000_000);
    }

    /// `/funding` for one bot on `chain`, and how many requests the node saw.
    async fn funding_with_hits(
        name: &str,
        chain: MockChain,
        vault: Option<&str>,
    ) -> (serde_json::Value, usize) {
        let h = harness(name);
        let node = mock_rpc(chain).await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        if let Some(vault) = vault {
            attach_vault(&h, "bot-a", vault, None);
        }
        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut v = Harness::parse(&body);
        v["checkedAtUnix"] = json!(0);
        (v, node.hits.load(Ordering::SeqCst))
    }

    /// Batching changes how many requests the node sees and nothing else: the
    /// same wallet reads the same with and without Multicall3.
    #[tokio::test]
    async fn a_wallet_bot_is_one_request_with_multicall3() {
        let chain = MockChain::on(CELO_CHAIN)
            .balance(USDT, 25_000_000)
            .balance(CNGN, 0)
            .native(20_000_000_000_000_000_000);
        let (one_by_one, _) = funding_with_hits("funding-seq", chain.clone(), None).await;
        let (batched, hits) =
            funding_with_hits("funding-batched", chain.with_multicall3(), None).await;
        // The client asks a new endpoint list its chain once, then the
        // whole poll is one batch.
        assert_eq!(
            hits, 2,
            "the chain check, then balances, allowances and gas in one request"
        );
        assert_eq!(batched, one_by_one);
        assert!(batched["readError"].is_null(), "{batched}");
    }

    #[tokio::test]
    async fn a_vault_bot_is_one_request_with_multicall3() {
        let chain = vault_views(
            MockChain::on(CELO_CHAIN)
                .balance_of(USDT, VAULT, 25_000_000)
                .balance_of(USDT, WALLET, 1_000_000)
                .balance(CNGN, 0)
                .native(20_000_000_000_000_000_000),
            25_000_000,
            25_000_000,
            0,
        );
        let (one_by_one, _) =
            funding_with_hits("funding-vault-seq", chain.clone(), Some(VAULT)).await;
        let (batched, hits) = funding_with_hits(
            "funding-vault-batched",
            chain.with_multicall3(),
            Some(VAULT),
        )
        .await;
        assert_eq!(
            hits, 2,
            "the chain check, then vault views, dust and gas in one request"
        );
        assert_eq!(batched, one_by_one);
        assert_eq!(token(&batched, "USDT")["balanceText"], "25", "{batched}");
    }

    /// A vault's assets are fixed at deploy, so the second poll reads neither
    /// them nor the vault's `balanceOf` for them (the rows come from its
    /// inventory views). Counted without Multicall3, where every read is a
    /// request of its own.
    #[tokio::test]
    async fn a_vault_bot_reads_its_assets_once() {
        let h = harness("funding-vault-constants");
        let node = mock_rpc(vault_views(
            MockChain::on(CELO_CHAIN)
                .balance_of(USDT, WALLET, 1_000_000)
                .native(20_000_000_000_000_000_000),
            25_000_000,
            25_000_000,
            0,
        ))
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        attach_vault(&h, "bot-a", VAULT, None);

        let (_, first) = h.get("/api/bots/bot-a/funding").await;
        let after_first = node.hits.swap(0, Ordering::SeqCst);
        let (_, second) = h.get("/api/bots/bot-a/funding").await;
        let after_second = node.hits.load(Ordering::SeqCst);
        let normalise = |body: &str| {
            let mut v = Harness::parse(body);
            v["checkedAtUnix"] = json!(0);
            v
        };
        assert_eq!(normalise(&first), normalise(&second));
        assert_eq!(
            after_first - after_second,
            7,
            "settlementAsset, corridorAsset, two balanceOf at the vault, the share token's \
             symbol and decimals, and the endpoint's one chain check"
        );
    }

    /// A cNGN/USDT bot whose container is running, as the snapshot tests need.
    fn seed_running(h: &Harness, name: &str, rpc_url: &str, api: &MockApi) {
        let corridor = setup::find_corridor("cngn-usdt-celo").unwrap();
        setup::write_config(h.root.join(name), corridor, TEST_KEY).unwrap();
        let path = h.root.join(name).join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace("https://forno.celo.org", rpc_url)
            .replace(
                "https://api.textilecredit.com/price?chainId=42220&pair=cngn-usdt",
                &feed_of(api),
            )
            .replace("https://api.textilecredit.com", &api.base);
        std::fs::write(&path, toml).unwrap();
        add_container_in(h, name, ContainerState::Running);
    }

    /// What a running wallet bot leaves for the panel: both balances and
    /// allowances, and the gas, as of `at`.
    fn write_bot_snapshot(h: &Harness, name: &str, at: u64, usdt: u128) {
        use crate::chain::multicall::{encode_get_eth_balance, Call, CANONICAL_MULTICALL3};
        use crate::chain::snapshot::{record, ChainReads, FILE};
        use crate::closer::executor::encode_allowance;
        let dir = h.root.join(name);
        let cfg =
            Config::from_toml(&std::fs::read_to_string(dir.join("stitch.toml")).unwrap()).unwrap();
        let owner: Address = WALLET.parse().unwrap();
        let permit2: Address = cfg.permit2.parse().unwrap();
        let (usdt_token, cngn): (Address, Address) = (USDT.parse().unwrap(), CNGN.parse().unwrap());
        let calls = [
            Call::new(usdt_token, encode_balance_of(owner)),
            Call::new(usdt_token, encode_allowance(owner, permit2)),
            Call::new(cngn, encode_balance_of(owner)),
            Call::new(cngn, encode_allowance(owner, permit2)),
            Call::new(CANONICAL_MULTICALL3, encode_get_eth_balance(owner)),
        ];
        let words = [
            U256::from(usdt),
            U256::MAX,
            U256::ZERO,
            U256::MAX,
            U256::from(20_000_000_000_000_000_000u128),
        ]
        .map(|w| {
            Some(alloy_primitives::Bytes::from(
                w.to_be_bytes::<32>().to_vec(),
            ))
        });
        let snapshot = ChainReads::new(cfg.chain_id, at, record(&calls, &words));
        std::fs::write(dir.join(FILE), serde_json::to_string(&snapshot).unwrap()).unwrap();
    }

    /// The chain the snapshot tests disagree with: 1 USDT and 20 CELO.
    async fn chain_with_one_usdt() -> crate::chain::mock_node::MockNode {
        mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 1_000_000)
                .balance(CNGN, 0)
                .native(20_000_000_000_000_000_000),
        )
        .await
    }

    #[tokio::test]
    async fn a_running_bot_answers_from_its_own_reads() {
        let h = harness("funding-snapshot");
        let node = chain_with_one_usdt().await;
        let api = mock_api(200, 200, 0.00073).await;
        seed_running(&h, "bot-a", &node.url, &api);
        write_bot_snapshot(&h, "bot-a", now_unix(), 25_000_000);

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(v["readError"].is_null(), "{body}");
        assert_eq!(token(&v, "USDT")["balanceText"], "25", "the bot's number");
        assert_eq!(token(&v, "USDT")["approved"], true);
        assert_eq!(v["gas"]["balanceText"], "20");
        assert_eq!(node.hits.load(Ordering::SeqCst), 0, "no RPC at all");
    }

    #[tokio::test]
    async fn a_stale_snapshot_or_a_stopped_bot_reads_the_chain() {
        let h = harness("funding-snapshot-stale");
        let node = chain_with_one_usdt().await;
        let api = mock_api(200, 200, 0.00073).await;
        seed_running(&h, "bot-a", &node.url, &api);
        write_bot_snapshot(
            &h,
            "bot-a",
            now_unix() - SNAPSHOT_MAX_AGE_SECS - 1,
            25_000_000,
        );
        let (_, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(token(&Harness::parse(&body), "USDT")["balanceText"], "1");

        // Fresh, but the bot isn't running: whatever wrote it isn't reading.
        let h = harness("funding-snapshot-stopped");
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        write_bot_snapshot(&h, "bot-a", now_unix(), 25_000_000);
        let (_, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(token(&Harness::parse(&body), "USDT")["balanceText"], "1");
    }

    /// Deleting a key is the one thing the panel can't undo, so its check never
    /// takes the bot's word: here the snapshot says the wallet is empty and
    /// the chain says it holds $25.
    #[tokio::test]
    async fn the_remove_gate_reads_the_chain_even_with_a_fresh_snapshot() {
        let h = harness("funding-snapshot-remove");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 25_000_000)
                .balance(CNGN, 0)
                .native(20_000_000_000_000_000_000),
        )
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed_running(&h, "bot-a", &node.url, &api);
        write_bot_snapshot(&h, "bot-a", now_unix(), 0);
        let bot = h.state.bot("bot-a").await.unwrap();

        let shown = read_funding(&h.state, &bot, FundingSource::PreferBot)
            .await
            .unwrap();
        assert!(
            shown.remove_blocked_by.is_none(),
            "the snapshot's empty wallet"
        );
        let gate = read_funding(&h.state, &bot, FundingSource::Chain)
            .await
            .unwrap();
        assert!(
            gate.remove_blocked_by.is_some(),
            "the chain's $25 blocks removal"
        );
    }

    /// 100 CELO in the wallet is 100 coins, not 200: the default 5 are gas,
    /// the other 95 are what the bot quotes.
    #[tokio::test]
    async fn a_celo_corridor_splits_the_coins_between_gas_and_inventory() {
        let h = harness("funding-celo-split");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 25_000_000)
                .balance(CELO, 100 * COIN)
                .symbol(CELO, "CELO")
                .native(100 * COIN),
        )
        .await;
        let api = mock_api(200, 200, 0.08).await;
        seed_soft(&h, "bot-a", CELO, &node.url, &api);

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(v["readError"].is_null(), "{body}");
        let celo = token(&v, "CELO");
        assert_eq!(celo["balanceText"], "95", "{body}");
        assert_eq!(v["gas"]["balanceText"], "5", "{body}");
        let gas_usd = v["gas"]["usd"].as_f64().unwrap();
        assert!((gas_usd - 0.4).abs() < 1e-9, "{body}");
        assert_eq!(v["gate"]["needsGas"], false, "{body}");
        // The stable side is untouched.
        assert_eq!(v["tokens"][0]["role"], "stable", "{body}");
        assert_eq!(v["tokens"][0]["balance"], "25000000", "{body}");
    }

    /// Below the reserve, every coin is gas and the row has nothing to quote.
    #[tokio::test]
    async fn a_celo_wallet_under_the_reserve_is_all_gas() {
        let h = harness("funding-celo-low");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 0)
                .balance(CELO, 3 * COIN)
                .symbol(CELO, "CELO")
                .native(3 * COIN),
        )
        .await;
        let api = mock_api(200, 200, 0.08).await;
        seed_soft(&h, "bot-a", CELO, &node.url, &api);

        let (_, body) = h.get("/api/bots/bot-a/funding").await;
        let v = Harness::parse(&body);
        assert_eq!(token(&v, "CELO")["balance"], "0", "{body}");
        assert_eq!(v["gas"]["balanceText"], "3", "{body}");
    }

    /// A token calling itself CELO at any other address is inventory, and gas
    /// is the whole native balance.
    #[tokio::test]
    async fn a_token_named_celo_elsewhere_is_not_gas() {
        let h = harness("funding-celo-spoof");
        let fake = "0x000000000000000000000000000000000000CE10";
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 0)
                .balance(fake, 100 * COIN)
                .symbol(fake, "CELO")
                .native(100 * COIN),
        )
        .await;
        let api = mock_api(200, 200, 0.08).await;
        seed_soft(&h, "bot-a", fake, &node.url, &api);

        let (_, body) = h.get("/api/bots/bot-a/funding").await;
        let v = Harness::parse(&body);
        assert_eq!(token(&v, "CELO")["balanceText"], "100", "{body}");
        assert_eq!(v["gas"]["balanceText"], "100", "{body}");
    }

    /// The screenshot this was reported from: a BSC wallet holding $0.07 of
    /// BNB, two approvals outstanding, and a wizard that would not move on.
    ///
    /// Sized off the chain, two approves on BSC are fractions of a cent, so the
    /// gate clears here. The end-to-end check exists because the unit test on
    /// [`min_gas_usd`] alone would not have caught a handler that passed the
    /// wrong chain id in: the copy on screen is this number and nothing else.
    #[tokio::test]
    async fn funding_on_bsc_asks_cents_of_gas_not_dollars() {
        let h = harness("funding-bsc");
        let node = mock_rpc(
            MockChain::on(56)
                .balance(USDT_BSC, 25_000_000_000_000_000_000)
                .balance(CNGN_BSC, 0)
                // 0.0001 BNB, the wallet from the report.
                .native(100_000_000_000_000),
        )
        .await;
        let api = mock_api_native(200, 200, 0.00073, 700.0).await;
        let feed = format!("{}/price?chainId=56&pair=cngn-usdt", api.base);
        seed_bsc(&h, "bot-a", &node.url, &api.base, &feed);

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["chainId"], 56);
        assert_eq!(v["gas"]["symbol"], "BNB");
        let gas_usd = v["gas"]["usd"].as_f64().unwrap();
        assert!((gas_usd - 0.07).abs() < 1e-9, "{body}");

        assert_eq!(
            v["gate"]["approvalsMissing"],
            json!(["USDT", "cNGN"]),
            "both sides are approved, so the gate is sized for two: {body}"
        );
        assert_eq!(v["gate"]["minGasUsd"], 0.05, "{body}");
        assert_eq!(v["gas"]["ok"], true, "{body}");
        assert_eq!(v["gate"]["needsGas"], false, "{body}");
        assert_eq!(v["gate"]["passes"], true, "{body}");
    }

    #[tokio::test]
    async fn a_vault_maker_reports_the_vault_as_its_assets() {
        // The money the bot quotes against is the vault's; the signer wallet
        // holds a dollar of dust and the gas.
        let h = harness("funding-vault");
        let node = mock_rpc(vault_views(
            MockChain::on(CELO_CHAIN)
                .balance_of(USDT, VAULT, 25_000_000)
                .balance_of(USDT, WALLET, 1_000_000)
                .balance(CNGN, 0)
                .native(20_000_000_000_000_000_000),
            25_000_000,
            25_000_000,
            0,
        ))
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        attach_vault(&h, "bot-a", VAULT, None);

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(v["readError"].is_null(), "{body}");

        // The rows are the vault's, and they say so.
        assert_eq!(v["capitalSource"], "vault");
        // Normalised by the inventory, whatever casing the operator typed.
        let vault = v["capitalAddress"].as_str().unwrap().to_string();
        assert_eq!(vault, VAULT.to_lowercase());
        assert_eq!(
            v["capitalExplorerUrl"],
            format!("https://celoscan.io/address/{vault}")
        );
        assert_eq!(token(&v, "USDT")["balanceText"], "25", "{body}");
        assert_eq!(token(&v, "USDT")["usd"], 25.0);
        assert_eq!(v["gate"]["fundedTokens"], json!(["USDT"]));

        // The signer wallet's own money is reported apart from it, priced the
        // same way, with no approvals attached.
        let wallet = v["walletTokens"].as_array().unwrap();
        let dust = wallet.iter().find(|t| t["symbol"] == "USDT").unwrap();
        assert_eq!(dust["balanceText"], "1", "{body}");
        assert_eq!(dust["usd"], 1.0);
        assert!(dust["permit2Allowance"].is_null(), "{body}");

        // A vault approved Permit2 in its constructor and the key signs only:
        // nothing here is waiting on an approval.
        assert_eq!(token(&v, "USDT")["approvalNeeded"], false);
        assert_eq!(v["gate"]["approvalsMissing"], json!([]));
        assert_eq!(v["gate"]["passes"], true, "{body}");

        // Gas is still the signer wallet's — it pays for the transactions.
        assert_eq!(v["gas"]["balanceText"], "20");
        assert_eq!(v["gas"]["ok"], true);

        // And the vault's $25 is not the key's to lose: the vault outlives it.
        assert!(v["removeBlockedBy"].is_null(), "{body}");
    }

    #[tokio::test]
    async fn a_vault_makers_own_dust_still_blocks_removal() {
        let h = harness("funding-vault-dust");
        let node = mock_rpc(vault_views(
            MockChain::on(CELO_CHAIN)
                .balance_of(USDT, VAULT, 25_000_000)
                .balance_of(USDT, WALLET, 40_000_000)
                .balance(CNGN, 0)
                .native(20_000_000_000_000_000_000),
            25_000_000,
            25_000_000,
            0,
        ))
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        attach_vault(&h, "bot-a", VAULT, None);

        let (_, body) = h.get("/api/bots/bot-a/funding").await;
        let v = Harness::parse(&body);
        // $40 of USDT sat down on the signing key by mistake. Deleting the key
        // loses it, vault or no vault.
        let why = v["removeBlockedBy"].as_str().unwrap_or_default();
        assert!(why.contains("$41.60"), "{body}");
    }

    /// A key that is the vault's fee recipient collects its fees as shares.
    /// They show on the signer wallet, priced at the last settled NAV, and
    /// deleting the key would lose them.
    #[tokio::test]
    async fn fee_shares_on_the_key_show_priced_and_block_removal() {
        let h = harness("funding-vault-shares");
        let node = mock_rpc(
            vault_views(
                MockChain::on(CELO_CHAIN)
                    .balance_of(USDT, VAULT, 25_000_000)
                    .balance(CNGN, 0)
                    .native(20_000_000_000_000_000_000),
                25_000_000,
                25_000_000,
                0,
            )
            .balance_of(VAULT, WALLET, 50_000_000)
            .view_address(VAULT, "feeRecipient()", WALLET),
        )
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        attach_vault(&h, "bot-a", VAULT, None);

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(v["readError"].is_null(), "{body}");
        let shares = v["walletTokens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["role"] == "share")
            .expect("a share row");
        assert_eq!(shares["symbol"], "tvUSDT", "{body}");
        assert_eq!(shares["token"], VAULT.to_lowercase());
        assert_eq!(shares["balanceText"], "50", "{body}");
        assert_eq!(shares["priceSource"], "nav");
        assert!(
            (shares["usd"].as_f64().unwrap() - 55.0).abs() < 1e-9,
            "{body}"
        );
        assert_eq!(v["vaultOwner"], WALLET_OWNER.to_lowercase());
        assert_eq!(v["vaultFeeRecipient"], WALLET.to_lowercase());
        // The vault's own rows don't change: the shares are a claim on them,
        // not more of them.
        assert_eq!(token(&v, "USDT")["balanceText"], "25", "{body}");
        let why = v["removeBlockedBy"].as_str().unwrap_or_default();
        // $55 of shares and $1.60 of gas.
        assert!(why.contains("$56.60"), "{body}");
    }

    #[tokio::test]
    async fn a_vault_maker_reports_what_it_can_quote_not_what_it_holds() {
        // A working vault has most of its settlement in the yield adapter, so
        // `balanceOf` reads almost empty. With an executor listed the whole
        // position is fillable, and that is the number the bot quotes.
        let h = harness("funding-vault-quotable");
        let node = mock_rpc(vault_views(
            MockChain::on(CELO_CHAIN)
                .balance_of(USDT, VAULT, 1_000_000)
                .balance(CNGN, 0)
                .native(20_000_000_000_000_000_000),
            30_000_000,
            1_000_000,
            0,
        ))
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        attach_vault(&h, "bot-a", VAULT, Some(EXECUTOR));

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(v["readError"].is_null(), "{body}");
        assert_eq!(token(&v, "USDT")["balanceText"], "30", "{body}");
        assert_eq!(token(&v, "USDT")["usd"], 30.0);
        assert_eq!(v["gate"]["fundedTokens"], json!(["USDT"]));
    }

    #[tokio::test]
    async fn a_vault_read_that_fails_does_not_block_removing_the_key() {
        // No views on this address, so the inventory read fails. The signer
        // wallet answered, and it is the only thing removal can lose.
        let h = harness("funding-vault-unreadable");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance_of(USDT, WALLET, 1_000_000)
                .balance(CNGN, 0)
                .native(20_000_000_000_000_000_000),
        )
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        attach_vault(&h, "bot-a", VAULT, None);

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        // The vault's rows are unknown, and the page says why.
        assert!(token(&v, "USDT")["balance"].is_null(), "{body}");
        let why = v["readError"].as_str().unwrap_or_default();
        assert!(why.contains("settlementAsset()"), "{body}");
        // But the key's own balances were read, so Remove is not held up by a
        // vault nobody could reach.
        assert!(v["removeBlockedBy"].is_null(), "{body}");
    }

    #[tokio::test]
    async fn funding_gate_needs_gas() {
        let h = harness("funding-gas-short");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 25_000_000)
                .native(500_000_000_000_000_000),
        )
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["gas"]["ok"], false, "{body}");
        assert_eq!(v["gate"]["passes"], false);
        assert_eq!(v["gate"]["needsGas"], true);
        assert_eq!(v["gate"]["needsSide"], false, "the USDT side is fine");
    }

    #[tokio::test]
    async fn funding_values_soft_token_off_the_feed() {
        let h = harness("funding-soft-side");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 0)
                .balance(CNGN, 30_000_000_000)
                .native(20_000_000_000_000_000_000),
        )
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        let cngn = token(&v, "cNGN");
        assert_eq!(cngn["balanceText"], "30000");
        let usd = cngn["usd"].as_f64().unwrap();
        assert!((usd - 21.9).abs() < 1e-6, "{body}");
        assert_eq!(cngn["funded"], true);
        assert_eq!(v["gate"]["passes"], true, "{body}");
        assert_eq!(v["gate"]["fundedTokens"], json!(["cNGN"]));
    }

    #[tokio::test]
    async fn funding_soft_side_unpriced_when_feed_is_down() {
        let h = harness("funding-feed-down");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(CNGN, 30_000_000_000)
                .native(20_000_000_000_000_000_000),
        )
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(
            &h,
            "bot-a",
            &node.url,
            &api.base,
            "http://127.0.0.1:1/price",
        );

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        let cngn = token(&v, "cNGN");
        assert!(cngn["price"].is_null(), "{body}");
        assert!(cngn["priceSource"].is_null(), "{body}");
        assert!(
            cngn["priceError"].as_str().is_some_and(|e| !e.is_empty()),
            "{body}"
        );
        assert!(cngn["funded"].is_null(), "unknown, not false: {body}");
        // The balance itself still reads fine.
        assert_eq!(cngn["balanceText"], "30000");
        // A dead feed cannot value the side, but the gate is gas-only now, so
        // the bot can still be approved and started; Live waits for the value.
        assert_eq!(v["gate"]["passes"], true, "{body}");
        assert_eq!(v["gate"]["needsSide"], true);
        assert!(v["readError"].is_null(), "a dead feed is not a chain error");
    }

    #[tokio::test]
    async fn funding_chain_unreachable_is_a_read_error_not_a_5xx() {
        let h = harness("funding-no-chain");
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", "http://127.0.0.1:1", &api.base, &feed_of(&api));

        let started = Instant::now();
        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(v["readError"].as_str().is_some(), "{body}");
        for t in v["tokens"].as_array().unwrap() {
            assert!(t["balance"].is_null(), "{body}");
            assert!(t["permit2Allowance"].is_null(), "{body}");
            assert!(t["approved"].is_null(), "{body}");
            assert!(t["funded"].is_null(), "{body}");
        }
        assert!(v["gas"]["balance"].is_null());
        assert!(v["gas"]["ok"].is_null());
        assert_eq!(v["gate"]["passes"], false);
        assert_eq!(v["gate"]["needsSide"], true);
        assert_eq!(v["gate"]["needsGas"], true);
        assert_eq!(v["gate"]["approvalsMissing"], json!(["USDT", "cNGN"]));
        // Prices are independent of the chain and still come through.
        assert_eq!(token(&v, "cNGN")["price"], 0.00073);
        assert_eq!(v["gas"]["priceSource"], "textile");
    }

    #[tokio::test]
    async fn funding_answers_within_budget_when_rpc_hangs() {
        let h = harness("funding-rpc-hang");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 25_000_000)
                .hung_for(Duration::from_secs(20)),
        )
        .await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));

        let started = Instant::now();
        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "took {:?}",
            started.elapsed()
        );
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(
            v["readError"]
                .as_str()
                .is_some_and(|e| e.contains("didn't answer within 6 seconds")),
            "{body}"
        );
        assert!(token(&v, "USDT")["balance"].is_null());
    }

    #[tokio::test]
    async fn funding_gas_price_falls_back_when_both_lookups_fail() {
        let h = harness("funding-gas-fallback");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 25_000_000)
                .native(20_000_000_000_000_000_000),
        )
        .await;
        // Textile 500s and the harness has no CoinGecko origin.
        let api = mock_api(500, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["gas"]["priceSource"], "fallback", "{body}");
        assert_eq!(v["gas"]["price"], 0.05);
        let usd = v["gas"]["usd"].as_f64().unwrap();
        assert!((usd - 1.0).abs() < 1e-9, "{body}");
        assert_eq!(
            v["gas"]["ok"], true,
            "20 CELO at the low figure is exactly $1"
        );
    }

    #[tokio::test]
    async fn funding_gas_price_is_cached_for_60s() {
        let h = harness("funding-gas-cache");
        let node = mock_rpc(MockChain::on(CELO_CHAIN).native(1)).await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));

        for _ in 0..2 {
            let (status, body) = h.get("/api/bots/bot-a/funding").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let v = Harness::parse(&body);
            assert_eq!(v["gas"]["priceSource"], "textile", "{body}");
        }
        assert_eq!(api.native_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn funding_no_operator_key_is_a_read_error() {
        let h = harness("funding-no-key");
        let node = mock_rpc(MockChain::on(CELO_CHAIN).native(1)).await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        std::fs::remove_file(h.root.join("bot-a").join("stitch.key")).unwrap();

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert!(v["operatorAddress"].is_null(), "{body}");
        assert_eq!(
            v["readError"],
            "this bot has no operator address the panel can read, so balances can't be checked."
        );
        assert!(v["explorerUrl"].is_null());
        assert_eq!(v["gate"]["passes"], false);
        assert_eq!(node.hits.load(Ordering::SeqCst), 0, "nothing to read for");
    }

    #[tokio::test]
    async fn funding_names_polygon_for_a_config_without_corridor_metadata() {
        let h = harness("funding-polygon");
        let node = mock_rpc(MockChain::on(137).native(1)).await;
        let api = mock_api(200, 200, 0.00073).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        let path = h.root.join("bot-a").join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace("chain_id        = 42220", "chain_id = 137");
        std::fs::write(&path, toml).unwrap();

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["chainId"], 137);
        assert_eq!(v["networkLabel"], "Polygon");
        assert!(v["explorerUrl"]
            .as_str()
            .unwrap()
            .starts_with("https://polygonscan.com/address/"));
    }

    #[tokio::test]
    async fn funding_unknown_chain_counts_nonzero_gas() {
        let h = harness("funding-unknown-chain");
        let node = mock_rpc(
            MockChain::on(999)
                .native(1)
                .symbol(USDT, "USD₮")
                .symbol(CNGN, "cNGN"),
        )
        .await;
        // No API at all: nothing prices this chain's gas.
        seed(
            &h,
            "bot-a",
            &node.url,
            "http://127.0.0.1:1",
            "http://127.0.0.1:1/price",
        );
        let path = h.root.join("bot-a").join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace("chain_id        = 42220", "chain_id = 999");
        std::fs::write(&path, toml).unwrap();

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["gas"]["symbol"], "gas", "{body}");
        assert!(v["gas"]["price"].is_null());
        assert!(v["gas"]["priceSource"].is_null());
        assert_eq!(
            v["gas"]["ok"], true,
            "one wei counts when nothing can price it"
        );
        assert!(v["networkLabel"].is_null());
        assert!(v["explorerUrl"].is_null());
        // No corridor on chain 999, so the tickers come from the chain itself.
        assert_eq!(v["tokens"][0]["symbol"], "USD₮");
        assert_eq!(v["tokens"][1]["symbol"], "cNGN");

        // Another chain, so the symbols just learned on 999 (kept, since they
        // can't change) don't answer for it.
        let empty = mock_rpc(MockChain::on(998).native(0)).await;
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace(&node.url, &empty.url)
            .replace("chain_id = 999", "chain_id = 998");
        std::fs::write(&path, toml).unwrap();
        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["gas"]["ok"], false, "{body}");
        assert_eq!(v["gate"]["needsGas"], true);
        // With no symbol() either, the row falls back to a shortened address.
        assert_eq!(v["tokens"][0]["symbol"], "0x4806…3d5e");
    }

    #[tokio::test]
    async fn funding_requires_editable_config() {
        let h = harness("funding-foreign");
        let mut c =
            crate::panel::docker::fake::container("stitch-adopted", ContainerState::Running);
        c.mounts = crate::panel::docker::fake::dir_layout_mounts("/srv/elsewhere/adopted");
        h.docker.add_container(c);

        let (status, body) = h.get("/api/bots/adopted/funding").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[tokio::test]
    async fn funding_prices_usdc_debt_at_one_dollar() {
        let h = harness("funding-usdc-base");
        let usdc = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
        let node = mock_rpc(MockChain::on(8453).balance(usdc, 40_000_000).native(1)).await;
        let api = mock_api(200, 200, 0.00073).await;
        let corridor = setup::find_corridor("cngn-usdc-base").unwrap();
        setup::write_config(h.root.join("bot-a"), corridor, TEST_KEY).unwrap();
        let path = h.root.join("bot-a").join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace("https://mainnet.base.org", &node.url)
            .replace("https://api.textilecredit.com", &api.base);
        std::fs::write(&path, toml).unwrap();
        add_container(&h, "bot-a");

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        let row = token(&v, "USDC");
        assert_eq!(row["role"], "stable");
        assert_eq!(row["price"], 1.0);
        assert_eq!(row["priceSource"], "fixed");
        assert_eq!(row["usd"], 40.0);
        assert_eq!(v["gas"]["symbol"], "ETH");
        assert_eq!(v["networkLabel"], "Base");
    }

    /// Textile lists `cNGN ↔ GD` on Celo, whose debt token is GoodDollar at
    /// about $0.00006. Valuing that side at a dollar (and the soft side off a
    /// feed denominated in it) certified a wallet holding a tenth of a cent as
    /// funded and started a bot with nothing to quote. Both rows must read
    /// unknown, and the gate must refuse.
    #[tokio::test]
    async fn funding_refuses_a_pool_that_does_not_quote_against_a_dollar() {
        let h = harness("funding-not-a-dollar");
        // GD on Celo, the debt token of the live cNGN/GD corridor.
        let gd = "0x62B8B11039FcfE5aB0C56E502b1C372A3d2a9c7A";
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(gd, 20_000_000_000_000_000_000)
                .balance(CNGN, 2_000_000)
                .native(20_000_000_000_000_000_000)
                .symbol(gd, "G$")
                .symbol(CNGN, "cNGN"),
        )
        .await;
        let api = mock_api(200, 200, 11.5).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        let path = h.root.join("bot-a").join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace(USDT, gd)
            .replace("debt_decimals = 6", "debt_decimals = 18");
        std::fs::write(&path, toml).unwrap();

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        for row in v["tokens"].as_array().unwrap() {
            assert!(row["price"].is_null(), "{body}");
            assert!(row["priceSource"].is_null(), "{body}");
            assert!(row["usd"].is_null(), "{body}");
            assert!(row["funded"].is_null(), "unknown, not funded: {body}");
            assert_eq!(row["priceError"], NOT_A_DOLLAR_PAIR, "{body}");
            // Per row, so a caller adding this corridor to a bot that also
            // quotes a dollar pair can still tell that THIS one can never be
            // checked. The bot-wide flag below cannot answer that.
            assert_eq!(row["unpriceable"], true, "{body}");
        }
        // The balances themselves still read fine; only the dollar value is
        // missing, so the screen can still show what arrived.
        assert!(v["tokens"][0]["balance"].as_str().is_some(), "{body}");
        // Gas-only gate: an unvaluable pair can still be approved and started.
        assert_eq!(v["gate"]["passes"], true, "{body}");
        assert_eq!(v["gate"]["needsSide"], true);
        // And the gate says WHY the sides will never value, so Live can say so
        // with an explanation instead of polling a wallet that cannot clear it
        // and asking for money that would not help.
        assert_eq!(v["gate"]["unpriceable"], true, "{body}");
    }

    /// Textile lists `USDT ↔ cNGN` on Ethereum: the dollar is the pool's
    /// COLLATERAL and cNGN its debt, so the feed reads cNGN per USDT. Valuing
    /// off the debt side alone left a wallet of nothing but USDT reading
    /// "+ unpriced USDT" with no dollar figure. The dollar is $1 on whichever
    /// side it sits, and the other side is the feed inverted.
    #[tokio::test]
    async fn a_pool_whose_collateral_is_the_dollar_still_values_both_sides() {
        let h = harness("funding-dollar-collateral");
        let node = mock_rpc(
            MockChain::on(CELO_CHAIN)
                .balance(USDT, 70_000_000_000)
                .balance(CNGN, 1_458_700_000)
                .native(20_000_000_000_000_000_000)
                .symbol(USDT, "USDT")
                .symbol(CNGN, "cNGN"),
        )
        .await;
        // cNGN per USDT, the way an inverted feed answers.
        let api = mock_api(200, 200, 1458.7).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));
        let path = h.root.join("bot-a").join("stitch.toml");
        let toml = std::fs::read_to_string(&path)
            .unwrap()
            .replace(USDT, "SWAP")
            .replace(CNGN, USDT)
            .replace("SWAP", CNGN);
        std::fs::write(&path, toml).unwrap();

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        let by_token = |address: &str| {
            v["tokens"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["token"] == address.to_lowercase())
                .unwrap_or_else(|| panic!("no {address} row: {body}"))
                .clone()
        };
        let usdt = by_token(USDT);
        assert_eq!(
            usdt["role"], "soft",
            "USDT is this pool's collateral: {body}"
        );
        assert_eq!(usdt["price"], 1.0, "{body}");
        assert_eq!(usdt["priceSource"], "fixed", "{body}");
        assert_eq!(usdt["usd"], 70_000.0, "{body}");
        assert_eq!(usdt["unpriceable"], false, "{body}");
        let cngn = by_token(CNGN);
        assert_eq!(cngn["priceSource"], "feed", "{body}");
        let usd = cngn["usd"].as_f64().unwrap();
        assert!(
            (usd - 1.0).abs() < 1e-9,
            "1458.7 cNGN at 1458.7 per dollar: {body}"
        );
        assert_eq!(cngn["unpriceable"], false, "{body}");
        assert_eq!(v["gate"]["unpriceable"], false, "{body}");
        assert_eq!(v["gate"]["needsSide"], false, "{body}");
    }

    /// A dollar is a dollar whichever pool listed it first. Tokens are planned
    /// once per bot, so a USDT first seen as some pool's collateral must not
    /// take a feed price (or none) when another pool quotes against it.
    #[test]
    fn a_dollar_token_prices_at_one_on_either_side_of_its_pool() {
        let toml = include_str!("../../setup/templates/cngn-usdt-celo.toml");
        let usdt = "0x48065fbBE25f71C9282ddf5e1cD6D6A887483D5e";
        let cngn = "0xF6829D7393dAe24509eb1E52eE8e572e2E271a4f";
        let swapped = toml
            .replace(usdt, "SWAP")
            .replace(cngn, usdt)
            .replace("SWAP", cngn);
        let cfg = Config::from_toml(&swapped).unwrap();
        let plans = plan_tokens(&cfg, true).unwrap();
        let fed = HashMap::from([(cfg.feed.url.clone(), Ok::<f64, String>(1458.7))]);
        let usdt_plan = plans.iter().find(|p| p.key == usdt.to_lowercase()).unwrap();
        assert_eq!(price_of(usdt_plan, &fed).price, Some(1.0));
        let cngn_plan = plans.iter().find(|p| p.key == cngn.to_lowercase()).unwrap();
        let cngn_price = price_of(cngn_plan, &fed).price.unwrap();
        assert!((cngn_price - 1.0 / 1458.7).abs() < 1e-12, "{cngn_price}");
    }

    /// The flag is about the pair, not about the wallet or the feed: a normal
    /// corridor never sets it, however empty the wallet is.
    #[tokio::test]
    async fn a_dollar_pool_is_never_flagged_unpriceable() {
        let h = harness("funding-priceable");
        let node = mock_rpc(MockChain::on(CELO_CHAIN).native(1)).await;
        let api = mock_api(200, 200, 11.5).await;
        seed(&h, "bot-a", &node.url, &api.base, &feed_of(&api));

        let (status, body) = h.get("/api/bots/bot-a/funding").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["gate"]["unpriceable"], false, "{body}");
        assert_eq!(v["gate"]["needsSide"], true, "empty wallet: {body}");
        for row in v["tokens"].as_array().unwrap() {
            assert_eq!(row["unpriceable"], false, "{body}");
        }
    }

    #[test]
    fn only_listed_addresses_count_as_dollars() {
        // Celo USDT, in both cases the panel may see it in.
        assert!(is_dollar_token(
            42220,
            "0x48065fbbe25f71c9282ddf5e1cd6d6a887483d5e"
        ));
        // Polygon USDT, the debt side of the Tesouro corridor.
        assert!(is_dollar_token(
            137,
            "0xc2132d05d31c914a87c6611c10748aeb04b58e8f"
        ));
        // The same token on another chain is a different token.
        assert!(!is_dollar_token(
            56,
            "0x48065fbbe25f71c9282ddf5e1cd6d6a887483d5e"
        ));
        // GoodDollar on Celo: a debt token, and nowhere near a dollar.
        assert!(!is_dollar_token(
            42220,
            "0x62b8b11039fcfe5ab0c56e502b1c372a3d2a9c7a"
        ));
        // Every listed address is stored the way `TokenPlan::key` writes one:
        // lowercase `0x…`, so the comparison never misses on case.
        for (_, address) in DOLLAR_TOKENS {
            let parsed = address.parse::<Address>().expect(address);
            assert_eq!(&format!("{parsed:#x}"), address, "not lowercase: {address}");
        }
    }

    #[tokio::test]
    async fn funding_unknown_bot_is_a_404() {
        let h = harness("funding-missing");
        let (status, body) = h.get("/api/bots/nope/funding").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[test]
    fn a_share_is_the_settled_nav_over_supply_in_the_settlement_assets_dollars() {
        let dollar = PlanPrice {
            price: Some(1.0),
            source: Some("fixed"),
            error: None,
        };
        let n = |v: u64| Some(U256::from(v));
        let priced = share_price(n(1_000), n(1_250), Some(&dollar));
        assert_eq!(priced.price, Some(1.25));
        assert_eq!(priced.source, Some("nav"));

        // Nothing settled yet, or nothing outstanding: no price, not a zero.
        assert_eq!(share_price(n(0), n(0), Some(&dollar)).price, None);
        assert_eq!(share_price(n(1_000), n(0), Some(&dollar)).price, None);
        assert_eq!(share_price(None, n(1), Some(&dollar)).price, None);

        // The settlement asset's own missing price is the reason given.
        let down = PlanPrice {
            price: None,
            source: None,
            error: Some("feed down".to_string()),
        };
        let unpriced = share_price(n(1_000), n(1_000), Some(&down));
        assert_eq!(unpriced.price, None);
        assert_eq!(unpriced.error.as_deref(), Some("feed down"));
        assert!(share_price(n(1_000), n(1_000), None).error.is_some());
    }

    #[test]
    fn units_are_exact_text_and_close_enough_floats() {
        assert_eq!(format_units(U256::from(25_000_000u64), 6), "25");
        assert_eq!(format_units(U256::from(500_000u64), 6), "0.5");
        assert_eq!(format_units(U256::from(1_368_726_683u64), 6), "1368.726683");
        assert_eq!(format_units(U256::from(100u64), 6), "0.0001");
        assert_eq!(format_units(U256::ZERO, 18), "0");
        assert_eq!(format_units(U256::from(7u64), 0), "7");
        assert_eq!(
            format_units(U256::from(20_000_000_000_000_000_000u128), 18),
            "20"
        );
        assert!((units(U256::from(30_000_000_000u64), 6) - 30_000.0).abs() < 1e-9);
    }

    #[test]
    fn the_gate_needs_gas_and_reports_the_sides() {
        fn row(symbol: &str, funded: Option<bool>, approved: Option<bool>) -> FundingTokenBody {
            FundingTokenBody {
                role: "stable",
                symbol: symbol.into(),
                token: String::new(),
                decimals: 6,
                balance: None,
                balance_text: None,
                price: None,
                price_source: None,
                price_error: None,
                unpriceable: false,
                usd: None,
                funded,
                approval_needed: true,
                permit2_allowance: None,
                permit2_required: None,
                uses_max_liquidity: false,
                approved,
            }
        }
        fn gas(ok: Option<bool>) -> FundingGasBody {
            FundingGasBody {
                symbol: "CELO",
                balance: None,
                balance_text: None,
                price: None,
                price_source: None,
                usd: None,
                ok,
            }
        }
        let g = gate_of(
            &[
                row("USDT", Some(true), Some(true)),
                row("cNGN", Some(false), None),
            ],
            &gas(Some(true)),
            0.5,
            false,
        );
        assert!(g.passes);
        assert_eq!(g.funded_tokens, vec!["USDT"]);
        assert_eq!(
            g.approvals_missing,
            vec!["cNGN"],
            "unknown counts as missing"
        );
        assert_eq!(g.min_gas_usd, 0.5, "the figure the caller sized");
        assert!(!g.unpriceable);

        // No side funded, gas fine: passes. Approval needs no money, and Live
        // is the screen that waits for it. `needs_side` still says so.
        let g = gate_of(&[row("USDT", None, None)], &gas(Some(true)), 1.0, false);
        assert!(g.passes && g.needs_side && !g.needs_gas);

        // A funded side without gas: refused. Nothing can be sent.
        let g = gate_of(&[row("USDT", Some(true), None)], &gas(None), 1.0, false);
        assert!(!g.passes && !g.needs_side && g.needs_gas);

        // Unpriceable is carried through untouched and no longer holds the
        // gate: the bot can be approved and started, and Live says why the
        // sides will never show a dollar value.
        let g = gate_of(&[row("GD", None, None)], &gas(Some(true)), 1.0, true);
        assert!(g.passes && g.needs_side && g.unpriceable);
    }

    /// The wizard sends one approve per unapproved side and then a start, so
    /// the gate has to ask for gas per transaction, per chain.
    #[test]
    fn the_gas_floor_scales_with_the_chain_and_the_approvals() {
        // Celo: cheap, two approvals to send clear on 12 cents.
        assert_eq!(min_gas_usd(42220, 2), 0.12);
        assert_eq!(min_gas_usd(42220, 0), 0.06, "the start still needs gas");
        // Ethereum: two approves there are dollars, not cents. A flat $1 floor
        // used to certify a wallet that could not pay for one of them.
        assert_eq!(min_gas_usd(1, 2), 10.0);
        assert!(min_gas_usd(1, 1) > 1.0);
        // Base pays in ETH too, but at L2 prices.
        assert_eq!(min_gas_usd(8453, 2), 0.12);
        assert_eq!(min_gas_usd(137, 2), 0.12);
        // BNB Smart Chain: two approves are fractions of a cent, so the gate
        // clears on a few cents of BNB rather than two dollars of it.
        assert_eq!(min_gas_usd(56, 2), 0.05);
        assert_eq!(min_gas_usd(56, 0), 0.025, "the start still needs gas");
        // A chain the panel can't name falls back to the flat figure.
        assert_eq!(min_gas_usd(999, 2), 2.0);
    }

    #[test]
    fn gas_without_a_price_counts_any_balance() {
        assert_eq!(gas_ok(Some(U256::from(1u8)), None, false, 1.0), Some(true));
        assert_eq!(gas_ok(Some(U256::ZERO), None, false, 1.0), Some(false));
        assert_eq!(
            gas_ok(Some(U256::from(1u8)), Some(0.5), true, 1.0),
            Some(false)
        );
        assert_eq!(
            gas_ok(Some(U256::from(1u8)), Some(1.0), true, 1.0),
            Some(true)
        );
        // The same balance against a bigger floor: an Ethereum wallet with a
        // dollar of ETH on it does not clear two approvals.
        assert_eq!(
            gas_ok(Some(U256::from(1u8)), Some(1.0), true, 10.0),
            Some(false)
        );
        assert_eq!(gas_ok(None, None, true, 1.0), None);
    }

    #[test]
    fn symbol_returns_decode_both_abi_shapes() {
        let mut dynamic = Vec::new();
        dynamic.extend_from_slice(&U256::from(32u8).to_be_bytes::<32>());
        dynamic.extend_from_slice(&U256::from(4u8).to_be_bytes::<32>());
        dynamic.extend_from_slice(b"cNGN");
        dynamic.extend_from_slice(&[0u8; 28]);
        assert_eq!(decode_string_return(&dynamic).as_deref(), Some("cNGN"));

        let mut fixed = [0u8; 32];
        fixed[..3].copy_from_slice(b"MKR");
        assert_eq!(decode_string_return(&fixed).as_deref(), Some("MKR"));

        assert_eq!(decode_string_return(&[]), None);
        assert_eq!(decode_string_return(&[0u8; 32]), None);
    }
}
