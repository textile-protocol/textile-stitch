// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! Operator config (a TOML file). The wallet key comes from the environment
//! (`STITCH_PRIVATE_KEY_FILE` or `STITCH_PRIVATE_KEY`), never the config file.

use alloy_primitives::U256;
use anyhow::Context;
use serde::Deserialize;

pub use crate::chain::rpc::MAX_RPC_FALLBACKS;
use crate::pricing::issuer_spread::{applied, IssuerSpread, SpreadBounds, SPREAD_LIMIT_BPS};
use crate::pricing::lean::{LeanMode, LeanParams, DEFAULT_BASE_BPS, DEFAULT_WIDE_BPS};
use crate::pricing::quote::Spread;

/// Default cap for generated ladder slices per side. Keep this low enough that
/// one market-maker wallet does not dominate or churn the live order book.
pub const MAX_SUPPORTED_LADDER_ORDERS: u32 = 40;
pub const DEFAULT_MAX_LADDER_ORDERS: u32 = MAX_SUPPORTED_LADDER_ORDERS;
pub const MAX_LIQUIDITY_SENTINEL: &str = "max";

/// Default seconds before a live order's deadline at which the bot reposts its
/// side, so the replacement overlaps the old order instead of leaving a gap.
/// Sized to clear the indexer's order-deadline margin (30s) plus the ~15s web
/// poll with headroom, so the live order book never blanks between reposts.
/// Effective overlap is capped at half the TTL (see `requote_age_secs`), so
/// keep `ttl_secs ≥ 2 × repost_lead_secs` to get the full lead.
pub const DEFAULT_REPOST_LEAD_SECS: u64 = 60;

/// Seconds the indexer (and stitch's own slot-reuse credit) subtract from an
/// order's deadline before serving it as live. Matches
/// `FILLER_ORDER_DEADLINE_MARGIN_SECS` / `REUSABLE_DEADLINE_MARGIN_SECS`.
/// `ttl_secs` must be strictly greater than this, or posted orders are accepted
/// but immediately excluded from the live book and never fillable.
pub const LIVE_ORDER_DEADLINE_MARGIN_SECS: u64 = 30;

/// The longest `ttl_secs` a pool with an `[pools.off_hours]` block may use.
/// A signed ladder order stays fillable on-chain until its deadline even
/// after the venue supersedes it, so the TTL is what bounds how long an order
/// can outlive the session it was priced for: the live ladder after the
/// market closes, a held one past `held_max_hours`, a side the inventory lean
/// pulled. Stitch posting a replacement only hides the old order from the
/// book. Five minutes keeps that tail short against a market that has just
/// closed or reopened.
pub const OFF_HOURS_MAX_TTL_SECS: u64 = 300;

/// Default cap on how far a TWAP-centered quote may post through the
/// instantaneous feed, in bps (see `quote::SpotDeviationGuard`). Wide enough
/// to keep selling into ordinary transient spikes (the strategy's win), tight
/// enough that a persistent trend can't pick the lagging side off by more
/// than this per fill while the average converges.
pub const DEFAULT_TWAP_MAX_DEVIATION_BPS: u32 = 50;

/// Exclusive upper bound on `twap_max_deviation_bps`. At 10_000 bps the ask
/// floor collapses to ≤ 0 and the guard silently disables itself.
pub const MAX_TWAP_MAX_DEVIATION_BPS: u32 = 10_000;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Fleet opt-in. Absent or disabled performs no hedge-service requests.
    #[serde(default)]
    pub perps: Option<crate::perps::PerpsConfig>,
    /// Master gate for module runtime, recording and panel controls.
    #[serde(default)]
    pub modules_enabled: bool,
    #[serde(default)]
    pub modules: crate::modules::ModulesConfig,
    pub chain_id: u64,
    pub rpc_url: String,
    /// Optional backup JSON-RPC endpoints, tried in order when `rpc_url`
    /// can't be reached. At most [`MAX_RPC_FALLBACKS`]; each must serve
    /// `chain_id` or the bot never uses it. See [`crate::chain::rpc::Rpc`].
    #[serde(default)]
    pub rpc_fallback_urls: Vec<String>,
    /// Textile indexer base URL (receives signed orders, serves the estimate).
    pub indexer_url: String,
    /// Canonical Permit2 for this chain.
    pub permit2: String,
    /// LimitOrderReactor for this chain.
    pub reactor: String,
    /// Subgraph endpoint for settlement-closing discovery (OPEN positions).
    /// Legacy: only configs that still run the closer set this.
    #[serde(default)]
    pub subgraph_url: Option<String>,
    /// Re-quote / close cadence.
    pub tick_interval_secs: u64,
    pub feed: FeedConfig,
    /// Signing backend. Omit for the local key (hotwallet) from the environment;
    /// set `provider = "turnkey" | "mpcvault" | "fireblocks"` to sign via an MPC
    /// wallet, or `"gcpkms"` / `"awskms"` to sign with a Google Cloud KMS
    /// (Cloud HSM) or AWS KMS key.
    #[serde(default)]
    pub signer: Option<crate::signer::SignerConfig>,
    /// RFQ responder. Omitted → the responder never spawns. See [`RfqConfig`].
    #[serde(default)]
    pub rfq: Option<RfqConfig>,
    /// Post resting orders on the public ladder. Defaults to **off**: Swap
    /// does not read the book, so a ladder nobody can see is inventory held
    /// behind live orders for nothing. Opting back in takes an explicit
    /// `book_enabled = true`. Spreads and liquidity size RFQ either way.
    ///
    /// This default was `true` while the ladder was the primary channel. A
    /// config written before the flip that omits the key therefore loses its
    /// ladder on upgrade — deliberate, and the reason the panel now pins an
    /// explicit `true` rather than relying on absence (see
    /// `setup::settings::apply_book_enabled`).
    #[serde(default)]
    pub book_enabled: bool,
    /// Raw experimental gates. Values are uninterpreted strings on purpose:
    /// each consumer matches its own exact token, so a typo fails closed
    /// instead of enabling something adjacent.
    #[serde(default)]
    pub experimental: Option<ExperimentalConfig>,
    /// Passive OperatorVault maker. When set, RFQ orders fund from this vault
    /// and the bot key is the strategy signer only. The public ladder stays
    /// off — vault makers do not rest on the book.
    #[serde(default)]
    pub vault: Option<VaultConfig>,
    /// Ceilings on what one transaction may bid. Omit for the chain's
    /// built-in ones ([`crate::chain::gas_caps::GasCaps::for_chain`]).
    #[serde(default)]
    pub gas: Option<GasConfig>,
    /// Price checks on the feed and on every order Stitch signs. On with
    /// defaults when the table is absent; see [`PriceGuardConfig`].
    #[serde(default)]
    pub price_guard: PriceGuardConfig,
    /// Where parameter-change records go besides this host. See
    /// [`ChangeLogConfig`] and [`crate::changelog`].
    #[serde(default)]
    pub change_log: ChangeLogConfig,
    /// Let an issuer set this bot's spreads from a Textile feed switch, by
    /// signature. Off when absent: a served spread is then ignored. See
    /// [`IssuerSpreadConfig`] and [`crate::pricing::issuer_spread`].
    #[serde(default)]
    pub issuer_spread: Option<IssuerSpreadConfig>,
    /// The bot's ERC-8004 agent identity, once `stitch register` has minted or
    /// linked one. See [`crate::chain::erc8004`].
    #[serde(default)]
    pub erc8004: Option<Erc8004Config>,
    pub pools: Vec<PoolConfig>,
}

/// The `[issuer_spread]` table: whose signed spreads this bot quotes at, and
/// from which feed switch. Each pool that takes them also sets
/// `issuer_spread_min_bps` and `issuer_spread_max_bps`; the rest ignore them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuerSpreadConfig {
    /// The feed switch's key, e.g. `idrx-usdt`. Pools that take its spread
    /// read the switch's URL, which carries `feedSwitch=<switch>`.
    pub switch: String,
    /// The Textile app host the issuer signs for (`app.textilecredit.com`),
    /// which keeps a staging signature off a production bot.
    pub environment: String,
    /// The wallets whose signature sets the spread, at most
    /// [`MAX_ISSUER_SIGNERS`]. A contract wallet (a deployed Safe) answers
    /// ERC-1271 on this bot's chain.
    pub signers: Vec<IssuerSignerConfig>,
}

/// One wallet in `[issuer_spread].signers`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuerSignerConfig {
    pub address: String,
    pub kind: IssuerSignerKind,
}

/// How a signer's signature is checked: recovery for a plain wallet
/// (MetaMask, a Ledger, an MPC key), ERC-1271 for a contract wallet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssuerSignerKind {
    Eoa,
    Contract,
}

/// Most wallets `[issuer_spread].signers` may list.
pub const MAX_ISSUER_SIGNERS: usize = 10;

impl IssuerSpreadConfig {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.switch.trim().is_empty() && !self.environment.trim().is_empty(),
            "[issuer_spread] needs a switch and an environment"
        );
        anyhow::ensure!(
            (1..=MAX_ISSUER_SIGNERS).contains(&self.signers.len()),
            "[issuer_spread].signers lists 1 to {MAX_ISSUER_SIGNERS} wallets"
        );
        let mut seen = std::collections::HashSet::new();
        for (idx, signer) in self.signers.iter().enumerate() {
            let address = signer
                .address
                .trim()
                .parse::<alloy_primitives::Address>()
                .with_context(|| {
                    format!("[issuer_spread].signers[{idx}].address is not an address")
                })?;
            anyhow::ensure!(
                seen.insert(address),
                "[issuer_spread].signers lists {address} twice"
            );
        }
        Ok(())
    }

    /// The signers as the change log records them: lowercase addresses,
    /// sorted, comma-separated, so Textile can compare them with its list.
    pub fn signer_list(&self) -> String {
        let mut addresses: Vec<String> = self
            .signers
            .iter()
            .map(|s| s.address.trim().to_lowercase())
            .collect();
        addresses.sort();
        addresses.join(",")
    }
}

/// The `feedSwitch` a feed URL names, lowercased, if any.
pub(crate) fn feed_switch_key(url: &str) -> Option<String> {
    url::Url::parse(url.trim()).ok().and_then(|u| {
        u.query_pairs()
            .find(|(k, _)| k == "feedSwitch")
            .map(|(_, v)| v.trim().to_lowercase())
    })
}

/// The `[erc8004]` block. Written by `stitch register`; nothing reads it to
/// quote. It is how a rerun knows the wallet already has an identity, and how
/// the panel knows which token to show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Erc8004Config {
    /// Token id on the Identity Registry of this config's chain. Ids start at 0.
    pub agent_id: Option<u64>,
}

/// The `[change_log]` block.
///
/// Every change to a tracked parameter is recorded locally under
/// `change-log.jsonl` next to this file whatever this says. `ship` decides whether
/// those records also go to Textile, signed in with the maker API key. Off by
/// default: a Stitch someone else operates sends nothing unless its operator
/// opts in. Textile-operated bots set it, and turning it off is itself shipped
/// before shipping stops (see [`crate::changelog::ship`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeLogConfig {
    #[serde(default)]
    pub ship: bool,
}

/// The `[price_guard]` block: two checks on the feed print and the orders
/// built from it, for every maker — vault or EOA. Absent means the defaults.
///
/// `max_loss_bps` is the price band: an order Stitch signs (a firm RFQ quote,
/// a ladder order, a module rebalance sale) or a level it publishes is
/// refused when it would pay the maker more than this below what it gives
/// is worth at the print ([`crate::pricing::band`]). Stitch's own spreads
/// never come near it; it catches amount math that came out wrong. The
/// taker and closer legs sign no order of their own: they take other
/// people's at prices through Stitch's quotes, and only the jump guard
/// applies to them. For a
/// vault maker keep it at or inside Warp's `max_loss_bps` for the vault
/// (1500 by default), so Stitch refuses before Warp does — a quote Warp
/// refuses comes back to the venue as an invalid reply, and a strike.
///
/// `max_jump_bps` and `settle_secs` are the jump guard: a print further
/// than `max_jump_bps` from the last one trusted holds quoting until the
/// feed comes back, or holds the new level for `settle_secs`
/// ([`crate::pricing::jump`]). RFQ, the ladder, the taker and the closer
/// all go dark on a held print.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceGuardConfig {
    #[serde(default = "default_guard_max_loss_bps")]
    pub max_loss_bps: u32,
    #[serde(default = "default_guard_max_jump_bps")]
    pub max_jump_bps: u32,
    #[serde(default = "default_guard_settle_secs")]
    pub settle_secs: u64,
}

impl Default for PriceGuardConfig {
    fn default() -> Self {
        Self {
            max_loss_bps: default_guard_max_loss_bps(),
            max_jump_bps: default_guard_max_jump_bps(),
            settle_secs: default_guard_settle_secs(),
        }
    }
}

impl PriceGuardConfig {
    pub fn jump(&self) -> crate::pricing::jump::JumpGuard {
        crate::pricing::jump::JumpGuard {
            max_jump_bps: self.max_jump_bps,
            settle_secs: self.settle_secs,
        }
    }

    fn validate(&self) -> anyhow::Result<()> {
        // Past half the input's value a 2x error passes; neither check
        // would bound anything a bad print or a bad build gets wrong.
        for (name, value) in [
            ("max_loss_bps", self.max_loss_bps),
            ("max_jump_bps", self.max_jump_bps),
        ] {
            anyhow::ensure!(
                (1..=MAX_PRICE_GUARD_BPS).contains(&value),
                "[price_guard].{name} must be within 1..={MAX_PRICE_GUARD_BPS}, got {value}"
            );
        }
        anyhow::ensure!(
            self.settle_secs <= MAX_PRICE_GUARD_SETTLE_SECS,
            "[price_guard].settle_secs must be at most {MAX_PRICE_GUARD_SETTLE_SECS}, got {}",
            self.settle_secs
        );
        Ok(())
    }
}

/// Widest `[price_guard]` band or jump threshold accepted.
pub const MAX_PRICE_GUARD_BPS: u32 = 5_000;
/// Longest a new level may be made to hold before it is trusted.
pub const MAX_PRICE_GUARD_SETTLE_SECS: u64 = 3_600;

fn default_guard_max_loss_bps() -> u32 {
    1_500
}
fn default_guard_max_jump_bps() -> u32 {
    1_000
}
fn default_guard_settle_secs() -> u64 {
    300
}

/// The `[gas]` block. Each key replaces one built-in ceiling; a missing key
/// keeps the chain's default. A send whose node-suggested fees go over a
/// ceiling is refused, and a stuck send stops bumping at it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GasConfig {
    /// Highest `max_fee_per_gas` (and tip), in gwei.
    #[serde(default)]
    pub max_fee_per_gas_gwei: Option<f64>,
    /// Most a single transaction may cost at its gas limit, in whole units of
    /// the chain's gas token (ETH, BNB, CELO, ...).
    #[serde(default)]
    pub max_tx_fee: Option<f64>,
    /// Gas coins kept out of inventory when a corridor trades the chain's gas
    /// coin as an ERC-20 (CELO on Celo), in whole units. Omit for the chain's
    /// default ([`crate::chain::gas_reserve`]); `0` quotes every coin and can
    /// leave the bot with no gas after a fill. No effect on other chains.
    #[serde(default)]
    pub native_reserve: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VaultConfig {
    pub address: String,
    /// The chain's VaultOrderExecutor. Listed beside the taker as a preferred
    /// filler, so the taker can fill through the executor, which unstakes
    /// yield-deployed settlement before the Permit2 pull. With it set the bot
    /// quotes the vault's whole settlement position, staked part included;
    /// without it only the idle balance is quotable, because a direct reactor
    /// fill cannot recall from the adapter. The executor only accepts the
    /// bound taker as caller, so listing it does not open the order up. The
    /// venue rejects the two-entry binding on a chain where it has no
    /// executor, so leave this unset until ops publishes the address.
    #[serde(default)]
    pub order_executor: Option<String>,
}

/// The `[rfq]` block: connection details for the venue's maker quote stream.
/// The maker API key is NOT here — it comes from `STITCH_RFQ_API_KEY[_FILE]`
/// or the panel-written `rfq-api.key`, mirroring how the wallet key stays out
/// of the file.
#[derive(Debug, Clone, Deserialize)]
pub struct RfqConfig {
    /// Master switch. `false` (the default) keeps the responder fully off even
    /// when the rest of the block is filled in — the kill switch.
    #[serde(default)]
    pub enabled: bool,
    /// The venue's maker stream, e.g. `wss://api.textilecredit.com/v2/maker/stream`.
    pub url: String,
    /// The maker id the venue issued at onboarding (sent as `X-Textile-Maker-Id`).
    pub maker_id: String,
    /// Legacy knob. Only [`RFQ_API_KEY_ENV`] is accepted and the loader never
    /// reads it: letting the file name the variable let it name the signer's
    /// secret instead (`STITCH_PRIVATE_KEY` reads `STITCH_PRIVATE_KEY_FILE`),
    /// which the handshake then sends to `url` as a bearer token.
    #[serde(default = "default_rfq_api_key_env")]
    pub api_key_env: String,
    /// The chain's PreferredFillerValidation contract. Every RFQ order binds
    /// its taker through this contract, so an off-venue observer can't fill a
    /// quote that lost.
    pub validation_contract: String,
    /// This bot's name on the venue, so one funding wallet can run several —
    /// per chain, or several on one chain, even over the same corridor. The
    /// venue only ever supersedes a session when the same id reconnects, so
    /// two bots sharing a wallet must not share this.
    ///
    /// Unset is fine and is the usual case: `rfq_instance_id` then falls back
    /// to `rfq-instance-id` next to stitch.toml, generated once on first
    /// connect. Set it when you want the venue's logs to name your bots
    /// ("bsc-cngn", "base-majors") rather than a random id.
    #[serde(default)]
    pub instance_id: Option<String>,
    /// Quote only these taker wallets. Absent (the default) quotes every
    /// taker the venue sends. Each entry is a 0x address; an empty list is
    /// refused rather than read as "nobody", so turning RFQ off stays the
    /// job of `enabled`.
    ///
    /// Enforced twice: the venue reads the list from the session frame and
    /// routes other takers elsewhere, and [`crate::rfq`] rejects any request
    /// whose taker is off it (`taker_not_allowed`), so a venue that ignores
    /// the field still can't get a quote out of the bot for them. Read it
    /// through [`RfqConfig::allowed_takers`].
    #[serde(default)]
    pub allowed_takers: Option<Vec<String>>,
    /// OTC desks this bot prices by taker (`[[rfq.desk_feeds]]`). Each names
    /// a signed desk feed and the desk's wallets: a request from one of them
    /// is priced off the desk's own bid and ask (when that beats the public
    /// price) and capped by the desk's virtual account on the feed. Everyone
    /// else is quoted as before. Read through [`RfqConfig::desk_feeds`].
    #[serde(default)]
    pub desk_feeds: Vec<DeskFeedConfig>,
}

/// One `[[rfq.desk_feeds]]` entry as written. Unknown keys are refused: a
/// misspelt `max_order_debt` would otherwise drop a cap on money without a
/// word.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DeskFeedConfig {
    /// The desk's feed, `/price?otc=<key>&pair=<pair>`.
    pub feed_url: String,
    /// The desk's wallets. The bot treats a taker as the desk's only when it
    /// is listed here AND in the feed's own `desk.takers`.
    pub takers: Vec<String>,
    /// How far the desk's midpoint may sit from the matching pool's own feed
    /// price before the bot stops quoting the desk's sides, in bps.
    #[serde(default)]
    pub max_deviation_bps: Option<u32>,
    /// A per-trade ceiling on the debt leg, atomic units, under the feed's
    /// own `maxOrderDebt`.
    #[serde(default)]
    pub max_order_debt: Option<String>,
}

/// `max_deviation_bps` when a desk feed doesn't set it.
pub const DEFAULT_DESK_MAX_DEVIATION_BPS: u32 = 200;

/// A desk feed, parsed and checked.
#[derive(Debug, Clone, PartialEq)]
pub struct DeskFeed {
    pub feed_url: String,
    pub takers: std::collections::BTreeSet<alloy_primitives::Address>,
    pub max_deviation_bps: u32,
    pub max_order_debt: Option<U256>,
}

impl DeskFeedConfig {
    /// This entry parsed. `idx` names it in errors.
    pub fn parse(&self, idx: usize) -> anyhow::Result<DeskFeed> {
        let field = format!("[[rfq.desk_feeds]][{idx}]");
        let raw_url = self.feed_url.trim();
        assert_feed_url(raw_url, &format!("{field}.feed_url"))?;
        // One spelling per desk: the feed URL is the desk's identity in the
        // price cache and the in-flight ledger, so aliases of it (a fragment,
        // reordered parameters) must not count as separate desks.
        let feed_url = canonical_feed_url(raw_url);
        anyhow::ensure!(
            feed_pair(&feed_url).is_some_and(|p| !p.is_empty()),
            "{field}.feed_url must name its pair (pair=...), got {:?}",
            shown_feed_url(&feed_url)
        );
        anyhow::ensure!(
            !self.takers.is_empty(),
            "{field}.takers is empty; list the desk's wallets"
        );
        let takers = self
            .takers
            .iter()
            .enumerate()
            .map(|(t, entry)| parse_taker(entry, &format!("{field}.takers[{t}]")))
            .collect::<anyhow::Result<std::collections::BTreeSet<_>>>()?;
        let max_deviation_bps = self
            .max_deviation_bps
            .unwrap_or(DEFAULT_DESK_MAX_DEVIATION_BPS);
        anyhow::ensure!(
            max_deviation_bps <= 10_000,
            "{field}.max_deviation_bps is {max_deviation_bps}; at most 10000"
        );
        let max_order_debt = self
            .max_order_debt
            .as_deref()
            .map(|raw| parse_atomic_cap(raw, &format!("{field}.max_order_debt")))
            .transpose()?;
        Ok(DeskFeed {
            feed_url,
            takers,
            max_deviation_bps,
            max_order_debt,
        })
    }
}

fn parse_taker(entry: &str, field: &str) -> anyhow::Result<alloy_primitives::Address> {
    let taker = entry
        .trim()
        .parse::<alloy_primitives::Address>()
        .with_context(|| format!("{field} is not a valid address: {entry:?}"))?;
    anyhow::ensure!(!taker.is_zero(), "{field} is the zero address");
    Ok(taker)
}

/// A positive whole number of atomic units, written in decimal.
fn parse_atomic_cap(raw: &str, field: &str) -> anyhow::Result<U256> {
    let raw = raw.trim();
    anyhow::ensure!(
        !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()),
        "{field} must be a decimal amount in atomic units, got {raw:?}"
    );
    let cap = U256::from_str_radix(raw, 10)
        .with_context(|| format!("{field} is out of range: {raw:?}"))?;
    anyhow::ensure!(
        !cap.is_zero(),
        "{field} is zero; omit it to use the feed's cap"
    );
    Ok(cap)
}

impl RfqConfig {
    /// Every `[[rfq.desk_feeds]]` entry, parsed. Rules that span entries or
    /// the rest of the config live in `Config::validate_desk_feeds`.
    pub fn desk_feeds(&self) -> anyhow::Result<Vec<DeskFeed>> {
        self.desk_feeds
            .iter()
            .enumerate()
            .map(|(idx, feed)| feed.parse(idx))
            .collect()
    }

    /// `allowed_takers` parsed and deduplicated. `Ok(None)` when the key is
    /// absent, which means every taker. An empty list, an unparseable entry
    /// or the zero address is an error naming the field.
    pub fn allowed_takers(
        &self,
    ) -> anyhow::Result<Option<std::collections::BTreeSet<alloy_primitives::Address>>> {
        let Some(raw) = &self.allowed_takers else {
            return Ok(None);
        };
        anyhow::ensure!(
            !raw.is_empty(),
            "[rfq].allowed_takers is empty — omit allowed_takers to quote every taker"
        );
        let takers = raw
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let taker = entry
                    .trim()
                    .parse::<alloy_primitives::Address>()
                    .with_context(|| {
                        format!("[rfq].allowed_takers[{idx}] is not a valid address: {entry:?}")
                    })?;
                anyhow::ensure!(
                    !taker.is_zero(),
                    "[rfq].allowed_takers[{idx}] is the zero address"
                );
                Ok(taker)
            })
            .collect::<anyhow::Result<std::collections::BTreeSet<_>>>()?;
        anyhow::ensure!(
            takers.len() <= MAX_ALLOWED_TAKERS,
            "[rfq].allowed_takers lists {} distinct takers; the venue accepts at most {MAX_ALLOWED_TAKERS}",
            takers.len()
        );
        Ok(Some(takers))
    }
}

/// Most distinct takers `[rfq].allowed_takers` may list. The venue refuses a
/// longer list at session time (`MAX_ALLOWED_TAKERS` in
/// `api/src/v2/maker/allowedTakers.ts`), which would leave the bot reconnecting
/// and quoting nobody after a clean start, so the config is held to the same
/// cap. Counted after deduplication, since the session frame carries the set.
/// `allowedTakers.test.ts` fails if the two drift apart.
pub const MAX_ALLOWED_TAKERS: usize = 100;

/// The one environment variable the maker API key is read from (plus its
/// `_FILE` form). Fixed, not configurable: see [`RfqConfig::api_key_env`].
pub const RFQ_API_KEY_ENV: &str = "STITCH_RFQ_API_KEY";

fn default_rfq_api_key_env() -> String {
    RFQ_API_KEY_ENV.to_string()
}

/// Venue maker stream: `wss://` anywhere, or `ws://` only on loopback.
/// A remote cleartext stream is a signing oracle for whoever can MITM it
/// (audit H-03): stitch binds the next firm quote to whatever `taker` the
/// frame names. Docker Compose sets `STITCH_ALLOW_CLEARTEXT_DOCKER=1` so
/// `ws://app:10000` (the API service name) is accepted on the local stack.
pub fn assert_rfq_stream_url(raw: &str) -> anyhow::Result<()> {
    assert_rfq_stream_url_with(raw, allow_cleartext_docker())
}

/// The rule itself, with the Docker escape hatch as an argument rather than a
/// process-global read.
///
/// Splitting it this way is what keeps the suite deterministic. `cargo test`
/// runs tests as threads in ONE process, so a test that sets
/// `STITCH_ALLOW_CLEARTEXT_DOCKER` to exercise the override was also silently
/// widening this gate for every other test running at that moment — and
/// `audit_h03_rfq_stream_url_rejects_remote_cleartext`, whose whole job is to
/// assert the gate is shut, failed roughly one run in ten. Nothing mutates the
/// environment now; the env read stays at the edge, in `allow_cleartext_docker`.
fn assert_rfq_stream_url_with(raw: &str, allow_cleartext: bool) -> anyhow::Result<()> {
    let parsed = url::Url::parse(raw.trim())
        .with_context(|| format!("[rfq].url must be a valid WebSocket URL, got {raw:?}"))?;
    anyhow::ensure!(parsed.host().is_some(), "[rfq].url must include a host");
    match parsed.scheme() {
        "wss" => Ok(()),
        "ws" => {
            anyhow::ensure!(
                host_is_loopback(parsed.host()) || allow_cleartext,
                "[rfq].url may use ws:// only on localhost, got {raw:?}"
            );
            Ok(())
        }
        other => anyhow::bail!("[rfq].url must be a ws(s):// URL, got scheme {other:?}"),
    }
}

/// Docker-internal http/ws (`http://app:8916`, `ws://app:10000`). Off unless
/// the compose file sets `STITCH_ALLOW_CLEARTEXT_DOCKER=1`.
///
/// The only place the process environment is consulted for this. Tests drive
/// the `*_with` functions directly instead of setting the variable, so no test
/// can change what a concurrently-running test sees.
fn allow_cleartext_docker() -> bool {
    matches!(
        std::env::var("STITCH_ALLOW_CLEARTEXT_DOCKER").as_deref(),
        Ok("1")
    )
}

