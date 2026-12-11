// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! `stitch allowance`: read a custody wallet's Permit2 allowances, and ask the
//! custodian to set one to an exact cap.
//!
//! For a custody wallet the allowance is a volume budget, not a one-time
//! switch. Every fill pulls through the token's `transferFrom`, which spends
//! the ERC-20 allowance down, and the bot quotes at most
//! `min(balance, allowance)`. So whoever holds the wallet caps it on purpose
//! and raises it from time to time. This is how the operator asks for that
//! raise without building calldata by hand.
//!
//! What it sends, and what it never sends:
//!
//! - Only `approve(Permit2, amount)`, to a token the config's pools spend,
//!   with the canonical Permit2 as spender. The calldata is built here from
//!   the config; nothing on the command line names a contract or a spender.
//! - Only a fixed amount. `max` is refused, and so is anything above the
//!   token's total supply, because that caps nothing.
//! - Only as a Fireblocks `CONTRACT_CALL` from the config's vault. The
//!   custodian's own policy decides whether it goes through, and nothing here
//!   can approve it. Nothing waits for it either: an approval can take hours.
//! - Never while another approve to the same token is still open in
//!   Fireblocks, whoever sent it. `approve` sets the allowance rather than
//!   adding to it, so two in flight land in whatever order the approver signs
//!   them, and the later one wins.
//! - On a token that won't change one non-zero allowance into another (USDT
//!   on Ethereum), two steps: `0` first, then the cap once that has mined.
//!   Found by simulating the direct approve from the wallet.
//!
//! Each request is recorded in [`JOURNAL_FILE`] beside the config before it
//! is sent, with the `externalTxId` it carries. A lost response or a crash
//! still leaves it findable, and the same request is never sent twice.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use alloy_primitives::{address, Address, Bytes, U256};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::chain::approve::required_approvals;
use crate::chain::rpc::Rpc;
use crate::chain::withdraw::{known_token_decimals, parse_decimal_amount};
use crate::closer::executor::{encode_allowance, encode_approve, encode_balance_of};
use crate::config::Config;
use crate::rfq::math::format_units;
use crate::signer::fireblocks::{CallState, FireblocksSigner, OpenCall};
use crate::signer::{FireblocksConfig, SignerConfig};

/// Permit2, at the same address on every chain Stitch trades on. The only
/// spender this module approves.
pub const CANONICAL_PERMIT2: Address = address!("000000000022D473030F116dDEE9F6B43aC78BA3");

/// Where requests are recorded, beside `stitch.toml`.
pub const JOURNAL_FILE: &str = "custody-allowance.json";

/// `decimals()`, `totalSupply()` and `symbol()`.
const DECIMALS: [u8; 4] = [0x31, 0x3c, 0xe5, 0x67];
const TOTAL_SUPPLY: [u8; 4] = [0x18, 0x16, 0x0d, 0xdd];
const SYMBOL: [u8; 4] = [0x95, 0xd8, 0x9b, 0x41];
/// `approve(address,uint256)`.
const APPROVE: [u8; 4] = [0x09, 0x5e, 0xa7, 0xb3];

/// Who holds the wallet, read from the config.
#[derive(Debug, Clone)]
pub struct Custody {
    pub fireblocks: FireblocksConfig,
    /// The wallet the allowance belongs to: the vault account's address.
    pub owner: Address,
    pub spender: Address,
}

/// The custodian this config signs through, or why there isn't one this
/// command can use.
pub fn custody_of(cfg: &Config) -> Result<Custody> {
    let fireblocks = match cfg.signer.as_ref() {
        Some(SignerConfig::Fireblocks(c)) => c.clone(),
        _ => bail!(
            "`stitch allowance` asks a custodian to set the allowance, and this config's signer \
             isn't Fireblocks. A wallet with its own key approves with `stitch approve --exact`."
        ),
    };
    if cfg.vault.is_some() {
        bail!(
            "[vault] is set: the trading capital is in the vault, which approved Permit2 for both \
             legs in its constructor. There is no wallet allowance to set."
        );
    }
    let spender: Address = cfg
        .permit2
        .trim()
        .parse()
        .context("the config's permit2 address is invalid")?;
    if spender != CANONICAL_PERMIT2 {
        bail!(
            "the config's permit2 is {spender:#x}, not the canonical Permit2 \
             {CANONICAL_PERMIT2:#x}. This command only approves the canonical Permit2."
        );
    }
    let owner: Address = fireblocks
        .operator_address
        .trim()
        .parse()
        .context("the config's [signer] operator_address is invalid")?;
    Ok(Custody {
        fireblocks,
        owner,
        spender,
    })
}

/// A token this bot's pools spend, as the config describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpentToken {
    pub address: Address,
    /// From the config's pools. Checked against the chain before any send.
    pub decimals: u8,
    /// The liquidity the config commits to it, in atoms, over every side.
    pub committed: U256,
    /// A side quotes the whole balance (`"max"`), which a capped allowance
    /// can't start.
    pub uses_max_liquidity: bool,
    /// Which sides spend it, e.g. "debt (buy side)".
    pub reasons: Vec<String>,
}

/// The tokens an allowance can be set on: the ones the enabled sides spend.
pub fn spent_tokens(cfg: &Config) -> Result<Vec<SpentToken>> {
    required_approvals(cfg)?
        .into_iter()
        .map(|r| {
            let decimals = known_token_decimals(cfg, r.token)
                .ok_or_else(|| anyhow!("the config has no decimals for {:#x}", r.token))?;
            Ok(SpentToken {
                address: r.token,
                decimals,
                committed: r.required,
                uses_max_liquidity: r.uses_max_liquidity,
                reasons: r.reasons,
            })
        })
        .collect()
}

