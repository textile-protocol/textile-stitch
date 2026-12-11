// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! Talking to an EVM node. [`rpc`] is the JSON-RPC client and the signing
//! wallet that lands transactions, [`tx`] is the EIP-1559 encoding underneath
//! it, [`gas_caps`] bounds what a send may bid whatever the node suggests,
//! [`gas_reserve`] keeps gas back when a corridor trades the gas coin itself,
//! [`multicall`] batches read-only calls so a polling loop costs one round
//! trip instead of one per view, [`snapshot`] puts the bot's latest reads on
//! disk so the panel doesn't ask the chain again, and [`approve`] is the
//! one-time Permit2 allowance every quoted token needs before a filler can
//! execute an order. [`custody_allowance`] sets that allowance to an exact
//! cap through a custodian, for a wallet whose key the bot doesn't hold.
//! [`erc8004`] is the optional onchain agent identity `stitch register` mints.

pub mod approve;
pub mod custody_allowance;
pub mod erc8004;
pub mod gas_caps;
pub mod gas_reserve;
#[cfg(test)]
pub(crate) mod mock_node;
pub mod multicall;
pub mod rpc;
pub mod snapshot;
pub mod tx;
pub mod withdraw;