fn host_is_loopback(host: Option<url::Host<&str>>) -> bool {
    match host {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// The `[experimental]` block. Every field is a raw string read verbatim; the
/// parser attaches no meaning so an unknown/old gate token can never turn a
/// feature on by accident.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ExperimentalConfig {
    /// Leftover gate tokens from the RFQ beta. Ignored: the Settings card
    /// and RFQ-as-default path are always on.
    #[serde(default)]
    pub rfq_panel: Option<String>,
    /// Leftover gate token from the RFQ-as-default rollout. Ignored.
    #[serde(default)]
    pub rfq_default: Option<String>,
}

/// Historical token that unlocked the Settings RFQ card. Kept so old files
/// still parse; the card is always visible now.
pub const RFQ_PANEL_GATE: &str = "enable-rfq-beta";

/// Historical token that turned RFQ into the default quoting mode. Kept so
/// old files still parse; RFQ-only is the only new-bot path now.
pub const RFQ_DEFAULT_GATE: &str = "enable-rfq";

/// Filename for the fleet-wide flag, dropped next to the per-bot folders
/// (`{bots_dir}/panel.toml`). Same `[experimental]` keys as a bot config.
pub const PANEL_FLAGS_FILE: &str = "panel.toml";

#[derive(Debug, Clone, Deserialize)]
pub struct FeedConfig {
    /// HTTP endpoint returning `{ price, timestamp }`.
    pub url: String,
    /// Stop quoting if the feed hasn't updated within this many seconds.
    /// The ladder uses this as written. RFQ firm quotes tighten it — see
    /// [`rfq_staleness_secs`].
    pub staleness_secs: u64,
    /// How old a mark firm RFQ quotes may price off, for THIS feed.
    ///
    /// Per feed rather than global because the right answer is a property of
    /// how often the feed republishes, and corridors differ by orders of
    /// magnitude. cNGN is a cron sample (once a minute, so a mark is routinely
    /// tens of seconds old and the window has to be wide enough to span it),
    /// while WETH or XAUT are fetched live per request and are never stale
    /// unless something has broken — at which point four minutes of drift on
    /// WETH is a very different risk from four minutes on cNGN.
    ///
    /// Absent means [`RFQ_DEFAULT_STALENESS_SECS`], and absent is the safe
    /// answer: a corridor that has not thought about this gets the tight
    /// window. Bounded above by [`RFQ_MAX_STALENESS_SECS`] so widening it
    /// stays a decision with a ceiling rather than an open dial.
    #[serde(default)]
    pub rfq_staleness_secs: Option<u64>,
}

/// How often Textile's `/price` restamps a cron-sampled mark: once a minute,
/// whether that is the `sample-cngn-pricing` cron or the one-fetch-a-minute
/// coalescing the handler applies to a custom HTTPS feed. The cap below is
/// expressed in terms of it, because the only thing that number has to be
/// right about is how many published marks it can afford to miss.
pub const PRICE_FEED_CADENCE_SECS: u64 = 60;

/// The tight window: RFQ firm quotes go dark on a mark older than a minute.
///
/// What a live-fetched feed gets, and what any feed we cannot place gets — see
/// [`default_rfq_staleness_secs`] for which is which. A feed that needs
/// something else says so in its own `[feed].rfq_staleness_secs`, which always
/// wins over the inference.
pub const RFQ_DEFAULT_STALENESS_SECS: u64 = 60;

/// Ceiling on what any feed may request, however wide `[feed].staleness_secs`
/// is (shipped templates use 900 for the ladder). The ladder keeps its own.
///
/// A cron-sampled feed has to clear its publication cadence with room to spare
/// or the corridor goes dark between marks and the venue reports
/// `no_makers_online` while the maker is connected and healthy. Textile's
/// `/price` stamps each cNGN quote with the pricing sampler's `observedAt`; at
/// 60s against a 3-minute sampler the corridor was quotable for one minute in
/// three.
///
/// Four intervals, not three, and the extra one is not padding. A sample's
/// `observedAt` is stamped at the top of the tick, *before* the Monierate read
/// and the Bybit probes, so by the time the row is readable the mark is already
/// a second or three old. At exactly three intervals the previous mark expires
/// at the very moment the replacement tick is scheduled, so that write latency
/// plus any cron jitter lands in a gap where the corridor publishes nothing —
/// the failure this bound exists to prevent, just narrower. A whole spare
/// interval keeps the expiry boundary away from a scheduled tick entirely.
pub const RFQ_MAX_STALENESS_SECS: u64 = PRICE_FEED_CADENCE_SECS * 4;

/// Effective RFQ staleness gate for one feed: the tightest of what the feed
/// asked for (or the safe default), the ladder's own window, and the ceiling.
///
/// Taking the feed rather than a bare number is the point. The previous global
/// `min(staleness_secs, CAP)` meant raising the cap for cNGN's cron sampler
/// silently raised it for every RFQ corridor, including live-fetched ones like
/// WETH and XAUT whose shipped templates also set `staleness_secs = 900`. Those
/// marks are fresh in normal operation, so the wider window would not show up
/// day to day — it would show up exactly when their feed broke, letting a maker
/// keep quoting minutes-old prices on a pair that moves.
pub fn rfq_staleness_secs(feed: &FeedConfig) -> u64 {
    let requested = feed
        .rfq_staleness_secs
        .unwrap_or_else(|| default_rfq_staleness_secs(&feed.url));
    feed.staleness_secs
        .min(requested)
        .min(RFQ_MAX_STALENESS_SECS)
}

/// The same rule for a pool that overrides `feed_url`.
///
/// A pool on its own feed must NOT inherit the bot-level window: that number
/// was reasoned about for a different publisher, and inheriting it is how a
/// cNGN bot carrying one WETH pool would quote that pool off a four-minute-old
/// mark. Bounded by the ladder's window for the same reason as above.
pub fn rfq_staleness_secs_for_pool(feed: &FeedConfig, pool: &PoolConfig) -> u64 {
    requested_rfq_staleness_secs(feed, pool)
        .min(feed.staleness_secs)
        .min(RFQ_MAX_STALENESS_SECS)
}

/// The RFQ freshness window for a desk feed: what a pool with that
/// `feed_url` and no `rfq_staleness_secs` of its own would get.
pub fn desk_feed_staleness_secs(feed: &FeedConfig, feed_url: &str) -> u64 {
    default_rfq_staleness_secs(feed_url)
        .min(feed.staleness_secs)
        .min(RFQ_MAX_STALENESS_SECS)
}

/// What a pool asks for, before the bot-level window and the ceiling clamp it.
///
/// Split out because `[feed].staleness_secs` is a bot-wide floor — the ladder
/// tick reads it directly for every pool — so a corridor that needs a wider
/// window than the bot allows quotes nothing at all rather than quoting late.
/// Callers that add a pool compare this against the bot's window to catch that
/// before it is written.
pub fn requested_rfq_staleness_secs(feed: &FeedConfig, pool: &PoolConfig) -> u64 {
    match pool.feed_url.as_deref() {
        Some(url) => pool
            .rfq_staleness_secs
            .unwrap_or_else(|| default_rfq_staleness_secs(url)),
        None => feed
            .rfq_staleness_secs
            .unwrap_or_else(|| default_rfq_staleness_secs(&feed.url)),
    }
}

/// Pairs Textile's `/price` fetches from the upstream on the request, so their
/// marks are seconds old and the tight window is the right one.
///
/// Mirrors `LIVE_SOURCES` in `api/src/services/fillerPrice/liveQuotes.ts`,
/// which the bot cannot read at runtime. `liveQuotes.test.ts` fails if the two
/// drift apart.
///
/// This is the inverse of the list it replaced. The old rule named the one
/// cron-sampled pair (`cngn`) and gave everything else the tight window, which
/// reads as the careful choice and is not: the corridors that need the wide
/// window are the ones nobody has tuned, because a corridor listed from the
/// admin has no shipped preset to carry the tuning and takes whatever this
/// function says. ZARU/USDC on Base went out that way — a custom HTTPS feed
/// restamped once a minute, gated at 60s, dark for the tail of every cycle
/// while the maker sat connected and funded.
///
/// So the polarity is: name what is provably fast, and let everything else
/// have the margin. Getting an entry wrong here costs a maker resting on a
/// mark up to [`RFQ_MAX_STALENESS_SECS`] old on a pair that is actually fresh;
/// omitting one costs a dark corridor. Only the first is recoverable by the
/// operator noticing, so the list errs toward being short.
const LIVE_FETCHED_PAIRS: &[&str] = &[
    "brla-usdt",
    "celo-usdt",
    "copm-usdt",
    "gd-cngn",
    "gd-usdt",
    "idr-usdt",
    "idr-usdt-indodax",
    "idr-usdt-reku",
    "nvda-usdg",
    "tesouro-usdc",
    "tesouro-usdt",
    "usdc-usdt",
    "usdt-celo",
    "wars-usdt",
    "wbrl-usdt",
    "weth-usdt",
    "xaue-usdt",
    "xaue-xaut",
    "xaut-usdt",
];

/// What a feed gets when its config says nothing, inferred from the feed URL.
///
/// Config always wins; this only decides the unset case. It exists because the
/// tight default is right for a live-fetched feed and wrong for a cron-sampled
/// one, and bots already deployed carry configs written before the setting
/// existed. Upgrading Stitch does not rewrite a mounted `stitch.toml`, so
/// without this those makers would silently take the 60s default and go dark
/// between samples — the bug this all started with, reintroduced by an upgrade.
///
/// Scoped to Textile `/price` feeds, because that is the only publisher whose
/// cadence we know. A third-party feed URL keeps the tight default: we have no
/// basis to widen it, and an operator who needs more says so in their config.
///
/// Keyed on the `pair` the feed selects rather than the host, because the pair
/// is what decides which publisher is behind the endpoint: every corridor uses
/// the same `/price` shape and differs only there. A self-hosted mirror of the
/// same endpoint therefore behaves identically.
fn default_rfq_staleness_secs(feed_url: &str) -> u64 {
    match feed_pair(feed_url) {
        Some(pair) if !LIVE_FETCHED_PAIRS.contains(&pair.as_str()) => RFQ_MAX_STALENESS_SECS,
        _ => RFQ_DEFAULT_STALENESS_SECS,
    }
}

/// The `pair` query parameter of a feed URL, lowercased. `None` when the URL
/// names no pair, which is every feed that is not Textile's `/price`.
/// A feed URL in one spelling: no fragment (never sent), query parameters
/// sorted. The same endpoint answers either way. Pure; returns the input
/// trimmed when it doesn't parse (validation refuses it separately).
pub fn canonical_feed_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut url) = url::Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    url.set_fragment(None);
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        url.set_query(None);
    } else {
        pairs.sort();
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.to_string()
}

/// Which desk a desk feed URL reads: its endpoint and `otc` key when it has
/// one, else the whole canonical URL. Two feeds with the same desk read one
/// account, so they can't be two entries. Pure.
pub fn desk_feed_identity(feed_url: &str) -> String {
    let canonical = canonical_feed_url(feed_url);
    let Ok(url) = url::Url::parse(&canonical) else {
        return canonical;
    };
    match url.query_pairs().find(|(k, _)| k == "otc") {
        Some((_, key)) => format!(
            "{}://{}{}?otc={key}",
            url.scheme(),
            url.host_str().unwrap_or_default(),
            url.port().map(|p| format!(":{p}")).unwrap_or_default() + url.path()
        ),
        None => canonical,
    }
}

pub fn feed_pair(feed_url: &str) -> Option<String> {
    let query = feed_url.split_once('?')?.1;
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k.eq_ignore_ascii_case("pair")).then(|| v.to_ascii_lowercase())
    })
}

/// Price feed: `https://` anywhere, or `http://` only on loopback.
/// A remote cleartext feed is a MITM'd mid (audit M-05).
/// A feed URL as an error may show it: credentials and an `otc` key
/// fingerprinted ([`crate::changelog::params::redact`]), or, when it doesn't
/// even parse, everything from the query on dropped. Config errors reach the
/// startup log and the panel, so they never carry a key.
pub fn shown_feed_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if url::Url::parse(trimmed).is_ok() {
        return crate::changelog::params::redact(trimmed);
    }
    match trimmed.split_once(['?', '#']) {
        Some((head, _)) => format!("{head}?…"),
        None => trimmed.to_string(),
    }
}

pub fn assert_feed_url(raw: &str, field: &str) -> anyhow::Result<()> {
    assert_feed_url_with(raw, field, allow_cleartext_docker())
}

/// As [`assert_rfq_stream_url_with`]: the escape hatch is an argument so tests
/// never have to touch the process environment to exercise it.
fn assert_feed_url_with(raw: &str, field: &str, allow_cleartext: bool) -> anyhow::Result<()> {
    let parsed = url::Url::parse(raw.trim()).with_context(|| {
        format!(
            "{field} must be a valid HTTP URL, got {:?}",
            shown_feed_url(raw)
        )
    })?;
    anyhow::ensure!(parsed.host().is_some(), "{field} must include a host");
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            anyhow::ensure!(
                host_is_loopback(parsed.host()) || allow_cleartext,
                "{field} may use http:// only on localhost, got {:?}",
                shown_feed_url(raw)
            );
            Ok(())
        }
        other => anyhow::bail!("{field} must be an http(s):// URL, got scheme {other:?}"),
    }
}

/// `rpc_fallback_urls`: at most [`MAX_RPC_FALLBACKS`] distinct http(s) URLs,
/// none of them the primary. Held to the primary's rules, not the feed's:
/// the primary has always been allowed a remote http:// node, and a fallback
/// is the same kind of endpoint.
///
/// `field` names entry `idx` in errors: the TOML key for the loader, the row
/// the operator sees for the panel.
pub fn assert_rpc_fallbacks(
    primary: &str,
    fallbacks: &[String],
    field: impl Fn(usize) -> String,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        fallbacks.len() <= MAX_RPC_FALLBACKS,
        "{} fallback RPC endpoints are listed; a bot can use at most {MAX_RPC_FALLBACKS}",
        fallbacks.len()
    );
    for (idx, raw) in fallbacks.iter().enumerate() {
        let field = field(idx);
        let url = raw.trim();
        let parsed = url::Url::parse(url)
            .with_context(|| format!("{field} must be a valid http(s) URL, got {raw:?}"))?;
        anyhow::ensure!(
            matches!(parsed.scheme(), "http" | "https"),
            "{field} must be an http(s):// URL, got scheme {:?}",
            parsed.scheme()
        );
        anyhow::ensure!(
            parsed.host_str().is_some_and(|h| !h.is_empty()),
            "{field} must include a host"
        );
        anyhow::ensure!(
            url != primary.trim(),
            "{field} is the same endpoint as the primary RPC URL, so it can't stand in when \
             the primary is down"
        );
        anyhow::ensure!(
            !fallbacks[..idx].iter().any(|earlier| earlier.trim() == url),
            "{field} repeats an earlier fallback"
        );
    }
    Ok(())
}

/// The closer's subgraph endpoint, held to the feed URL's rules.
///
/// Same exposure: an attacker who can rewrite plaintext responses picks which
/// positions the closer sees, so cleartext is loopback-only here too.
pub fn assert_subgraph_url(raw: &str, field: &str) -> anyhow::Result<()> {
    assert_feed_url(raw, field)
}

/// A `[gas]` ceiling, when set, is a positive finite number. Zero or negative
/// would refuse every send, which is what stopping the bot is for.
fn assert_gas_ceiling(value: Option<f64>, field: &str) -> anyhow::Result<()> {
    match value {
        Some(v) if !(v.is_finite() && v > 0.0) => {
            anyhow::bail!("{field} must be a positive number, got {v}")
        }
        _ => Ok(()),
    }
}

/// `[gas].native_reserve`, when set, is a finite number of coins, zero
/// included: zero is the explicit way to quote the whole balance.
fn assert_gas_reserve(value: Option<f64>, field: &str) -> anyhow::Result<()> {
    match value {
        Some(v) if !(v.is_finite() && v >= 0.0) => {
            anyhow::bail!("{field} must be zero or a positive number, got {v}")
        }
        _ => Ok(()),
    }
}

/// Predicate form of [`assert_subgraph_url`], for the Start guards.
fn subgraph_url_usable(raw: &str) -> bool {
    !raw.trim().is_empty() && assert_subgraph_url(raw, "subgraph_url").is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiquidityAmount {
    Exact(U256),
    Max,
}

pub fn parse_liquidity_amount(value: &str, field: &str) -> anyhow::Result<LiquidityAmount> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case(MAX_LIQUIDITY_SENTINEL) {
        return Ok(LiquidityAmount::Max);
    }
    trimmed
        .parse::<U256>()
        .map(LiquidityAmount::Exact)
        .with_context(|| {
            format!("invalid {field}; use an atomic integer or \"{MAX_LIQUIDITY_SENTINEL}\"")
        })
}

/// Parse a ladder floor in atomic debt units.
///
/// Unlike total liquidity, a minimum slice cannot use `max` and must fit the
/// `u128` ladder arithmetic. Rejecting it while loading config prevents a bad
/// value from disabling one side only after the bot has started.
pub fn parse_min_slice_debt(value: &str, field: &str) -> anyhow::Result<u128> {
    let parsed = value
        .trim()
        .parse::<u128>()
        .with_context(|| format!("invalid {field}; use a positive atomic integer"))?;
    anyhow::ensure!(parsed > 0, "{field} must be greater than zero");
    Ok(parsed)
}

#[derive(Debug, Clone, Deserialize)]
pub struct PoolConfig {
    /// The soft/collateral asset of the pair (e.g. cNGN). The bot buys it on the
    /// bid and sells it on the ask.
    pub collateral: String,
    pub collateral_decimals: u8,
    /// The stable/debt asset of the pair (e.g. USDT).
    pub debt: String,
    pub debt_decimals: u8,
    /// Per-pool price feed (overrides the bot-level `[feed]` for this pool).
    /// Required when corridors have different prices — one shared feed can't
    /// price cNGN, COPM, and KES at once.
    #[serde(default)]
    pub feed_url: Option<String>,
    /// RFQ freshness window for THIS pool's feed. Only meaningful alongside
    /// `feed_url` — a pool on the bot-level feed uses the bot-level setting.
    #[serde(default)]
    pub rfq_staleness_secs: Option<u64>,
    /// Quote the feed's own `bid` and `ask` over RFQ instead of spreads around
    /// `price`. For a source that sets both sides itself, such as Textile's
    /// OTC desk feed. A print without the pair is treated as stale.
    ///
    /// Each side is still switched on by its spread key (`buy_offset_bps` /
    /// `sell_offset_bps`), which has to be 0: the feed's side is the price, so
    /// a spread on top would be a second one. Everything else that moves the
    /// centre or the spreads is refused too (see [`Config::validate`]).
    #[serde(default)]
    pub feed_sides: bool,
    /// Off-hours quoting for a session-bound feed (`[pools.off_hours]`).
    /// Absent, the default, keeps today's behaviour: the feed is requested
    /// as written and an off-hours price is never quoted. Present, the feed
    /// is requested with `offHours=1` and offshore or held prints are quoted
    /// wider and smaller. See [`crate::pricing::off_hours`].
    #[serde(default)]
    pub off_hours: Option<crate::pricing::off_hours::OffHoursConfig>,
    /// Extra bps on both sides while the feed serves a move-clamped price
    /// (`"degraded": true` with `"degradedReason": "clamped"`, Textile's cNGN
    /// center held back to its per-sample move budget). The ladder, RFQ levels
    /// and RFQ firm quotes keep quoting, this much wider, and at least as wide
    /// as the feed's `clampGapBps`; the taker and closer sit the print out.
    /// Defaults to [`crate::pricing::clamped::DEFAULT_EXTRA_BPS`]. A feed that
    /// never sends the reason is unaffected. See [`crate::pricing::clamped`].
    #[serde(default)]
    pub clamped_extra_bps: Option<u32>,
    /// Optional venue slug override. Unset is fine: when `[rfq].enabled` the
    /// pool is solicitable and the bot matches quote requests by tokens.
    /// Kept so existing configs that already set it still parse.
    #[serde(default)]
    pub rfq_corridor: Option<String>,
    /// Which corridor this pool is, stamped by whoever rendered the file.
    ///
    /// Identity used to be *recomputed* — match the pair against the corridor
    /// catalog compiled into the binary — which stops working the moment the
    /// corridor list outlives the release: a market listed after this build
    /// isn't in that catalog, so the panel would show raw token addresses and
    /// send an access request naming no corridor. Carrying it in the file fixes
    /// that for good, survives an API outage, and needs nothing async.
    ///
    /// Absent on shipped presets and hand-written configs; the catalog lookup is
    /// still the fallback, so nothing regresses when it isn't here. The bot
    /// itself never reads these — they're for the panel's labels and the venue.
    #[serde(default)]
    pub corridor_id: Option<String>,
    /// The pair as Textile displays it, e.g. `cNGN → USDT`.
    #[serde(default)]
    pub corridor_name: Option<String>,
    /// The network as Textile displays it, e.g. `Celo`.
    #[serde(default)]
    pub corridor_network: Option<String>,

    // ----- Buy side (bid below mid — "buy low"). Configure a spread (one of
    // bps / abs) and a size to enable it; omit to run sell-only. The operator
    // funds `debt` (USDT) + a Permit2 approval on it. -----
    /// Bid spread as basis points below the mid. Fractions are allowed
    /// (`1.5`); a whole number reads as it always has. Finite, non-negative and
    /// below 10,000, or the config doesn't load.
    #[serde(default)]
    pub buy_offset_bps: Option<f64>,
    /// Bid spread as an absolute amount in collateral per debt below the mid:
    /// cNGN per USDT on a forward pool, USDT per cNGN on a reversed one.
    #[serde(default)]
    pub buy_offset_abs: Option<f64>,
    /// Debt (USDT) committed per bid, atomic units (uint256 as string).
    #[serde(default)]
    pub buy_order_size_debt: Option<String>,
    /// Total debt liquidity to quote as a balanced ladder, atomic units.
    /// When set with `buy_min_slice_debt`, this takes precedence over
    /// `buy_order_size_debt`.
    #[serde(default)]
    pub buy_total_liquidity_debt: Option<String>,
    /// Smallest bid slice, atomic debt units. For USDC/USDT this is usually
    /// 10e6 for a 10 stablecoin minimum.
    #[serde(default)]
    pub buy_min_slice_debt: Option<String>,
    /// Maximum number of bid slices to keep live for this pool.
    #[serde(default)]
    pub buy_max_orders: Option<u32>,

    // ----- Sell side (ask above mid — "sell high"). The operator funds
    // `collateral` (cNGN) + a Permit2 approval on it. -----
    /// Ask spread as basis points above the mid. Fractions are allowed, as
    /// on the bid. Finite, non-negative and at most [`MAX_SELL_OFFSET_BPS`].
    #[serde(default)]
    pub sell_offset_bps: Option<f64>,
    /// Ask spread as an absolute amount in collateral per debt above the mid:
    /// cNGN per USDT on a forward pool, USDT per cNGN on a reversed one.
    #[serde(default)]
    pub sell_offset_abs: Option<f64>,
    /// The narrowest an absolute side (`buy_offset_abs` / `sell_offset_abs`)
    /// may price, in bps off the mid. A fixed absolute offset is fewer bps the
    /// weaker the collateral gets, so below this the side quotes at this many
    /// bps instead. Only valid with an absolute side; bps sides ignore it.
    #[serde(default)]
    pub min_spread_bps: Option<u32>,
    /// With `[issuer_spread]`: the narrowest and widest offset, in bps, this
    /// pool takes from the issuer, for each side. Both or neither. A spread
    /// outside them is passed over and the pool quotes its own offsets.
    #[serde(default)]
    pub issuer_spread_min_bps: Option<u32>,
    #[serde(default)]
    pub issuer_spread_max_bps: Option<u32>,
    /// Collateral (cNGN) committed per ask, atomic units (uint256 as string).
    #[serde(default)]
    pub sell_order_size_collateral: Option<String>,
    /// Total collateral inventory to quote as a balanced ladder, atomic units.
    /// When set with `sell_min_slice_debt`, this takes precedence over
    /// `sell_order_size_collateral`.
    #[serde(default)]
    pub sell_total_liquidity_collateral: Option<String>,
    /// Smallest ask slice expressed as debt/stablecoin equivalent, atomic debt
    /// units. The bot converts each generated debt-denominated slice into
    /// collateral at the live ask price.
    #[serde(default)]
    pub sell_min_slice_debt: Option<String>,
    /// Maximum number of ask slices to keep live for this pool.
    #[serde(default)]
    pub sell_max_orders: Option<u32>,

    /// Order lifetime.
    pub ttl_secs: u64,
    /// Repost a side this many seconds before its live order expires, so the
    /// replacement overlaps the old order rather than leaving a book gap.
    /// Capped at half the TTL. Defaults to `DEFAULT_REPOST_LEAD_SECS`.
    #[serde(default)]
    pub repost_lead_secs: Option<u64>,
    /// Re-sign a side only when its price moves more than this since its last
    /// order (plus the TTL-driven age repost either way). 0 — the default —
    /// re-quotes every tick, keeping the book pinned to the current price:
    /// posting is off-chain and free, and a deadband lets quotes drift stale
    /// on slow moves. Set it above 0 only to cut signing/RPC churn (e.g. a
    /// rate-limited MPC signer).
    #[serde(default)]
    pub refresh_threshold_bps: u32,

    // ----- TWAP quoting. Center the spread on a short rolling time-weighted
    // average of the feed instead of the instantaneous value, so the book
    // stops chasing every tick: transient spikes get sold into above the
    // reverting mean instead of picking off a chased quote. See
    // [`crate::pricing::twap`]. -----
    /// Rolling TWAP window in seconds (~60-300 is sensible). Omit to quote
    /// off the instantaneous feed (the historical behavior). Longer filters
    /// more noise but lags real moves more.
    #[serde(default)]
    pub twap_window_secs: Option<u64>,
    /// With TWAP on: never post a side more than this many bps through the
    /// instantaneous feed (ask below spot / bid above spot), bounding what a
    /// persistent trend can extract from the lagging center. Defaults to
    /// `DEFAULT_TWAP_MAX_DEVIATION_BPS`.
    #[serde(default)]
    pub twap_max_deviation_bps: Option<u32>,

    // ----- Taker leg (user limit orders). Users rest signed limit orders in
    // the same book the bot quotes into; when one's price reaches the bot's
    // own bid/ask it can be filled on-chain via `reactor.executeBatch`. The
    // side spreads above are the pricing — a user ask fills at or below the
    // bid, a user bid at or above the ask — so a side without a spread is
    // never taken. -----
    /// Fill users' resting limit orders when they cross the bot's own quote.
    #[serde(default)]
    pub limit_taker_enabled: Option<bool>,
    /// Minimum profit per filled order, valued in debt atomic units (a
    /// gas/dust guard). Default 0 — the side spreads carry the margin.
    #[serde(default)]
    pub limit_taker_min_profit_debt: Option<String>,
    /// Most resting orders to fill in one `executeBatch` (default 10).
    #[serde(default)]
    pub limit_taker_max_orders: Option<u32>,

    // ----- Inventory-lean quoting. Leans both spreads against the wallet's
    // own inventory so the book self-rebalances and never freezes one-sided,
    // while no quote ever crosses fair (every offset is clamped to the
    // measured feed-accuracy floor). See [`crate::pricing::lean`]. -----
    /// Quote the live book off the lean prices. The pilot feature flag —
    /// revert instantly by setting it back to false and restarting.
    #[serde(default)]
    pub lean_enabled: Option<bool>,
    /// Compute and log the lean quotes next to the live ones each tick; no
    /// behavior change. The rollout's shadow step. `lean_enabled` wins if both
    /// are set.
    #[serde(default)]
    pub lean_shadow: Option<bool>,
    /// Balanced-zone half-spread in bps (default 1.0).
    #[serde(default)]
    pub lean_base_bps: Option<f64>,
    /// Extra widening of the accumulating side at the critical inventory edge,
    /// in bps (default 3.0).
    #[serde(default)]
    pub lean_wide_bps: Option<f64>,
    /// The tightest honest spread in bps: the measured p95 of the feed's error
    /// vs live Pyth. Measured, not assumed — required when lean is on.
    #[serde(default)]
    pub lean_floor_bps: Option<f64>,

    // ----- Settlement closing (auction closer). The default setup fills these;
    // omit `closer_pool` only for market-making-only configs. -----
    /// The SettlementPool to close positions in.
    #[serde(default)]
    pub closer_pool: Option<String>,
    /// Auction floor rate (RAY) — the pool's opening rate component.
    #[serde(default)]
    pub floor_ray: Option<String>,
    /// Auction buffer rate (RAY) — the decaying premium component.
    #[serde(default)]
    pub buffer_ray: Option<String>,
    /// Auction window in seconds (the decay horizon).
    #[serde(default)]
    pub window_secs: Option<u64>,
    /// Minimum net margin to close a position, collateral atomic (default 0).
    #[serde(default)]
    pub min_margin_collateral: Option<String>,
    /// Most positions to close per `fill()` (default 10).
    #[serde(default)]
    pub max_positions_per_fill: Option<u32>,
    /// Candidate positions to pull from the subgraph per tick (default 200).
    #[serde(default)]
    pub discover_first: Option<u32>,
    /// Skip positions past the auction window (default true).
    #[serde(default)]
    pub skip_past_window: Option<bool>,
}

/// Pick a spread from the two optional representations. Bps wins if both are
/// set (operators shouldn't, but be deterministic).
/// The pool-level half of [`Config::validate_feed_sides`].
fn feed_sides_pool_conflicts(pool: &PoolConfig, idx: usize) -> anyhow::Result<()> {
    let nonzero_spread = [
        ("buy_offset_bps", pool.buy_offset_bps),
        ("buy_offset_abs", pool.buy_offset_abs),
        ("sell_offset_bps", pool.sell_offset_bps),
        ("sell_offset_abs", pool.sell_offset_abs),
    ]
    .into_iter()
    .find(|(_, value)| value.is_some_and(|v| v != 0.0));
    if let Some((field, _)) = nonzero_spread {
        anyhow::bail!(
            "pools[{idx}].feed_sides quotes the feed's own bid and ask, so {field} must be 0 \
             (it only switches the side on)"
        );
    }
    let conflict = [
        ("twap_window_secs", pool.twap_window().is_some()),
        ("lean_enabled", pool.lean_mode() == LeanMode::Live),
        (
            "limit_taker_enabled",
            pool.limit_taker_enabled.unwrap_or(false),
        ),
        ("closer_pool", pool.closer_enabled()),
        ("min_spread_bps", pool.min_spread_bps.is_some()),
    ]
    .into_iter()
    .find_map(|(field, on)| on.then_some(field));
    match conflict {
        Some(field) => anyhow::bail!(
            "pools[{idx}].feed_sides quotes the feed's own bid and ask; {field} would price \
             this pool another way. Remove it"
        ),
        None => Ok(()),
    }
}

/// What floors a pool's spreads when `min_spread_bps` can't
/// ([`Config::spread_floor_owner`]). The panel names it to the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SpreadFloorOwner {
    /// Live lean, down to `lean_floor_bps`.
    Lean,
    /// Inventory balancing, down to `modules.inventory.spread_floor_bps`.
    Inventory,
}

impl SpreadFloorOwner {
    /// Why the pool floor is refused, for the config load error.
    fn refusal(self) -> &'static str {
        match self {
            Self::Lean => {
                "live lean quotes the ladder and the taker leg at its own prices, down to \
                 lean_floor_bps. Set that floor instead."
            }
            Self::Inventory => {
                "inventory balancing narrows spreads down to its own floor \
                 (modules.inventory.spread_floor_bps). Set that floor instead."
            }
        }
    }
}

fn spread_from(bps: Option<f64>, abs: Option<f64>, min_bps: Option<u32>) -> Option<Spread> {
    match (bps, abs) {
        (Some(b), _) => Some(Spread::Bps(b)),
        (None, Some(d)) => Some(Spread::absolute(d, min_bps)),
        (None, None) => None,
    }
}

/// Whether a `/price` feed URL asks for the reciprocal (`invert=1` or
/// `invert=true`, as the API's `parseFlag` reads it): the reversed pools the
/// corridor registry generates. An unparseable URL is left to the feed
/// checks.
pub(crate) fn feed_inverts(url: &str) -> bool {
    url::Url::parse(url.trim()).is_ok_and(|u| {
        u.query_pairs()
            .any(|(k, v)| k == "invert" && matches!(v.to_ascii_lowercase().as_str(), "1" | "true"))
    })
}

/// The inventory curve and profit unwind price an RFQ ask above the flat
/// spread, after the off-hours cap has been turned into collateral at that
/// flat ask, so the order's debt leg could exceed `max_notional_debt`. Both
/// run only on feeds that serve a reference book (cNGN today), never on a
/// session-bound one, so the combination is refused rather than supported.
/// The widest ask spread a pool may set, in bps: the most the field held
/// while it was a whole number (`u32::MAX`). Far past any real spread; the
/// bound keeps the ask, and any off-hours widening on top of it, finite.
pub const MAX_SELL_OFFSET_BPS: f64 = u32::MAX as f64;

/// `buy_offset_bps` and `sell_offset_bps` take fractions, so TOML's float
/// spellings reach them too: `nan`, `inf` and `-0.0` parse. A NaN or infinite
/// spread prices to nothing, and turned into whole bps (the vault quote
/// policy's unit) a NaN would read as 0, the mid. A negative one crosses the
/// mid. So each side must be a finite number of bps, 0 or more: under 10,000
/// on the bid, where the bid would price at zero and never quote, and at most
/// [`MAX_SELL_OFFSET_BPS`] on the ask. A whole-number value loads exactly as
/// it did before fractions were allowed.
fn validate_offset_bps(pool: &PoolConfig, idx: usize) -> anyhow::Result<()> {
    if let Some(bps) = pool.buy_offset_bps {
        anyhow::ensure!(
            bps.is_finite() && !bps.is_sign_negative() && bps < 10_000.0,
            "pools[{idx}].buy_offset_bps {bps} must be a number of bps from 0 to below 10000; \
             at 10000 the bid prices at zero and no quote is usable"
        );
    }
    if let Some(bps) = pool.sell_offset_bps {
        anyhow::ensure!(
            bps.is_finite() && !bps.is_sign_negative() && bps <= MAX_SELL_OFFSET_BPS,
            "pools[{idx}].sell_offset_bps {bps} must be a number of bps from 0 to \
             {MAX_SELL_OFFSET_BPS}"
        );
    }
    Ok(())
}