/// Which of `tokens` the operator meant by `wanted`: an address, or a symbol
/// as the chain reports it (`symbols` is in `tokens` order).
pub fn resolve_token(tokens: &[SpentToken], symbols: &[String], wanted: &str) -> Result<usize> {
    let wanted = wanted.trim();
    let listing = || {
        tokens
            .iter()
            .zip(symbols)
            .map(|(t, s)| format!("{s} ({})", t.address.to_checksum(None)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Ok(address) = wanted.parse::<Address>() {
        return tokens
            .iter()
            .position(|t| t.address == address)
            .ok_or_else(|| {
                anyhow!(
                    "{address} isn't a token this bot's pools spend, so it needs no Permit2 \
                     allowance. The tokens are: {}",
                    listing()
                )
            });
    }
    let matches: Vec<usize> = symbols
        .iter()
        .enumerate()
        .filter(|(_, s)| s.eq_ignore_ascii_case(wanted))
        .map(|(i, _)| i)
        .collect();
    match matches.as_slice() {
        [one] => Ok(*one),
        [] => bail!(
            "no token this bot's pools spend is called {wanted:?}. The tokens are: {}",
            listing()
        ),
        _ => bail!(
            "more than one token this bot's pools spend is called {wanted:?}; name it by address. \
             The tokens are: {}",
            listing()
        ),
    }
}

/// The cap the operator typed, in atoms. Always a number of whole tokens.
pub fn parse_cap(raw: &str, decimals: u8) -> Result<U256> {
    let text = raw.trim();
    if ["max", "unlimited", "infinite", "all"]
        .iter()
        .any(|word| text.eq_ignore_ascii_case(word))
    {
        bail!(
            "the allowance is always a fixed number of tokens here, never unlimited. A cap is \
             what limits what Permit2 can pull if anything upstream of it fails."
        );
    }
    parse_decimal_amount(text, decimals).ok_or_else(|| {
        anyhow!(
            "{raw:?} isn't an amount. Give whole tokens as a plain decimal, such as 10000 or \
             2500.5, with at most {decimals} decimal places."
        )
    })
}

/// Refuse a cap that caps nothing: more than every token in existence.
pub fn check_cap(cap: U256, total_supply: U256, decimals: u8, symbol: &str) -> Result<()> {
    if cap > total_supply {
        bail!(
            "{} is more than the total supply of {symbol} ({}), so it would cap nothing. Pick a \
             cap you'd accept Permit2 pulling in the worst case.",
            display(cap, decimals, symbol),
            display(total_supply, decimals, symbol),
        );
    }
    Ok(())
}

/// One `approve` this command sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    /// `approve(Permit2, 0)`, before a token that won't go straight from one
    /// non-zero allowance to another.
    Reset,
    /// `approve(Permit2, cap)`.
    Set,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub kind: StepKind,
    pub amount: U256,
}

/// The approves that take the allowance from `current` to `target`, in order.
/// Empty when it is already there. `direct` says whether the token accepts
/// going straight from `current` to `target`.
pub fn plan_steps(current: U256, target: U256, direct: bool) -> Vec<Step> {
    let set = Step {
        kind: StepKind::Set,
        amount: target,
    };
    if current == target {
        return Vec::new();
    }
    if current.is_zero() || target.is_zero() || direct {
        return vec![set];
    }
    vec![
        Step {
            kind: StepKind::Reset,
            amount: U256::ZERO,
        },
        set,
    ]
}

/// What the chain says about one token and the wallet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub balance: U256,
    pub allowance: U256,
    pub total_supply: U256,
}

/// Read `token` for `owner` and check its decimals match the config's. A
/// mismatch would scale the cap by a power of ten, so it stops everything.
pub async fn read_token(
    rpc: &Rpc,
    token: &SpentToken,
    owner: Address,
    spender: Address,
) -> Result<Reading> {
    let word = |data: Vec<u8>, what: &'static str| async move {
        let out = rpc
            .eth_call(token.address, &Bytes::from(data))
            .await
            .with_context(|| format!("reading {what} on {:#x}", token.address))?;
        if out.len() < 32 {
            bail!(
                "{:#x} returned nothing for {what}, so it isn't an ERC-20 on this chain",
                token.address
            );
        }
        Ok(U256::from_be_slice(&out[..32]))
    };
    let decimals = word(DECIMALS.to_vec(), "decimals()").await?;
    if decimals != U256::from(token.decimals) {
        bail!(
            "{:#x} reports {decimals} decimals but the config says {}. Fix the config before \
             setting an allowance: every amount would be off by a power of ten.",
            token.address,
            token.decimals
        );
    }
    Ok(Reading {
        balance: word(encode_balance_of(owner), "balanceOf").await?,
        allowance: word(encode_allowance(owner, spender), "allowance").await?,
        total_supply: word(TOTAL_SUPPLY.to_vec(), "totalSupply()").await?,
    })
}

/// The token's symbol for display, or its short address when it has none.
/// Token contracts choose their own symbol, so only a few plain characters of
/// it reach the terminal.
pub async fn read_symbol(rpc: &Rpc, token: Address) -> String {
    rpc.eth_call(token, &Bytes::from(SYMBOL.to_vec()))
        .await
        .ok()
        .and_then(|out| decode_symbol(&out))
        .unwrap_or_else(|| short(token))
}

/// A `symbol()` return as display text: an ABI string, or the `bytes32` some
/// older tokens use. Anything but letters, digits, `.`, `-` and `_` is dropped.
pub fn decode_symbol(out: &[u8]) -> Option<String> {
    let raw: Vec<u8> = if out.len() >= 64 {
        let offset = usize::try_from(U256::from_be_slice(&out[..32])).ok()?;
        let len_end = offset.checked_add(32)?;
        let len = usize::try_from(U256::from_be_slice(out.get(offset..len_end)?)).ok()?;
        out.get(len_end..len_end.checked_add(len)?)?.to_vec()
    } else if out.len() == 32 {
        out.iter().copied().take_while(|b| *b != 0).collect()
    } else {
        return None;
    };
    let clean: String = String::from_utf8_lossy(&raw)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(16)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// `(spender, amount)` when `calldata` is an ERC-20 `approve`.
pub fn decode_approve(calldata: &[u8]) -> Option<(Address, U256)> {
    if calldata.len() != 68 || calldata[..4] != APPROVE {
        return None;
    }
    Some((
        Address::from_slice(&calldata[16..36]),
        U256::from_be_slice(&calldata[36..68]),
    ))
}

/// A request this command sent and hasn't seen finish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub token: String,
    pub kind: StepKind,
    /// What this `approve` sets, in atoms.
    pub amount: String,
    /// The cap the operator asked for, in atoms. Differs from `amount` on a
    /// reset step.
    pub target: String,
    pub external_tx_id: String,
    /// Known once Fireblocks answered the submission.
    pub fireblocks_tx_id: Option<String>,
    pub submitted_at_ms: u64,
}

/// Requests in flight, by token address in lowercase hex.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub pending: BTreeMap<String, Pending>,
}

fn key(token: Address) -> String {
    format!("{token:#x}")
}

pub fn journal_path(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(JOURNAL_FILE)
}

/// The journal, or an empty one when there is no file yet. A file that won't
/// parse is an error: forgetting a request in flight is how it gets sent twice.
pub fn read_journal(path: &Path) -> Result<Journal> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| {
            format!(
                "{} doesn't parse. It records allowance requests in flight; check it, then fix \
                 or remove it",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Journal::default()),
        Err(e) => Err(anyhow!(e).context(format!("reading {}", path.display()))),
    }
}

/// Replace the journal in one rename, so a crash leaves the old one or the new.
pub fn write_journal(path: &Path, journal: &Journal) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(journal)? + "\n")
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

/// What the operator should know before confirming, beyond the plan itself.
pub fn notes(
    token: &SpentToken,
    symbol: &str,
    reading: &Reading,
    cap: U256,
    steps: &[Step],
) -> Vec<String> {
    let amount = |a: U256| display(a, token.decimals, symbol);
    let mut out = Vec::new();
    if token.uses_max_liquidity {
        out.push(
            "A side of this bot quotes its whole balance (\"max\"), and the bot won't start \
             against a capped allowance. Give that side a fixed liquidity first."
                .to_string(),
        );
    } else if cap < token.committed {
        out.push(format!(
            "The bot is set to quote up to {}. Below that it quotes at most what's left, and it \
             won't start (restart, reboot or image update) until the allowance is back above it.",
            amount(token.committed)
        ));
    }
    if steps.len() == 2 {
        out.push(format!(
            "{symbol} won't change one non-zero allowance into another, so this takes two \
             approves. From the moment step 1 mines until step 2 mines, this side can't fill."
        ));
    }
    if cap > reading.balance {
        out.push(format!(
            "That's more than the wallet holds now ({}). That's fine: it's a ceiling, and the \
             bot never quotes more than the balance.",
            amount(reading.balance)
        ));
    }
    out.push(
        "Nothing changes until the custodian approves it in Fireblocks. A co-signer that caps \
         approvals refuses anything above its cap."
            .to_string(),
    );
    out
}