/// Whether a spread is a bps spread with a fractional part, e.g. 1.5 bps.
fn is_fractional_bps(spread: Option<Spread>) -> bool {
    matches!(spread, Some(Spread::Bps(b)) if b.fract() != 0.0)
}

fn refuse_off_hours_with(pool: &PoolConfig, module: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        pool.off_hours.is_none(),
        "{module} can't run on a pool with an off_hours block: it prices quotes past the \
         off-hours size cap. Turn one of them off"
    );
    Ok(())
}

impl PoolConfig {
    /// The off-hours cap must fit at least one ladder slice on each side.
    /// A cap below a side's `*_min_slice_debt` sizes that side's ladder to
    /// nothing, and an empty ladder posts no batch, so nothing would replace
    /// the live-sized orders still on the book. Stitch can't retire a side
    /// without posting: the venue supersedes a slot only when a batch lands.
    fn validate_off_hours_cap(
        &self,
        off_hours: &crate::pricing::off_hours::OffHoursConfig,
        field: &str,
    ) -> anyhow::Result<()> {
        let cap = off_hours.max_notional()?;
        for (name, min) in [
            ("buy_min_slice_debt", self.buy_min_slice_debt.as_deref()),
            ("sell_min_slice_debt", self.sell_min_slice_debt.as_deref()),
        ] {
            let Some(min) = min.and_then(|m| m.trim().parse::<u128>().ok()) else {
                continue;
            };
            anyhow::ensure!(
                cap >= min,
                "{field}.max_notional_debt ({cap}) must be at least {name} ({min}): a smaller \
                 cap leaves that side no ladder slice off-hours, so its live orders stay up"
            );
        }
        Ok(())
    }

    /// The URL this pool's feed is fetched from: its own `feed_url` or the
    /// bot-level `default`, with `offHours=1` appended when the pool has an
    /// `off_hours` block. Every reader of the pool's price uses this, so an
    /// off-hours pool and a plain one on the same base URL keep separate
    /// cache entries and jump guards.
    pub fn feed_request_url(&self, default: &str) -> String {
        let base = self.feed_url.as_deref().unwrap_or(default);
        crate::pricing::off_hours::feed_request_url(base, self.off_hours.is_some())
    }
    /// Seconds before expiry at which this side reposts, with the default applied.
    pub fn repost_lead_secs(&self) -> u64 {
        self.repost_lead_secs.unwrap_or(DEFAULT_REPOST_LEAD_SECS)
    }
    /// Extra bps on a clamped print, with the default applied.
    pub fn clamped_extra_bps(&self) -> u32 {
        self.clamped_extra_bps
            .unwrap_or(crate::pricing::clamped::DEFAULT_EXTRA_BPS)
    }
    /// The bid spread for this pool, however the operator expressed it.
    pub fn buy_spread(&self) -> Option<Spread> {
        spread_from(
            self.buy_offset_bps,
            self.buy_offset_abs,
            self.min_spread_bps,
        )
    }
    /// The ask spread for this pool, however the operator expressed it.
    pub fn sell_spread(&self) -> Option<Spread> {
        spread_from(
            self.sell_offset_bps,
            self.sell_offset_abs,
            self.min_spread_bps,
        )
    }
    /// The range this pool takes an issuer's spread in, when it opted in.
    pub fn issuer_spread_bounds(&self) -> Option<SpreadBounds> {
        Some(SpreadBounds {
            min_bps: self.issuer_spread_min_bps?,
            max_bps: self.issuer_spread_max_bps?,
        })
    }
    /// This pool with an issuer's verified offsets in place of its own, when
    /// it takes them and they sit in its bounds; otherwise the pool as
    /// configured. A side the operator turned off stays off. `even_only`
    /// ([`Config::issuer_spread_even_only`]) passes over an uneven spread, as
    /// the RFQ book does, so both price from the same offsets. The ladder and
    /// the taker leg price from the result.
    pub fn with_issuer_spread(
        &self,
        spread: Option<IssuerSpread>,
        even_only: bool,
    ) -> std::borrow::Cow<'_, Self> {
        let scope = format!(
            "{}/{}",
            self.collateral.to_lowercase(),
            self.debt.to_lowercase()
        );
        match applied(&scope, self.issuer_spread_bounds(), even_only, spread) {
            Some(spread) => std::borrow::Cow::Owned(Self {
                buy_offset_bps: self.buy_spread().map(|_| f64::from(spread.buy_bps)),
                sell_offset_bps: self.sell_spread().map(|_| f64::from(spread.sell_bps)),
                ..self.clone()
            }),
            None => std::borrow::Cow::Borrowed(self),
        }
    }
    /// True when the buy side is fully configured (a spread + a size).
    pub fn buy_enabled(&self) -> bool {
        self.buy_spread().is_some()
            && (self.buy_order_size_debt.is_some() || self.buy_ladder_enabled())
    }
    /// True when the sell side is fully configured (a spread + a size).
    pub fn sell_enabled(&self) -> bool {
        self.sell_spread().is_some()
            && (self.sell_order_size_collateral.is_some() || self.sell_ladder_enabled())
    }
    /// True when bid ladder fields are present. The max-order field is optional.
    pub fn buy_ladder_enabled(&self) -> bool {
        self.buy_total_liquidity_debt.is_some() && self.buy_min_slice_debt.is_some()
    }
    /// True when ask ladder fields are present. The max-order field is optional.
    pub fn sell_ladder_enabled(&self) -> bool {
        self.sell_total_liquidity_collateral.is_some() && self.sell_min_slice_debt.is_some()
    }
    /// True when this pool has the blue-leg close parameters wired.
    ///
    /// Presence only, on purpose: `main.rs` gates on this and then warns when
    /// `build_closer_pool` rejects the values, which is how an operator finds
    /// out their closer config is broken. Use [`Self::closer_runnable`] when
    /// the answer has to mean "this leg will actually trade".
    pub fn closer_enabled(&self) -> bool {
        self.closer_pool.is_some()
            && self.floor_ray.is_some()
            && self.buffer_ray.is_some()
            && self.window_secs.is_some()
    }
    /// True when the closer is wired *and* every value parses — i.e. `main.rs`'s
    /// `build_closer_pool` would succeed. An unparseable `floor_ray` fails on
    /// every tick, which is the same dead leg as no closer at all, so anything
    /// deciding whether the bot has real work to do must ask this instead.
    pub fn closer_runnable(&self) -> bool {
        // Nonzero, same as the tokens: `close_pool_once` asks the subgraph for
        // positions in this pool, and the zero address matches none of them —
        // forever. That is a closer leg that never trades behind a Start guard
        // that says it will.
        let address = |s: &String| {
            s.parse::<alloy_primitives::Address>()
                .is_ok_and(|a| !a.is_zero())
        };
        let ray = |s: &String| s.parse::<U256>().is_ok();
        self.closer_enabled()
            && self.tokens_parse()
            && self.closer_pool.as_ref().is_some_and(address)
            && self.floor_ray.as_ref().is_some_and(ray)
            && self.buffer_ray.as_ref().is_some_and(ray)
    }
    /// True when both token addresses are usable. `main.rs` resolves `debt` and
    /// `collateral` at the top of every pool tick and `continue`s past the
    /// whole pool if either fails, so a pool that doesn't clear this bar runs
    /// no leg at all — not the ladder, not the taker, not the closer.
    ///
    /// The zero address parses but is not a token: every `balanceOf` and
    /// `allowance` against it reverts or reads zero, so the pool funds nothing
    /// and `levels_for` publishes no level. That is the same dead pool as an
    /// unparseable address, and a half-filled template is exactly how it
    /// happens — so treat it the same rather than let a Start guard call it
    /// live.
    pub fn tokens_parse(&self) -> bool {
        let usable = |s: &str| {
            s.parse::<alloy_primitives::Address>()
                .is_ok_and(|a| !a.is_zero())
        };
        usable(&self.collateral) && usable(&self.debt)
    }
    /// True when the taker leg is on and at least one side has a spread to
    /// price fills with.
    pub fn limit_taker_enabled(&self) -> bool {
        self.limit_taker_enabled.unwrap_or(false)
            && (self.buy_spread().is_some() || self.sell_spread().is_some())
            && self.tokens_parse()
    }
    /// True when the bid side would actually rest something: a spread, and a
    /// size that resolves to a positive amount. [`Self::buy_enabled`] is
    /// presence-only and is what decides approvals and funding checks; this is
    /// the stricter question — "will the ladder post" — for anything gating a
    /// restart on the book being useful.
    pub fn buy_postable(&self) -> bool {
        self.buy_spread().is_some()
            && side_drafts_orders(
                self.buy_total_liquidity_debt.as_deref(),
                self.buy_min_slice_debt.as_deref(),
                self.buy_max_orders,
                self.buy_order_size_debt.as_deref(),
                LadderUnits::SameAsSlice,
            )
    }
    /// True when `rfq::responder::book_from_pool` would succeed for this pool.
    ///
    /// Mirrors that function's four fallible steps: both token addresses, and
    /// both capacity strings. Kept in sync deliberately — `build_runtime`
    /// collects over every pool with `?`, so one pool failing here takes the
    /// whole responder down, not just its own side.
    pub fn rfq_book_buildable(&self) -> bool {
        self.tokens_parse()
            && self.rfq_buy_capacity_debt().is_ok()
            && self.rfq_sell_capacity_collateral().is_ok()
    }
    /// True when at least one RFQ side would actually publish a level.
    ///
    /// A side needs its spread *and* its capacity — `levels_for` destructures
    /// `(spread, capacity)` as a pair per side and skips the side if either is
    /// missing. That pairing is already enforced one layer down:
    /// [`Self::rfq_buy_capacity_debt`] and
    /// [`Self::rfq_sell_capacity_collateral`] both return `Ok(None)` when their
    /// side has no spread, so a spreadless side can never report capacity here.
    /// Pinned by `an_rfq_side_needs_its_spread_and_its_capacity`.
    ///
    /// A zero exact capacity is not a capacity: the responder omits that level
    /// and rejects every request against it, same as a side never configured.
    /// `Wallet` is the live balance, decided at request time.
    pub fn rfq_has_usable_capacity(&self) -> bool {
        let usable = |c: anyhow::Result<Option<RfqCapacity>>| {
            matches!(c, Ok(Some(RfqCapacity::Wallet)))
                || matches!(c, Ok(Some(RfqCapacity::Exact(v))) if !v.is_zero())
        };
        usable(self.rfq_buy_capacity_debt()) || usable(self.rfq_sell_capacity_collateral())
    }
    /// The ask-side counterpart of [`Self::buy_postable`].
    pub fn sell_postable(&self) -> bool {
        self.sell_spread().is_some()
            && side_drafts_orders(
                self.sell_total_liquidity_collateral.as_deref(),
                self.sell_min_slice_debt.as_deref(),
                self.sell_max_orders,
                self.sell_order_size_collateral.as_deref(),
                LadderUnits::ConvertedAtPrice,
            )
    }
    /// The TWAP window when TWAP quoting is on for this pool.
    pub fn twap_window(&self) -> Option<u64> {
        self.twap_window_secs.filter(|w| *w > 0)
    }
    /// The spot-deviation cap for TWAP-centered quotes, with the default.
    pub fn twap_deviation_bps(&self) -> u32 {
        self.twap_max_deviation_bps
            .unwrap_or(DEFAULT_TWAP_MAX_DEVIATION_BPS)
    }
    /// The pool's inventory-lean rollout mode. Live wins over shadow.
    pub fn lean_mode(&self) -> LeanMode {
        if self.lean_enabled.unwrap_or(false) {
            LeanMode::Live
        } else if self.lean_shadow.unwrap_or(false) {
            LeanMode::Shadow
        } else {
            LeanMode::Off
        }
    }
    /// Lean tunables with defaults applied. `None` only when the required
    /// measured floor is missing (validation rejects that for lean pools).
    pub fn lean_params(&self) -> Option<LeanParams> {
        Some(LeanParams {
            base_bps: self.lean_base_bps.unwrap_or(DEFAULT_BASE_BPS),
            wide_bps: self.lean_wide_bps.unwrap_or(DEFAULT_WIDE_BPS),
            floor_bps: self.lean_floor_bps?,
        })
    }

    /// Debt capacity the RFQ responder may commit on the bid side, or `None`
    /// when the side doesn't quote over RFQ (no spread configured).
    ///
    /// `"max"` is [`RfqCapacity::Wallet`]: the responder reads
    /// `min(balance, Permit2 allowance)` minus live book commitments on its
    /// own 1s loop and reserves in-flight quotes against that leftover. An
    /// explicit amount stays a hard cap. Neither path does an RPC on the
    /// quote hot path.
    pub fn rfq_buy_capacity_debt(&self) -> anyhow::Result<Option<RfqCapacity>> {
        if self.buy_spread().is_none() {
            return Ok(None);
        }
        rfq_side_capacity(
            self.buy_total_liquidity_debt.as_deref(),
            self.buy_order_size_debt.as_deref(),
            "buy",
        )
    }

    /// Collateral capacity for the RFQ ask side; see
    /// [`Self::rfq_buy_capacity_debt`].
    pub fn rfq_sell_capacity_collateral(&self) -> anyhow::Result<Option<RfqCapacity>> {
        if self.sell_spread().is_none() {
            return Ok(None);
        }
        rfq_side_capacity(
            self.sell_total_liquidity_collateral.as_deref(),
            self.sell_order_size_collateral.as_deref(),
            "sell",
        )
    }
}

/// How one RFQ side sizes itself. [`RfqCapacity::Exact`] is a configured
/// atomic cap; [`RfqCapacity::Wallet`] tracks the live funded balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RfqCapacity {
    Exact(U256),
    Wallet,
}

/// Is a side's ladder total denominated in the same unit as its minimum slice?
///
/// The bid side funds in debt and slices in debt, so `balanced_ladder` sees them
/// directly. The ask side funds in *collateral* and slices in debt:
/// `maker::ask_ladder_sizes` converts the total at the live price and both token
/// decimals before laddering. Comparing those two raw numbers is a category
/// error — 1000 units of a low-priced collateral is numerically over a 1-unit
/// debt slice while being worth far less than it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LadderUnits {
    /// Total and slice share a unit: ask the builder directly.
    SameAsSlice,
    /// Total is converted at the live price first, so its size against the slice
    /// is a runtime question config cannot answer.
    ConvertedAtPrice,
}

/// True when a side would actually draft at least one order.
///
/// For a ladder this asks [`crate::book::ladder::balanced_ladder`] itself rather than
/// re-deriving its preconditions — it returns nothing when `total < min_slice`,
/// when `min_slice` is 0, and when `max_orders` is 0, and re-implementing that
/// here is exactly how a guard drifts from the builder.
///
/// Two cases are decided at tick time, not in config, and this can only rule out
/// what is dead whatever that tick brings: `"max"`, which the live wallet sizes,
/// and an ask total, whose comparison against the slice needs the live price.
/// For both, that leaves a positive total, a positive slice, and a positive
/// order budget — the conditions no price or balance can rescue.
fn side_drafts_orders(
    total: Option<&str>,
    min_slice: Option<&str>,
    max_orders: Option<u32>,
    order_size: Option<&str>,
    units: LadderUnits,
) -> bool {
    let orders = max_orders.unwrap_or(DEFAULT_MAX_LADDER_ORDERS) as usize;
    if let Some(raw) = total {
        let Ok(amount) = parse_liquidity_amount(raw, "total liquidity") else {
            return false;
        };
        let Some(min) = min_slice.and_then(|s| s.trim().parse::<u128>().ok()) else {
            return false;
        };
        let plausible = |t: U256| !t.is_zero() && min > 0 && orders > 0;
        return match amount {
            LiquidityAmount::Max => min > 0 && orders > 0,
            LiquidityAmount::Exact(v) => match units {
                LadderUnits::SameAsSlice => u128::try_from(v).is_ok_and(|t| {
                    !crate::book::ladder::balanced_ladder(t, min, orders).is_empty()
                }),
                // The conversion is `u128`-bounded too (`u256_to_u128` on the
                // debt equivalent), but the collateral total itself is only
                // read as `u128` after conversion, so bound the input the same
                // way the funded balance is.
                LadderUnits::ConvertedAtPrice => u128::try_from(v).is_ok() && plausible(v),
            },
        };
    }
    // No ladder: a flat per-order size, which posts as long as it is positive
    // *and* fits the quote path's `u128`. `maker.rs` runs the same value through
    // `parse_input_liquidity`, which drops the side on overflow — so accepting
    // anything that merely parses as `U256` here would call a side postable that
    // draws no orders, the exact drift this predicate exists to prevent. The
    // ladder branch above already bounds the same way.
    order_size.is_some_and(|raw| raw.trim().parse::<u128>().is_ok_and(|v| v > 0))
}

/// One RFQ side's capacity policy: the ladder total (`max` → live wallet,
/// otherwise a hard cap), else the flat order size, else the side is off.
fn rfq_side_capacity(
    total: Option<&str>,
    order_size: Option<&str>,
    side: &str,
) -> anyhow::Result<Option<RfqCapacity>> {
    if let Some(raw) = total {
        return match parse_liquidity_amount(raw, &format!("{side} total liquidity"))? {
            LiquidityAmount::Exact(v) => Ok(Some(RfqCapacity::Exact(v))),
            LiquidityAmount::Max => Ok(Some(RfqCapacity::Wallet)),
        };
    }
    match order_size {
        Some(raw) => {
            let v = raw
                .trim()
                .parse::<U256>()
                .with_context(|| format!("invalid {side} order size for an rfq pool"))?;
            Ok(Some(RfqCapacity::Exact(v)))
        }
        None => Ok(None),
    }
}