/// The Fireblocks note on step `index` (from 1) of `count`. The approver sees it.
pub fn note_for(
    symbol: &str,
    step: &Step,
    index: usize,
    count: usize,
    target: U256,
    decimals: u8,
) -> String {
    let set_to = format_units(target, decimals);
    match step.kind {
        StepKind::Reset => format!(
            "Textile Stitch: Permit2 allowance on {symbol} to 0, step {index} of {count}, before \
             setting it to {set_to}"
        ),
        StepKind::Set => format!(
            "Textile Stitch: Permit2 allowance on {symbol} to {set_to}, step {index} of {count}"
        ),
    }
}

/// `amount` in whole tokens with thousands separators: `"17,750.5 ZARU"`.
pub fn display(amount: U256, decimals: u8, symbol: &str) -> String {
    let plain = format_units(amount, decimals);
    let (whole, frac) = plain.split_once('.').unwrap_or((&plain, ""));
    let grouped = whole
        .as_bytes()
        .rchunks(3)
        .rev()
        .map(|c| std::str::from_utf8(c).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",");
    if frac.is_empty() {
        format!("{grouped} {symbol}")
    } else {
        format!("{grouped}.{frac} {symbol}")
    }
}

/// `0xdAC1…1ec7`.
pub fn short(address: Address) -> String {
    let full = address.to_checksum(None);
    format!("{}…{}", &full[..6], &full[full.len() - 4..])
}

/// What a run of `stitch allowance --token … --cap …` ended with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The allowance is already exactly the cap.
    AlreadyAtCap,
    /// This command's earlier request for the same cap is still open.
    StillWaiting {
        fireblocks_tx_id: String,
        status: String,
    },
    /// `--dry-run`: planned, nothing sent.
    DryRun,
    /// The operator didn't confirm.
    Declined,
    /// Step `index` of `count` is in Fireblocks.
    Submitted {
        fireblocks_tx_id: String,
        index: usize,
        count: usize,
    },
}

/// Everything a run needs, built once by the caller.
pub struct Ctx<'a> {
    pub cfg: &'a Config,
    pub custody: &'a Custody,
    pub journal: PathBuf,
    pub rpc: &'a Rpc,
    pub fireblocks: &'a FireblocksSigner,
}

/// Where a recorded request stands in Fireblocks.
enum Settled {
    Open {
        id: String,
        status: String,
    },
    Mined {
        id: String,
    },
    Dead {
        why: String,
    },
    /// Recorded before sending, but Fireblocks never created it.
    NeverSent,
}

async fn settle(fireblocks: &FireblocksSigner, pending: &Pending) -> Result<Settled> {
    let id = match &pending.fireblocks_tx_id {
        Some(id) => id.clone(),
        None => match fireblocks
            .find_by_external_id(&pending.external_tx_id)
            .await
            .context("asking Fireblocks about the request this command recorded")?
        {
            Some(id) => id,
            None => return Ok(Settled::NeverSent),
        },
    };
    let (status, state) = fireblocks.contract_call_status(&id).await?;
    Ok(match state {
        CallState::InFlight => Settled::Open { id, status },
        CallState::Mined(_) => Settled::Mined { id },
        CallState::Dead(why) => Settled::Dead { why },
    })
}