impl Config {
    /// The legs that broadcast transactions from the operator wallet, named for
    /// an error message. Empty means this config only ever signs orders.
    ///
    /// The ladder is deliberately absent: `book_enabled` rests signed Permit2
    /// orders through `sign_submission`, which costs no nonce. One definition,
    /// because the panel's `sends_transactions` asks the same question and the
    /// two silently disagreeing is how a third broadcasting leg would slip past
    /// the typed-only signer check.
    pub fn on_chain_legs(&self) -> Vec<&'static str> {
        [
            self.pools
                .iter()
                .any(|p| p.limit_taker_enabled())
                .then_some("pools[].limit_taker"),
            self.pools
                .iter()
                .any(|p| p.closer_enabled())
                .then_some("pools[].closer"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Whether an issuer spread must be even (buy = sell) to apply: while the
    /// inventory curve runs, in Preview or Live, as the corridor book carries
    /// it ([`crate::rfq`]'s `book_curve`). The curve prices one mid with one
    /// spread, as it takes only an even configured one.
    pub fn issuer_spread_even_only(&self) -> bool {
        self.modules_enabled && self.modules.runs(crate::modules::Module::Curve)
    }

    /// Whether the inventory curve prices live quotes: modules on and the
    /// curve in Live. Preview only computes it.
    pub fn curve_live(&self) -> bool {
        self.modules_enabled && self.modules.is_live(crate::modules::Module::Curve)
    }

    /// Whether profit unwind quotes with its lift: modules on and profit
    /// unwind in Live ([`crate::modules::ModulesConfig::mode_of`] reads its
    /// older `live` switch too). Otherwise it previews (or doesn't run).
    /// Independent of the inventory curve.
    pub fn profit_unwind_live(&self) -> bool {
        self.modules_enabled && self.modules.is_live(crate::modules::Module::ProfitUnwind)
    }

    /// The price every reader of this bot's feed quotes around: the tick
    /// loop, RFQ and NAV co-signing share one jump guard per feed URL, so
    /// they must all read the same series. A Live inventory curve reads the
    /// centre before the admin's manual adjustments, so the hand-set lean
    /// moves none of its quotes, the flat fallbacks included. Preview keeps
    /// the served price, which is what it answers at.
    pub fn price_basis(&self) -> crate::pricing::feed::PriceBasis {
        if self.curve_live() {
            crate::pricing::feed::PriceBasis::Unadjusted
        } else {
            crate::pricing::feed::PriceBasis::Served
        }
    }

    /// Whether the liquidity schedule will send its own floor and recall
    /// transactions: the schedule in Live, with modules on. Preview only reads.
    pub fn liquidity_schedule_sends(&self) -> bool {
        self.modules_enabled && self.modules.is_live(crate::modules::Module::Liquidity)
    }

    /// Whether this config broadcasts transactions from the operator wallet at
    /// all: an on-chain leg, or a live liquidity schedule. The panel's
    /// `sends_transactions` reads this, so its one-process-per-key guards and
    /// the signer checks here count the same senders.
    pub fn sends_transactions(&self) -> bool {
        !self.on_chain_legs().is_empty() || self.liquidity_schedule_sends()
    }

    /// Why `modules_enabled = true` would be refused on this config, in the
    /// order `validate` reports them. Empty when modules can be turned on. The
    /// panel shows these before the operator tries, so they read as fixes.
    pub fn modules_blockers(&self) -> Vec<String> {
        [
            self.modules_corridor_blocker(),
            (!self.rfq.as_ref().is_some_and(|r| r.enabled)).then(|| {
                "modules answer Swap quotes over RFQ, which is off for this bot. \
                 Connect to Textile under Textile connection first \
                 (that sets enabled = true under [rfq] in stitch.toml)"
                    .to_string()
            }),
            (self.book_enabled || !self.on_chain_legs().is_empty()).then(|| {
                "modules require RFQ-only operation; disable the ladder, limit taker and closer"
                    .to_string()
            }),
            (!self
                .pools
                .iter()
                .all(|p| p.lean_mode() == LeanMode::Off && p.twap_window_secs.is_none()))
            .then(|| "modules cannot be combined with legacy lean or TWAP settings".to_string()),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Modules hold one corridor's inventory, so they need exactly one
    /// `[[pools]]` entry. With several, the message names each pair so the
    /// operator knows what to remove; a bare count reads as "one corridor" to
    /// someone who thinks of the bot as quoting one market.
    fn modules_corridor_blocker(&self) -> Option<String> {
        match self.pools.len() {
            1 => None,
            0 => Some(
                "modules need a corridor to run on, and this bot has none. \
                 Add one first"
                    .to_string(),
            ),
            n => Some(format!(
                "modules run on one corridor, and this bot has {n}: {}. \
                 Remove all but one under Corridors, or move the others to a bot of their own \
                 (each corridor is a [[pools]] entry in stitch.toml)",
                crate::chain::erc8004::pair_labels(self).join(", ")
            )),
        }
    }

    /// Inventory balancing and dynamic spreads decide a vault's spreads in
    /// whole bps ([`crate::modules::Decision`]), the way they always have, and
    /// while either runs Live that decision is what quotes go out at. A
    /// fractional spread would then quote rounded up to the next whole bp
    /// ([`crate::modules::base_spreads`]), not as written, so the combination
    /// is refused and the operator picks: whole bps, or both in Preview or
    /// Off. In Preview the recorded decision starts from the rounded-up spread
    /// and quotes go out as written. On a wallet bot neither runs
    /// ([`crate::modules::config::ModulesConfig::runnable`]).
    fn validate_whole_bps_policy(&self) -> anyhow::Result<()> {
        use crate::modules::Module;
        let m = &self.modules;
        if self.vault.is_none() || !(m.is_live(Module::Inventory) || m.is_live(Module::Spreads)) {
            return Ok(());
        }
        let Some(pool) = self.pools.first() else {
            return Ok(());
        };
        let fractional = [
            ("buy_offset_bps", pool.buy_spread()),
            ("sell_offset_bps", pool.sell_spread()),
        ]
        .into_iter()
        .find_map(|(field, spread)| is_fractional_bps(spread).then_some(field));
        match fractional {
            Some(field) => anyhow::bail!(
                "pools[0].{field} has a fraction of a bp, but inventory balancing and dynamic \
                 spreads price a vault's quotes in whole bps while Live. Use a whole number, or \
                 put both in Preview or Off"
            ),
            None => Ok(()),
        }
    }

    /// What the inventory curve needs, once modules are known to quote one
    /// corridor. On a wallet bot it runs beside profit unwind only; on a
    /// vault beside the others except inventory balancing.
    fn validate_curve(&self) -> anyhow::Result<()> {
        let m = &self.modules;
        // Whether a module runs, not its raw switch: `mode = "off"` turns a
        // module off even with `enabled = true`.
        if !m.runs(crate::modules::Module::Curve) {
            return Ok(());
        }
        let pool = &self.pools[0];
        refuse_off_hours_with(pool, "the inventory curve")?;
        // One curve serves both directions and sizes its endpoints in bps off
        // the all-in cost. Unequal spreads would give the two directions two
        // different curves, which reopens the round trip; an absolute spread
        // has no bps at all.
        let spreads: Vec<Spread> = [pool.buy_spread(), pool.sell_spread()]
            .into_iter()
            .flatten()
            .collect();
        anyhow::ensure!(
            !spreads.is_empty(),
            "the inventory curve needs at least one quoting side (a buy or sell spread)"
        );
        anyhow::ensure!(
            spreads.iter().all(|sp| matches!(sp, Spread::Bps(_))),
            "the inventory curve sizes its endpoints in bps, so it needs bps spreads, not \
             absolute offsets"
        );
        anyhow::ensure!(
            spreads.windows(2).all(|w| w[0] == w[1]),
            "one inventory curve serves both directions, so the buy and sell spreads must be \
             equal"
        );
        // The ends are not mirror images (the reference half-range sits on
        // the full-of-collateral end), so the curve assumes collateral is the
        // soft currency and debt the dollar. A generated reverse pool (USDT
        // collateral) reads its feed with invert=1; on it the share would be
        // the dollar share and the curve would lean on the wrong leg.
        let feed = pool.feed_url.as_deref().unwrap_or(&self.feed.url);
        anyhow::ensure!(
            !feed_inverts(feed),
            "the inventory curve assumes the collateral is the soft currency and the debt the \
             dollar, but this pool's feed has invert=1 (a reversed pool), where it would lean \
             on the wrong leg"
        );
        // Both lean quotes on what the vault holds: run together they would
        // stack two inventory leans, and the inventory module's per-side
        // skew would hand the curve's two directions different spreads.
        // Dynamic spreads can stay: they add the same buffer to both sides
        // (weighting it by inventory needs inventory balancing), so the curve
        // only sees a wider all-in.
        anyhow::ensure!(
            self.vault.is_none() || !m.runs(crate::modules::Module::Inventory),
            "inventory balancing and the inventory curve both lean quotes on what the vault \
             holds; turn one of them off"
        );
        Ok(())
    }

    /// Why pool `idx` can't take an absolute spread, in operator words, or
    /// `None` when it can. The panel greys its unit toggle out with this. Most
    /// of these are load errors with an absolute side ([`Self::validate`]);
    /// a reversed pool loads fine, but there the offset is in dollars per
    /// local unit, which nobody means when they type "1".
    pub fn absolute_spread_refusal(&self, idx: usize) -> Option<String> {
        use crate::modules::Module;
        let pool = self.pools.get(idx)?;
        let modules = |module| idx == 0 && self.modules_enabled && self.modules.runs(module);
        let reason = if pool.feed_sides {
            "This pool quotes the feed's own bid and ask, so it has no spread to set."
        } else if feed_inverts(pool.feed_url.as_deref().unwrap_or(&self.feed.url)) {
            "This is a reversed pool: an absolute offset here is in dollars per local unit, \
             not local currency per dollar. Use bps."
        } else if pool.issuer_spread_bounds().is_some() {
            "This pool takes the issuer's spread, which is set in bps."
        } else if modules(Module::Curve) {
            "The inventory curve sizes its ends in bps, so it needs bps spreads."
        } else if modules(Module::ProfitUnwind) {
            "Profit unwind sizes its round-trip limit off a bps spread."
        } else {
            return None;
        };
        Some(reason.to_string())
    }

    /// What floors pool `idx`'s spreads in place of `min_spread_bps`, or
    /// `None` when `min_spread_bps` is the floor. The pool floor holds where a
    /// side prices through `bid_price`/`ask_price`; live lean and inventory
    /// balancing narrow a spread on purpose after that, each down to a floor
    /// of its own, so a pool floor there would show and not hold.
    pub fn spread_floor_owner(&self, idx: usize) -> Option<SpreadFloorOwner> {
        let pool = self.pools.get(idx)?;
        if pool.lean_mode() == LeanMode::Live {
            Some(SpreadFloorOwner::Lean)
        } else if idx == 0
            && self.modules_enabled
            // Live, not merely running: in Preview inventory balancing only
            // records its decision and quotes go out at the base spreads
            // (`ModulesConfig::live_quotes`), so the pool floor is the one
            // that holds. Switching it to Live re-validates the config and
            // refuses a pool floor then.
            && self.modules.is_live(crate::modules::Module::Inventory)
        {
            Some(SpreadFloorOwner::Inventory)
        } else {
            None
        }
    }

    /// What profit unwind needs, once modules are known to quote one
    /// corridor. It lifts both sides by the same bps, and its advisory
    /// round-trip limit is a multiple of the spread
    /// ([`crate::pricing::unwind::lift_limit_ngn`]), so the spreads must be
    /// bps; and it tracks what the collateral cost in the debt, so the
    /// collateral must be the soft currency.
    fn validate_profit_unwind(&self) -> anyhow::Result<()> {
        if !self.modules.runs(crate::modules::Module::ProfitUnwind) {
            return Ok(());
        }
        let pool = &self.pools[0];
        refuse_off_hours_with(pool, "profit unwind")?;
        let spreads: Vec<Spread> = [pool.buy_spread(), pool.sell_spread()]
            .into_iter()
            .flatten()
            .collect();
        anyhow::ensure!(
            !spreads.is_empty(),
            "profit unwind needs at least one quoting side (a buy or sell spread)"
        );
        anyhow::ensure!(
            spreads.iter().all(|sp| matches!(sp, Spread::Bps(_))),
            "profit unwind moves both sides by the same bps and sizes its round-trip limit off \
             the spread, so it needs bps spreads, not absolute offsets"
        );
        let feed = pool.feed_url.as_deref().unwrap_or(&self.feed.url);
        anyhow::ensure!(
            !feed_inverts(feed),
            "profit unwind assumes the collateral is the soft currency and the debt the dollar, \
             but this pool's feed has invert=1 (a reversed pool), where it would track the \
             wrong leg's cost"
        );
        // Its round-trip limit counts on no return leg paying less than the
        // configured spread. Inventory balancing skews the sides below it as
        // the vault's share moves, so between a taker's legs; dynamic spreads
        // only add to it, so they can stay.
        anyhow::ensure!(
            self.vault.is_none() || !self.modules.runs(crate::modules::Module::Inventory),
            "inventory balancing narrows a side below the configured spread, which profit \
             unwind's round-trip limit counts on; turn one of them off"
        );
        Ok(())
    }

    /// What this config has switched on that modules can't run beside, as the
    /// panel names it: the settings [`crate::setup::turn_off_module_conflicts`]
    /// turns off when modules are turned on. Read from the keys themselves, so a
    /// flag set without the values that would make the leg run still counts:
    /// it's still in the file, and it's still what gets removed.
    pub fn module_conflicts(&self) -> Vec<&'static str> {
        let any = |on: fn(&PoolConfig) -> bool| self.pools.iter().any(on);
        [
            self.book_enabled.then_some("the public ladder"),
            any(|p| p.limit_taker_enabled == Some(true)).then_some("the taker leg"),
            any(|p| p.closer_pool.is_some()).then_some("the closer"),
            any(|p| p.lean_mode() != LeanMode::Off).then_some("lean"),
            any(|p| p.twap_window_secs.is_some() || p.twap_max_deviation_bps.is_some())
                .then_some("TWAP"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub fn from_toml(s: &str) -> anyhow::Result<Self> {
        let cfg = toml::from_str::<Self>(s)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// The gas ceilings every wallet this config builds signs under: the
    /// chain's built-in ones, with any `[gas]` keys applied.
    /// `rpc_url` and its fallbacks, for every client that talks to the chain.
    pub fn rpc_endpoints(&self) -> crate::chain::rpc::RpcEndpoints {
        crate::chain::rpc::RpcEndpoints::with_fallbacks(
            self.rpc_url.clone(),
            self.rpc_fallback_urls.iter().cloned(),
            self.chain_id,
        )
    }

    pub fn gas_caps(&self) -> crate::chain::gas_caps::GasCaps {
        let gas = self.gas.clone().unwrap_or_default();
        crate::chain::gas_caps::GasCaps::for_chain(self.chain_id)
            .with_overrides(gas.max_fee_per_gas_gwei, gas.max_tx_fee)
    }

    /// What every quoting path holds back for gas on this chain: the built-in
    /// reserve, with `[gas].native_reserve` applied.
    pub fn gas_reserve(&self) -> crate::chain::gas_reserve::GasReserve {
        let native_reserve = self.gas.as_ref().and_then(|g| g.native_reserve);
        crate::chain::gas_reserve::GasReserve::for_chain(self.chain_id)
            .with_override(native_reserve)
    }

    /// True when the RFQ responder should run: the master switch is on and
    /// there is at least one pool to quote. The public ladder is a separate
    /// switch ([`Self::book_enabled`]).
    pub fn rfq_active(&self) -> bool {
        self.rfq.as_ref().is_some_and(|r| r.enabled) && !self.pools.is_empty()
    }

    /// True when the responder could actually answer something: active, and at
    /// least one pool whose tokens parse and whose buy or sell side resolves to
    /// a capacity. [`Self::rfq_active`] only asks whether the responder spawns —
    /// it will happily spawn on pools with no spread or no size, publish no
    /// usable levels, and reject every request. Anything deciding "does this bot
    /// have work to do" needs this instead.
    pub fn rfq_quotable(&self) -> bool {
        // Three conditions. The pool one is easy to miss: `build_runtime`
        // collects `book_from_pool` over *every* pool into one `Result`, so a
        // single unbuildable pool aborts the whole responder even when it has
        // no RFQ sides of its own. One good pool is not enough.
        //
        // The validation contract has to be real too — the venue rejects a
        // reply signed against the zero address as `unbound_order`, so a bot
        // with one connects, publishes levels, and never lands a quote.
        // `validate` refuses that config at load; this keeps the predicate
        // honest for one that never went through it.
        self.rfq_active()
            && self.rfq.as_ref().is_some_and(|r| {
                r.validation_contract
                    .parse::<alloy_primitives::Address>()
                    .is_ok_and(|a| !a.is_zero())
            })
            && self.pools.iter().all(|p| p.rfq_book_buildable())
            && self.pools.iter().any(|p| p.rfq_has_usable_capacity())
    }

    /// True when a leg other than the ladder and the RFQ responder has work to
    /// do. `main.rs` runs the taker and closer legs off the same feed tick but
    /// independently of both [`Self::book_enabled`] and [`Self::rfq_active`],
    /// so a bot with either one configured still trades with RFQ off.
    ///
    /// The closer needs more than its pool fields being present: `main.rs`
    /// builds the discoverer only from `subgraph_url` and puts the whole closer
    /// path behind it, and then `build_closer_pool` still has to parse the
    /// values. Either one missing is a leg that never trades. Mirror both here —
    /// this predicate decides whether Start is allowed, and claiming a dead leg
    /// is how a bot ends up "running" and silently idle.
    ///
    /// "Present" has to mean *usable*, not just non-blank. `Discoverer::new`
    /// validates nothing, so a value like `not-a-url` builds a discoverer whose
    /// every `open_positions` call fails at send time — a closer that never
    /// trades behind a panel that says running. `validate` rejects such a URL at
    /// load, and this keeps the predicate honest for configs that never got
    /// there.
    pub fn has_independent_leg(&self) -> bool {
        let closer_reachable = self
            .subgraph_url
            .as_deref()
            .is_some_and(subgraph_url_usable);
        self.pools
            .iter()
            .any(|p| p.limit_taker_enabled() || (closer_reachable && p.closer_runnable()))
    }

    /// Settings RFQ card is always visible. Tokens on disk are ignored.
    pub fn rfq_panel_unlocked(&self) -> bool {
        true
    }

    /// RFQ-as-default is always on. New bots are RFQ-only; leftover book
    /// bots see the migrate nudge. Tokens on disk are ignored.
    pub fn rfq_default_unlocked(&self) -> bool {
        true
    }

    fn validate(&self) -> anyhow::Result<()> {
        if let Some(perps) = &self.perps {
            perps.validate()?;
            if perps.enabled {
                anyhow::ensure!(
                    self.chain_id == 42220 && self.rfq_active(),
                    "FX hedging currently requires a connected Celo Stitch"
                );
            }
        }
        assert_feed_url(&self.feed.url, "[feed].url")?;
        assert_rpc_fallbacks(&self.rpc_url, &self.rpc_fallback_urls, |idx| {
            format!("rpc_fallback_urls[{idx}]")
        })?;
        if let Some(gas) = &self.gas {
            assert_gas_ceiling(gas.max_fee_per_gas_gwei, "[gas].max_fee_per_gas_gwei")?;
            assert_gas_ceiling(gas.max_tx_fee, "[gas].max_tx_fee")?;
            assert_gas_reserve(gas.native_reserve, "[gas].native_reserve")?;
        }
        // `Discoverer::new` takes this string as-is and validates nothing, so a
        // typo'd endpoint only surfaces as a failed send on every closer tick —
        // a leg that silently never trades. Catch it at load instead.
        if let Some(url) = self.subgraph_url.as_deref() {
            if !url.trim().is_empty() {
                assert_subgraph_url(url, "subgraph_url")?;
            }
        }
        for (idx, pool) in self.pools.iter().enumerate() {
            if let Some(url) = &pool.feed_url {
                assert_feed_url(url, &format!("pools[{idx}].feed_url"))?;
            }
            if let Some(extra) = pool.clamped_extra_bps {
                let max = crate::pricing::clamped::MAX_EXTRA_BPS;
                anyhow::ensure!(
                    extra <= max,
                    "pools[{idx}].clamped_extra_bps must be at most {max}, got {extra}"
                );
            }
            if let Some(off_hours) = &pool.off_hours {
                let field = format!("pools[{idx}].off_hours");
                off_hours.validate(&field)?;
                pool.validate_off_hours_cap(off_hours, &field)?;
                anyhow::ensure!(
                    pool.ttl_secs <= OFF_HOURS_MAX_TTL_SECS,
                    "pools[{idx}].ttl_secs ({}) must be at most {OFF_HOURS_MAX_TTL_SECS} with an \
                     off_hours block: a signed order stays fillable until its deadline, so the \
                     TTL is how long an order can outlive the session it was priced for",
                    pool.ttl_secs
                );
            }
            anyhow::ensure!(
                pool.ttl_secs > LIVE_ORDER_DEADLINE_MARGIN_SECS,
                "pools[{idx}].ttl_secs ({}) must be greater than the live-order deadline \
                 margin ({LIVE_ORDER_DEADLINE_MARGIN_SECS}s) — the indexer and stitch's own \
                 slot reuse only serve orders whose deadline is later than chain time plus \
                 that margin, so a shorter TTL posts orders that never appear as fillable depth",
                pool.ttl_secs
            );
            if let Some(min_slice) = pool.buy_min_slice_debt.as_deref() {
                parse_min_slice_debt(min_slice, &format!("pools[{idx}].buy_min_slice_debt"))?;
            }
            if let Some(min_slice) = pool.sell_min_slice_debt.as_deref() {
                parse_min_slice_debt(min_slice, &format!("pools[{idx}].sell_min_slice_debt"))?;
            }
            if let Some(max_orders) = pool.buy_max_orders {
                anyhow::ensure!(
                    max_orders <= MAX_SUPPORTED_LADDER_ORDERS,
                    "pools[{idx}].buy_max_orders {max_orders} exceeds supported limit {MAX_SUPPORTED_LADDER_ORDERS}"
                );
            }
            if let Some(max_orders) = pool.sell_max_orders {
                anyhow::ensure!(
                    max_orders <= MAX_SUPPORTED_LADDER_ORDERS,
                    "pools[{idx}].sell_max_orders {max_orders} exceeds supported limit {MAX_SUPPORTED_LADDER_ORDERS}"
                );
            }
            // The absolute spread's other representation. A NaN or negative
            // offset passes `spread_from` and then prices to NaN or the wrong
            // side, which `is_price_usable` drops — configured, never quotable.
            for (field, value) in [
                ("buy_offset_abs", pool.buy_offset_abs),
                ("sell_offset_abs", pool.sell_offset_abs),
            ] {
                if let Some(value) = value {
                    anyhow::ensure!(
                        value.is_finite() && value >= 0.0,
                        "pools[{idx}].{field} must be a finite, non-negative number, got {value}"
                    );
                }
            }
            if let Some(min) = pool.min_spread_bps {
                if let Some(owner) = self.spread_floor_owner(idx) {
                    anyhow::bail!(
                        "pools[{idx}].min_spread_bps can't hold here: {}",
                        owner.refusal()
                    );
                }
                let absolute = [pool.buy_spread(), pool.sell_spread()]
                    .into_iter()
                    .flatten()
                    .any(|sp| matches!(sp, Spread::AbsMin { .. }));
                anyhow::ensure!(
                    absolute,
                    "pools[{idx}].min_spread_bps floors an absolute spread, and neither side \
                     uses one (buy_offset_abs / sell_offset_abs). Remove it"
                );
                anyhow::ensure!(
                    min > 0 && min < 10_000,
                    "pools[{idx}].min_spread_bps {min} must be between 1 and 9999; at 10000 \
                     the bid floor is zero"
                );
            }
            // Zero batch limits are configured-but-inert: `.take(0)` yields an
            // empty batch every tick, so the leg reads as on and never acts.
            // Reject at load rather than teaching each predicate about them —
            // the bot binary has the same problem and no Start guard.
            for (field, value) in [
                ("limit_taker_max_orders", pool.limit_taker_max_orders),
                ("max_positions_per_fill", pool.max_positions_per_fill),
                ("discover_first", pool.discover_first),
            ] {
                if let Some(value) = value {
                    anyhow::ensure!(
                        value > 0,
                        "pools[{idx}].{field} must be positive; 0 makes every batch empty. \
                         Omit it for the default."
                    );
                }
            }
            // In-window the closer ramps floor→buffer via `buffer_ray -
            // floor_ray`, an unsigned subtraction. A floor above the buffer
            // underflows on the first position still inside its window, so
            // this is a crash, not a mispriced fill.
            if let (Some(floor), Some(buffer)) = (&pool.floor_ray, &pool.buffer_ray) {
                if let (Ok(floor), Ok(buffer)) =
                    (floor.trim().parse::<U256>(), buffer.trim().parse::<U256>())
                {
                    anyhow::ensure!(
                        floor <= buffer,
                        "pools[{idx}].floor_ray ({floor}) must not exceed buffer_ray ({buffer}); \
                         the closer fee ramps from the floor up to the buffer"
                    );
                }
            }
            // `fee_and_principal` divides by the closer window, so zero is a
            // panic on the first discovered position — not a misconfiguration
            // that merely quotes nothing. Same bar as `twap_window_secs` below.
            if let Some(window) = pool.window_secs {
                anyhow::ensure!(
                    window > 0,
                    "pools[{idx}].window_secs must be positive; the closer divides by it"
                );
            }
            validate_offset_bps(pool, idx)?;
            if let Some(window) = pool.twap_window_secs {
                anyhow::ensure!(
                    window > 0,
                    "pools[{idx}].twap_window_secs must be positive; omit it to quote off the \
                     instantaneous feed"
                );
            }
            if let Some(dev) = pool.twap_max_deviation_bps {
                anyhow::ensure!(
                    pool.twap_window_secs.is_some(),
                    "pools[{idx}].twap_max_deviation_bps only applies with twap_window_secs set"
                );
                anyhow::ensure!(
                    dev > 0,
                    "pools[{idx}].twap_max_deviation_bps must be positive — 0 would pin every \
                     quote to the instantaneous feed and disable the TWAP center entirely"
                );
                anyhow::ensure!(
                    dev < MAX_TWAP_MAX_DEVIATION_BPS,
                    "pools[{idx}].twap_max_deviation_bps ({dev}) must be < {MAX_TWAP_MAX_DEVIATION_BPS} \
                     — at 10000 bps the ask floor collapses to ≤ 0 and the spot-deviation guard \
                     silently disables itself"
                );
            }
            if pool.lean_mode() != LeanMode::Off {
                let floor = pool.lean_floor_bps.ok_or_else(|| {
                    anyhow::anyhow!(
                        "pools[{idx}]: lean quoting needs lean_floor_bps — the measured p95 \
                         error of the price feed vs live Pyth, in bps (measure it, don't assume)"
                    )
                })?;
                anyhow::ensure!(
                    floor.is_finite() && floor > 0.0,
                    "pools[{idx}].lean_floor_bps must be a positive number of bps"
                );
                if let Some(base) = pool.lean_base_bps {
                    anyhow::ensure!(
                        base.is_finite() && base > 0.0,
                        "pools[{idx}].lean_base_bps must be a positive number of bps"
                    );
                }
                if let Some(wide) = pool.lean_wide_bps {
                    anyhow::ensure!(
                        wide.is_finite() && wide >= 0.0,
                        "pools[{idx}].lean_wide_bps must be zero or a positive number of bps"
                    );
                }
            }
        }
        if self.modules_enabled {
            self.modules.validate()?;
            if let Some(blocker) = self.modules_blockers().first() {
                anyhow::bail!("{blocker}");
            }
            self.validate_curve()?;
            self.validate_profit_unwind()?;
            self.validate_whole_bps_policy()?;
            // The schedule sends its own transactions in Live mode; Preview
            // only reads, so any signer can preview it.
            if let Some(why) = self
                .signer
                .as_ref()
                .and_then(|s| s.raw_signing_unavailable())
                .filter(|_| self.liquidity_schedule_sends())
            {
                anyhow::bail!(
                    "this bot {why}, so the liquidity schedule cannot send its floor and \
                     recall transactions in Live mode. Use Preview, or a signer that can \
                     sign transactions."
                );
            }
        }
        if let Some(signer) = &self.signer {
            match signer {
                crate::signer::SignerConfig::Turnkey(c) => {
                    crate::signer::validate_signer_api_base_url("turnkey", &c.api_base_url)?;
                }
                crate::signer::SignerConfig::Mpcvault(c) => {
                    crate::signer::validate_signer_api_base_url("mpcvault", &c.api_base_url)?;
                }
                crate::signer::SignerConfig::Fireblocks(c) => {
                    crate::signer::validate_signer_api_base_url("fireblocks", &c.api_base_url)?;
                }
                crate::signer::SignerConfig::Gcpkms(c) => {
                    crate::signer::validate_signer_api_base_url("gcpkms", &c.api_base_url)?;
                    crate::signer::gcpkms::validate_key_version(&c.key_version)?;
                    crate::signer::parse_address(&c.operator_address)?;
                }
                crate::signer::SignerConfig::Awskms(c) => {
                    if let Some(url) = c.api_base_url.as_deref().filter(|u| !u.trim().is_empty()) {
                        crate::signer::validate_signer_api_base_url("awskms", url)?;
                    }
                    crate::signer::awskms::validate_key_id(&c.key_id)?;
                    crate::signer::parse_address(&c.operator_address)?;
                }
                crate::signer::SignerConfig::Local => {}
            }
            // A backend that can only sign EIP-712 structures covers every
            // quoting signature, but not the EIP-1559 transaction hash — that is
            // not typed data. Catch the combination here, where the message can
            // name the fix, rather than at the first fill hours into a run.
            if let Some(why) = signer.raw_signing_unavailable() {
                let on_chain = self.on_chain_legs();
                anyhow::ensure!(
                    on_chain.is_empty(),
                    "this bot {why}, so it cannot run the on-chain legs this config turns on \
                     ({}). Quoting and the ladder are unaffected — they only sign orders.",
                    on_chain.join(", ")
                );
            }
        }
        if let Some(vault) = &self.vault {
            let address = vault
                .address
                .parse::<alloy_primitives::Address>()
                .context("[vault].address is not a valid address")?;
            anyhow::ensure!(!address.is_zero(), "[vault].address is the zero address");
            if let Some(executor) = &vault.order_executor {
                let executor = executor
                    .parse::<alloy_primitives::Address>()
                    .context("[vault].order_executor is not a valid address")?;
                anyhow::ensure!(
                    !executor.is_zero(),
                    "[vault].order_executor is the zero address"
                );
                anyhow::ensure!(
                    executor != address,
                    "[vault].order_executor is the vault itself"
                );
            }
            anyhow::ensure!(
                !self.book_enabled,
                "[vault] is set — the public ladder must stay off (book_enabled = false)."
            );
        }
        self.price_guard.validate()?;
        self.validate_allowed_takers()?;
        self.validate_desk_feeds()?;
        self.validate_feed_sides()?;
        self.validate_issuer_spread()?;
        self.validate_rfq()?;
        Ok(())
    }

    /// `[rfq].allowed_takers` rules. Checked even while `[rfq]` is disabled:
    /// the list is a restriction the operator wrote down, and the panel's
    /// RFQ switch must not be the thing that turns a bad list live.
    ///
    /// The public ladder can't honour the list. Its orders are resting
    /// Permit2 orders any wallet can fill, so a restricted bot with
    /// `book_enabled = true` would quote everyone anyway.
    fn validate_allowed_takers(&self) -> anyhow::Result<()> {
        let Some(rfq) = &self.rfq else { return Ok(()) };
        if rfq.allowed_takers()?.is_none() {
            return Ok(());
        }
        anyhow::ensure!(
            !self.book_enabled,
            "[rfq].allowed_takers is set, but book_enabled = true rests public orders any \
             wallet can fill. Set book_enabled = false (the default) or remove allowed_takers"
        );
        Ok(())
    }

    /// `[[rfq.desk_feeds]]` rules. Checked even while `[rfq]` is disabled,
    /// like `allowed_takers`.
    ///
    /// - The public ladder (`book_enabled`) can't price by taker: its orders
    ///   rest for any wallet to fill, desk wallets included, at the pool price
    ///   and outside the desk's caps.
    /// - A taker belongs to one desk. Two feeds claiming one wallet would put
    ///   its fills on two accounts.
    /// - One entry per desk: by [`desk_feed_identity`], so two spellings of
    ///   one desk's URL, or the same `otc` key with other parameters, can't
    ///   keep separate in-flight counts against one account.
    /// - With `allowed_takers` set, every desk wallet must be on it, or the
    ///   bot refuses it before the desk is ever read.
    fn validate_desk_feeds(&self) -> anyhow::Result<()> {
        let Some(rfq) = &self.rfq else { return Ok(()) };
        let feeds = rfq.desk_feeds()?;
        if feeds.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(
            !self.book_enabled,
            "[[rfq.desk_feeds]] prices desk wallets apart from everyone else, but \
             book_enabled = true rests public orders any wallet can fill. Set \
             book_enabled = false (the default) or remove the desk feeds"
        );
        let allowed = rfq.allowed_takers()?;
        let mut owner: std::collections::BTreeMap<alloy_primitives::Address, usize> =
            std::collections::BTreeMap::new();
        for (idx, feed) in feeds.iter().enumerate() {
            let desk = desk_feed_identity(&feed.feed_url);
            if let Some(first) = feeds[..idx]
                .iter()
                .position(|f| desk_feed_identity(&f.feed_url) == desk)
            {
                anyhow::bail!(
                    "[[rfq.desk_feeds]][{idx}] reads the same desk as [[rfq.desk_feeds]][{first}] (repeats the feed_url)"
                );
            }
            for taker in &feed.takers {
                if let Some(first) = owner.insert(*taker, idx) {
                    anyhow::bail!(
                        "{taker:#x} is a taker of both [[rfq.desk_feeds]][{first}] and \
                         [[rfq.desk_feeds]][{idx}]; a wallet belongs to one desk"
                    );
                }
                if let Some(list) = &allowed {
                    anyhow::ensure!(
                        list.contains(taker),
                        "[[rfq.desk_feeds]][{idx}] lists {taker:#x}, which is not on \
                         [rfq].allowed_takers, so the bot would never quote it"
                    );
                }
            }
        }
        Ok(())
    }

    /// `feed_sides` pools quote exactly the feed's bid and ask, so nothing
    /// else may move a price on them:
    ///
    /// - the public ladder (`book_enabled`): it prices off pool spreads and
    ///   never reads the feed's sides;
    /// - modules: the spread policy rewrites spreads, and the inventory curve
    ///   and profit unwind move the quote, all bot-wide;
    /// - on the pool, a non-zero spread, TWAP (moves the centre), the lean
    ///   (moves the spreads), and the limit-order taker and closer legs, which
    ///   price off pool spreads around the tick's mid, not the feed's sides.
    fn validate_feed_sides(&self) -> anyhow::Result<()> {
        let sided: Vec<usize> = (0..self.pools.len())
            .filter(|&idx| self.pools[idx].feed_sides)
            .collect();
        let Some(&first) = sided.first() else {
            return Ok(());
        };
        anyhow::ensure!(
            !self.book_enabled,
            "pools[{first}].feed_sides quotes the feed's own bid and ask over RFQ; \
             the public ladder can't. Set book_enabled = false"
        );
        anyhow::ensure!(
            !self.modules_enabled,
            "pools[{first}].feed_sides quotes the feed's own bid and ask; modules \
             would reprice it. Set modules_enabled = false"
        );
        sided
            .into_iter()
            .try_for_each(|idx| feed_sides_pool_conflicts(&self.pools[idx], idx))
    }

    /// `[issuer_spread]` and the pools that take it.
    fn validate_issuer_spread(&self) -> anyhow::Result<()> {
        let takers: Vec<usize> = (0..self.pools.len())
            .filter(|&idx| {
                let pool = &self.pools[idx];
                pool.issuer_spread_min_bps.is_some() || pool.issuer_spread_max_bps.is_some()
            })
            .collect();
        let Some(table) = &self.issuer_spread else {
            return match takers.first() {
                Some(idx) => anyhow::bail!(
                    "pools[{idx}] sets issuer_spread bounds but there's no [issuer_spread] \
                     table saying whose spreads to take"
                ),
                None => Ok(()),
            };
        };
        table.validate()?;
        takers
            .into_iter()
            .try_for_each(|idx| self.validate_issuer_spread_pool(table, idx))
    }

    fn validate_issuer_spread_pool(
        &self,
        table: &IssuerSpreadConfig,
        idx: usize,
    ) -> anyhow::Result<()> {
        let pool = &self.pools[idx];
        let Some(bounds) = pool.issuer_spread_bounds() else {
            anyhow::bail!(
                "pools[{idx}] needs both issuer_spread_min_bps and issuer_spread_max_bps"
            );
        };
        anyhow::ensure!(
            bounds.min_bps <= bounds.max_bps && bounds.max_bps < SPREAD_LIMIT_BPS,
            "pools[{idx}].issuer_spread_max_bps must be at least issuer_spread_min_bps \
             and below {SPREAD_LIMIT_BPS}"
        );
        let switch = table.switch.trim().to_lowercase();
        let url = pool.feed_url.as_deref().unwrap_or(&self.feed.url);
        anyhow::ensure!(
            feed_switch_key(url).as_deref() == Some(switch.as_str()),
            "pools[{idx}] takes the spread of switch {switch}, so its feed URL must carry \
             feedSwitch={switch}"
        );
        anyhow::ensure!(
            !feed_inverts(url),
            "pools[{idx}] reads its feed inverted; the issuer's buy and sell offsets would \
             land on the wrong sides"
        );
        anyhow::ensure!(
            !pool.feed_sides,
            "pools[{idx}].feed_sides quotes the feed's own bid and ask, which would replace \
             the issuer's spread. Remove one of them"
        );
        let in_bps = |side: Option<Spread>| side.is_none_or(|s| matches!(s, Spread::Bps(_)));
        anyhow::ensure!(
            in_bps(pool.buy_spread()) && in_bps(pool.sell_spread()),
            "pools[{idx}] takes an issuer spread in bps: set buy_offset_bps and \
             sell_offset_bps, not the _abs offsets"
        );
        Ok(())
    }

    /// RFQ cross-field rules. All of them are scoped to configs that actually
    /// turn the responder on, so a pre-RFQ config can never trip them.
    fn validate_rfq(&self) -> anyhow::Result<()> {
        let Some(rfq) = &self.rfq else { return Ok(()) };
        if !rfq.enabled {
            return Ok(());
        }
        assert_rfq_stream_url(&rfq.url)?;
        anyhow::ensure!(!rfq.maker_id.trim().is_empty(), "[rfq].maker_id is empty");
        anyhow::ensure!(
            rfq.api_key_env.trim() == RFQ_API_KEY_ENV,
            "[rfq].api_key_env must be {RFQ_API_KEY_ENV:?} (or left out), got {:?}. \
             The maker API key is read from {RFQ_API_KEY_ENV}[_FILE] or rfq-api.key \
             next to stitch.toml; the file can't point it at another variable.",
            rfq.api_key_env.trim()
        );
        let validation_contract = rfq
            .validation_contract
            .parse::<alloy_primitives::Address>()
            .context("[rfq].validation_contract is not a valid address")?;
        // Zero parses but is not the validator. The venue's `validateReply`
        // requires the deployed preferred-filler contract and rejects every
        // reply signed against anything else as `unbound_order`, so a zero here
        // is a responder that connects, publishes levels, and never lands a
        // quote. The commented `[rfq]` block in the shipped templates carries
        // the zero address as a placeholder, so uncommenting it lands exactly
        // here — with a message naming the field instead of silence.
        anyhow::ensure!(
            !validation_contract.is_zero(),
            "[rfq].validation_contract is the zero address — the venue rejects \
             every reply signed against it as `unbound_order`, so the responder \
             would run and never land a quote. Connect writes the real address; \
             don't fill this in by hand"
        );
        for (idx, pool) in self.pools.iter().enumerate() {
            if let Some(slug) = &pool.rfq_corridor {
                anyhow::ensure!(
                    !slug.trim().is_empty(),
                    "pools[{idx}].rfq_corridor is empty"
                );
            }
            // Surface unparseable capacity at load time. `"max"` is valid —
            // it means live wallet, resolved at runtime.
            pool.rfq_buy_capacity_debt()
                .with_context(|| format!("pools[{idx}] RFQ capacity"))?;
            pool.rfq_sell_capacity_collateral()
                .with_context(|| format!("pools[{idx}] RFQ capacity"))?;
        }
        Ok(())
    }
}

/// Historical parser for a fleet `panel.toml` token. Always true now —
/// RFQ-as-default does not depend on a file.
pub fn toml_has_rfq_default_gate(_toml: &str) -> bool {
    true
}

/// Fleet-wide RFQ-default is always on. `{dir}/panel.toml` is ignored.
pub fn rfq_default_flag_in_dir(_dir: &std::path::Path) -> bool {
    true
}

/// Stamp a fresh corridor template as RFQ-only. Always.
pub fn rfq_default_preset_applies(_cfg: Option<&Config>, _bots_dir: &std::path::Path) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../stitch.example.toml");

    #[test]
    fn the_price_guard_is_on_by_default_and_bounded() {
        let cfg = Config::from_toml(EXAMPLE).unwrap();
        assert_eq!(cfg.price_guard, PriceGuardConfig::default());
        assert_eq!(cfg.price_guard.max_loss_bps, 1_500);
        assert_eq!(cfg.price_guard.max_jump_bps, 1_000);
        assert_eq!(cfg.price_guard.settle_secs, 300);

        let with = |body: &str| format!("{EXAMPLE}\n[price_guard]\n{body}\n");
        let tuned = Config::from_toml(&with(
            "max_loss_bps = 500\nmax_jump_bps = 2000\nsettle_secs = 0",
        ))
        .unwrap();
        assert_eq!(tuned.price_guard.max_loss_bps, 500);
        assert_eq!(tuned.price_guard.jump().max_jump_bps, 2_000);
        assert_eq!(tuned.price_guard.jump().settle_secs, 0);
        for (body, needle) in [
            ("max_loss_bps = 0", "max_loss_bps"),
            ("max_loss_bps = 5001", "max_loss_bps"),
            ("max_jump_bps = 0", "max_jump_bps"),
            ("max_jump_bps = 5001", "max_jump_bps"),
            ("settle_secs = 3601", "settle_secs"),
            ("enabled = false", "enabled"),
        ] {
            let err = format!("{:#}", Config::from_toml(&with(body)).unwrap_err());
            assert!(err.contains(needle), "{body}: {err}");
        }
    }

    /// The example with an off-hours block on its first pool.
    fn with_off_hours(block: &str) -> String {
        EXAMPLE.replacen(
            "[[pools]]\n",
            &format!("[[pools]]\noff_hours = {{ {block} }}\n"),
            1,
        )
    }

    #[test]
    fn the_clamp_extra_defaults_and_is_bounded() {
        let plain = Config::from_toml(EXAMPLE).unwrap();
        assert!(plain.pools.iter().all(|p| p.clamped_extra_bps.is_none()));
        assert_eq!(
            plain.pools[0].clamped_extra_bps(),
            crate::pricing::clamped::DEFAULT_EXTRA_BPS
        );
        let set = |raw: &str| {
            Config::from_toml(&EXAMPLE.replacen(
                "[[pools]]\n",
                &format!("[[pools]]\nclamped_extra_bps = {raw}\n"),
                1,
            ))
        };
        assert_eq!(set("25").unwrap().pools[0].clamped_extra_bps(), 25);
        // Zero widens by the feed's gap alone.
        assert_eq!(set("0").unwrap().pools[0].clamped_extra_bps(), 0);
        assert_eq!(set("5000").unwrap().pools[0].clamped_extra_bps(), 5_000);
        let err = set("5001").unwrap_err().to_string();
        assert!(err.contains("pools[0].clamped_extra_bps"), "{err}");
        assert!(set("-1").is_err());
    }

    const OFF_HOURS: &str = "offshore_extra_bps = 40, held_extra_bps = 60, \
        held_extra_bps_per_hour = 10, held_max_extra_bps = 200, held_max_hours = 72, \
        max_notional_debt = \"5000000000\"";

    #[test]
    fn off_hours_is_off_unless_the_block_is_present() {
        let plain = Config::from_toml(EXAMPLE).unwrap();
        assert!(plain.pools.iter().all(|p| p.off_hours.is_none()));
        // Without the block the request URL is the configured one, byte for byte.
        let pool = &plain.pools[0];
        assert_eq!(
            pool.feed_request_url(&plain.feed.url),
            pool.feed_url.as_deref().unwrap_or(&plain.feed.url)
        );

        let on = Config::from_toml(&with_off_hours(OFF_HOURS)).unwrap();
        let block = on.pools[0].off_hours.as_ref().unwrap();
        assert_eq!(block.held_max_hours, 72.0);
        assert_eq!(block.max_notional().unwrap(), 5_000_000_000);
        assert_eq!(
            on.pools[0].feed_request_url(&on.feed.url),
            format!("{}?offHours=1", on.feed.url)
        );
        // The other pools are untouched.
        assert!(on.pools[1..].iter().all(|p| p.off_hours.is_none()));
    }

    #[test]
    fn an_incomplete_or_inconsistent_off_hours_block_is_refused() {
        for (block, needle) in [
            ("offshore_extra_bps = 40", "missing field"),
            (
                &OFF_HOURS.replace("held_max_extra_bps = 200", "held_max_extra_bps = 50") as &str,
                "held_max_extra_bps",
            ),
            (
                &OFF_HOURS.replace("held_max_hours = 72", "held_max_hours = 0"),
                "held_max_hours",
            ),
            (
                &OFF_HOURS.replace("\"5000000000\"", "\"max\""),
                "max_notional_debt",
            ),
            (&format!("{OFF_HOURS}, typo_bps = 1"), "typo_bps"),
            // The example's first pool slices at 10 USDC minimum.
            (
                &OFF_HOURS.replace("\"5000000000\"", "\"9999999\""),
                "buy_min_slice_debt",
            ),
        ] {
            let err = format!(
                "{:#}",
                Config::from_toml(&with_off_hours(block)).unwrap_err()
            );
            assert!(err.contains(needle), "{block}: {err}");
        }
    }

    #[test]
    fn an_off_hours_pool_keeps_its_ttl_short() {
        // The example's first pool uses 120 s.
        assert!(Config::from_toml(&with_off_hours(OFF_HOURS)).is_ok());
        let long = with_off_hours(OFF_HOURS).replacen("ttl_secs = 120", "ttl_secs = 301", 1);
        let err = format!("{:#}", Config::from_toml(&long).unwrap_err());
        assert!(err.contains("ttl_secs (301) must be at most 300"), "{err}");
        // Without the block a long TTL is the operator's call, as before.
        let plain = EXAMPLE.replacen("ttl_secs = 120", "ttl_secs = 301", 1);
        assert!(Config::from_toml(&plain).is_ok());
    }

    #[test]
    fn off_hours_is_refused_beside_the_curve_and_profit_unwind() {
        let block = "off_hours = { offshore_extra_bps = 40, held_extra_bps = 60, \
            held_extra_bps_per_hour = 10, held_max_extra_bps = 200, held_max_hours = 72, \
            max_notional_debt = \"1000000000000000000000000\" }\n";
        let curve = curve_bot(block, false, "");
        let err = format!("{:#}", Config::from_toml(&curve).unwrap_err());
        assert!(err.contains("the inventory curve can't run"), "{err}");
        let unwind = curve_bot(block, false, "[modules.profit_unwind]\nenabled = true\n")
            .replace("[modules.curve]\nenabled = true\n", "");
        let err = format!("{:#}", Config::from_toml(&unwind).unwrap_err());
        assert!(err.contains("profit unwind can't run"), "{err}");
        // The same bots load without the block.
        assert!(Config::from_toml(&curve_bot("", false, "")).is_ok());
    }

    #[test]
    fn parses_the_example_config() {
        let cfg = Config::from_toml(EXAMPLE).expect("example config parses");
        assert_eq!(cfg.chain_id, 8453);
        assert!(!cfg.pools.is_empty());
        let pool = &cfg.pools[0];
        assert_eq!(pool.collateral_decimals, 6);
        // The example runs both sides of the book...
        assert!(pool.buy_enabled());
        assert!(pool.sell_enabled());
        assert!(cfg.feed.staleness_secs > 0);
        // The taker leg is opt-in: the example documents it commented out.
        assert!(!pool.limit_taker_enabled());
    }

    /// The Terraform host ships its own copy of the sample, and nothing used to
    /// check it. It drifted: when `book_enabled` flipped to off by default, that
    /// copy still had no `book_enabled` and no `[rfq]`, so an operator following
    /// the README built a bot with BOTH quoting channels dark. Pin it here so
    /// the next default flip can't quietly do the same thing again.
    ///
    /// Read at runtime rather than `include_str!` on purpose: the path leaves
    /// this crate's directory, and a packaged/vendored build has no `infra/`
    /// beside it. Missing file → skip, so packaging never breaks on this test.
    #[test]
    fn parses_the_terraform_host_example_config() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../infra/terraform/stitch-bots/files/stitch.example.toml");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            eprintln!("skipping: {} is not present", path.display());
            return;
        };
        let cfg = Config::from_toml(&raw)
            .unwrap_or_else(|e| panic!("terraform example config must parse: {e:#}"));

        // The point of the test: this sample must not ship a bot that quotes
        // nothing. The ladder is off, so RFQ is the channel, and the spreads and
        // sizes that feed RFQ have to actually be set on both sides.
        assert!(
            !cfg.book_enabled,
            "the terraform sample must not rest a public ladder"
        );
        let pool = &cfg.pools[0];
        assert!(
            pool.buy_enabled() && pool.sell_enabled(),
            "both sides need a spread and a size or RFQ quotes nothing"
        );

        // `[rfq]` stays commented out: `stitch connect` writes the real block.
        // An uncommented placeholder would carry the zero validation_contract,
        // which `validate_rfq` rejects.
        assert!(
            cfg.rfq.is_none(),
            "the sample must leave [rfq] to `stitch connect`"
        );
    }

    /// Every `[signer]` shape that shipped before Fireblocks existed, still
    /// parsing on the current binary.
    ///
    /// Adding a variant to a `#[serde(tag = "provider")]` enum is additive, but
    /// "should be" is not a guarantee an operator can rely on: these are the
    /// configs already sitting on disk on running bots, and an upgrade that
    /// can't read them is an outage, not a bug report. So pin them.
    ///
    /// Note what each case asserts beyond parsing: `can_sign_raw_digests()` is
    /// true for all of them, which is what keeps the new typed-only validation
    /// inert for every pre-existing bot.
    #[test]
    fn every_pre_fireblocks_signer_config_still_parses() {
        let cases: [(&str, &str); 4] = [
            ("no [signer] section at all", ""),
            (
                "explicit local",
                "[signer]\n            provider = \"local\"\n",
            ),
            (
                "turnkey",
                "[signer]\n            provider = \"turnkey\"\n\
                 organization_id = \"org-1\"\n\
                 sign_with = \"0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266\"\n\
                 operator_address = \"0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266\"\n",
            ),
            (
                "mpcvault",
                "[signer]\n            provider = \"mpcvault\"\n\
                 vault_uuid = \"1111\"\n\
                 client_signer_pubkey = \"ssh-ed25519 AAAA\"\n\
                 operator_address = \"0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266\"\n",
            ),
        ];
        for (what, signer) in cases {
            let cfg = Config::from_toml(&rfq_only_with_signer(signer))
                .unwrap_or_else(|e| panic!("{what} must still parse: {e:#}"));
            assert!(
                cfg.signer.as_ref().is_none_or(|s| s.can_sign_raw_digests()),
                "{what}: the typed-only validation must stay inert for signers \
                 that can sign transactions"
            );
        }
    }

    /// The ladder and the taker legs on a pre-existing signer are untouched by
    /// the typed-only gate — an upgraded bot keeps running exactly what it ran.
    #[test]
    fn an_upgraded_hot_wallet_bot_may_still_run_every_leg() {
        let toml = rfq_only_with_signer("")
            .replace("book_enabled = false", "book_enabled = true")
            .replace(
                "refresh_threshold_bps = 10",
                "refresh_threshold_bps = 10\n            limit_taker_enabled = true",
            );
        let cfg = Config::from_toml(&toml).expect("a hot wallet signs transactions as before");
        assert!(cfg.book_enabled);
        assert!(cfg.pools[0].limit_taker_enabled());
    }

    #[test]
    fn fallback_rpcs_load_in_order_and_bad_ones_are_refused() {
        let with = |list: &str| {
            Config::from_toml(&rfq_only_with_signer("").replace(
                "rpc_url = \"http://x\"",
                &format!("rpc_url = \"http://x\"\nrpc_fallback_urls = [{list}]"),
            ))
        };
        let cfg = with(r#""https://a.example", "http://b.example""#).unwrap();
        assert_eq!(
            cfg.rpc_endpoints().urls(),
            ["http://x", "https://a.example", "http://b.example"]
        );
        assert_eq!(
            Config::from_toml(&rfq_only_with_signer(""))
                .unwrap()
                .rpc_endpoints()
                .urls(),
            ["http://x"]
        );
        let refused = |list: &str| with(list).unwrap_err().to_string();
        assert!(refused(r#""http://x""#).contains("same endpoint as the primary"));
        assert!(refused(r#""https://a.example", "https://a.example""#).contains("repeats"));
        assert!(refused(r#""wss://a.example""#).contains("http(s)"));
        assert!(refused(r#""not a url""#).contains("rpc_fallback_urls[0]"));
        assert!(refused(
            r#""https://a.example", "https://b.example", "https://c.example", "https://d.example""#
        )
        .contains("at most 3"));
    }

    /// A minimal RFQ-only config (no ladder, no taker, no closer) with whatever
    /// `[signer]` section the caller wants appended.
    fn rfq_only_with_signer(signer: &str) -> String {
        format!(
            r#"
            chain_id = 8453
            rpc_url = "http://x"
            indexer_url = "http://x"
            permit2 = "0x0000000000000000000000000000000000000000"
            reactor = "0x0000000000000000000000000000000000000000"
            tick_interval_secs = 5
            book_enabled = false
            [feed]
            url = "https://x"
            staleness_secs = 30
            [[pools]]
            collateral = "0x0000000000000000000000000000000000000001"
            collateral_decimals = 18
            debt = "0x0000000000000000000000000000000000000002"
            debt_decimals = 6
            buy_offset_bps = 150
            buy_total_liquidity_debt = "50000000000"
            buy_min_slice_debt = "10000000"
            buy_max_orders = 40
            sell_offset_bps = 150
            sell_total_liquidity_collateral = "30000000000000000000000"
            sell_min_slice_debt = "10000000"
            sell_max_orders = 40
            ttl_secs = 60
            refresh_threshold_bps = 10
            {signer}
        "#
        )
    }

    /// A bot running the inventory curve: one corridor, RFQ only, equal bps
    /// spreads, and its own wallet unless `vault` says otherwise.
    fn curve_bot(pool_extra: &str, vault: bool, modules_extra: &str) -> String {
        let vault = if vault {
            "[vault]\naddress = \"0x1111111111111111111111111111111111111111\"\n"
        } else {
            ""
        };
        format!(
            "modules_enabled = true\n{}{pool_extra}\n{vault}\
             [rfq]\nenabled = true\nurl = \"wss://x\"\nmaker_id = \"mk\"\n\
             validation_contract = \"0x2222222222222222222222222222222222222222\"\n\
             [modules.curve]\nenabled = true\n{modules_extra}",
            rfq_only_with_signer("")
        )
    }

    /// A module a file turns off with its own `mode = "off"` doesn't run, so
    /// it can't conflict: the bot still starts.
    #[test]
    fn a_module_off_by_its_own_mode_is_not_validated_as_running() {
        // A curve that is off beside inventory balancing on a vault, then
        // inventory balancing off beside a curve and profit unwind.
        let off_curve = curve_bot(
            "",
            true,
            "mode = \"off\"\n[modules.inventory]\nenabled = true\n",
        );
        let cfg = Config::from_toml(&off_curve).unwrap();
        assert!(!cfg.modules.runs(crate::modules::Module::Curve));
        let off_inventory = curve_bot(
            "",
            true,
            "[modules.inventory]\nenabled = true\nmode = \"off\"\n\
             [modules.profit_unwind]\nenabled = true\n",
        );
        Config::from_toml(&off_inventory).unwrap();
        // While inventory balancing runs, the conflict still refuses.
        let both = curve_bot("", true, "[modules.inventory]\nenabled = true\n");
        let err = Config::from_toml(&both).unwrap_err().to_string();
        assert!(err.contains("turn one of them off"), "{err}");
    }

    /// An operator who thinks of the bot as "one corridor" needs to be told
    /// it has several, and which, or the refusal reads as wrong.
    #[test]
    fn modules_on_several_corridors_name_each_one_and_the_fix() {
        let mut cfg: Config = toml::from_str(&curve_bot("", false, "")).unwrap();
        assert!(cfg.modules_blockers().is_empty());
        let stamp = |pool: &mut PoolConfig, id: &str, name: &str| {
            pool.corridor_id = Some(id.to_string());
            pool.corridor_name = Some(name.to_string());
            pool.corridor_network = Some("Base".to_string());
        };
        stamp(&mut cfg.pools[0], "c1", "cNGN → USDC");
        let mut second = cfg.pools[0].clone();
        stamp(&mut second, "c2", "KES → USDC");
        cfg.pools.push(second);
        let blockers = cfg.modules_blockers();
        assert_eq!(blockers.len(), 1, "{blockers:?}");
        let msg = &blockers[0];
        assert!(
            msg.contains("this bot has 2: cNGN → USDC, KES → USDC"),
            "{msg}"
        );
        assert!(msg.contains("Remove all but one under Corridors"), "{msg}");
        // RFQ is on, so the message doesn't send the operator looking there.
        assert!(!msg.contains("RFQ"), "{msg}");

        cfg.pools.clear();
        assert!(cfg.modules_blockers()[0].contains("has none"));
    }

    #[test]
    fn modules_with_rfq_off_say_so_and_where_to_turn_it_on() {
        let off =
            curve_bot("", false, "").replace("[rfq]\nenabled = true", "[rfq]\nenabled = false");
        let err = Config::from_toml(&off).unwrap_err().to_string();
        assert!(err.contains("RFQ, which is off for this bot"), "{err}");
        assert!(err.contains("Connect to Textile"), "{err}");
        // One corridor, so nothing about corridors.
        assert!(!err.contains("corridor"), "{err}");
    }

    #[test]
    fn only_a_live_curve_reads_the_centre_before_manual_adjustments() {
        use crate::pricing::feed::PriceBasis;
        let basis = |toml: String| Config::from_toml(&toml).unwrap().price_basis();
        let live = "[modules]\nmode = \"live\"\n";
        assert_eq!(basis(curve_bot("", false, live)), PriceBasis::Unadjusted);
        // Preview answers at the served price, so it reads that one.
        assert_eq!(basis(curve_bot("", false, "")), PriceBasis::Served);
        // Live modules without the curve, and a bot without modules.
        let no_curve = curve_bot("", false, live).replace(
            "[modules.curve]\nenabled = true",
            "[modules.curve]\nenabled = false",
        );
        assert_eq!(basis(no_curve), PriceBasis::Served);
        assert_eq!(basis(rfq_only_with_signer("")), PriceBasis::Served);
    }

    #[test]
    fn the_curve_is_off_unless_switched_on() {
        // Upgrading changes nothing: a config that never mentions the curve,
        // modules on or off, runs it nowhere.
        let cfg = Config::from_toml(&rfq_only_with_signer("")).unwrap();
        assert!(!cfg.modules.curve.enabled);
        assert_eq!(
            cfg.modules.curve,
            crate::modules::config::CurveConfig::default()
        );
    }

    #[test]
    fn the_curve_runs_on_a_wallet_bot_without_a_vault() {
        // The first module that doesn't need a vault. The vault-only ones
        // default on in the file but can't run here (`runnable`), so they
        // don't block it.
        let cfg = Config::from_toml(&curve_bot("", false, "start_below_mid = 0.5\n")).unwrap();
        assert!(cfg.vault.is_none() && cfg.modules.curve.enabled);
        assert_eq!(cfg.modules.curve.start_below_mid, 0.5);
        let runs = cfg.modules.runnable(false);
        assert!(runs.curve.enabled);
        assert!(!runs.inventory.enabled && !runs.spreads.enabled);
        assert!(!runs.rebalance.enabled && !runs.liquidity.enabled);
        assert_eq!(
            cfg.modules.vault_only_enabled(),
            ["inventory balancing", "dynamic spreads"]
        );
    }

    #[test]
    fn the_curve_runs_on_a_vault_instead_of_inventory_balancing() {
        // Two inventory leans on one vault would stack, so it's one or the
        // other. Dynamic spreads add the same buffer to both sides and stay.
        let both = Config::from_toml(&curve_bot("", true, ""))
            .unwrap_err()
            .to_string();
        assert!(both.contains("turn one of them off"), "{both}");
        let curve = curve_bot("", true, "[modules.inventory]\nenabled = false\n");
        let cfg = Config::from_toml(&curve).unwrap();
        assert!(cfg.modules.spreads.enabled && cfg.modules.curve.enabled);
        assert_eq!(cfg.modules.runnable(true), cfg.modules);
    }

    #[test]
    fn profit_unwind_runs_on_a_vault_without_inventory_balancing() {
        // On a flat vault: inventory balancing skews a side below the
        // configured spread its limit counts on, so it's one or the other.
        let flat = |modules: &str| {
            curve_bot(
                "",
                true,
                &format!("[modules.profit_unwind]\nenabled = true\n{modules}"),
            )
            .replace("[modules.curve]\nenabled = true\n", "")
        };
        let both = Config::from_toml(&flat("")).unwrap_err().to_string();
        assert!(
            both.contains("profit unwind") && both.contains("turn one of them off"),
            "{both}"
        );
        let cfg = Config::from_toml(&flat("[modules.inventory]\nenabled = false\n")).unwrap();
        assert!(cfg.modules.profit_unwind.enabled && cfg.modules.spreads.enabled);
    }

    #[test]
    fn the_curve_refuses_spreads_it_cannot_price_and_a_reversed_feed() {
        let unequal =
            curve_bot("", false, "").replace("sell_offset_bps = 150", "sell_offset_bps = 300");
        assert!(Config::from_toml(&unequal)
            .unwrap_err()
            .to_string()
            .contains("must be equal"));
        let absolute =
            curve_bot("", false, "").replace("sell_offset_bps = 150", "sell_offset_abs = 2.0");
        assert!(Config::from_toml(&absolute)
            .unwrap_err()
            .to_string()
            .contains("bps spreads"));
        let reversed = curve_bot(
            "feed_url = \"https://api.example/price?pair=cngn-usdt&invert=TRUE\"\n",
            false,
            "",
        );
        assert!(Config::from_toml(&reversed)
            .unwrap_err()
            .to_string()
            .contains("invert=1"));
        assert!(Config::from_toml(&reversed.replace("invert=TRUE", "invert=0")).is_ok());
        // Negative offsets narrow the curve and load; a non-number does not.
        let negative = curve_bot("", false, "start_below_mid = -0.5\nend_above_buy = -0.25\n");
        let cfg = Config::from_toml(&negative).unwrap();
        assert_eq!(cfg.modules.curve.start_below_mid, -0.5);
        assert_eq!(cfg.modules.curve.end_above_buy, -0.25);
        let not_a_number = curve_bot("", false, "start_below_mid = nan\n");
        assert!(Config::from_toml(&not_a_number)
            .unwrap_err()
            .to_string()
            .contains("finite amount"));
        // None of it is checked while the curve stays off.
        assert!(
            Config::from_toml(&unequal.replace("[modules.curve]\nenabled = true\n", "")).is_ok()
        );
    }

    /// `rfq_only_with_signer`'s pool with one spread line swapped.
    fn with_spread(field: &str, value: &str) -> String {
        rfq_only_with_signer("").replace(&format!("{field} = 150"), &format!("{field} = {value}"))
    }

    #[test]
    fn a_bps_spread_takes_a_fraction() {
        let toml = with_spread("buy_offset_bps", "1.5")
            .replace("sell_offset_bps = 150", "sell_offset_bps = 2.25");
        let cfg = Config::from_toml(&toml).unwrap();
        let pool = &cfg.pools[0];
        assert_eq!(pool.buy_spread(), Some(Spread::Bps(1.5)));
        assert_eq!(pool.sell_spread(), Some(Spread::Bps(2.25)));
        // 1.5 bps under a 1,493.3 cNGN per USDT mid.
        let mid = 1.0 / 1493.3;
        let bid = crate::pricing::quote::bid_price(mid, Spread::Bps(1.5));
        let ask = crate::pricing::quote::ask_price(mid, Spread::Bps(1.5));
        assert!(((1.0 - bid / mid) * 10_000.0 - 1.5).abs() < 1e-9);
        assert!(((ask / mid - 1.0) * 10_000.0 - 1.5).abs() < 1e-9);
        // A whole number loads exactly as it did when the field was an integer.
        let whole = Config::from_toml(&rfq_only_with_signer("")).unwrap();
        assert_eq!(whole.pools[0].buy_offset_bps, Some(150.0));
        assert_eq!(whole.pools[0].buy_spread(), Some(Spread::Bps(150.0)));
    }

    /// TOML reads `nan`, `inf` and `-0.0` as floats, so a fractional field has
    /// to turn them away itself, along with anything past the old bounds.
    #[test]
    fn a_bps_spread_that_isnt_a_usable_number_of_bps_is_refused() {
        for (field, value) in [
            ("buy_offset_bps", "nan"),
            ("buy_offset_bps", "inf"),
            ("buy_offset_bps", "-inf"),
            ("buy_offset_bps", "-1"),
            ("buy_offset_bps", "-0.5"),
            ("buy_offset_bps", "-0.0"),
            ("buy_offset_bps", "10000"),
            ("buy_offset_bps", "1e4"),
            ("sell_offset_bps", "nan"),
            ("sell_offset_bps", "+inf"),
            ("sell_offset_bps", "-1.5"),
            ("sell_offset_bps", "-0.0"),
            ("sell_offset_bps", "4294967296"),
            ("sell_offset_bps", "1e300"),
        ] {
            let err = Config::from_toml(&with_spread(field, value))
                .map(|_| ())
                .expect_err(&format!("{field} = {value} loaded"))
                .to_string();
            assert!(err.contains(field), "{field} = {value}: {err}");
        }
        // The edges that still quote load.
        for (field, value) in [
            ("buy_offset_bps", "0"),
            ("buy_offset_bps", "0.0"),
            ("buy_offset_bps", "9999.99"),
            ("sell_offset_bps", "0.01"),
            ("sell_offset_bps", "4294967295"),
        ] {
            Config::from_toml(&with_spread(field, value))
                .unwrap_or_else(|e| panic!("{field} = {value}: {e:#}"));
        }
    }

    #[test]
    fn the_curve_takes_a_fractional_spread_when_both_sides_match() {
        let even = curve_bot("", false, "[modules.profit_unwind]\nenabled = true\n")
            .replace("buy_offset_bps = 150", "buy_offset_bps = 1.5")
            .replace("sell_offset_bps = 150", "sell_offset_bps = 1.5");
        let cfg = Config::from_toml(&even).unwrap();
        assert_eq!(cfg.pools[0].buy_spread(), Some(Spread::Bps(1.5)));
        let uneven = even.replace("sell_offset_bps = 1.5", "sell_offset_bps = 2");
        assert!(Config::from_toml(&uneven)
            .unwrap_err()
            .to_string()
            .contains("must be equal"));
    }

    /// Inventory balancing and dynamic spreads price a vault's quotes in
    /// whole bps while Live, so a fractional spread is refused there rather
    /// than quoted rounded up.
    #[test]
    fn a_live_vault_quote_policy_refuses_a_fractional_spread() {
        let policy_bot = |module: &str, live: bool, vault: bool, buy: &str| {
            let mode = if live { "mode = \"live\"\n" } else { "" };
            curve_bot(
                "",
                vault,
                &format!("[modules.{module}]\nenabled = true\n{mode}"),
            )
            .replace(
                "[modules.curve]\nenabled = true",
                "[modules.curve]\nenabled = false",
            )
            .replace("buy_offset_bps = 150", &format!("buy_offset_bps = {buy}"))
        };
        for module in ["inventory", "spreads"] {
            let err = Config::from_toml(&policy_bot(module, true, true, "1.5"))
                .map(|_| ())
                .expect_err(module)
                .to_string();
            assert!(
                err.contains("buy_offset_bps") && err.contains("whole bps"),
                "{module}: {err}"
            );
            // In Preview it records a decision and quotes go out as written.
            Config::from_toml(&policy_bot(module, false, true, "1.5"))
                .unwrap_or_else(|e| panic!("{module} preview: {e:#}"));
            // On a wallet bot it never runs.
            Config::from_toml(&policy_bot(module, true, false, "1.5"))
                .unwrap_or_else(|e| panic!("{module} wallet: {e:#}"));
            // Whole bps, as before.
            Config::from_toml(&policy_bot(module, true, true, "2"))
                .unwrap_or_else(|e| panic!("{module} whole: {e:#}"));
        }
    }

    #[test]
    fn profit_unwind_runs_with_or_without_the_curve_and_checks_its_knobs() {
        // On with the curve: loads with the panel's defaults.
        let on = curve_bot("", false, "[modules.profit_unwind]\nenabled = true\n");
        let cfg = Config::from_toml(&on).unwrap();
        let u = &cfg.modules.profit_unwind;
        assert!(u.enabled && !u.live && u.share == 0.5 && u.cap_ngn == 2.0);
        assert!(u.min_gain_ngn == 0.7 && u.start_pct == 50.0 && u.refresh_secs == 900);
        // On a flat price: its own module, no curve needed, and unequal bps
        // spreads are fine (the limit takes the smaller one).
        let alone = on
            .replace("[modules.curve]\nenabled = true\n", "")
            .replace("sell_offset_bps = 150", "sell_offset_bps = 300");
        let cfg = Config::from_toml(&alone).unwrap();
        assert!(cfg.modules.profit_unwind.enabled && !cfg.modules.curve.enabled);
        // It quotes only with its own `live`, in Live mode.
        assert!(!cfg.profit_unwind_live());
        let live = alone.replace(
            "[modules.profit_unwind]\nenabled = true\n",
            "[modules]\nmode = \"live\"\n[modules.profit_unwind]\nenabled = true\nlive = true\n",
        );
        assert!(Config::from_toml(&live).unwrap().profit_unwind_live());
        let previewing = live.replace("mode = \"live\"", "mode = \"shadow\"");
        assert!(!Config::from_toml(&previewing).unwrap().profit_unwind_live());
        // Its limit is a multiple of the spread, so the spreads must be bps,
        // and the collateral must be the soft currency.
        let absolute = alone.replace("sell_offset_bps = 300", "sell_offset_abs = 2.0");
        assert!(Config::from_toml(&absolute)
            .unwrap_err()
            .to_string()
            .contains("bps spreads"));
        let reversed = alone.replace(
            "[[pools]]\n",
            "[[pools]]\nfeed_url = \"https://api.example/price?pair=cngn-usdt&invert=1\"\n",
        );
        assert!(Config::from_toml(&reversed)
            .unwrap_err()
            .to_string()
            .contains("invert=1"));
        for (bad, says) in [
            ("share = 1.5", "share"),
            ("cap_ngn = -1.0", "cap_ngn"),
            ("start_pct = 100.0", "start_pct"),
            ("refresh_secs = 10", "refresh_secs"),
        ] {
            let file = curve_bot(
                "",
                false,
                &format!("[modules.profit_unwind]\nenabled = true\n{bad}\n"),
            );
            let err = Config::from_toml(&file).unwrap_err().to_string();
            assert!(err.contains(says), "{bad}: {err}");
        }
    }

    /// A live liquidity schedule broadcasts from the operator wallet, so the
    /// panel's one-process-per-key guards must count it; Preview only reads.
    #[test]
    fn a_live_liquidity_schedule_counts_as_sending_transactions() {
        let mut cfg = Config::from_toml(&rfq_only_with_signer("")).unwrap();
        assert!(!cfg.sends_transactions());
        cfg.modules_enabled = true;
        cfg.modules.liquidity.enabled = true;
        cfg.modules.mode = crate::modules::Mode::Shadow;
        assert!(!cfg.sends_transactions());
        cfg.modules.mode = crate::modules::Mode::Live;
        assert!(cfg.sends_transactions() && cfg.on_chain_legs().is_empty());
        cfg.modules_enabled = false;
        assert!(!cfg.sends_transactions());
    }

    const FIREBLOCKS_SIGNER: &str = r#"
            [signer]
            provider = "fireblocks"
            vault_account_id = "0"
            operator_address = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"
        "#;

    /// Fireblocks without raw signing covers every EIP-712 signature, which is
    /// all an RFQ-only bot ever makes. This must parse.
    #[test]
    fn a_typed_message_only_signer_is_fine_for_an_rfq_only_bot() {
        let cfg = Config::from_toml(&rfq_only_with_signer(FIREBLOCKS_SIGNER))
            .expect("RFQ-only + typed-message signer must be a valid config");
        assert!(!cfg.book_enabled);
        assert!(!cfg.signer.as_ref().unwrap().can_sign_raw_digests());
    }

    /// The ladder only rests *signed orders*: `sign_submission` signs typed data
    /// and nothing is broadcast, which is why the panel's `sends_transactions`
    /// excludes it too. A typed-only signer must be allowed to run it, or
    /// operators get pushed into buying Raw Signing for nothing.
    #[test]
    fn a_typed_message_only_signer_may_still_run_the_ladder() {
        let toml = rfq_only_with_signer(FIREBLOCKS_SIGNER)
            .replace("book_enabled = false", "book_enabled = true");
        let cfg = Config::from_toml(&toml).expect("the ladder signs orders, not transactions");
        assert!(cfg.book_enabled);
    }

    /// The taker settles on chain, so it genuinely needs raw signing. Reject at
    /// config time and name the fix, rather than failing at the first fill hours
    /// into a run.
    #[test]
    fn a_typed_message_only_signer_refuses_the_taker_leg() {
        let toml = rfq_only_with_signer(FIREBLOCKS_SIGNER).replace(
            "refresh_threshold_bps = 10",
            "refresh_threshold_bps = 10\n            limit_taker_enabled = true",
        );
        let err = Config::from_toml(&toml).expect_err("the taker settles on chain");
        let shown = format!("{err:#}");
        assert!(shown.contains("limit_taker"), "{shown}");
        // The remedy is a hot wallet for that bot, not buying an entitlement
        // that would let this key sign arbitrary bytes. See
        // `SignerConfig::raw_signing_unavailable`.
        assert!(
            shown.contains("hot wallet"),
            "the error must point at the fix we actually recommend: {shown}"
        );
        assert!(
            !shown.contains("Raw Signing"),
            "must not suggest enabling raw signing: {shown}"
        );
    }

    /// With raw signing turned on the same bot is allowed to run them.
    #[test]
    fn raw_signing_re_enables_the_on_chain_legs() {
        let toml = rfq_only_with_signer(&format!(
            "{FIREBLOCKS_SIGNER}            raw_signing = true\n"
        ))
        .replace("book_enabled = false", "book_enabled = true");
        Config::from_toml(&toml).expect("raw signing covers the on-chain legs");
    }

    /// The host allowlist applies to Fireblocks like every other backend, so a
    /// hostile base URL cannot be used to exfiltrate the JWT.
    #[test]
    fn a_hostile_fireblocks_api_host_is_rejected() {
        let toml = rfq_only_with_signer(
            "[signer]\n            provider = \"fireblocks\"\n            vault_account_id = \"0\"\n            operator_address = \"0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266\"\n            api_base_url = \"https://evil.example\"\n",
        );
        let err = Config::from_toml(&toml).expect_err("attacker host must be refused");
        assert!(format!("{err:#}").contains("evil.example"), "{err:#}");
    }

    /// Sells cNGN 1 per USDT off the mid and buys it 5 bps off.
    const MIXED_POOL: &str = r#"
            chain_id = 8453
            rpc_url = "http://x"
            indexer_url = "http://x"
            permit2 = "0x0000000000000000000000000000000000000000"
            reactor = "0x0000000000000000000000000000000000000000"
            tick_interval_secs = 5
            [feed]
            url = "https://x"
            staleness_secs = 30
            [[pools]]
            collateral = "0x0000000000000000000000000000000000000001"
            collateral_decimals = 18
            debt = "0x0000000000000000000000000000000000000002"
            debt_decimals = 6
            buy_offset_bps = 5
            buy_order_size_debt = "10000000"
            sell_offset_abs = 1.0
            sell_order_size_collateral = "10000000000000000000000"
            ttl_secs = 60
            refresh_threshold_bps = 10
        "#;

    #[test]
    fn a_floor_applies_to_the_absolute_side_only() {
        let cfg = Config::from_toml(&MIXED_POOL.replace(
            "sell_offset_abs = 1.0",
            "sell_offset_abs = 1.0\n            min_spread_bps = 5",
        ))
        .expect("config parses");
        let pool = &cfg.pools[0];
        assert_eq!(pool.buy_spread(), Some(Spread::Bps(5.0)));
        assert_eq!(
            pool.sell_spread(),
            Some(Spread::AbsMin {
                abs: 1.0,
                min_bps: 5
            })
        );
        let plain = Config::from_toml(MIXED_POOL).unwrap();
        assert_eq!(plain.pools[0].sell_spread(), Some(Spread::Abs(1.0)));
    }

    #[test]
    fn a_floor_needs_an_absolute_side_and_a_usable_value() {
        let err = |toml: String, needle: &str| {
            let e = Config::from_toml(&toml).expect_err(needle);
            assert!(format!("{e:#}").contains(needle), "{e:#}");
        };
        let bps_only = MIXED_POOL.replace("sell_offset_abs = 1.0", "sell_offset_bps = 5");
        err(
            bps_only.replace("ttl_secs = 60", "ttl_secs = 60\nmin_spread_bps = 5"),
            "neither side uses one",
        );
        for bad in [0, 10_000] {
            err(
                MIXED_POOL.replace(
                    "ttl_secs = 60",
                    &format!("ttl_secs = 60\nmin_spread_bps = {bad}"),
                ),
                "between 1 and 9999",
            );
        }
    }

    #[test]
    fn a_floor_is_refused_where_lean_or_inventory_narrows_the_spread() {
        let floored = |toml: &str| {
            format!("{toml}\nmin_spread_bps = 5")
                .replace("sell_offset_bps = 1\n", "sell_offset_abs = 0.5\n")
        };
        let live = floored(&format!(
            "{LEAN_POOL_BASE}lean_enabled = true\nlean_floor_bps = 3.0"
        ));
        let e = Config::from_toml(&live).expect_err("floor under live lean");
        assert!(format!("{e:#}").contains("live lean"), "{e:#}");
        // Shadow lean only logs, so the floor still holds.
        let shadow = floored(&format!(
            "{LEAN_POOL_BASE}lean_shadow = true\nlean_floor_bps = 3.0"
        ));
        let cfg = Config::from_toml(&shadow).expect("floor beside shadow lean");
        assert_eq!(cfg.spread_floor_owner(0), None);
        assert_eq!(
            Config::from_toml(&live.replace("min_spread_bps = 5", ""))
                .unwrap()
                .spread_floor_owner(0),
            Some(SpreadFloorOwner::Lean)
        );

        let inventory = |modules: &str| {
            curve_bot("min_spread_bps = 5", true, modules)
                .replace("[modules.curve]\nenabled = true\n", "")
                .replace("sell_offset_bps = 150", "sell_offset_abs = 2.0")
        };
        let live = inventory("[modules.inventory]\nenabled = true\nmode = \"live\"\n");
        let e = Config::from_toml(&live).expect_err("floor under live inventory balancing");
        assert!(format!("{e:#}").contains("inventory balancing"), "{e:#}");
        assert_eq!(
            Config::from_toml(&live.replace("min_spread_bps = 5", ""))
                .unwrap()
                .spread_floor_owner(0),
            Some(SpreadFloorOwner::Inventory)
        );
        // Preview (the default mode) only records: quotes go out at the base
        // spreads, so the pool floor is the one that holds.
        let preview = Config::from_toml(&inventory("[modules.inventory]\nenabled = true\n"))
            .expect("floor beside inventory balancing in Preview");
        assert!(!preview.modules.is_live(crate::modules::Module::Inventory));
        assert_eq!(preview.spread_floor_owner(0), None);
        Config::from_toml(&inventory("[modules.inventory]\nenabled = false\n"))
            .expect("floor with inventory balancing off");
    }

    #[test]
    fn the_floor_owner_reaches_the_panel_as_a_plain_word() {
        assert_eq!(
            serde_json::to_value(SpreadFloorOwner::Lean).unwrap(),
            "lean"
        );
        assert_eq!(
            serde_json::to_value(SpreadFloorOwner::Inventory).unwrap(),
            "inventory"
        );
    }

    #[test]
    fn feed_sides_refuses_a_floor() {
        let pool = feed_sides_pool().replace(
            "sell_offset_bps = 0",
            "sell_offset_abs = 0.0\nmin_spread_bps = 5",
        );
        let e = Config::from_toml(&pool).expect_err("floor on feed_sides");
        assert!(format!("{e:#}").contains("min_spread_bps"), "{e:#}");
    }

    #[test]
    fn a_forward_pool_takes_an_absolute_spread_and_a_reversed_one_does_not() {
        let cfg = Config::from_toml(MIXED_POOL).unwrap();
        assert_eq!(cfg.absolute_spread_refusal(0), None);
        assert_eq!(cfg.absolute_spread_refusal(1), None);
        let reversed = Config::from_toml(
            &MIXED_POOL.replace("url = \"https://x\"", "url = \"https://x/price?invert=1\""),
        )
        .unwrap();
        let reason = reversed.absolute_spread_refusal(0).expect("reversed pool");
        assert!(reason.contains("reversed pool"), "{reason}");
    }

    #[test]
    fn modules_and_the_issuer_spread_refuse_an_absolute_spread() {
        let curve = Config::from_toml(&curve_bot("", false, "")).unwrap();
        let reason = curve.absolute_spread_refusal(0).expect("curve");
        assert!(reason.contains("inventory curve"), "{reason}");
        let issuer = Config::from_toml(&issuer_spread_bot(
            &issuer_pool(10, 60),
            &issuer_table(&eoa(ISSUER)),
        ))
        .unwrap();
        let reason = issuer.absolute_spread_refusal(0).expect("issuer spread");
        assert!(reason.contains("issuer"), "{reason}");
    }

    #[test]
    fn bps_and_abs_spreads_both_parse_per_side() {
        let toml = r#"
            chain_id = 8453
            rpc_url = "http://x"
            indexer_url = "http://x"
            permit2 = "0x0000000000000000000000000000000000000000"
            reactor = "0x0000000000000000000000000000000000000000"
            tick_interval_secs = 5
            [feed]
            url = "https://x"
            staleness_secs = 30
            [[pools]]
            collateral = "0x0000000000000000000000000000000000000001"
            collateral_decimals = 18
            debt = "0x0000000000000000000000000000000000000002"
            debt_decimals = 6
            buy_offset_bps = 150
            buy_total_liquidity_debt = "50000000000"
            buy_min_slice_debt = "10000000"
            buy_max_orders = 40
            sell_offset_abs = 2.0
            sell_total_liquidity_collateral = "30000000000000000000000"
            sell_min_slice_debt = "10000000"
            sell_max_orders = 40
            ttl_secs = 60
            refresh_threshold_bps = 10
        "#;
        let cfg = Config::from_toml(toml).expect("config parses");
        let pool = &cfg.pools[0];
        assert_eq!(pool.buy_spread(), Some(Spread::Bps(150.0)));
        assert_eq!(pool.sell_spread(), Some(Spread::Abs(2.0)));
        assert!(pool.buy_enabled() && pool.sell_enabled());
        assert!(pool.buy_ladder_enabled() && pool.sell_ladder_enabled());
        assert!(!pool.closer_enabled());
    }

    #[test]
    fn max_liquidity_sentinel_parses_case_insensitively() {
        assert_eq!(
            parse_liquidity_amount("max", "buy_total_liquidity_debt").unwrap(),
            LiquidityAmount::Max
        );
        assert_eq!(
            parse_liquidity_amount(" MAX ", "sell_total_liquidity_collateral").unwrap(),
            LiquidityAmount::Max
        );
        assert_eq!(
            parse_liquidity_amount("50000000000", "buy_total_liquidity_debt").unwrap(),
            LiquidityAmount::Exact(U256::from(50_000_000_000u64))
        );
    }

    #[test]
    fn parses_500_usdt_min_slice_in_atomic_units() {
        assert_eq!(
            parse_min_slice_debt("500000000", "buy_min_slice_debt").unwrap(),
            500_000_000
        );
    }

    #[test]
    fn rejects_invalid_min_slices_while_loading_config() {
        for (field, value) in [
            ("buy_min_slice_debt", "not-an-integer"),
            ("sell_min_slice_debt", "0"),
            (
                "buy_min_slice_debt",
                "340282366920938463463374607431768211456",
            ),
        ] {
            let toml = format!("{LEAN_POOL_BASE}\n{field} = \"{value}\"\n");
            let err = Config::from_toml(&toml).expect_err("invalid floor must stop startup");
            assert!(
                err.to_string().contains(field),
                "error should name {field}: {err}"
            );
        }
    }

    #[test]
    fn rejects_ladder_order_caps_above_supported_limit() {
        let toml = r#"
            chain_id = 8453
            rpc_url = "http://x"
            indexer_url = "http://x"
            permit2 = "0x0000000000000000000000000000000000000000"
            reactor = "0x0000000000000000000000000000000000000000"
            tick_interval_secs = 5
            [feed]
            url = "https://x"
            staleness_secs = 30
            [[pools]]
            collateral = "0x0000000000000000000000000000000000000001"
            collateral_decimals = 18
            debt = "0x0000000000000000000000000000000000000002"
            debt_decimals = 6
            buy_offset_bps = 150
            buy_total_liquidity_debt = "50000000000"
            buy_min_slice_debt = "10000000"
            buy_max_orders = 41
            sell_offset_abs = 2.0
            sell_total_liquidity_collateral = "30000000000000000000000"
            sell_min_slice_debt = "10000000"
            sell_max_orders = 40
            ttl_secs = 60
            refresh_threshold_bps = 10
        "#;
        let err = Config::from_toml(toml).expect_err("oversized buy cap is rejected");
        let msg = err.to_string();
        assert!(msg.contains("buy_max_orders"));
        assert!(msg.contains("40"));

        let toml = toml
            .replace("buy_max_orders = 41", "buy_max_orders = 40")
            .replace("sell_max_orders = 40", "sell_max_orders = 41");
        let err = Config::from_toml(&toml).expect_err("oversized sell cap is rejected");
        let msg = err.to_string();
        assert!(msg.contains("sell_max_orders"));
        assert!(msg.contains("40"));
    }

    const LEAN_POOL_BASE: &str = r#"
        chain_id = 1
        rpc_url = "http://x"
        indexer_url = "http://x"
        permit2 = "0x0000000000000000000000000000000000000000"
        reactor = "0x0000000000000000000000000000000000000000"
        tick_interval_secs = 5
        [feed]
        url = "https://x"
        staleness_secs = 30
        [[pools]]
        collateral = "0x0000000000000000000000000000000000000001"
        collateral_decimals = 6
        debt = "0x0000000000000000000000000000000000000002"
        debt_decimals = 6
        buy_offset_bps = 1
        buy_order_size_debt = "1000000000"
        sell_offset_bps = 1
        sell_order_size_collateral = "1000000"
        ttl_secs = 120
        refresh_threshold_bps = 10
    "#;

    /// A pool quoting the feed's own sides: zero spreads switch both sides on.
    fn feed_sides_pool() -> String {
        LEAN_POOL_BASE
            .replace(
                "buy_offset_bps = 1",
                "buy_offset_bps = 0\nfeed_sides = true",
            )
            .replace("sell_offset_bps = 1", "sell_offset_bps = 0")
    }

    #[test]
    fn feed_sides_is_off_by_default_and_loads_with_zero_spreads() {
        assert!(!Config::from_toml(LEAN_POOL_BASE).unwrap().pools[0].feed_sides);
        let cfg = Config::from_toml(&feed_sides_pool()).expect("zero spreads, nothing else");
        assert!(cfg.pools[0].feed_sides);
        assert_eq!(cfg.pools[0].buy_spread(), Some(Spread::Bps(0.0)));
    }

    #[test]
    fn feed_sides_refuses_everything_else_that_prices_the_pool() {
        let refused = |toml: String, field: &str| {
            let err = format!("{:#}", Config::from_toml(&toml).unwrap_err());
            assert!(
                err.contains("feed_sides") && err.contains(field),
                "{field}: {err}"
            );
        };
        let base = feed_sides_pool();
        refused(
            base.replace("buy_offset_bps = 0", "buy_offset_bps = 5"),
            "buy_offset_bps",
        );
        refused(
            base.replace("sell_offset_bps = 0", "sell_offset_bps = 5"),
            "sell_offset_bps",
        );
        refused(
            base.replace("sell_offset_bps = 0", "sell_offset_abs = 0.5"),
            "sell_offset_abs",
        );
        let on_pool =
            |line: &str| base.replace("ttl_secs = 120", &format!("ttl_secs = 120\n{line}"));
        refused(on_pool("twap_window_secs = 60"), "twap_window_secs");
        refused(
            on_pool("lean_enabled = true\nlean_floor_bps = 5"),
            "lean_enabled",
        );
        refused(on_pool("limit_taker_enabled = true"), "limit_taker_enabled");
        refused(
            on_pool(
                "closer_pool = \"0x0000000000000000000000000000000000000009\"\n\
                 floor_ray = \"1\"\nbuffer_ray = \"2\"\nwindow_secs = 60",
            ),
            "closer_pool",
        );
        let at_root = |line: &str| {
            base.replace(
                "tick_interval_secs = 5",
                &format!("tick_interval_secs = 5\n{line}"),
            )
        };
        refused(at_root("book_enabled = true"), "book_enabled");
        // Modules carry their own load-time rules that fire first on this
        // fixture (they need RFQ on), so ask the feed_sides rule directly.
        let modules: Config = toml::from_str(&at_root("modules_enabled = true")).unwrap();
        let err = format!("{:#}", modules.validate_feed_sides().unwrap_err());
        assert!(err.contains("modules_enabled"), "{err}");

        // Shadow lean only logs, and a zero abs spread is a zero spread.
        Config::from_toml(&on_pool("lean_shadow = true\nlean_floor_bps = 5"))
            .expect("shadow lean prices nothing");
        Config::from_toml(&base.replace("sell_offset_bps = 0", "sell_offset_abs = 0.0"))
            .expect("a zero abs spread");
        // None of it applies to a pool that doesn't quote the feed's sides.
        Config::from_toml(&at_root("book_enabled = true").replace("feed_sides = true", ""))
            .expect("the ladder on an ordinary pool");
    }

    #[test]
    fn refresh_threshold_defaults_to_requoting_every_tick() {
        let toml = LEAN_POOL_BASE.replace("refresh_threshold_bps = 10", "");
        let cfg = Config::from_toml(&toml).expect("threshold is optional");
        assert_eq!(cfg.pools[0].refresh_threshold_bps, 0);
    }

    #[test]
    fn twap_defaults_to_off_with_a_default_deviation_cap() {
        let cfg = Config::from_toml(LEAN_POOL_BASE).unwrap();
        assert_eq!(cfg.pools[0].twap_window(), None);
        assert_eq!(
            cfg.pools[0].twap_deviation_bps(),
            DEFAULT_TWAP_MAX_DEVIATION_BPS
        );
    }

    #[test]
    fn twap_window_and_deviation_parse_together() {
        let toml =
            format!("{LEAN_POOL_BASE}\ntwap_window_secs = 180\ntwap_max_deviation_bps = 80\n");
        let cfg = Config::from_toml(&toml).unwrap();
        assert_eq!(cfg.pools[0].twap_window(), Some(180));
        assert_eq!(cfg.pools[0].twap_deviation_bps(), 80);
    }

    #[test]
    fn a_zero_twap_window_is_rejected() {
        let toml = format!("{LEAN_POOL_BASE}\ntwap_window_secs = 0\n");
        let err = Config::from_toml(&toml).expect_err("zero window is rejected");
        assert!(err.to_string().contains("twap_window_secs"));
    }

    #[test]
    fn a_twap_deviation_without_a_window_is_rejected() {
        let toml = format!("{LEAN_POOL_BASE}\ntwap_max_deviation_bps = 50\n");
        let err = Config::from_toml(&toml).expect_err("deviation needs the window");
        assert!(err.to_string().contains("twap_window_secs"));
    }

    #[test]
    fn a_zero_twap_deviation_is_rejected() {
        let toml =
            format!("{LEAN_POOL_BASE}\ntwap_window_secs = 180\ntwap_max_deviation_bps = 0\n");
        let err = Config::from_toml(&toml).expect_err("zero deviation is rejected");
        assert!(err.to_string().contains("twap_max_deviation_bps"));
    }

    #[test]
    fn a_twap_deviation_at_or_above_10000_bps_is_rejected() {
        // 10000 bps collapses ask_floor to ≤ 0 and silently disables the guard.
        let toml =
            format!("{LEAN_POOL_BASE}\ntwap_window_secs = 60\ntwap_max_deviation_bps = 10000\n");
        let err = Config::from_toml(&toml).expect_err("10000 bps deviation is rejected");
        assert!(err.to_string().contains("twap_max_deviation_bps"));
    }

    #[test]
    fn a_ttl_at_or_below_the_live_deadline_margin_is_rejected() {
        // The indexer only serves orders with deadline > chain_time + 30s.
        // ttl == 30 posts orders that are immediately invisible; ttl == 15
        // (the short-ETH temptation) is the same footgun.
        for ttl in [0_u64, 15, LIVE_ORDER_DEADLINE_MARGIN_SECS] {
            let toml = LEAN_POOL_BASE.replace("ttl_secs = 120", &format!("ttl_secs = {ttl}"));
            let err =
                Config::from_toml(&toml).expect_err(&format!("ttl_secs = {ttl} must be rejected"));
            let msg = err.to_string();
            assert!(
                msg.contains("ttl_secs") && msg.contains("deadline margin"),
                "unexpected error for ttl={ttl}: {msg}"
            );
        }
    }

    #[test]
    fn lean_defaults_to_off_and_live_wins_over_shadow() {
        let cfg = Config::from_toml(LEAN_POOL_BASE).unwrap();
        assert_eq!(cfg.pools[0].lean_mode(), LeanMode::Off);

        let toml = format!("{LEAN_POOL_BASE}\nlean_shadow = true\nlean_floor_bps = 3.0\n");
        let cfg = Config::from_toml(&toml).unwrap();
        assert_eq!(cfg.pools[0].lean_mode(), LeanMode::Shadow);
        let p = cfg.pools[0].lean_params().unwrap();
        assert_eq!(p.base_bps, DEFAULT_BASE_BPS);
        assert_eq!(p.wide_bps, DEFAULT_WIDE_BPS);
        assert_eq!(p.floor_bps, 3.0);

        let toml = format!(
            "{LEAN_POOL_BASE}\nlean_shadow = true\nlean_enabled = true\nlean_floor_bps = 3.0\n"
        );
        let cfg = Config::from_toml(&toml).unwrap();
        assert_eq!(cfg.pools[0].lean_mode(), LeanMode::Live);
    }

    #[test]
    fn lean_without_a_measured_floor_is_rejected() {
        let toml = format!("{LEAN_POOL_BASE}\nlean_shadow = true\n");
        let err = Config::from_toml(&toml).expect_err("floor is required");
        assert!(err.to_string().contains("lean_floor_bps"));

        let toml = format!("{LEAN_POOL_BASE}\nlean_enabled = true\nlean_floor_bps = 0.0\n");
        let err = Config::from_toml(&toml).expect_err("zero floor is rejected");
        assert!(err.to_string().contains("lean_floor_bps"));
    }

    #[test]
    fn lean_tunables_must_be_sane_numbers() {
        let toml = format!(
            "{LEAN_POOL_BASE}\nlean_shadow = true\nlean_floor_bps = 3.0\nlean_base_bps = -1.0\n"
        );
        let err = Config::from_toml(&toml).expect_err("negative base is rejected");
        assert!(err.to_string().contains("lean_base_bps"));

        let toml = format!(
            "{LEAN_POOL_BASE}\nlean_shadow = true\nlean_floor_bps = 3.0\nlean_wide_bps = -0.1\n"
        );
        let err = Config::from_toml(&toml).expect_err("negative wide is rejected");
        assert!(err.to_string().contains("lean_wide_bps"));
    }

    #[test]
    fn the_example_config_is_rfq_only_with_the_responder_off() {
        // Shipped example: book off, [rfq] commented so Connect can write it.
        // The Settings card is always unlocked.
        let cfg = Config::from_toml(EXAMPLE).expect("example config parses");
        assert!(cfg.rfq.is_none());
        assert!(!cfg.rfq_active());
        assert!(!cfg.book_enabled);
        assert!(cfg.rfq_panel_unlocked());
        assert!(cfg.rfq_default_unlocked());
        assert!(cfg.pools.iter().all(|p| p.rfq_corridor.is_none()));
        let book = EXAMPLE
            .find("book_enabled = false")
            .expect("example must set book_enabled = false");
        let feed = EXAMPLE.find("\n[feed]\n").expect("example has [feed]");
        assert!(
            book < feed,
            "book_enabled must be a root key, before [feed] — after [[pools]] it is ignored"
        );
    }

    #[test]
    fn rfq_panel_and_default_are_always_on() {
        let cfg = Config::from_toml(LEAN_POOL_BASE).unwrap();
        assert!(cfg.rfq_panel_unlocked());
        assert!(cfg.rfq_default_unlocked());
        assert!(toml_has_rfq_default_gate(""));
        assert!(rfq_default_preset_applies(
            Some(&cfg),
            &std::env::temp_dir()
        ));
    }

    #[test]
    fn has_independent_leg_tracks_what_main_actually_runs() {
        // Neither leg configured.
        let bare = Config::from_toml(LEAN_POOL_BASE).unwrap();
        assert!(!bare.has_independent_leg());

        // The taker leg needs nothing beyond its own pool fields.
        let taker =
            Config::from_toml(&format!("{LEAN_POOL_BASE}\nlimit_taker_enabled = true\n")).unwrap();
        assert!(taker.has_independent_leg());

        // Closer fields with no subgraph: `main.rs` never builds the
        // discoverer, so the whole closer path is dead and Start must not
        // treat it as a live leg.
        const CLOSER_FIELDS: &str = concat!(
            "\ncloser_pool = \"0x0000000000000000000000000000000000000003\"\n",
            "floor_ray = \"1000000000000000000000000000\"\n",
            "buffer_ray = \"1000000000000000000000000000\"\n",
            "window_secs = 60\n"
        );
        let orphan_closer = Config::from_toml(&format!("{LEAN_POOL_BASE}{CLOSER_FIELDS}")).unwrap();
        assert!(orphan_closer.pools[0].closer_enabled());
        assert!(
            !orphan_closer.has_independent_leg(),
            "closer without subgraph_url is a leg that never runs"
        );

        // With the subgraph the discoverer exists and the leg is real.
        let with_subgraph = |closer: &str| {
            Config::from_toml(&format!(
                "{}{closer}",
                LEAN_POOL_BASE.replace(
                    "tick_interval_secs = 5",
                    "tick_interval_secs = 5\nsubgraph_url = \"https://subgraph\""
                )
            ))
            .unwrap()
        };
        assert!(with_subgraph(CLOSER_FIELDS).has_independent_leg());

        // A blank subgraph_url is the same as none.
        let blank = Config::from_toml(&format!(
            "{}{CLOSER_FIELDS}",
            LEAN_POOL_BASE.replace(
                "tick_interval_secs = 5",
                "tick_interval_secs = 5\nsubgraph_url = \"  \""
            )
        ))
        .unwrap();
        assert!(!blank.has_independent_leg());

        // Present but unparseable values: `build_closer_pool` rejects them on
        // every tick, so the leg is just as dead as a missing subgraph.
        // (An empty ray is not one of these — alloy parses "" as zero, so
        // `build_closer_pool` accepts it and the leg does run, just with a
        // zero floor. Only genuinely unparseable values kill it.)
        for bad in [
            CLOSER_FIELDS.replace(
                "floor_ray = \"1000000000000000000000000000\"",
                "floor_ray = \"  \"",
            ),
            CLOSER_FIELDS.replace(
                "buffer_ray = \"1000000000000000000000000000\"",
                "buffer_ray = \"not-a-number\"",
            ),
            CLOSER_FIELDS.replace(
                "closer_pool = \"0x0000000000000000000000000000000000000003\"",
                "closer_pool = \"0xnope\"",
            ),
        ] {
            let cfg = with_subgraph(&bad);
            assert!(
                cfg.pools[0].closer_enabled(),
                "presence must still hold so main.rs keeps warning: {bad}"
            );
            assert!(
                !cfg.has_independent_leg(),
                "unparseable closer must not count as a live leg: {bad}"
            );
        }
    }

    #[test]
    fn a_pool_whose_tokens_do_not_parse_runs_no_leg_at_all() {
        // `main.rs` resolves debt + collateral at the top of the pool tick and
        // `continue`s past the whole pool when either fails, so neither the
        // taker nor the closer ever reaches such a pool.
        for broken in [
            LEAN_POOL_BASE.replace(
                "collateral = \"0x0000000000000000000000000000000000000001\"",
                "collateral = \"0xnope\"",
            ),
            LEAN_POOL_BASE.replace(
                "debt = \"0x0000000000000000000000000000000000000002\"",
                "debt = \"not-an-address\"",
            ),
        ] {
            let cfg =
                Config::from_toml(&format!("{broken}\nlimit_taker_enabled = true\n")).unwrap();
            assert!(!cfg.pools[0].tokens_parse());
            assert!(
                !cfg.pools[0].limit_taker_enabled(),
                "the taker leg never runs on a pool main.rs skips"
            );
            assert!(!cfg.has_independent_leg());
        }
    }

    #[test]
    fn non_finite_absolute_offsets_are_rejected_at_load() {
        // The bps path is bounded a few lines up; this is the other spread
        // representation. NaN prices to NaN and negative prices the wrong side
        // — `is_price_usable` drops both, so the side never quotes.
        for field in ["buy_offset_abs", "sell_offset_abs"] {
            for bad in ["nan", "-1.0", "inf"] {
                let toml = LEAN_POOL_BASE.replace(
                    "refresh_threshold_bps = 10",
                    &format!("refresh_threshold_bps = 10\n{field} = {bad}"),
                );
                let err = Config::from_toml(&toml).unwrap_err().to_string();
                assert!(err.contains(field), "{field} = {bad}: {err}");
            }
            // Zero is a legitimate spread: quote at the mid.
            let ok = LEAN_POOL_BASE.replace(
                "refresh_threshold_bps = 10",
                &format!("refresh_threshold_bps = 10\n{field} = 0.0"),
            );
            assert!(Config::from_toml(&ok).is_ok(), "{field} = 0.0 must load");
        }
    }

    #[test]
    fn zero_batch_limits_are_rejected_at_load() {
        // `.take(0)` returns an empty batch forever, so these read as a live
        // leg while nothing can ever be filled or closed.
        for field in [
            "limit_taker_max_orders",
            "max_positions_per_fill",
            "discover_first",
        ] {
            let toml = LEAN_POOL_BASE.replace(
                "refresh_threshold_bps = 10",
                &format!("refresh_threshold_bps = 10\n{field} = 0"),
            );
            let err = Config::from_toml(&toml).unwrap_err().to_string();
            assert!(err.contains(field), "{field}: {err}");
            assert!(err.contains("positive"), "{field}: {err}");

            // A positive value, and omitting it entirely, both still load.
            let ok = toml.replace(&format!("{field} = 0"), &format!("{field} = 5"));
            assert!(Config::from_toml(&ok).is_ok(), "{field} = 5 must load");
        }
        assert!(
            Config::from_toml(LEAN_POOL_BASE).is_ok(),
            "defaults still load"
        );
    }

    #[test]
    fn a_closer_floor_above_its_buffer_is_rejected_at_load() {
        // `fee_and_principal` computes `buffer_ray - floor_ray` on U256 while
        // the position is still in its window — inverted, that underflows.
        let closer = |floor: &str, buffer: &str| {
            LEAN_POOL_BASE.replace(
                "refresh_threshold_bps = 10",
                &format!(
                    "refresh_threshold_bps = 10\n\
                     closer_pool = \"0x0000000000000000000000000000000000000003\"\n\
                     floor_ray = \"{floor}\"\n\
                     buffer_ray = \"{buffer}\"\n\
                     window_secs = 60"
                ),
            )
        };
        let err = Config::from_toml(&closer("2000", "1000"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("floor_ray"), "{err}");
        assert!(err.contains("buffer_ray"), "{err}");

        // Equal is fine — a flat fee with no ramp.
        assert!(Config::from_toml(&closer("1000", "1000")).is_ok());
        assert!(Config::from_toml(&closer("1000", "2000")).is_ok());
    }

    #[test]
    fn a_zero_closer_window_is_rejected_at_load() {
        // `fee_and_principal` divides by the window, so zero panics the bot on
        // the first discovered position. Reject it where twap_window_secs is.
        let toml = LEAN_POOL_BASE.replace(
            "refresh_threshold_bps = 10",
            concat!(
                "refresh_threshold_bps = 10\n",
                "closer_pool = \"0x0000000000000000000000000000000000000003\"\n",
                "floor_ray = \"1000000000000000000000000000\"\n",
                "buffer_ray = \"1000000000000000000000000000\"\n",
                "window_secs = 0\n"
            ),
        );
        let err = Config::from_toml(&toml).unwrap_err().to_string();
        assert!(err.contains("window_secs"), "{err}");
        assert!(err.contains("positive"), "{err}");

        // A positive window still loads.
        assert!(Config::from_toml(&toml.replace("window_secs = 0", "window_secs = 60")).is_ok());
    }

    #[test]
    fn a_bid_spread_that_prices_at_zero_is_rejected_at_load() {
        // 10_000 bps takes the bid to zero, which `is_price_usable` drops — the
        // side reads as configured but can never quote.
        let err = Config::from_toml(
            &LEAN_POOL_BASE.replace("buy_offset_bps = 1", "buy_offset_bps = 10000"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("buy_offset_bps"), "{err}");

        // Just under the bound is still a (very wide) usable bid.
        assert!(Config::from_toml(
            &LEAN_POOL_BASE.replace("buy_offset_bps = 1", "buy_offset_bps = 9999")
        )
        .is_ok());
    }

    #[test]
    fn a_zero_sized_side_is_not_postable() {
        // Presence is not a size: the ladder builder finds nothing above the
        // minimum slice and drafts no orders, so `"0"` must not read as a
        // ladder that would post.
        let cfg = Config::from_toml(LEAN_POOL_BASE).unwrap();
        assert!(cfg.pools[0].buy_postable() && cfg.pools[0].sell_postable());

        let zeroed = LEAN_POOL_BASE
            .replace(
                "buy_order_size_debt = \"1000000000\"",
                "buy_order_size_debt = \"0\"",
            )
            .replace(
                "sell_order_size_collateral = \"1000000\"",
                "sell_order_size_collateral = \"0\"",
            );
        let cfg = Config::from_toml(&zeroed).unwrap();
        assert!(
            cfg.pools[0].buy_enabled() && cfg.pools[0].sell_enabled(),
            "presence still holds — approvals and funding key off that"
        );
        assert!(!cfg.pools[0].buy_postable());
        assert!(!cfg.pools[0].sell_postable());

        // "max" is a real size: the live wallet supplies the total.
        let maxed = LEAN_POOL_BASE.replace(
            "buy_order_size_debt = \"1000000000\"",
            "buy_total_liquidity_debt = \"max\"\nbuy_min_slice_debt = \"1000000\"",
        );
        assert!(Config::from_toml(&maxed).unwrap().pools[0].buy_postable());
    }

    #[test]
    fn the_zero_address_is_not_a_token() {
        // It parses, but nothing lives there: every `balanceOf` and `allowance`
        // reads empty, so the pool funds nothing and publishes no level. A
        // half-filled template is exactly how a bot ends up here, and a Start
        // guard that called it live would report a bot quoting nothing.
        const ZERO: &str = "0x0000000000000000000000000000000000000000";
        assert!(Config::from_toml(LEAN_POOL_BASE).unwrap().pools[0].tokens_parse());
        for token in [
            "0x0000000000000000000000000000000000000001", // collateral
            "0x0000000000000000000000000000000000000002", // debt
        ] {
            let toml = LEAN_POOL_BASE.replace(token, ZERO);
            let cfg = Config::from_toml(&toml).unwrap();
            assert!(
                !cfg.pools[0].tokens_parse(),
                "a zero token is a pool that can never quote"
            );
            // Everything gated on the tokens follows: the RFQ book the
            // responder would build, and the taker leg Start counts as live.
            assert!(!cfg.pools[0].rfq_book_buildable());
            assert!(!cfg.pools[0].closer_runnable());
            let taker =
                Config::from_toml(&format!("{toml}\nlimit_taker_enabled = true\n")).unwrap();
            assert!(!taker.pools[0].limit_taker_enabled());
            assert!(!taker.has_independent_leg());
        }
    }

    #[test]
    fn the_ask_ladder_is_not_judged_in_the_wrong_unit() {
        // `sell_total_liquidity_collateral` is collateral atomic units;
        // `sell_min_slice_debt` is debt. `maker::ask_ladder_sizes` converts the
        // total at the live price *before* laddering, so comparing the two raw
        // numbers here is a category error in both directions — and config
        // cannot resolve it, because the price is a tick-time value.
        let ask = |total: &str, min: &str| {
            let toml = LEAN_POOL_BASE.replace(
                "sell_order_size_collateral = \"1000000\"",
                &format!(
                    "sell_total_liquidity_collateral = \"{total}\"\nsell_min_slice_debt = \"{min}\""
                ),
            );
            Config::from_toml(&toml)
                .unwrap_or_else(|e| panic!("config must parse: {e:#}"))
                .pools[0]
                .sell_postable()
        };

        // A total numerically under the slice is *not* dead: a high-priced
        // collateral converts to far more debt than its own count.
        assert!(
            ask("100", "1000"),
            "only the live price decides whether this clears the slice"
        );
        // What no price can rescue: nothing to sell, or no order budget. (A
        // zero slice never reaches the predicate — `validate` rejects it at
        // load — so the `min > 0` arm is belt and braces.)
        assert!(!ask("0", "1000"), "an empty total drafts nothing");
        let no_budget = LEAN_POOL_BASE.replace(
            "sell_order_size_collateral = \"1000000\"",
            "sell_total_liquidity_collateral = \"1000000\"\nsell_min_slice_debt = \"1000\"\nsell_max_orders = 0",
        );
        assert!(
            !Config::from_toml(&no_budget).unwrap().pools[0].sell_postable(),
            "a zero order budget drafts nothing at any price"
        );

        // The bid side shares a unit with its slice, so it still asks the
        // builder directly and a total under one slice really is dead.
        let bid = |total: &str, min: &str| {
            let toml = LEAN_POOL_BASE.replace(
                "buy_order_size_debt = \"1000000000\"",
                &format!("buy_total_liquidity_debt = \"{total}\"\nbuy_min_slice_debt = \"{min}\""),
            );
            Config::from_toml(&toml).unwrap().pools[0].buy_postable()
        };
        assert!(!bid("100", "1000"));
        assert!(bid("1000000", "1000"));
    }

    #[test]
    fn a_zero_closer_pool_is_not_a_closer_leg() {
        // Same as a zero token: it parses, but the subgraph has no positions in
        // it, so `close_pool_once` loops on an empty set forever.
        const CLOSER: &str = concat!(
            "\ncloser_pool = \"{POOL}\"\n",
            "floor_ray = \"1000000000000000000000000000\"\n",
            "buffer_ray = \"1000000000000000000000000000\"\n",
            "window_secs = 60\n"
        );
        let with_pool = |pool: &str| {
            let toml = format!(
                "{}{}",
                LEAN_POOL_BASE.replace(
                    "tick_interval_secs = 5",
                    "tick_interval_secs = 5\nsubgraph_url = \"https://subgraph\"",
                ),
                CLOSER.replace("{POOL}", pool)
            );
            Config::from_toml(&toml).unwrap()
        };
        assert!(with_pool("0x0000000000000000000000000000000000000003").has_independent_leg());
        let zero = with_pool("0x0000000000000000000000000000000000000000");
        assert!(zero.pools[0].closer_enabled(), "presence still holds");
        assert!(!zero.pools[0].closer_runnable());
        assert!(
            !zero.has_independent_leg(),
            "a closer pointed at the zero address never trades"
        );
    }

    #[test]
    fn a_flat_size_above_u128_is_not_postable() {
        // `maker.rs` runs the flat size through `parse_input_liquidity`, which
        // is `u128`-bounded and drops the side on overflow. A value that only
        // parses as `U256` is therefore a side that draws no orders — and for a
        // book-only bot, a Start guard that called it postable would report a
        // running bot posting nothing.
        let over = "340282366920938463463374607431768211456"; // u128::MAX + 1
        let toml = LEAN_POOL_BASE.replace(
            "buy_order_size_debt = \"1000000000\"",
            &format!("buy_order_size_debt = \"{over}\""),
        );
        let cfg = Config::from_toml(&toml).unwrap();
        assert!(
            !cfg.pools[0].buy_postable(),
            "a flat size the quote path cannot parse is not a live ladder"
        );
        // The boundary itself still posts.
        let at_max = LEAN_POOL_BASE.replace(
            "buy_order_size_debt = \"1000000000\"",
            &format!("buy_order_size_debt = \"{}\"", u128::MAX),
        );
        assert!(Config::from_toml(&at_max).unwrap().pools[0].buy_postable());
    }

    #[test]
    fn an_rfq_side_needs_its_spread_and_its_capacity() {
        // `levels_for` destructures `(spread, capacity)` per side and skips the
        // side when either is missing, so a config with buy capacity but no buy
        // spread must not read as quotable. The capacity accessors enforce that
        // themselves — no spread, no capacity — which is what keeps
        // `rfq_has_usable_capacity` honest without re-checking spreads.
        let base = LEAN_POOL_BASE
            .replace("buy_offset_bps = 1\n", "")
            .replace("buy_order_size_debt = \"1000000000\"\n", "")
            .replace("sell_offset_bps = 1\n", "")
            .replace("sell_order_size_collateral = \"1000000\"\n", "");
        let cfg = |extra: &str| {
            Config::from_toml(&format!("{base}{extra}"))
                .unwrap_or_else(|e| panic!("config must parse: {e:#}"))
        };

        // Size with no spread on the same side: the accessor reports no
        // capacity at all, so the side cannot claim to be live.
        let spreadless = cfg("buy_order_size_debt = \"1000000\"\n");
        assert!(matches!(
            spreadless.pools[0].rfq_buy_capacity_debt(),
            Ok(None)
        ));
        assert!(!spreadless.pools[0].rfq_has_usable_capacity());

        // Buy size without buy spread, plus a sell spread with no sell size:
        // neither side is whole, so neither publishes.
        assert!(
            !cfg("buy_order_size_debt = \"1000000\"\nsell_offset_bps = 1\n").pools[0]
                .rfq_has_usable_capacity()
        );

        // A spread with no size is not a side either.
        assert!(!cfg("buy_offset_bps = 1\n").pools[0].rfq_has_usable_capacity());

        // One complete side is enough.
        assert!(
            cfg("buy_offset_bps = 1\nbuy_order_size_debt = \"1000000\"\n").pools[0]
                .rfq_has_usable_capacity()
        );
        assert!(
            cfg("sell_offset_bps = 1\nsell_order_size_collateral = \"1000000\"\n").pools[0]
                .rfq_has_usable_capacity()
        );
    }

    #[test]
    fn a_zero_validation_contract_is_not_quotable() {
        // The venue's `validateReply` requires the deployed preferred-filler
        // validator and rejects anything else as `unbound_order`, so a zero
        // address is a responder that connects, publishes levels, and never
        // lands a quote — the panel would call it running.
        const RFQ: &str = concat!(
            "\n[rfq]\nenabled = true\n",
            "url = \"wss://api.textilecredit.com/v2/maker/stream\"\n",
            "maker_id = \"mk_test\"\n",
            "validation_contract = \"{ADDR}\"\n"
        );
        let with_contract = |addr: &str| format!("{LEAN_POOL_BASE}{}", RFQ.replace("{ADDR}", addr));

        let real = "0x00000000000000000000000000000000000000aa";
        let cfg = Config::from_toml(&with_contract(real)).expect("a real validator loads");
        assert!(cfg.rfq_quotable());

        // The shipped templates carry the zero address in their commented
        // `[rfq]` block, so uncommenting it lands here.
        let zero = "0x0000000000000000000000000000000000000000";
        let err = Config::from_toml(&with_contract(zero))
            .expect_err("a zero validator must not load")
            .to_string();
        assert!(err.contains("validation_contract"), "{err}");
        assert!(err.contains("unbound_order"), "{err}");

        // And the predicate agrees for a config that never went through
        // `validate` — the panel's Start guard reads it directly.
        let mut hand_edited = cfg;
        hand_edited.rfq.as_mut().unwrap().validation_contract = zero.to_string();
        assert!(
            !hand_edited.rfq_quotable(),
            "a bot that can never land a quote is not a live RFQ leg"
        );
    }

    #[test]
    fn an_unusable_subgraph_url_is_not_a_closer_leg() {
        const CLOSER_FIELDS: &str = concat!(
            "\ncloser_pool = \"0x0000000000000000000000000000000000000003\"\n",
            "floor_ray = \"1000000000000000000000000000\"\n",
            "buffer_ray = \"1000000000000000000000000000\"\n",
            "window_secs = 60\n"
        );
        let with_url = |url: &str| {
            format!(
                "{}{CLOSER_FIELDS}",
                LEAN_POOL_BASE.replace(
                    "tick_interval_secs = 5",
                    &format!("tick_interval_secs = 5\nsubgraph_url = \"{url}\""),
                )
            )
        };

        // `Discoverer::new` validates nothing, so a non-URL would build a
        // discoverer whose every request fails at send time. Refuse it at load
        // rather than run a closer that can never trade.
        let err = Config::from_toml(&with_url("not-a-url"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("subgraph_url"),
            "load must name the bad field, got {err}"
        );
        assert!(Config::from_toml(&with_url("ftp://subgraph")).is_err());
        // Remote cleartext is the feed's MITM exposure, same answer.
        assert!(Config::from_toml(&with_url("http://subgraph")).is_err());

        // The predicate agrees for a config that never went through validate.
        let mut cfg = Config::from_toml(&with_url("https://subgraph")).unwrap();
        assert!(cfg.has_independent_leg());
        cfg.subgraph_url = Some("not-a-url".to_string());
        assert!(
            !cfg.has_independent_leg(),
            "an unreachable subgraph is not a leg Start may count"
        );
    }

    #[test]
    fn a_ladder_that_drafts_no_orders_is_not_postable() {
        // `balanced_ladder` returns nothing when the total is under one slice,
        // when the slice is zero, or when the order budget is zero. The
        // predicate asks the builder rather than re-deriving those rules.
        let ladder = |total: &str, min: &str, max_orders: &str| {
            let toml = LEAN_POOL_BASE.replace(
                "buy_order_size_debt = \"1000000000\"",
                &format!(
                    "buy_total_liquidity_debt = \"{total}\"\nbuy_min_slice_debt = \"{min}\"\n{max_orders}"
                ),
            );
            Config::from_toml(&toml)
                .unwrap_or_else(|e| panic!("config must parse: {e:#}"))
                .pools[0]
                .buy_postable()
        };

        assert!(ladder("1000000", "1000", ""), "a real ladder posts");
        assert!(
            !ladder("100", "1000", ""),
            "a total under one slice drafts nothing"
        );
        assert!(
            !ladder("1000000", "1000", "buy_max_orders = 0"),
            "a zero order budget drafts nothing"
        );
        // `balanced_ladder`'s third dead case, a zero minimum slice, can't get
        // this far — `parse_min_slice_debt` rejects it at load.
        let zero_slice = LEAN_POOL_BASE.replace(
            "buy_order_size_debt = \"1000000000\"",
            "buy_total_liquidity_debt = \"1000000\"\nbuy_min_slice_debt = \"0\"",
        );
        assert!(Config::from_toml(&zero_slice)
            .unwrap_err()
            .to_string()
            .contains("greater than zero"));
    }

    #[test]
    fn one_unbuildable_pool_makes_the_whole_bot_unquotable() {
        // `build_runtime` collects `book_from_pool` over every pool with `?`,
        // so a malformed extra pool aborts the responder even though it has no
        // RFQ sides of its own. One good pool is not enough.
        let second = LEAN_POOL_BASE
            .split("[[pools]]")
            .nth(1)
            .expect("base has a pool");
        let two_pools = format!("{LEAN_POOL_BASE}\n[[pools]]{second}\n{RFQ_BLOCK}");
        assert!(Config::from_toml(&two_pools).unwrap().rfq_quotable());

        let broken_second = format!(
            "{LEAN_POOL_BASE}\n[[pools]]{}\n{RFQ_BLOCK}",
            second.replace(
                "collateral = \"0x0000000000000000000000000000000000000001\"",
                "collateral = \"0xnope\"",
            )
        );
        let cfg = Config::from_toml(&broken_second).unwrap();
        assert!(cfg.pools[0].rfq_has_usable_capacity(), "pool 1 is fine");
        assert!(!cfg.pools[1].rfq_book_buildable(), "pool 2 is not");
        assert!(
            !cfg.rfq_quotable(),
            "a pool that aborts build_runtime takes the whole responder with it"
        );
    }

    #[test]
    fn a_zero_rfq_capacity_is_not_quotable() {
        // "0" resolves to Some(Exact(0)): present, but the responder omits the
        // level and rejects every request against it.
        let zero_buy = LEAN_POOL_BASE.replace("sell_offset_bps = 1", "").replace(
            "buy_order_size_debt = \"1000000000\"",
            "buy_total_liquidity_debt = \"0\"",
        );
        let cfg = Config::from_toml(&format!("{zero_buy}\n{RFQ_BLOCK}")).unwrap();
        assert!(matches!(
            cfg.pools[0].rfq_buy_capacity_debt(),
            Ok(Some(RfqCapacity::Exact(_)))
        ));
        assert!(cfg.rfq_active());
        assert!(
            !cfg.rfq_quotable(),
            "a zero capacity is the same as no side at all"
        );
    }

    #[test]
    fn rfq_quotable_needs_a_side_that_can_actually_answer() {
        // `rfq_active` only asks whether the responder spawns. A pool with no
        // spread yields a CorridorBook with both capacities None: it publishes
        // no usable levels and rejects every request.
        let with_rfq =
            |pool: &str| Config::from_toml(&format!("{pool}\n{RFQ_BLOCK}")).expect("config parses");
        assert!(with_rfq(LEAN_POOL_BASE).rfq_quotable());

        let no_spreads = LEAN_POOL_BASE
            .replace("buy_offset_bps = 1", "")
            .replace("sell_offset_bps = 1", "");
        let cfg = with_rfq(&no_spreads);
        assert!(cfg.rfq_active(), "the responder would still spawn");
        assert!(
            !cfg.rfq_quotable(),
            "but it can answer nothing, so Start must not count it"
        );
    }

    #[test]
    fn vault_mode_requires_the_ladder_off() {
        // The ladder now has to be asked for, so the failing case is explicit.
        let ladder_on = LEAN_POOL_BASE.replace(
            "tick_interval_secs = 5",
            "tick_interval_secs = 5\nbook_enabled = true",
        );
        let on = format!(
            "{ladder_on}\n[vault]\naddress = \"0x00000000000000000000000000000000000000aa\"\n"
        );
        let err = Config::from_toml(&on).expect_err("vault + an explicit ladder must fail");
        assert!(err.to_string().contains("book_enabled"));

        // And the default now satisfies the rule on its own.
        let defaulted = format!(
            "{LEAN_POOL_BASE}\n[vault]\naddress = \"0x00000000000000000000000000000000000000aa\"\n"
        );
        Config::from_toml(&defaulted).expect("vault + defaulted (off) ladder parses");

        let off = LEAN_POOL_BASE.replace(
            "tick_interval_secs = 5",
            "tick_interval_secs = 5\nbook_enabled = false",
        );
        let ok =
            format!("{off}\n[vault]\naddress = \"0x00000000000000000000000000000000000000aa\"\n");
        let cfg = Config::from_toml(&ok).expect("vault + book off parses");
        assert_eq!(
            cfg.vault.as_ref().unwrap().address.to_lowercase(),
            "0x00000000000000000000000000000000000000aa"
        );
        assert!(cfg.vault.as_ref().unwrap().order_executor.is_none());
    }

    #[test]
    fn vault_order_executor_is_optional_and_checked() {
        let base = LEAN_POOL_BASE.replace(
            "tick_interval_secs = 5",
            "tick_interval_secs = 5\nbook_enabled = false",
        );
        let vault = |executor: &str| {
            format!(
                "{base}\n[vault]\naddress = \"0x00000000000000000000000000000000000000aa\"\n\
                 order_executor = \"{executor}\"\n"
            )
        };

        let cfg = Config::from_toml(&vault("0x00000000000000000000000000000000000000ee"))
            .expect("vault + executor parses");
        assert_eq!(
            cfg.vault.unwrap().order_executor.unwrap().to_lowercase(),
            "0x00000000000000000000000000000000000000ee"
        );

        let zero = Config::from_toml(&vault("0x0000000000000000000000000000000000000000"))
            .expect_err("a zero executor must fail");
        assert!(zero.to_string().contains("order_executor"));

        let self_ref = Config::from_toml(&vault("0x00000000000000000000000000000000000000aa"))
            .expect_err("the vault is not its own executor");
        assert!(self_ref.to_string().contains("vault itself"));

        let junk = Config::from_toml(&vault("not-an-address")).expect_err("junk must fail");
        assert!(junk.to_string().contains("order_executor"));
    }

    #[test]
    fn book_enabled_defaults_off_and_can_be_turned_on() {
        let cfg = Config::from_toml(LEAN_POOL_BASE).unwrap();
        assert!(
            !cfg.book_enabled,
            "omitted book_enabled must leave the ladder off"
        );

        // Root-level key — appending after [[pools]] would land on the pool.
        let on = LEAN_POOL_BASE.replace(
            "tick_interval_secs = 5",
            "tick_interval_secs = 5\nbook_enabled = true",
        );
        assert!(Config::from_toml(&on).unwrap().book_enabled);

        let off = LEAN_POOL_BASE.replace(
            "tick_interval_secs = 5",
            "tick_interval_secs = 5\nbook_enabled = false",
        );
        assert!(!Config::from_toml(&off).unwrap().book_enabled);
    }

    #[test]
    fn leftover_gate_tokens_still_parse() {
        let toml = format!(
            "{LEAN_POOL_BASE}\n[experimental]\nrfq_panel = \"nope\"\nrfq_default = \"nope\"\n"
        );
        let cfg = Config::from_toml(&toml).unwrap();
        assert!(cfg.rfq_panel_unlocked());
        assert!(cfg.rfq_default_unlocked());
    }

    const RFQ_BLOCK: &str = r#"
        [rfq]
        enabled = true
        url = "wss://api.textilecredit.com/v2/maker/stream"
        maker_id = "mk_test"
        validation_contract = "0x00000000000000000000000000000000000000aa"
    "#;

    #[test]
    fn rfq_is_inert_unless_enabled() {
        // Block present but disabled → inactive.
        let toml = format!(
            "{LEAN_POOL_BASE}\n{}",
            RFQ_BLOCK.replace("enabled = true", "enabled = false")
        );
        let cfg = Config::from_toml(&toml).unwrap();
        assert!(!cfg.rfq_active());

        // Enabled + a pool → active. No rfq_corridor label required.
        let toml = format!("{LEAN_POOL_BASE}\n{RFQ_BLOCK}");
        let cfg = Config::from_toml(&toml).unwrap();
        assert!(cfg.rfq_active());
        assert_eq!(
            cfg.rfq.as_ref().unwrap().api_key_env,
            "STITCH_RFQ_API_KEY",
            "the api key env var name has a default"
        );
    }

    #[test]
    fn rfq_api_key_env_cannot_name_another_secret() {
        // The loader reads `{api_key_env}_FILE`, and the panel gives every bot
        // `STITCH_PRIVATE_KEY_FILE` (or an MPC `*_FILE`). A file that could
        // pick the name could hand the signer's secret to `[rfq].url`.
        let base = format!("{LEAN_POOL_BASE}\n{RFQ_BLOCK}");
        let with = |name: &str| base.replace("[rfq]", &format!("[rfq]\napi_key_env = {name:?}"));

        for hostile in [
            "STITCH_PRIVATE_KEY",
            "MPCVAULT_API_TOKEN",
            "TURNKEY_API_PRIVATE_KEY",
            "FIREBLOCKS_API_PRIVATE_KEY",
            "STITCH_MAKER_API_KEY",
        ] {
            let err = format!("{:#}", Config::from_toml(&with(hostile)).unwrap_err());
            assert!(err.contains("[rfq].api_key_env"), "{hostile}: {err}");
        }

        // Left out, or spelled out as the default, still loads.
        assert!(Config::from_toml(&base).is_ok());
        assert!(Config::from_toml(&with("STITCH_RFQ_API_KEY")).is_ok());

        // A disabled block is inert, as with every other [rfq] rule.
        let off = with("STITCH_PRIVATE_KEY").replace("enabled = true", "enabled = false");
        assert!(Config::from_toml(&off).is_ok());
    }

    #[test]
    fn an_enabled_rfq_block_is_validated() {
        let base = format!(
            "{}\nrfq_corridor = \"cngn-usdt\"\n{RFQ_BLOCK}",
            LEAN_POOL_BASE
        );
        let bad_url = base.replace("wss://api.textilecredit.com/v2/maker/stream", "https://x");
        assert!(Config::from_toml(&bad_url)
            .unwrap_err()
            .to_string()
            .contains("[rfq].url"));

        let remote_ws = base.replace(
            "wss://api.textilecredit.com/v2/maker/stream",
            "ws://api.textilecredit.com/v2/maker/stream",
        );
        let err = Config::from_toml(&remote_ws).unwrap_err().to_string();
        assert!(
            err.contains("localhost"),
            "remote ws:// must be rejected, got {err}"
        );

        let local_ws = base.replace(
            "wss://api.textilecredit.com/v2/maker/stream",
            "ws://localhost:10000/v2/maker/stream",
        );
        assert!(Config::from_toml(&local_ws).is_ok());

        let bad_contract = base.replace(
            "0x00000000000000000000000000000000000000aa",
            "not-an-address",
        );
        assert!(
            format!("{:#}", Config::from_toml(&bad_contract).unwrap_err())
                .contains("validation_contract")
        );
    }

    #[test]
    fn rfq_allowed_takers_parse_into_a_deduplicated_set() {
        let base = format!("{LEAN_POOL_BASE}\n{RFQ_BLOCK}");
        let cfg = Config::from_toml(&base).unwrap();
        assert_eq!(cfg.rfq.as_ref().unwrap().allowed_takers().unwrap(), None);

        let listed = base.replace(
            "[rfq]",
            "[rfq]\nallowed_takers = [\n  \"0x00000000000000000000000000000000000000AB\",\n  \
             \" 0x00000000000000000000000000000000000000ab \",\n  \
             \"0x00000000000000000000000000000000000000cd\",\n]",
        );
        let set = Config::from_toml(&listed)
            .unwrap()
            .rfq
            .unwrap()
            .allowed_takers()
            .unwrap()
            .expect("a listed key is a restriction");
        let expected: std::collections::BTreeSet<alloy_primitives::Address> = [
            "0x00000000000000000000000000000000000000ab",
            "0x00000000000000000000000000000000000000cd",
        ]
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
        assert_eq!(set, expected);
    }

    const DESK_URL: &str = "https://api.textilecredit.com/price?otc=tradepal&pair=cngn-usdt";
    const DESK_TAKER: &str = "0x00000000000000000000000000000000000000ab";

    /// `RFQ_BLOCK` with one desk feed, `extra` lines appended to it.
    fn desk_toml(extra: &str) -> String {
        format!(
            "{LEAN_POOL_BASE}\n{RFQ_BLOCK}\n[[rfq.desk_feeds]]\nfeed_url = \"{DESK_URL}\"\n\
             takers = [\"{DESK_TAKER}\"]\n{extra}"
        )
    }

    fn desk_err(toml: &str) -> String {
        format!("{:#}", Config::from_toml(toml).unwrap_err())
    }

    #[test]
    fn a_desk_feed_parses_with_its_defaults_and_its_caps() {
        let cfg = Config::from_toml(&desk_toml("")).unwrap();
        let feeds = cfg.rfq.as_ref().unwrap().desk_feeds().unwrap();
        assert_eq!(feeds.len(), 1);
        assert_eq!(feeds[0].feed_url, DESK_URL);
        assert_eq!(feeds[0].takers.len(), 1);
        assert_eq!(feeds[0].max_deviation_bps, DEFAULT_DESK_MAX_DEVIATION_BPS);
        assert_eq!(feeds[0].max_order_debt, None);

        let capped = Config::from_toml(&desk_toml(
            "max_deviation_bps = 50\nmax_order_debt = \"100000000000000000000000\"\n",
        ))
        .unwrap();
        let feed = &capped.rfq.unwrap().desk_feeds().unwrap()[0];
        assert_eq!(feed.max_deviation_bps, 50);
        assert_eq!(
            feed.max_order_debt,
            Some(U256::from(100_000u64) * U256::from(10u64).pow(U256::from(18u64)))
        );

        let none = Config::from_toml(&format!("{LEAN_POOL_BASE}\n{RFQ_BLOCK}")).unwrap();
        assert!(none.rfq.unwrap().desk_feeds().unwrap().is_empty());
    }

    #[test]
    fn a_desk_feed_refuses_bad_takers_urls_and_caps() {
        let with_takers = |list: &str| desk_toml("").replace(&format!("[\"{DESK_TAKER}\"]"), list);
        assert!(desk_err(&with_takers("[]")).contains("takers is empty"));
        assert!(desk_err(&with_takers("[\"0x12\"]")).contains("takers[0] is not a valid address"));
        assert!(desk_err(&with_takers(
            "[\"0x0000000000000000000000000000000000000000\"]"
        ))
        .contains("zero address"));

        let with_url = |url: &str| desk_toml("").replace(DESK_URL, url);
        assert!(
            desk_err(&with_url("http://api.example/price?otc=k&pair=cngn-usdt"))
                .contains("http:// only on localhost")
        );
        assert!(desk_err(&with_url("https://api.example/price?otc=k")).contains("pair="));
        assert!(desk_err(&with_url("not a url")).contains("feed_url"));

        assert!(desk_err(&desk_toml("max_order_debt = \"0\"\n")).contains("is zero"));
        assert!(desk_err(&desk_toml("max_order_debt = \"1e24\"\n")).contains("decimal amount"));
        assert!(desk_err(&desk_toml("max_deviation_bps = 10001\n")).contains("at most 10000"));
        let typo = desk_err(&desk_toml("max_order_dept = \"1\"\n"));
        assert!(typo.contains("max_order_dept"), "{typo}");
        // Refused while RFQ is off too: the switch must not turn a bad list live.
        let off = desk_toml("").replacen("enabled = true", "enabled = false", 1);
        assert!(desk_err(&off.replace(&format!("[\"{DESK_TAKER}\"]"), "[]")).contains("takers"));
    }

    #[test]
    fn a_rejected_feed_url_never_shows_its_key() {
        let no_pair = DeskFeedConfig {
            feed_url: "https://api.x/price?otc=otc-secret".into(),
            takers: vec!["0x00000000000000000000000000000000000000ab".into()],
            max_deviation_bps: None,
            max_order_debt: None,
        };
        let err = format!("{:#}", no_pair.parse(0).unwrap_err());
        assert!(err.contains("must name its pair"), "{err}");
        assert!(!err.contains("otc-secret"), "{err}");
        let remote = assert_feed_url_with("http://api.x/price?otc=otc-secret&pair=a-b", "f", false)
            .unwrap_err();
        assert!(!format!("{remote:#}").contains("otc-secret"), "{remote:#}");
        let garbled = assert_feed_url_with("not a url?otc=otc-secret", "f", false).unwrap_err();
        assert!(
            !format!("{garbled:#}").contains("otc-secret"),
            "{garbled:#}"
        );
    }

    #[test]
    fn a_desk_feed_has_one_spelling_and_one_entry_per_desk() {
        let base = "https://api.x/price?otc=k1&pair=cngn-usdt";
        assert_eq!(
            canonical_feed_url("https://api.x/price?pair=cngn-usdt&otc=k1#x"),
            base
        );
        assert_eq!(canonical_feed_url(base), base);
        // Aliases of one desk: reordered, a fragment, an extra parameter.
        for alias in [
            "https://api.x/price?pair=cngn-usdt&otc=k1",
            "https://api.x/price?otc=k1&pair=cngn-usdt#again",
            "https://api.x/price?otc=k1&pair=cngn-usdt&v=2",
        ] {
            assert_eq!(
                desk_feed_identity(alias),
                desk_feed_identity(base),
                "{alias}"
            );
        }
        assert_ne!(
            desk_feed_identity("https://api.x/price?otc=k2&pair=cngn-usdt"),
            desk_feed_identity(base)
        );
    }

    #[test]
    fn desk_feeds_refuse_the_ladder_a_shared_wallet_and_a_repeated_feed() {
        let ladder = desk_toml("").replace(
            "tick_interval_secs = 5",
            "tick_interval_secs = 5\nbook_enabled = true",
        );
        assert!(desk_err(&ladder).contains("book_enabled = true"));

        let second = |url: &str, taker: &str| {
            desk_toml(&format!(
                "\n[[rfq.desk_feeds]]\nfeed_url = \"{url}\"\ntakers = [\"{taker}\"]\n"
            ))
        };
        let other_url = "https://api.textilecredit.com/price?otc=other&pair=cngn-usdt";
        let shared = desk_err(&second(other_url, DESK_TAKER));
        assert!(shared.contains("a wallet belongs to one desk"), "{shared}");
        let repeated = desk_err(&second(
            DESK_URL,
            "0x00000000000000000000000000000000000000cd",
        ));
        assert!(repeated.contains("repeats the feed_url"), "{repeated}");
        // The same desk spelled differently is still the same desk.
        for alias in [format!("{DESK_URL}#again"), format!("{DESK_URL}&v=2")] {
            let err = desk_err(&second(
                &alias,
                "0x00000000000000000000000000000000000000cd",
            ));
            assert!(err.contains("reads the same desk"), "{alias}: {err}");
        }
        Config::from_toml(&second(
            other_url,
            "0x00000000000000000000000000000000000000cd",
        ))
        .expect("two desks, two wallets");
    }

    #[test]
    fn desk_takers_must_be_on_the_allowlist_when_there_is_one() {
        let listed = |taker: &str| {
            desk_toml("").replace("[rfq]", &format!("[rfq]\nallowed_takers = [\"{taker}\"]"))
        };
        Config::from_toml(&listed(DESK_TAKER)).expect("desk wallet on the list");
        let err = desk_err(&listed("0x00000000000000000000000000000000000000cd"));
        assert!(err.contains("not on [rfq].allowed_takers"), "{err}");
    }

    #[test]
    fn a_desk_feed_is_as_fresh_as_a_pool_on_the_same_url() {
        let cfg = Config::from_toml(&desk_toml("")).unwrap();
        let feed = FeedConfig {
            staleness_secs: 900,
            ..cfg.feed.clone()
        };
        assert_eq!(
            desk_feed_staleness_secs(&feed, DESK_URL),
            RFQ_MAX_STALENESS_SECS
        );
        assert_eq!(
            desk_feed_staleness_secs(&feed, "https://api.example/price?pair=weth-usdt"),
            RFQ_DEFAULT_STALENESS_SECS
        );
        // The ladder's window still bounds it, as it bounds a pool.
        assert_eq!(desk_feed_staleness_secs(&cfg.feed, DESK_URL), 30);
    }

    #[test]
    fn rfq_allowed_takers_stop_at_the_venues_cap() {
        let base = format!("{LEAN_POOL_BASE}\n{RFQ_BLOCK}");
        // `n` distinct takers, plus `dupes` repeats of the first.
        let with = |n: usize, dupes: usize| {
            let takers = (1..=n)
                .chain(std::iter::repeat_n(1, dupes))
                .map(|i| format!("\"{i:#042x}\""))
                .collect::<Vec<_>>()
                .join(", ");
            base.replace("[rfq]", &format!("[rfq]\nallowed_takers = [{takers}]"))
        };
        let at_cap = Config::from_toml(&with(MAX_ALLOWED_TAKERS, 5))
            .expect("duplicates don't count toward the cap");
        let set = at_cap.rfq.unwrap().allowed_takers().unwrap().unwrap();
        assert_eq!(set.len(), MAX_ALLOWED_TAKERS);

        let over = format!(
            "{:#}",
            Config::from_toml(&with(MAX_ALLOWED_TAKERS + 1, 0)).unwrap_err()
        );
        assert!(over.contains("the venue accepts at most 100"), "{over}");
    }

    #[test]
    fn rfq_allowed_takers_refuse_bad_lists_and_the_public_ladder() {
        let base = format!("{LEAN_POOL_BASE}\n{RFQ_BLOCK}");
        let with = |list: &str| base.replace("[rfq]", &format!("[rfq]\nallowed_takers = {list}"));
        let err = |toml: &str| format!("{:#}", Config::from_toml(toml).unwrap_err());

        assert!(err(&with("[]")).contains("omit allowed_takers to quote every taker"));
        assert!(err(&with("[\"0x12\"]")).contains("[rfq].allowed_takers[0]"));
        assert!(err(&with(
            "[\"0x00000000000000000000000000000000000000ab\", \"nope\"]"
        ))
        .contains("[rfq].allowed_takers[1]"));
        assert!(
            err(&with("[\"0x0000000000000000000000000000000000000000\"]")).contains("zero address")
        );

        let one = with("[\"0x00000000000000000000000000000000000000ab\"]");
        Config::from_toml(&one).expect("one taker, ladder off by default");
        let ladder = one.replace(
            "tick_interval_secs = 5",
            "tick_interval_secs = 5\nbook_enabled = true",
        );
        assert!(err(&ladder).contains("book_enabled"));

        // Unlike the other [rfq] rules, a disabled block is still checked, so
        // flipping RFQ on can never be what turns a bad list live.
        let off = with("[]").replace("enabled = true", "enabled = false");
        assert!(err(&off).contains("allowed_takers"));
    }

    #[test]
    fn rfq_capacity_accepts_max_as_live_wallet() {
        // The LEAN_POOL_BASE pool sizes both sides with flat order sizes, so
        // those are exact capacities.
        let toml = format!(
            "{}\nrfq_corridor = \"cngn-usdt\"\n{RFQ_BLOCK}",
            LEAN_POOL_BASE
        );
        let cfg = Config::from_toml(&toml).unwrap();
        let pool = &cfg.pools[0];
        assert_eq!(
            pool.rfq_buy_capacity_debt().unwrap(),
            Some(RfqCapacity::Exact(U256::from(1_000_000_000u64)))
        );
        assert_eq!(
            pool.rfq_sell_capacity_collateral().unwrap(),
            Some(RfqCapacity::Exact(U256::from(1_000_000u64)))
        );

        // A ladder total wins over the flat size when both are set.
        let toml = format!(
            "{}\nbuy_total_liquidity_debt = \"5000000000\"\nbuy_min_slice_debt = \"10000000\"\nrfq_corridor = \"cngn-usdt\"\n{RFQ_BLOCK}",
            LEAN_POOL_BASE
        );
        let cfg = Config::from_toml(&toml).unwrap();
        assert_eq!(
            cfg.pools[0].rfq_buy_capacity_debt().unwrap(),
            Some(RfqCapacity::Exact(U256::from(5_000_000_000u64)))
        );

        // `max` is the live-wallet policy — same sentinel the ladder uses.
        let toml = format!(
            "{}\nbuy_total_liquidity_debt = \"max\"\nbuy_min_slice_debt = \"10000000\"\nrfq_corridor = \"cngn-usdt\"\n{RFQ_BLOCK}",
            LEAN_POOL_BASE
        );
        let cfg = Config::from_toml(&toml).unwrap();
        assert_eq!(
            cfg.pools[0].rfq_buy_capacity_debt().unwrap(),
            Some(RfqCapacity::Wallet)
        );

        // A side with no spread simply doesn't quote over RFQ.
        let toml = format!(
            "{}\nrfq_corridor = \"cngn-usdt\"\n{RFQ_BLOCK}",
            LEAN_POOL_BASE.replace("sell_offset_bps = 1", "")
        );
        let cfg = Config::from_toml(&toml).unwrap();
        assert_eq!(cfg.pools[0].rfq_sell_capacity_collateral().unwrap(), None);
    }

    #[test]
    fn a_side_without_a_size_or_spread_is_disabled() {
        let toml = r#"
            chain_id = 8453
            rpc_url = "http://x"
            indexer_url = "http://x"
            permit2 = "0x0000000000000000000000000000000000000000"
            reactor = "0x0000000000000000000000000000000000000000"
            tick_interval_secs = 5
            [feed]
            url = "https://x"
            staleness_secs = 30
            [[pools]]
            collateral = "0x0000000000000000000000000000000000000001"
            collateral_decimals = 18
            debt = "0x0000000000000000000000000000000000000002"
            debt_decimals = 6
            buy_offset_bps = 150
            buy_order_size_debt = "1000000000"
            ttl_secs = 60
            refresh_threshold_bps = 10
        "#;
        let cfg = Config::from_toml(toml).expect("buy-only config parses");
        assert!(cfg.pools[0].buy_enabled());
        assert!(!cfg.pools[0].sell_enabled());
    }

    #[test]
    fn remote_cleartext_feed_urls_are_rejected() {
        assert!(assert_feed_url("https://api.textilecredit.com/price", "[feed].url").is_ok());
        assert!(assert_feed_url("http://localhost/feed", "[feed].url").is_ok());
        assert!(assert_feed_url("http://127.0.0.1/feed", "[feed].url").is_ok());
        assert!(assert_feed_url("http://[::1]/feed", "[feed].url").is_ok());
        let err = assert_feed_url("http://8.8.8.8/feed", "[feed].url")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("localhost"),
            "remote http:// must be rejected, got {err}"
        );
        assert!(assert_feed_url("http://192.168.1.10/feed", "[feed].url").is_err());

        let toml = LEAN_POOL_BASE.replace("url = \"https://x\"", "url = \"http://8.8.8.8/feed\"");
        let err = Config::from_toml(&toml).unwrap_err().to_string();
        assert!(
            err.contains("[feed].url"),
            "config load must reject a remote cleartext feed, got {err}"
        );
    }

    fn feed(staleness_secs: u64, rfq_staleness: Option<u64>) -> FeedConfig {
        FeedConfig {
            url: "https://x".into(),
            staleness_secs,
            rfq_staleness_secs: rfq_staleness,
        }
    }

    #[test]
    fn rfq_caps_staleness_without_rejecting_a_900s_template() {
        // A 900s ladder template that says nothing about RFQ gets the tight
        // default, not the ceiling. This is the whole point of the per-feed
        // split: raising the ceiling for cNGN must not widen anything else.
        assert_eq!(
            rfq_staleness_secs(&feed(900, None)),
            RFQ_DEFAULT_STALENESS_SECS
        );
        // A feed that opts in gets what it asked for...
        assert_eq!(rfq_staleness_secs(&feed(900, Some(240))), 240);
        // ...but never past the ceiling.
        assert_eq!(
            rfq_staleness_secs(&feed(900, Some(3_600))),
            RFQ_MAX_STALENESS_SECS
        );
        // And the ladder's own window still wins when it is tighter — quoting
        // firm off a mark the ladder itself considers dead makes no sense.
        assert_eq!(rfq_staleness_secs(&feed(30, Some(240))), 30);
        assert_eq!(rfq_staleness_secs(&feed(30, None)), 30);

        let toml = format!(
            "{}\nrfq_corridor = \"cngn-usdt\"\n{RFQ_BLOCK}",
            LEAN_POOL_BASE.replace("staleness_secs = 30", "staleness_secs = 900")
        );
        let cfg = Config::from_toml(&toml).unwrap();
        assert_eq!(cfg.feed.staleness_secs, 900);
        assert_eq!(cfg.feed.rfq_staleness_secs, None);
        assert_eq!(
            rfq_staleness_secs(&cfg.feed),
            RFQ_DEFAULT_STALENESS_SECS,
            "a template that never mentions rfq_staleness_secs must stay tight"
        );
        assert!(cfg.rfq_active());
    }

    /// Bots deployed before `rfq_staleness_secs` existed have configs that
    /// never mention it, and upgrading Stitch does not rewrite a mounted
    /// `stitch.toml`. Without an inferred default those makers would take the
    /// tight 60s on upgrade and go dark between samples — the original bug,
    /// reintroduced by the fix for it.
    #[test]
    fn an_existing_cngn_config_keeps_its_window_without_being_edited() {
        let cngn = "https://api.textilecredit.com/price?chainId=56&pair=cngn-usdt";
        assert_eq!(
            rfq_staleness_secs(&feed(900, None)),
            RFQ_DEFAULT_STALENESS_SECS,
            "a feed we know nothing about still gets the tight window"
        );
        assert_eq!(
            rfq_staleness_secs(&FeedConfig {
                url: cngn.into(),
                staleness_secs: 900,
                rfq_staleness_secs: None,
            }),
            RFQ_MAX_STALENESS_SECS
        );
    }

    /// The inference keys on the pair, not the host, because the pair is what
    /// selects the publisher — every corridor shares the same `/price` shape.
    #[test]
    fn only_live_fetched_pairs_infer_the_tight_window() {
        let with = |url: &str| {
            rfq_staleness_secs(&FeedConfig {
                url: url.into(),
                staleness_secs: 900,
                rfq_staleness_secs: None,
            })
        };
        let host = "https://api.textilecredit.com/price?chainId=1";
        // Live-fetched: the mark is seconds old, so the tight window holds.
        for pair in LIVE_FETCHED_PAIRS {
            assert_eq!(
                with(&format!("{host}&pair={pair}")),
                RFQ_DEFAULT_STALENESS_SECS,
                "{pair} is live-fetched and must not take the sampler window"
            );
        }
        // Cron-sampled: the minute sampler, and a custom HTTPS feed the
        // handler coalesces to one upstream fetch a minute.
        for pair in ["cngn-usdt", "CNGN-USDC", "usdc-zaru", "wcngn-usdt"] {
            assert_eq!(
                with(&format!("{host}&pair={pair}")),
                RFQ_MAX_STALENESS_SECS,
                "{pair} is restamped on a cron and needs the margin"
            );
        }
        // A private pair's keyed URL (`/price?pair=idr-usdt-xe&key=…`) is
        // still read by its pair: XE is collected once a minute and stamped
        // with XE's own minute, so it needs the sampler window too.
        assert_eq!(
            with(&format!("{host}&pair=idr-usdt-xe&key=k_123")),
            RFQ_MAX_STALENESS_SECS
        );
        // A feed that names no pair is not Textile's `/price`, so we have no
        // cadence to reason from and must not widen it.
        assert_eq!(with(host), RFQ_DEFAULT_STALENESS_SECS);
        assert_eq!(
            with("https://rates.example.com/v1/zar"),
            RFQ_DEFAULT_STALENESS_SECS
        );
        // Explicit config still beats the inference, in both directions.
        assert_eq!(
            rfq_staleness_secs(&FeedConfig {
                url: format!("{host}&pair=cngn-usdt"),
                staleness_secs: 900,
                rfq_staleness_secs: Some(60),
            }),
            60
        );
    }

    /// A bot can carry pools on differently paced feeds. The window has to
    /// follow the pool's feed, or one cNGN pool widens the whole bot.
    #[test]
    fn a_pool_on_its_own_feed_does_not_inherit_the_bot_window() {
        let cngn_feed = FeedConfig {
            url: "https://api.textilecredit.com/price?chainId=56&pair=cngn-usdt".into(),
            staleness_secs: 900,
            rfq_staleness_secs: Some(240),
        };
        let toml = format!(
            "{}\nrfq_corridor = \"cngn-usdt\"\n{RFQ_BLOCK}",
            LEAN_POOL_BASE.replace("staleness_secs = 30", "staleness_secs = 900")
        );
        let cfg = Config::from_toml(&toml).unwrap();
        let mut pool = cfg.pools[0].clone();

        // No override: the pool is on the bot's feed, so it takes its window.
        assert_eq!(rfq_staleness_secs_for_pool(&cngn_feed, &pool), 240);

        // Its own live-fetched feed: tight, even though the bot is on 240.
        pool.feed_url = Some("https://api.textilecredit.com/price?chainId=1&pair=weth-usdt".into());
        assert_eq!(
            rfq_staleness_secs_for_pool(&cngn_feed, &pool),
            RFQ_DEFAULT_STALENESS_SECS
        );

        // And it can still say otherwise for itself, within the ceiling.
        pool.rfq_staleness_secs = Some(3_600);
        assert_eq!(
            rfq_staleness_secs_for_pool(&cngn_feed, &pool),
            RFQ_MAX_STALENESS_SECS
        );
    }

    /// The shipped cNGN templates are the ones that need the wide window, and
    /// they are also the ones a regression would silently darken. Pin that they
    /// opt in, and that the fast live-fetched corridors do not.
    #[test]
    fn only_the_cron_sampled_templates_widen_the_rfq_window() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/setup/templates");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("templates dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let body = std::fs::read_to_string(&path).expect("template readable");
            let opts_in = body.contains("rfq_staleness_secs");
            checked += 1;
            if name.starts_with("cngn-") {
                assert!(
                    opts_in,
                    "{name} prices off the cron sampler and must widen its RFQ window"
                );
            } else {
                assert!(
                    !opts_in,
                    "{name} is live-fetched; widening its RFQ window needs its own reasoning"
                );
            }
        }
        assert!(
            checked >= 4,
            "expected the shipped templates, found {checked}"
        );
    }

    /// The cap is a freshness gate on a feed that publishes on a cron, so it
    /// has to clear that cron's period with slack. Textile's `/price` restamps
    /// cNGN once a minute; a cap at or under that period means the corridor is
    /// dark between marks and the venue answers `no_makers_online` while the
    /// maker is connected and quoting — the failure this constant was raised
    /// to fix.
    ///
    /// Strictly greater than three intervals, not `>=`. At exactly three the
    /// old mark expires the instant the third tick is scheduled, and since
    /// `observedAt` is stamped before that tick does its fetches, the write
    /// latency alone opens a gap. The margin has to survive two missed ticks
    /// *plus* the time it takes the next one to land.
    #[test]
    fn rfq_staleness_cap_clears_the_price_feed_cadence() {
        assert!(
            RFQ_MAX_STALENESS_SECS > PRICE_FEED_CADENCE_SECS * 3,
            "cap {RFQ_MAX_STALENESS_SECS}s leaves no room beyond three \
             {PRICE_FEED_CADENCE_SECS}s intervals for cron jitter and the \
             sampler's own write latency"
        );
    }

    /// Passes `false` explicitly rather than relying on the variable being
    /// unset: this asserts the gate is SHUT, and reading it from the process
    /// environment meant a sibling test setting the Docker override could open
    /// it mid-run. That is exactly what made this test fail ~1 run in 10.
    #[test]
    fn audit_h03_rfq_stream_url_rejects_remote_cleartext() {
        let check = |u: &str| assert_rfq_stream_url_with(u, false);
        assert!(check("wss://api.textilecredit.com/v2/maker/stream").is_ok());
        assert!(check("ws://localhost:10000/v2/maker/stream").is_ok());
        assert!(check("ws://127.0.0.1:10000/v2/maker/stream").is_ok());
        assert!(check("ws://[::1]:10000/v2/maker/stream").is_ok());
        assert!(check("ws://api.textilecredit.com/v2/maker/stream").is_err());
        assert!(check("ws://192.168.1.10/v2/maker/stream").is_err());
        assert!(check("https://api.textilecredit.com/v2/maker/stream").is_err());
    }

    #[test]
    fn docker_cleartext_override_allows_compose_service_hosts() {
        let stream = assert_rfq_stream_url_with("ws://app:10000/v2/maker/stream", true);
        let feed = assert_feed_url_with("http://app:8916/api/price", "[feed].url", true);
        assert!(stream.is_ok(), "{stream:?}");
        assert!(feed.is_ok(), "{feed:?}");
    }

    /// The override is opt-in and exact: only `1` opens it. Without this the
    /// argument-passing split above could drift from what the compose stack
    /// actually sets and nothing would notice.
    #[test]
    fn the_docker_override_stays_shut_for_a_compose_host() {
        assert!(assert_rfq_stream_url_with("ws://app:10000/v2/maker/stream", false).is_err());
        assert!(assert_feed_url_with("http://app:8916/api/price", "[feed].url", false).is_err());
    }

    #[test]
    fn gas_ceilings_default_to_the_chain_and_take_gas_overrides() {
        use crate::chain::gas_caps::GasCaps;
        let cfg = Config::from_toml(LEAN_POOL_BASE).unwrap();
        assert_eq!(cfg.gas_caps(), GasCaps::for_chain(1));

        let cfg =
            Config::from_toml(&format!("{LEAN_POOL_BASE}\n[gas]\nmax_tx_fee = 0.5\n")).unwrap();
        assert_eq!(
            cfg.gas_caps(),
            GasCaps::for_chain(1).with_overrides(None, Some(0.5))
        );
    }

    #[test]
    fn the_gas_reserve_defaults_to_the_chain_and_takes_an_override() {
        use crate::chain::gas_reserve::GasReserve;
        let cfg = Config::from_toml(LEAN_POOL_BASE).unwrap();
        assert_eq!(cfg.gas_reserve(), GasReserve::for_chain(cfg.chain_id));

        let cfg =
            Config::from_toml(&format!("{LEAN_POOL_BASE}\n[gas]\nnative_reserve = 2.5\n")).unwrap();
        assert_eq!(
            cfg.gas_reserve(),
            GasReserve::for_chain(cfg.chain_id).with_override(Some(2.5))
        );
        // Zero is the explicit opt-out, not an error.
        Config::from_toml(&format!("{LEAN_POOL_BASE}\n[gas]\nnative_reserve = 0\n")).unwrap();
    }

    #[test]
    fn a_negative_or_unreadable_gas_reserve_is_rejected() {
        for bad in ["-1.0", "nan", "inf"] {
            let toml = format!("{LEAN_POOL_BASE}\n[gas]\nnative_reserve = {bad}\n");
            let err = Config::from_toml(&toml).expect_err(bad);
            assert!(err.to_string().contains("native_reserve"), "{err}");
        }
    }

    #[test]
    fn a_gas_ceiling_that_would_refuse_every_send_is_rejected() {
        for bad in ["0", "-1.0", "nan"] {
            let toml = format!("{LEAN_POOL_BASE}\n[gas]\nmax_fee_per_gas_gwei = {bad}\n");
            let err = Config::from_toml(&toml).expect_err(bad);
            assert!(err.to_string().contains("max_fee_per_gas_gwei"), "{err}");
        }
    }

    const SWITCH_URL: &str =
        "https://api.textilecredit.com/price?chainId=8453&pair=idr-usdt&feedSwitch=idrx-usdt";
    const ISSUER: &str = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";

    /// One RFQ pool on the `idrx-usdt` switch taking its spread. `pool` lands
    /// in the pool's table; `table` is the `[issuer_spread]` table.
    fn issuer_spread_bot(pool: &str, table: &str) -> String {
        rfq_only_with_signer(&format!("{pool}\n{table}"))
    }

    fn issuer_pool(min: u32, max: u32) -> String {
        format!(
            "feed_url = \"{SWITCH_URL}\"\nissuer_spread_min_bps = {min}\nissuer_spread_max_bps = {max}"
        )
    }

    fn issuer_table(signers: &str) -> String {
        format!(
            "[issuer_spread]\nswitch = \"IDRX-USDT\"\nenvironment = \"app.textilecredit.com\"\n{signers}"
        )
    }

    fn eoa(address: &str) -> String {
        format!("[[issuer_spread.signers]]\naddress = \"{address}\"\nkind = \"eoa\"\n")
    }

    #[test]
    fn issuer_spread_replaces_offsets_only_inside_the_pools_bounds() {
        let cfg = Config::from_toml(&issuer_spread_bot(
            &issuer_pool(10, 60),
            &issuer_table(&eoa(ISSUER)),
        ))
        .unwrap();
        let pool = &cfg.pools[0];
        assert_eq!(
            pool.issuer_spread_bounds(),
            Some(SpreadBounds {
                min_bps: 10,
                max_bps: 60
            })
        );
        let spread = |buy, sell| {
            Some(IssuerSpread {
                buy_bps: buy,
                sell_bps: sell,
                revision: 4,
            })
        };
        let taken = pool.with_issuer_spread(spread(20, 30), false);
        assert_eq!(taken.buy_spread(), Some(Spread::Bps(20.0)));
        assert_eq!(taken.sell_spread(), Some(Spread::Bps(30.0)));
        // Outside the bounds, or none at all: the pool as configured.
        for passed in [spread(5, 30), spread(20, 61), None] {
            let kept = pool.with_issuer_spread(passed, false);
            assert!(matches!(kept, std::borrow::Cow::Borrowed(_)));
            assert_eq!(kept.buy_spread(), Some(Spread::Bps(150.0)));
        }
        // While the curve runs, only an even spread, as on the RFQ book.
        let uneven = pool.with_issuer_spread(spread(20, 30), true);
        assert!(matches!(uneven, std::borrow::Cow::Borrowed(_)));
        let even = pool.with_issuer_spread(spread(25, 25), true);
        assert_eq!(even.buy_spread(), Some(Spread::Bps(25.0)));
    }

    #[test]
    fn issuer_spread_never_turns_on_a_side_the_operator_turned_off() {
        let toml = issuer_spread_bot(&issuer_pool(10, 60), &issuer_table(&eoa(ISSUER)))
            .replace("sell_offset_bps = 150\n", "");
        let cfg = Config::from_toml(&toml).unwrap();
        let spread = Some(IssuerSpread {
            buy_bps: 20,
            sell_bps: 30,
            revision: 4,
        });
        let taken = cfg.pools[0].with_issuer_spread(spread, cfg.issuer_spread_even_only());
        assert_eq!(taken.buy_spread(), Some(Spread::Bps(20.0)));
        assert_eq!(taken.sell_spread(), None);
    }

    #[test]
    fn issuer_spread_config_is_checked_at_load() {
        let err = |toml: String, needle: &str| {
            let e = Config::from_toml(&toml).expect_err(needle).to_string();
            assert!(e.contains(needle), "{needle}: {e}");
        };
        // Bounds with no table saying whose spreads to take.
        err(
            issuer_spread_bot(&issuer_pool(10, 60), ""),
            "no [issuer_spread]",
        );
        // A pool that doesn't read the switch.
        err(
            issuer_spread_bot(
                "issuer_spread_min_bps = 10\nissuer_spread_max_bps = 60",
                &issuer_table(&eoa(ISSUER)),
            ),
            "feedSwitch=idrx-usdt",
        );
        // Only one bound, an inverted range, a range the bid can't quote.
        err(
            issuer_spread_bot(
                &format!("feed_url = \"{SWITCH_URL}\"\nissuer_spread_min_bps = 10"),
                &issuer_table(&eoa(ISSUER)),
            ),
            "needs both",
        );
        err(
            issuer_spread_bot(&issuer_pool(60, 10), &issuer_table(&eoa(ISSUER))),
            "at least",
        );
        err(
            issuer_spread_bot(&issuer_pool(10, 10_000), &issuer_table(&eoa(ISSUER))),
            "below 10000",
        );
        // A reversed pool reads the switch inverted.
        err(
            issuer_spread_bot(
                &issuer_pool(10, 60)
                    .replace("feedSwitch=idrx-usdt", "feedSwitch=idrx-usdt&invert=1"),
                &issuer_table(&eoa(ISSUER)),
            ),
            "inverted",
        );
        // Absolute offsets.
        err(
            issuer_spread_bot(&issuer_pool(10, 60), &issuer_table(&eoa(ISSUER)))
                .replace("buy_offset_bps = 150", "buy_offset_abs = 2.0"),
            "in bps",
        );
        // Signers: none, twice, not an address.
        err(
            issuer_spread_bot(&issuer_pool(10, 60), &issuer_table("signers = []")),
            "1 to 10",
        );
        err(
            issuer_spread_bot(
                &issuer_pool(10, 60),
                &issuer_table(&format!(
                    "{}{}",
                    eoa(ISSUER),
                    eoa(&ISSUER.to_uppercase().replace("0X", "0x"))
                )),
            ),
            "twice",
        );
        err(
            issuer_spread_bot(&issuer_pool(10, 60), &issuer_table(&eoa("0x12"))),
            "not an address",
        );
    }

    #[test]
    fn issuer_spread_signer_list_is_sorted_lowercase() {
        let cfg = Config::from_toml(&issuer_spread_bot(
            &issuer_pool(10, 60),
            &issuer_table(&format!(
                "{}{}",
                eoa("0xB000000000000000000000000000000000000001"),
                eoa("0xA000000000000000000000000000000000000002")
            )),
        ))
        .unwrap();
        assert_eq!(
            cfg.issuer_spread.unwrap().signer_list(),
            "0xa000000000000000000000000000000000000002,0xb000000000000000000000000000000000000001"
        );
    }
}