/// Open calls in Fireblocks to `token`, as one line each.
fn describe_open(calls: &[&OpenCall], decimals: u8, symbol: &str) -> String {
    calls
        .iter()
        .map(|c| {
            let what = c
                .calldata
                .as_deref()
                .and_then(decode_approve)
                .map(|(spender, amount)| {
                    let to = if spender == CANONICAL_PERMIT2 {
                        "Permit2".to_string()
                    } else {
                        spender.to_checksum(None)
                    };
                    format!("approve({to}, {})", display(amount, decimals, symbol))
                })
                .unwrap_or_else(|| "a contract call".to_string());
            format!("  {} {}: {what}", c.id, c.status)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Ask the custodian to set the allowance on `wanted` to `cap` whole tokens.
///
/// `confirm` is shown the plan's question and says whether to go ahead; it
/// is not asked on a dry run, or when there is nothing to send.
pub async fn set(
    ctx: &Ctx<'_>,
    wanted: &str,
    cap: &str,
    dry_run: bool,
    confirm: &mut dyn FnMut(&str) -> Result<bool>,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let Custody { owner, spender, .. } = *ctx.custody;
    let tokens = spent_tokens(ctx.cfg)?;
    let mut symbols = Vec::with_capacity(tokens.len());
    for t in &tokens {
        symbols.push(read_symbol(ctx.rpc, t.address).await);
    }
    let index = resolve_token(&tokens, &symbols, wanted)?;
    let (token, symbol) = (&tokens[index], symbols[index].as_str());
    let target = parse_cap(cap, token.decimals)?;
    let amount = |a: U256| display(a, token.decimals, symbol);

    // An earlier request from this command first: it may be the step this
    // run is meant to follow, or the reason this run has to wait.
    let mut journal = read_journal(&ctx.journal)?;
    // Set when this run follows a reset this command sent for the same cap,
    // so the approver sees "step 2 of 2" rather than a fresh "1 of 1".
    let mut after_reset = false;
    if let Some(pending) = journal.pending.get(&key(token.address)).cloned() {
        match settle(ctx.fireblocks, &pending).await? {
            Settled::Open { id, status } => {
                let same = pending.target == target.to_string();
                if !same {
                    bail!(
                        "an earlier request to set {symbol} to {} is still open in Fireblocks \
                         ({id}, {status}). approve sets the allowance rather than adding to it, \
                         so two in flight can leave the wrong cap. Have it approved or rejected \
                         first, then run this again.",
                        amount(pending.target.parse().unwrap_or_default())
                    );
                }
                let what = match pending.kind {
                    StepKind::Reset => {
                        format!("the reset of {symbol} to 0, before {},", amount(target))
                    }
                    StepKind::Set => format!("the request to set {symbol} to {}", amount(target)),
                };
                writeln!(
                    out,
                    "Still waiting: {what} is in Fireblocks as {id}, {status}. Nothing new was \
                     sent. The custodian approves it in Fireblocks."
                )?;
                return Ok(Outcome::StillWaiting {
                    fireblocks_tx_id: id,
                    status,
                });
            }
            Settled::Mined { id } => {
                after_reset =
                    pending.kind == StepKind::Reset && pending.target == target.to_string();
                writeln!(
                    out,
                    "The earlier request {id} ({symbol} to {}) has mined.",
                    amount(pending.amount.parse().unwrap_or_default())
                )?
            }
            Settled::Dead { why } => writeln!(
                out,
                "The earlier request for {symbol} ended without mining: {why}"
            )?,
            Settled::NeverSent => writeln!(
                out,
                "An earlier request for {symbol} was recorded, but Fireblocks has no record of \
                 it, so it was never sent."
            )?,
        }
        journal.pending.remove(&key(token.address));
        // A mined reset stays on file until the chain shows it (below), so a
        // run stopped by a lagging node still numbers the next step 2 of 2.
        if !after_reset {
            write_journal(&ctx.journal, &journal)?;
        }
    }

    // Then anything else in flight to this token, from anyone.
    let open = ctx
        .fireblocks
        .open_contract_calls()
        .await
        .context("checking Fireblocks for other approves in flight. Nothing was sent")?;
    let to_token: Vec<&OpenCall> = open
        .iter()
        .filter(|c| c.destination == Some(token.address))
        .collect();
    if !to_token.is_empty() {
        bail!(
            "another contract call to {symbol} from this vault is still open in Fireblocks:\n{}\n\
             approve sets the allowance rather than adding to it, so whichever lands last wins. \
             Have it approved, rejected or cancelled first, then run this again. Nothing was sent.",
            describe_open(&to_token, token.decimals, symbol)
        );
    }

    let reading = read_token(ctx.rpc, token, owner, spender).await?;
    if after_reset && !reading.allowance.is_zero() {
        // Planning from this read would send a second reset.
        bail!(
            "the reset to 0 has mined, but the chain still reads {}. Either the RPC hasn't caught \
             up or something approved since. Run this again in a minute; if it still reads the \
             same, check the wallet's recent approvals. Nothing was sent.",
            amount(reading.allowance)
        );
    }
    if after_reset {
        write_journal(&ctx.journal, &journal)?;
    }
    check_cap(target, reading.total_supply, token.decimals, symbol)?;
    let direct = if target.is_zero() || reading.allowance == target {
        true
    } else {
        let call = Bytes::from(encode_approve(spender, target));
        match ctx
            .rpc
            .simulate(owner, token.address, &call)
            .await
            .context("simulating the approve. Nothing was sent")?
        {
            Ok(_) => true,
            Err(_) if !reading.allowance.is_zero() => false,
            Err(reason) => bail!(
                "{symbol} refuses approve(Permit2, {}) from {owner} even from 0 ({reason}). \
                 The token may be paused or the wallet blocked. Nothing was sent.",
                amount(target)
            ),
        }
    };
    let steps = plan_steps(reading.allowance, target, direct);
    if steps.is_empty() {
        writeln!(
            out,
            "The Permit2 allowance on {symbol} is already {}. Nothing to send.",
            amount(target)
        )?;
        return Ok(Outcome::AlreadyAtCap);
    }

    let numbering = Numbering {
        first: if after_reset { 2 } else { 1 },
        count: steps.len() + usize::from(after_reset),
    };
    write_plan(ctx, out, token, symbol, &reading, target, &steps, numbering)?;
    if dry_run {
        writeln!(out, "\n--dry-run: nothing was sent.")?;
        return Ok(Outcome::DryRun);
    }
    let question = format!(
        "Send step {} of {} to Fireblocks for the custodian to approve?",
        numbering.first, numbering.count
    );
    if !confirm(&question)? {
        writeln!(out, "Not sent.")?;
        return Ok(Outcome::Declined);
    }
    submit(
        ctx,
        out,
        &mut journal,
        token,
        symbol,
        steps[0],
        target,
        numbering,
    )
    .await
}

/// How the steps of one change are numbered for the operator and the
/// approver: from `first`, out of `count` in the whole change.
#[derive(Debug, Clone, Copy)]
struct Numbering {
    first: usize,
    count: usize,
}

#[allow(clippy::too_many_arguments)]
fn write_plan(
    ctx: &Ctx<'_>,
    out: &mut dyn Write,
    token: &SpentToken,
    symbol: &str,
    reading: &Reading,
    target: U256,
    steps: &[Step],
    numbering: Numbering,
) -> Result<()> {
    let amount = |a: U256| display(a, token.decimals, symbol);
    writeln!(
        out,
        "Permit2 allowance on {symbol} ({}), chain {}",
        token.address.to_checksum(None),
        ctx.cfg.chain_id
    )?;
    writeln!(
        out,
        "  wallet     {}, Fireblocks vault {}",
        ctx.custody.owner.to_checksum(None),
        ctx.custody.fireblocks.vault_account_id
    )?;
    writeln!(
        out,
        "  spender    {} (Permit2)",
        ctx.custody.spender.to_checksum(None)
    )?;
    writeln!(out, "  now        {}", amount(reading.allowance))?;
    writeln!(out, "  new cap    {}", amount(target))?;
    writeln!(out, "  balance    {}", amount(reading.balance))?;
    if !token.uses_max_liquidity {
        writeln!(
            out,
            "  bot quotes up to {}: {}",
            amount(token.committed),
            token.reasons.join(", ")
        )?;
    }
    writeln!(out)?;
    for (i, step) in steps.iter().enumerate() {
        let n = numbering.first + i;
        let when = if i == 0 {
            "sent now".to_string()
        } else {
            format!("run this command again once step {} has mined", n - 1)
        };
        writeln!(
            out,
            "  {n}. approve(Permit2, {})   {when}",
            amount(step.amount)
        )?;
    }
    writeln!(out)?;
    for note in notes(token, symbol, reading, target, steps) {
        writeln!(out, "- {note}")?;
    }
    writeln!(out)?;
    Ok(())
}

/// Record `step`, then send it. Recorded first, so a lost response still
/// leaves the external id to find it by.
#[allow(clippy::too_many_arguments)]
async fn submit(
    ctx: &Ctx<'_>,
    out: &mut dyn Write,
    journal: &mut Journal,
    token: &SpentToken,
    symbol: &str,
    step: Step,
    target: U256,
    numbering: Numbering,
) -> Result<Outcome> {
    let Numbering { first, count } = numbering;
    let asset_id = ctx
        .fireblocks
        .evm_asset_id(ctx.cfg.chain_id)
        .await
        .context("finding this chain's asset in Fireblocks. Nothing was sent")?;
    let mut pending = Pending {
        token: key(token.address),
        kind: step.kind,
        amount: step.amount.to_string(),
        target: target.to_string(),
        external_tx_id: format!(
            "stitch-allowance-{}",
            crate::changelog::record::random_uuid()
        ),
        fireblocks_tx_id: None,
        submitted_at_ms: now_ms(),
    };
    journal.pending.insert(key(token.address), pending.clone());
    write_journal(&ctx.journal, journal)?;

    let note = note_for(symbol, &step, first, count, target, token.decimals);
    let calldata = encode_approve(ctx.custody.spender, step.amount);
    let id = match ctx
        .fireblocks
        .submit_contract_call(
            &asset_id,
            token.address,
            &calldata,
            &note,
            Some(&pending.external_tx_id),
        )
        .await
    {
        Ok(id) => id,
        Err(sent) => match ctx
            .fireblocks
            .find_by_external_id(&pending.external_tx_id)
            .await
        {
            Ok(Some(id)) => id,
            Ok(None) => {
                journal.pending.remove(&key(token.address));
                write_journal(&ctx.journal, journal)?;
                bail!(
                    "Fireblocks didn't take the request ({sent:#}) and has no record of it, so \
                     nothing was sent."
                );
            }
            Err(lookup) => bail!(
                "the request failed ({sent:#}), and asking Fireblocks whether it arrived failed \
                 too ({lookup:#}). It is recorded in {}: run this command again to check before \
                 sending anything else.",
                ctx.journal.display()
            ),
        },
    };
    pending.fireblocks_tx_id = Some(id.clone());
    journal.pending.insert(key(token.address), pending);
    write_journal(&ctx.journal, journal)?;

    let status = ctx
        .fireblocks
        .contract_call_status(&id)
        .await
        .map(|(s, _)| s)
        .unwrap_or_else(|_| "status unknown".to_string());
    writeln!(
        out,
        "Sent step {first} of {count}: Fireblocks transaction {id}, {status}.\n  note: {note}"
    )?;
    writeln!(
        out,
        "The custodian approves it in Fireblocks. Nothing has changed on-chain yet."
    )?;
    if first < count {
        writeln!(
            out,
            "Once it has mined, run the same command again to send step {}.",
            first + 1
        )?;
    }
    Ok(Outcome::Submitted {
        fireblocks_tx_id: id,
        index: first,
        count,
    })
}

/// `stitch allowance` without `--cap`: every token the bot spends, its
/// allowance against what the bot is set to quote, and what's in flight.
/// Read-only. A Fireblocks query that fails is reported, not fatal.
pub async fn report(ctx: &Ctx<'_>, out: &mut dyn Write) -> Result<()> {
    let Custody { owner, spender, .. } = *ctx.custody;
    let journal = read_journal(&ctx.journal)?;
    let open = ctx.fireblocks.open_contract_calls().await;
    writeln!(
        out,
        "Permit2 allowances of {} (Fireblocks vault {}), chain {}",
        owner.to_checksum(None),
        ctx.custody.fireblocks.vault_account_id,
        ctx.cfg.chain_id
    )?;
    for token in spent_tokens(ctx.cfg)? {
        let symbol = read_symbol(ctx.rpc, token.address).await;
        let amount = |a: U256| display(a, token.decimals, &symbol);
        writeln!(
            out,
            "\n{symbol} ({}), {}",
            token.address.to_checksum(None),
            token.reasons.join(", ")
        )?;
        match read_token(ctx.rpc, &token, owner, spender).await {
            Ok(r) => {
                writeln!(out, "  allowance  {}", amount(r.allowance))?;
                writeln!(out, "  balance    {}", amount(r.balance))?;
                if token.uses_max_liquidity {
                    writeln!(out, "  bot quotes its whole balance (\"max\")")?;
                } else {
                    let verdict = if r.allowance >= token.committed {
                        "enough to start"
                    } else {
                        "below that, so the bot won't start until it's raised"
                    };
                    writeln!(
                        out,
                        "  bot quotes up to {}: {verdict}",
                        amount(token.committed)
                    )?;
                }
            }
            Err(e) => writeln!(out, "  couldn't read it: {e:#}")?,
        }
        let own = journal.pending.get(&key(token.address));
        if let Some(p) = own {
            let id = p
                .fireblocks_tx_id
                .as_deref()
                .unwrap_or("(id not known yet)");
            let status = match &p.fireblocks_tx_id {
                Some(id) => ctx
                    .fireblocks
                    .contract_call_status(id)
                    .await
                    .map(|(s, _)| s)
                    .unwrap_or_else(|e| format!("status unknown: {e:#}")),
                None => "recorded, not confirmed sent".to_string(),
            };
            writeln!(
                out,
                "  requested  {} by this command: {id}, {status}",
                amount(p.amount.parse().unwrap_or_default())
            )?;
        }
        if let Ok(open) = &open {
            let to_token: Vec<&OpenCall> = open
                .iter()
                .filter(|c| c.destination == Some(token.address))
                .filter(|c| {
                    own.is_none_or(|p| c.external_tx_id.as_deref() != Some(&p.external_tx_id))
                })
                .collect();
            if !to_token.is_empty() {
                writeln!(out, "  also open in Fireblocks:")?;
                writeln!(out, "{}", describe_open(&to_token, token.decimals, &symbol))?;
            }
        }
    }
    if let Err(e) = open {
        writeln!(
            out,
            "\nCouldn't list open contract calls in Fireblocks: {e:#}"
        )?;
    }
    Ok(())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::mock_node::{mock_rpc, MockChain, MockNode};
    use axum::extract::{Path as UrlPath, Query, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    const OWNER: &str = "0x6b8499a0e002d3ece3fdbb320a127c9f0f4d4fe5";
    /// The BSC preset's tokens: USDT (18 decimals) and cNGN (6).
    const USDT: &str = "0x55d398326f99059fF775485246999027B3197955";
    const CNGN: &str = "0xa8AEA66B361a8d53e8865c62D142167Af28Af058";
    const E18: u128 = 1_000_000_000_000_000_000;

    /// The shipped BSC preset on a Fireblocks signer, quoting a fixed 1,000
    /// of each token instead of `"max"`.
    fn config_with(signer: &str) -> Config {
        let corridor = crate::setup::find_corridor("cngn-usdt-bsc").unwrap();
        let toml = corridor
            .toml_template
            .replace(
                r#"buy_total_liquidity_debt = "max""#,
                r#"buy_total_liquidity_debt = "1000000000000000000000""#,
            )
            .replace(
                r#"sell_total_liquidity_collateral = "max""#,
                r#"sell_total_liquidity_collateral = "1000000000""#,
            );
        Config::from_toml(&format!("{toml}\n{signer}")).unwrap()
    }

    const FIREBLOCKS: &str = r#"
[signer]
provider = "fireblocks"
vault_account_id = "7"
operator_address = "0x6b8499a0e002d3ece3fdbb320a127c9f0f4d4fe5"
"#;

    fn usdt() -> SpentToken {
        SpentToken {
            address: USDT.parse().unwrap(),
            decimals: 18,
            committed: U256::from(1_000 * E18),
            uses_max_liquidity: false,
            reasons: vec!["debt (buy side)".into()],
        }
    }

    fn atoms(whole: u128) -> U256 {
        U256::from(whole * E18)
    }

    #[test]
    fn steps_go_through_zero_only_when_the_token_refuses_a_direct_change() {
        let set = |a| Step {
            kind: StepKind::Set,
            amount: a,
        };
        let reset = Step {
            kind: StepKind::Reset,
            amount: U256::ZERO,
        };
        let (a, b) = (U256::from(5), U256::from(9));
        assert_eq!(plan_steps(a, a, false), vec![]);
        assert_eq!(plan_steps(U256::ZERO, b, false), vec![set(b)]);
        assert_eq!(plan_steps(a, U256::ZERO, false), vec![set(U256::ZERO)]);
        assert_eq!(plan_steps(a, b, true), vec![set(b)]);
        assert_eq!(plan_steps(a, b, false), vec![reset, set(b)]);
    }

    #[test]
    fn a_cap_is_a_number_of_whole_tokens_and_never_unlimited() {
        assert_eq!(
            parse_cap("10000", 6).unwrap(),
            U256::from(10_000_000_000u64)
        );
        assert_eq!(parse_cap(" 2.5 ", 6).unwrap(), U256::from(2_500_000u64));
        for word in ["max", "MAX", "unlimited", "all"] {
            let err = parse_cap(word, 6).unwrap_err().to_string();
            assert!(err.contains("never unlimited"), "{word}: {err}");
        }
        for typo in ["-1", "1e6", "1.1234567", "", "10,000", "0x10"] {
            assert!(parse_cap(typo, 6).is_err(), "{typo:?} must be refused");
        }
        // Above every token in existence caps nothing.
        let supply = U256::from(1_000_000u64);
        assert!(check_cap(supply, supply, 0, "T").is_ok());
        let err = check_cap(supply + U256::from(1), supply, 0, "T").unwrap_err();
        assert!(err.to_string().contains("total supply"), "{err}");
    }

    #[test]
    fn only_fireblocks_wallets_approving_the_canonical_permit2_qualify() {
        let custody = custody_of(&config_with(FIREBLOCKS)).unwrap();
        assert_eq!(custody.spender, CANONICAL_PERMIT2);
        assert_eq!(custody.owner, OWNER.parse::<Address>().unwrap());

        let err = custody_of(&config_with("")).unwrap_err().to_string();
        assert!(err.contains("isn't Fireblocks"), "{err}");

        let mut other = config_with(FIREBLOCKS);
        other.permit2 = "0x1111111111111111111111111111111111111111".into();
        let err = custody_of(&other).unwrap_err().to_string();
        assert!(err.contains("canonical Permit2"), "{err}");
    }

    #[test]
    fn a_token_is_named_by_address_or_by_its_symbol() {
        let tokens = spent_tokens(&config_with(FIREBLOCKS)).unwrap();
        let symbols: Vec<String> = tokens
            .iter()
            .map(|t| {
                if t.address == USDT.parse::<Address>().unwrap() {
                    "USDT".into()
                } else {
                    "cNGN".into()
                }
            })
            .collect();
        let usdt = resolve_token(&tokens, &symbols, "usdt").unwrap();
        assert_eq!(tokens[usdt].address, USDT.parse::<Address>().unwrap());
        assert_eq!(tokens[usdt].decimals, 18);
        assert_eq!(resolve_token(&tokens, &symbols, CNGN).ok(), Some(1 - usdt));

        let err = resolve_token(&tokens, &symbols, "WETH")
            .unwrap_err()
            .to_string();
        assert!(err.contains("USDT") && err.contains("cNGN"), "{err}");
        let stranger = "0x2222222222222222222222222222222222222222";
        let err = resolve_token(&tokens, &symbols, stranger)
            .unwrap_err()
            .to_string();
        assert!(err.contains("needs no Permit2"), "{err}");
        let twins = vec!["X".to_string(), "x".to_string()];
        let err = resolve_token(&tokens, &twins, "X").unwrap_err().to_string();
        assert!(err.contains("by address"), "{err}");
    }

    #[test]
    fn a_symbol_reaches_the_terminal_as_plain_characters_only() {
        let abi = |s: &[u8]| {
            let mut out = U256::from(32).to_be_bytes::<32>().to_vec();
            out.extend(U256::from(s.len()).to_be_bytes::<32>());
            let mut body = s.to_vec();
            body.resize(s.len().div_ceil(32) * 32, 0);
            out.extend(body);
            out
        };
        assert_eq!(decode_symbol(&abi(b"USDT")).as_deref(), Some("USDT"));
        // A terminal escape in a token's own symbol is dropped, not printed.
        assert_eq!(
            decode_symbol(&abi(b"US\x1b[2JDT\n")).as_deref(),
            Some("US2JDT")
        );
        let mut bytes32 = b"MKR".to_vec();
        bytes32.resize(32, 0);
        assert_eq!(decode_symbol(&bytes32).as_deref(), Some("MKR"));
        assert_eq!(decode_symbol(&[]), None);
        assert_eq!(decode_symbol(&abi(b"\x00\x01")), None);
    }

    #[test]
    fn an_approve_is_read_back_from_its_calldata() {
        let data = encode_approve(CANONICAL_PERMIT2, U256::from(42));
        assert_eq!(
            decode_approve(&data),
            Some((CANONICAL_PERMIT2, U256::from(42)))
        );
        assert_eq!(decode_approve(&data[..67]), None);
        assert_eq!(decode_approve(&encode_balance_of(CANONICAL_PERMIT2)), None);
    }

    #[test]
    fn amounts_read_like_amounts() {
        assert_eq!(
            display(U256::from(17_750_500_000u64), 6, "ZARU"),
            "17,750.5 ZARU"
        );
        assert_eq!(display(U256::from(999u64), 0, "T"), "999 T");
        assert_eq!(display(U256::ZERO, 6, "USDT"), "0 USDT");
        assert_eq!(display(atoms(1_000_000), 18, "USDT"), "1,000,000 USDT");
    }

    #[test]
    fn the_notes_say_what_the_cap_does_to_the_bot() {
        let reading = Reading {
            balance: atoms(500),
            allowance: atoms(100),
            total_supply: atoms(1_000_000),
        };
        let two = plan_steps(atoms(100), atoms(800), false);
        let text = notes(&usdt(), "USDT", &reading, atoms(800), &two).join("\n");
        assert!(text.contains("won't start"), "below the bot's size: {text}");
        assert!(text.contains("two approves"), "{text}");
        assert!(text.contains("more than the wallet holds"), "{text}");
        assert!(text.contains("custodian approves"), "{text}");

        let one = plan_steps(atoms(100), atoms(5_000), true);
        let text = notes(&usdt(), "USDT", &reading, atoms(5_000), &one).join("\n");
        assert!(
            !text.contains("won't start") && !text.contains("two approves"),
            "{text}"
        );

        let max = SpentToken {
            uses_max_liquidity: true,
            ..usdt()
        };
        let text = notes(&max, "USDT", &reading, atoms(5_000), &one).join("\n");
        assert!(text.contains("\"max\""), "{text}");
    }

    #[test]
    fn the_journal_round_trips_and_a_broken_one_stops_everything() {
        let dir = scratch("journal");
        let path = dir.join(JOURNAL_FILE);
        assert_eq!(read_journal(&path).unwrap(), Journal::default());
        let mut journal = Journal::default();
        journal.pending.insert(
            "0xabc".into(),
            Pending {
                token: "0xabc".into(),
                kind: StepKind::Reset,
                amount: "0".into(),
                target: "5".into(),
                external_tx_id: "stitch-allowance-x".into(),
                fireblocks_tx_id: Some("fb-1".into()),
                submitted_at_ms: 1,
            },
        );
        write_journal(&path, &journal).unwrap();
        assert_eq!(read_journal(&path).unwrap(), journal);
        std::fs::write(&path, "{ not json").unwrap();
        let err = read_journal(&path).unwrap_err().to_string();
        assert!(err.contains("doesn't parse"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn only_open_contract_calls_from_the_vault_count_as_in_flight() {
        let row = |op: &str, vault: &str, status: &str| {
            json!({
                "id": format!("{op}-{vault}-{status}"), "operation": op, "status": status,
                "source": { "type": "VAULT_ACCOUNT", "id": vault },
                "destinationAddress": USDT,
                "extraParameters": { "contractCallData": alloy_primitives::hex::encode_prefixed(encode_approve(CANONICAL_PERMIT2, U256::from(1))) },
            })
        };
        let list = json!([
            row("CONTRACT_CALL", "7", "PENDING_AUTHORIZATION"),
            row("TYPED_MESSAGE", "7", "PENDING_SIGNATURE"),
            row("CONTRACT_CALL", "8", "PENDING_AUTHORIZATION"),
            row("CONTRACT_CALL", "7", "COMPLETED"),
            row("CONTRACT_CALL", "7", "REJECTED"),
        ]);
        let open = crate::signer::fireblocks::open_calls_in(&list, "7");
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!(open[0].destination, Some(USDT.parse().unwrap()));
        assert_eq!(
            open[0].calldata.as_deref().and_then(decode_approve),
            Some((CANONICAL_PERMIT2, U256::from(1)))
        );
    }

    // End to end, against the mock node and a fake Fireblocks.

    #[derive(Default)]
    struct Fake {
        /// Every `POST /v1/transactions` body, in order.
        posted: Vec<Value>,
        /// Every transaction Fireblocks knows, as its list rows.
        txs: Vec<Value>,
        /// Create the next submission, then answer 500: a lost response.
        lose_next_response: bool,
        /// Refuse the next submission without creating it.
        refuse_next: bool,
    }

    type Shared = Arc<Mutex<Fake>>;

    async fn fake_fireblocks(fake: Shared) -> String {
        fake_fireblocks_on(fake, 56, "BNB_BSC").await
    }

    async fn fake_fireblocks_on(fake: Shared, chain_id: u64, native: &'static str) -> String {
        async fn list(
            State(f): State<Shared>,
            Query(q): Query<HashMap<String, String>>,
        ) -> Json<Value> {
            let f = f.lock().unwrap();
            Json(Value::Array(
                f.txs
                    .iter()
                    .filter(|t| q.get("status").map(String::as_str) == t["status"].as_str())
                    .filter(|t| q.get("sourceId").map(String::as_str) == t["source"]["id"].as_str())
                    .cloned()
                    .collect(),
            ))
        }
        async fn create(State(f): State<Shared>, Json(body): Json<Value>) -> Response {
            let mut f = f.lock().unwrap();
            if std::mem::take(&mut f.refuse_next) {
                return (StatusCode::BAD_REQUEST, "refused").into_response();
            }
            let id = format!("fb-{}", f.txs.len() + 1);
            f.posted.push(body.clone());
            f.txs.push(json!({
                "id": id, "status": "PENDING_AUTHORIZATION", "operation": body["operation"],
                "source": body["source"], "externalTxId": body["externalTxId"],
                "destinationAddress": body["destination"]["oneTimeAddress"]["address"],
                "note": body["note"], "extraParameters": body["extraParameters"],
            }));
            if std::mem::take(&mut f.lose_next_response) {
                return (StatusCode::INTERNAL_SERVER_ERROR, "lost").into_response();
            }
            Json(json!({ "id": id, "status": "SUBMITTED" })).into_response()
        }
        async fn one(State(f): State<Shared>, UrlPath(id): UrlPath<String>) -> Response {
            let f = f.lock().unwrap();
            match f.txs.iter().find(|t| t["id"] == id.as_str()) {
                Some(t) => Json(t.clone()).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        async fn by_external(State(f): State<Shared>, UrlPath(ext): UrlPath<String>) -> Response {
            let f = f.lock().unwrap();
            match f.txs.iter().find(|t| t["externalTxId"] == ext.as_str()) {
                Some(t) => Json(t.clone()).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        let app = Router::new()
            .route(
                "/v1/blockchains",
                get(move || async move {
                    Json(json!({
                        "data": [{ "onchain": { "protocol": "EVM", "chainId": chain_id.to_string() }, "nativeAssetId": native }],
                        "next": null,
                    }))
                }),
            )
            .route(
                "/v1/assets/{id}",
                get(|UrlPath(id): UrlPath<String>| async move { Json(json!({ "legacyId": id })) }),
            )
            .route("/v1/transactions", get(list).post(create))
            .route("/v1/transactions/{id}", get(one))
            .route("/v1/transactions/external_tx_id/{ext}", get(by_external))
            .with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        format!("http://{addr}")
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stitch-allowance-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The chain as most tests want it: both tokens readable, nothing
    /// approved yet, 500 of each in the wallet.
    fn chain() -> MockChain {
        MockChain::on(56)
            .symbol(USDT, "USDT")
            .symbol(CNGN, "cNGN")
            .view(USDT, "decimals()", U256::from(18))
            .view(CNGN, "decimals()", U256::from(6))
            .view(USDT, "totalSupply()", atoms(10_000_000_000))
            .view(CNGN, "totalSupply()", U256::from(1_000_000_000_000_000u64))
            .balance(USDT, 500 * E18)
            .balance(CNGN, 500_000_000)
    }

    struct Harness {
        _node: MockNode,
        rpc: Rpc,
        fake: Shared,
        fireblocks: FireblocksSigner,
        cfg: Config,
        custody: Custody,
        dir: PathBuf,
    }

    impl Harness {
        async fn new(chain: MockChain) -> Self {
            let cfg = config_with(FIREBLOCKS);
            let custody = custody_of(&cfg).unwrap();
            let fake = Shared::default();
            let url = fake_fireblocks(fake.clone()).await;
            let node = mock_rpc(chain).await;
            Self {
                rpc: Rpc::new(node.url.clone()),
                _node: node,
                fireblocks: FireblocksSigner::for_fake_api(&url, "7", custody.owner),
                fake,
                cfg,
                custody,
                dir: scratch("e2e"),
            }
        }

        /// The same Fireblocks and journal, after the chain moved on.
        async fn on_chain(mut self, chain: MockChain) -> Self {
            let node = mock_rpc(chain).await;
            self.rpc = Rpc::new(node.url.clone());
            self._node = node;
            self
        }

        fn ctx(&self) -> Ctx<'_> {
            Ctx {
                cfg: &self.cfg,
                custody: &self.custody,
                journal: self.dir.join(JOURNAL_FILE),
                rpc: &self.rpc,
                fireblocks: &self.fireblocks,
            }
        }

        async fn set(
            &self,
            token: &str,
            cap: &str,
            dry_run: bool,
            answer: bool,
        ) -> (Result<Outcome>, String) {
            let mut out = Vec::new();
            let mut confirm = |_: &str| Ok(answer);
            let result = set(&self.ctx(), token, cap, dry_run, &mut confirm, &mut out).await;
            (result, String::from_utf8(out).unwrap())
        }

        fn posted(&self) -> Vec<Value> {
            self.fake.lock().unwrap().posted.clone()
        }

        fn mark(&self, id: &str, status: &str) {
            let mut f = self.fake.lock().unwrap();
            let tx = f.txs.iter_mut().find(|t| t["id"] == id).unwrap();
            tx["status"] = json!(status);
            tx["txHash"] = json!("0xfeed");
        }

        fn journal(&self) -> Journal {
            read_journal(&self.dir.join(JOURNAL_FILE)).unwrap()
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    fn calldata_of(body: &Value) -> Vec<u8> {
        let hex = body["extraParameters"]["contractCallData"]
            .as_str()
            .unwrap();
        alloy_primitives::hex::decode(hex.trim_start_matches("0x")).unwrap()
    }

    #[tokio::test]
    async fn a_cap_from_zero_is_one_contract_call_the_custodian_approves() {
        let h = Harness::new(chain()).await;
        let (result, out) = h.set("USDT", "10000", false, true).await;
        assert_eq!(
            result.unwrap(),
            Outcome::Submitted {
                fireblocks_tx_id: "fb-1".into(),
                index: 1,
                count: 1
            },
            "{out}"
        );
        let posted = h.posted();
        assert_eq!(posted.len(), 1);
        let body = &posted[0];
        assert_eq!(body["operation"], "CONTRACT_CALL");
        assert_eq!(body["source"]["id"], "7");
        assert_eq!(body["assetId"], "BNB_BSC");
        assert_eq!(body["amount"], "0", "an approve moves no native value");
        assert_eq!(
            body["destination"]["oneTimeAddress"]["address"],
            USDT.to_lowercase(),
            "the call goes to the token, never to Permit2 or anywhere typed"
        );
        assert_eq!(
            decode_approve(&calldata_of(body)),
            Some((CANONICAL_PERMIT2, atoms(10_000)))
        );
        let note = body["note"].as_str().unwrap();
        assert!(note.contains("USDT to 10000, step 1 of 1"), "{note}");
        let ext = body["externalTxId"].as_str().unwrap();
        assert!(ext.starts_with("stitch-allowance-"), "{ext}");

        let pending = &h.journal().pending[&USDT.to_lowercase()];
        assert_eq!(pending.external_tx_id, ext);
        assert_eq!(pending.fireblocks_tx_id.as_deref(), Some("fb-1"));
        assert!(out.contains("PENDING_AUTHORIZATION"), "{out}");
        assert!(out.contains("Nothing has changed on-chain yet"), "{out}");
    }

    #[tokio::test]
    async fn a_rerun_while_the_custodian_hasnt_decided_sends_nothing() {
        let h = Harness::new(chain()).await;
        h.set("USDT", "10000", false, true).await.0.unwrap();

        let (result, out) = h.set("USDT", "10000", false, true).await;
        assert!(
            matches!(result.unwrap(), Outcome::StillWaiting { ref status, .. } if status == "PENDING_AUTHORIZATION"),
            "{out}"
        );
        // A different cap while the first is open could land in either order.
        let (result, _) = h.set("USDT", "20000", false, true).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("still open"), "{err}");
        assert_eq!(h.posted().len(), 1, "nothing new was sent");
    }

    #[tokio::test]
    async fn someone_elses_open_approve_to_the_token_blocks_a_new_one() {
        let h = Harness::new(chain()).await;
        h.fake.lock().unwrap().txs.push(json!({
            "id": "console-1", "status": "PENDING_AUTHORIZATION", "operation": "CONTRACT_CALL",
            "source": { "type": "VAULT_ACCOUNT", "id": "7" }, "destinationAddress": USDT,
            "extraParameters": { "contractCallData": alloy_primitives::hex::encode_prefixed(encode_approve(CANONICAL_PERMIT2, atoms(1_000))) },
        }));
        let (result, _) = h.set("USDT", "10000", false, true).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("console-1"), "{err}");
        assert!(err.contains("approve(Permit2, 1,000 USDT)"), "{err}");
        assert!(h.posted().is_empty());
        // The other token isn't held up by it.
        let (result, out) = h.set("cNGN", "2000", false, true).await;
        assert!(
            matches!(result.unwrap(), Outcome::Submitted { .. }),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_token_that_refuses_a_direct_change_goes_through_zero_in_two_runs() {
        let usdt_like = chain()
            .allowance(USDT, 1_000 * E18)
            .reverting(USDT, "approve(address,uint256)");
        let h = Harness::new(usdt_like).await;
        let (result, out) = h.set("USDT", "10000", false, true).await;
        assert_eq!(
            result.unwrap(),
            Outcome::Submitted {
                fireblocks_tx_id: "fb-1".into(),
                index: 1,
                count: 2
            },
            "{out}"
        );
        assert!(out.contains("2. approve(Permit2, 10,000 USDT)"), "{out}");
        assert!(out.contains("this side can't fill"), "{out}");
        let first = &h.posted()[0];
        assert_eq!(
            decode_approve(&calldata_of(first)),
            Some((CANONICAL_PERMIT2, U256::ZERO)),
            "step 1 resets to zero"
        );
        assert!(first["note"]
            .as_str()
            .unwrap()
            .contains("to 0, step 1 of 2"));

        // The reset mines; the chain now shows a zero allowance.
        h.mark("fb-1", "COMPLETED");
        let h = h.on_chain(chain()).await;
        let (result, out) = h.set("USDT", "10000", false, true).await;
        assert_eq!(
            result.unwrap(),
            Outcome::Submitted {
                fireblocks_tx_id: "fb-2".into(),
                index: 2,
                count: 2
            },
            "{out}"
        );
        let second = &h.posted()[1];
        assert_eq!(
            decode_approve(&calldata_of(second)),
            Some((CANONICAL_PERMIT2, atoms(10_000)))
        );
        assert!(second["note"]
            .as_str()
            .unwrap()
            .contains("to 10000, step 2 of 2"));
    }

    #[tokio::test]
    async fn a_reset_that_mined_on_a_node_that_hasnt_caught_up_sends_nothing() {
        let usdt_like = || {
            chain()
                .allowance(USDT, 1_000 * E18)
                .reverting(USDT, "approve(address,uint256)")
        };
        let h = Harness::new(usdt_like()).await;
        h.set("USDT", "10000", false, true).await.0.unwrap();
        let (result, out) = h.set("USDT", "10000", false, true).await;
        assert!(
            matches!(result.unwrap(), Outcome::StillWaiting { .. }),
            "{out}"
        );
        assert!(out.contains("the reset of USDT to 0"), "{out}");

        h.mark("fb-1", "COMPLETED");
        // Fireblocks says it mined; this node still reads the old allowance.
        let h = h.on_chain(usdt_like()).await;
        let (result, _) = h.set("USDT", "10000", false, true).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("hasn't caught up"), "{err}");
        assert_eq!(h.posted().len(), 1, "no second reset");

        // Once it has, the cap goes out as the second of two steps.
        let h = h.on_chain(chain()).await;
        let (result, out) = h.set("USDT", "10000", false, true).await;
        assert!(
            matches!(
                result.unwrap(),
                Outcome::Submitted {
                    index: 2,
                    count: 2,
                    ..
                }
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn nothing_is_sent_for_a_dry_run_a_no_or_a_cap_already_in_place() {
        let h = Harness::new(chain().allowance(USDT, 10_000 * E18)).await;
        let (result, _) = h.set("USDT", "10000", false, true).await;
        assert_eq!(result.unwrap(), Outcome::AlreadyAtCap);

        let (result, out) = h.set("USDT", "20000", true, true).await;
        assert_eq!(result.unwrap(), Outcome::DryRun);
        assert!(out.contains("new cap    20,000 USDT"), "{out}");

        let (result, _) = h.set("USDT", "20000", false, false).await;
        assert_eq!(result.unwrap(), Outcome::Declined);

        for cap in ["max", "20000000000"] {
            let (result, _) = h.set("USDT", cap, false, true).await;
            assert!(result.is_err(), "{cap} must be refused");
        }
        assert!(h.posted().is_empty());
        assert!(h.journal().pending.is_empty());
    }

    #[tokio::test]
    async fn a_lost_response_is_found_by_its_external_id_and_a_refusal_is_forgotten() {
        let h = Harness::new(chain()).await;
        h.fake.lock().unwrap().lose_next_response = true;
        let (result, out) = h.set("USDT", "10000", false, true).await;
        assert!(
            matches!(result.unwrap(), Outcome::Submitted { ref fireblocks_tx_id, .. } if fireblocks_tx_id == "fb-1"),
            "{out}"
        );
        assert_eq!(h.posted().len(), 1, "sent once, not again");

        h.fake.lock().unwrap().refuse_next = true;
        let (result, _) = h.set("cNGN", "2000", false, true).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("nothing was sent"), "{err}");
        assert!(!h.journal().pending.contains_key(&CNGN.to_lowercase()));
    }

    #[tokio::test]
    async fn a_token_whose_decimals_disagree_with_the_config_stops_everything() {
        let h = Harness::new(chain().view(USDT, "decimals()", U256::from(6))).await;
        let (result, _) = h.set("USDT", "10000", false, true).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("power of ten"), "{err}");
        assert!(h.posted().is_empty());
    }

    #[tokio::test]
    async fn the_report_shows_each_allowance_against_the_bots_size_and_whats_in_flight() {
        let h = Harness::new(chain().allowance(USDT, 400 * E18)).await;
        h.set("cNGN", "2000", false, true).await.0.unwrap();
        h.fake.lock().unwrap().txs.push(json!({
            "id": "console-1", "status": "PENDING_AUTHORIZATION", "operation": "CONTRACT_CALL",
            "source": { "type": "VAULT_ACCOUNT", "id": "7" }, "destinationAddress": USDT,
            "extraParameters": { "contractCallData": alloy_primitives::hex::encode_prefixed(encode_approve(CANONICAL_PERMIT2, atoms(1_000))) },
        }));
        let mut out = Vec::new();
        report(&h.ctx(), &mut out).await.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("allowance  400 USDT"), "{out}");
        assert!(out.contains("won't start until it's raised"), "{out}");
        assert!(
            out.contains("enough to start") || out.contains("cNGN"),
            "{out}"
        );
        assert!(
            out.contains("requested  2,000 cNGN by this command: fb-1, PENDING_AUTHORIZATION"),
            "{out}"
        );
        assert!(
            out.contains("console-1 PENDING_AUTHORIZATION: approve(Permit2, 1,000 USDT)"),
            "{out}"
        );
        assert_eq!(
            out.matches("fb-1").count(),
            1,
            "its own request is listed once: {out}"
        );
    }
}
