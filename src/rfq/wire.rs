// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! JSON frame types for the venue's maker WebSocket (`/v2/maker/stream`).
//!
//! Amounts are atomic-unit decimal strings, rates are RAY (1e27) decimal
//! strings, timestamps are ISO-8601 — all kept as strings here and converted
//! at the use site, so a frame round-trips byte-stable and a change in the
//! venue's precision can't silently truncate through a float.
//!
//! Both directions derive `Serialize` and `Deserialize`: the extra derive is
//! only used by tests, and it keeps the round-trip property checkable.

use serde::{Deserialize, Serialize};

// --- venue → maker ---

/// Every frame the venue sends. Internally tagged on `type`; an unknown tag
/// fails to parse and the read loop logs-and-ignores it, so the venue can add
/// frame types without breaking older makers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum VenueFrame {
    #[serde(rename = "challenge")]
    Challenge(ChallengeFrame),
    #[serde(rename = "sessionAccepted")]
    SessionAccepted(SessionAcceptedFrame),
    #[serde(rename = "quoteRequest")]
    QuoteRequest(QuoteRequestFrame),
    #[serde(rename = "quoteResult")]
    QuoteResult(QuoteResultFrame),
    #[serde(rename = "quoteExpired")]
    QuoteExpired(QuoteExpiredFrame),
    #[serde(rename = "attestRequest")]
    AttestRequest(AttestRequestFrame),
    #[serde(rename = "closeRedeemRequest")]
    CloseRedeemRequest(CloseRedeemRequestFrame),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChallengeFrame {
    /// 32-byte hex challenge, echoed back verbatim in the session frame.
    pub challenge: String,
    /// When the venue stops accepting an answer, ISO-8601 UTC. The bot signs
    /// until then. Empty if the venue left it out.
    #[serde(default)]
    pub expires_at: String,
    pub domain: SessionDomain,
}

/// The EIP-712 domain the venue asks the maker to sign under. The name is the
/// LIVE/TEST split; version is currently always "1".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDomain {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CorridorPairFrame {
    pub slug: String,
    pub chain_id: u64,
    pub collateral_token: String,
    pub debt_token: String,
    /// How much worse for the taker than the levels it routed on a firm reply
    /// may be before the venue strikes it as `level_slack`, in bps. Read at
    /// authentication, so a change arrives with the next session. Absent from
    /// a venue that predates the field.
    #[serde(default)]
    pub level_slack_bps: Option<u32>,
}

/// A wallet slot the venue holds for this maker. For a vault maker
/// `funding_wallet` is the OperatorVault and `signing_address` is its strategy
/// signer; for an EOA maker the two are the same address.
///
/// A maker is not limited to one slot per chain — the only uniqueness the
/// venue enforces is `(chainId, fundingWallet)` — so `signing_address` is what
/// says which slot the session that just authenticated belongs to.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MakerWalletFrame {
    pub chain_id: u64,
    pub funding_wallet: String,
    /// Absent from a venue that predates the field.
    #[serde(default)]
    pub signing_address: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAcceptedFrame {
    pub maker_id: String,
    pub signing_address: String,
    pub heartbeat_interval_ms: u64,
    pub heartbeat_timeout_ms: u64,
    /// Corridor slugs the venue routes to this maker.
    pub corridors: Vec<String>,
    /// Additive: tokens per slug so the bot can bind without `rfq_corridor`.
    #[serde(default)]
    pub corridor_pairs: Vec<CorridorPairFrame>,
    /// Additive: the wallet every order this session signs is attributed to.
    /// Empty from a venue that predates the field, which reads as "cannot
    /// check" rather than "mismatch".
    #[serde(default)]
    pub funding_wallets: Vec<MakerWalletFrame>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteRequestFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall: Option<RecallOffer>,
    pub rfq_id: String,
    pub corridor_id: String,
    pub chain_id: u64,
    /// Token the TAKER sells — what the maker's signed order receives.
    pub sell_token: String,
    /// Token the taker buys — what the maker's signed order pays.
    pub buy_token: String,
    /// Exactly one of `sell_amount` / `buy_amount` is set.
    pub sell_amount: Option<String>,
    pub buy_amount: Option<String>,
    pub taker: String,
    /// Hard reply cutoff; the venue drops anything after it.
    pub reply_by: String,
    pub quote_ttl_ms: u64,
    pub max_expires_at: String,
    pub fee_bps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteResultFrame {
    pub rfq_id: String,
    /// `selected` | `lost_price` | `late` | `invalid` | `no_quote`. Kept as a
    /// string: results are informational and a new value must not break parsing.
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
/// The venue accept window closed. This does not revoke the signed order;
/// inventory remains reserved through its deadline plus clock skew.
pub struct QuoteExpiredFrame {
    pub rfq_id: String,
}

// --- maker → venue ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum MakerFrame {
    #[serde(rename = "session")]
    Session(SessionFrame),
    #[serde(rename = "levels")]
    Levels(LevelsFrame),
    #[serde(rename = "quoteResponse")]
    QuoteResponse(QuoteResponseFrame),
    #[serde(rename = "quoteReject")]
    QuoteReject(QuoteRejectFrame),
    #[serde(rename = "attestResponse")]
    AttestResponse(AttestResponseFrame),
    #[serde(rename = "attestReject")]
    AttestReject(AttestRejectFrame),
    #[serde(rename = "closeRedeemAck")]
    CloseRedeemAck(CloseRedeemAckFrame),
    #[serde(rename = "closeRedeemReject")]
    CloseRedeemReject(CloseRedeemRejectFrame),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFrame {
    pub maker_id: String,
    pub signing_address: String,
    /// The challenge hex from the venue, echoed verbatim.
    pub challenge: String,
    /// Unix milliseconds, a JSON number (not a string).
    pub issued_at: u64,
    /// 65-byte EIP-712 signature over the MakerSession struct, 0x-hex.
    pub signature: String,
    /// Which bot this is, so one funding wallet can run several — per chain,
    /// or several on one chain, even quoting the same corridor. The venue
    /// supersedes a session only when the same instance id reconnects, so this
    /// value must be stable across restarts and distinct per process.
    ///
    /// Outside the signature deliberately: it grants nothing (the venue still
    /// takes a session's corridors from its own registry), so it can only split
    /// this maker's own footprint. Omitted by older builds, which the venue
    /// then treats as one session per credential chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// `[rfq].allowed_takers`, lowercased 0x hex. The venue only sends this
    /// session requests from these takers and keeps its levels out of public
    /// prices. Outside the signature for the same reason as `instance_id`: it
    /// can only narrow this maker's own footprint. Omitted when the bot quotes
    /// every taker, which is what older builds look like.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_takers: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LevelsFrame {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recall_asks: Vec<Level>,
    pub corridor_id: String,
    pub as_of: String,
    /// Maker buys collateral. Sizes are collateral atomic on BOTH sides.
    pub bids: Vec<Level>,
    /// Maker sells collateral.
    pub asks: Vec<Level>,
    /// The mid this book was priced from: debt-per-collateral, decimal-
    /// normalized, RAY scaled — the same units as each level's `rate_ray`.
    /// Bid and ask are this mid less and plus the configured offsets, so it
    /// lets the venue say how the spread splits between the two sides.
    /// Informational only: routing never reads it. Omitted when not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_rate_ray: Option<String>,
    /// Fixed offsets from Stitch settings, before pricing adjustments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_bid_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_ask_bps: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Level {
    /// Collateral atomic units.
    pub size: String,
    /// Debt-per-collateral rate, decimal-normalized, RAY (1e27) scaled.
    pub rate_ray: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteResponseFrame {
    /// Fixed configured offset for this order's side, for reporting only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_spread_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall: Option<RecallAuthorization>,
    pub rfq_id: String,
    /// Gross the taker sends. Exact-input: echoes the request's sellAmount.
    pub sell_amount: String,
    /// What the maker pays — the signed order's input amount.
    pub buy_amount: String,
    /// Venue-fee projection: floor(output × feeBps / 10000). NOT an output of
    /// the signed order; the reactor's controller injects it at fill time.
    pub fee_amount: String,
    pub expires_at: String,
    /// `abi.encode(LimitOrder)`, 0x-hex.
    pub encoded_order: String,
    /// Permit2 witness signature, 0x-hex, 65 bytes.
    pub signature: String,
    /// The funding wallet (same address signs and funds).
    pub signer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteRejectFrame {
    pub rfq_id: String,
    pub reason: RejectReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    Inventory,
    ToxicTaker,
    StaleFeed,
    /// The feed's print is fresh, but the feed flagged it `degraded`: a held,
    /// clamped or fallback value. The venue stores reject reasons as free
    /// text, so it takes this one without a venue change.
    DegradedFeed,
    Size,
    Busy,
    /// `[rfq].allowed_takers` is set and the request's taker is not on it.
    /// A policy answer, not a failure to quote: the venue does not count it
    /// as a miss against this maker's health.
    TakerNotAllowed,
    /// The taker is an OTC desk's wallet and its account on this bot has no
    /// room left on this side ([`crate::rfq::desk`]). Over the room but not at
    /// zero, the bot sizes the quote down instead. A limit of that taker's,
    /// not a failure to quote: the venue excuses it from the maker's bench
    /// when its own desk records back it.
    TakerLimit,
}

// --- NAV attestation co-signing ---

/// `NavAttestation` as the venue sends it: address as-is, every uint a
/// decimal string. Mirrors `serializeNavAttestation` on the venue.
///
/// `nav` is there only for vaults built before the struct dropped it (domain
/// version `1`); newer vaults derive it themselves and the venue leaves it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavAttestationWire {
    pub vault: String,
    pub chain_id: String,
    pub epoch_id: String,
    pub corridor_asset_price: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nav: Option<String>,
    pub last_settled_nav: String,
    pub free_settlement: String,
    pub free_corridor: String,
    pub valid_after: String,
    pub valid_until: String,
}

/// The venue asking this bot, as the vault's strategy signer, to countersign
/// an attestation the risk signer already signed. The vault settles an epoch
/// only against both signatures.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttestRequestFrame {
    pub request_id: String,
    pub chain_id: u64,
    pub vault: String,
    pub epoch_id: String,
    pub attestation: NavAttestationWire,
    /// Hard cutoff (absolute venue clock). A later reply is dropped.
    pub reply_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttestResponseFrame {
    pub request_id: String,
    pub signature: String,
    pub signer: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttestRejectFrame {
    pub request_id: String,
    pub reason: AttestRejectReason,
}

/// Close a redeem epoch on the vault this bot signs for.
///
/// Not a signature — a transaction. `closeRedeemEpoch` gates on `msg.sender`,
/// and the venue's keeper is on the permissionless path, which waits
/// `redemptionEpochDuration + valuationTimeout`. This key does not, so the
/// venue asks it to send the close. Closing bumps the trading epoch and kills
/// every order signed under the old one, so the bot checks the epoch against
/// its own chain read first.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseRedeemRequestFrame {
    pub request_id: String,
    pub chain_id: u64,
    pub vault: String,
    pub epoch_id: String,
    /// Hard cutoff (absolute venue clock). A later reply is dropped.
    pub reply_by: String,
}

/// Accepted. Not "mined", and not even "sent": the close plans a nonce,
/// estimates gas and waits on a receipt, all of it past the reply budget. The
/// venue does not watch it — it reads the epoch's state on its next tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseRedeemAckFrame {
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseRedeemRejectFrame {
    pub request_id: String,
    pub reason: CloseRedeemRejectReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseRedeemRejectReason {
    /// Not the vault this bot signs for, or not its chain.
    WrongVault,
    /// Our own read says this is not an open redeem epoch, or not yet due.
    NotDue,
    /// A close for this epoch is already in flight from this bot.
    InFlight,
    /// The signing key holds no native balance to pay for the close.
    Unfunded,
    /// Could not read the chain, sign, or broadcast in time.
    Busy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttestRejectReason {
    /// Not the vault this bot signs for, or not its chain.
    WrongVault,
    /// No usable price of our own to check the attested one against.
    StaleFeed,
    /// Our own price is fresh, but the feed flagged it `degraded`, so it
    /// can't vouch for the attested one. Free text to the venue, like
    /// [`RejectReason::DegradedFeed`].
    DegradedFeed,
    /// The attested corridor price is too far from our own.
    Price,
    /// The attested figures do not match what the chain shows.
    Figures,
    /// Could not read the chain in time.
    Busy,
    /// The validity window is not a short, current one: it opens in the
    /// future, has already ended, or runs longer than the bot will sign for.
    Window,
    /// The epoch is not closed on chain, so it cannot be settled yet.
    NotClosed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_request_round_trips_the_documented_shape() {
        let json = r#"{
            "type": "quoteRequest",
            "rfqId": "rfq_123",
            "corridorId": "cngn-usdc",
            "chainId": 8453,
            "sellToken": "0x1111111111111111111111111111111111111111",
            "buyToken": "0x2222222222222222222222222222222222222222",
            "sellAmount": "1000000000",
            "buyAmount": null,
            "taker": "0x3333333333333333333333333333333333333333",
            "replyBy": "2026-08-05T10:00:00.750Z",
            "quoteTtlMs": 5000,
            "maxExpiresAt": "2026-08-05T10:02:00.000Z",
            "feeBps": 1
        }"#;
        let frame: VenueFrame = serde_json::from_str(json).unwrap();
        let VenueFrame::QuoteRequest(req) = &frame else {
            panic!("wrong variant: {frame:?}");
        };
        assert_eq!(req.rfq_id, "rfq_123");
        assert_eq!(req.sell_amount.as_deref(), Some("1000000000"));
        assert_eq!(req.buy_amount, None);
        assert_eq!(req.fee_bps, 1);
        assert_eq!(req.quote_ttl_ms, 5000);

        // Round trip: re-serialized fields keep their wire names and the tag.
        let out: serde_json::Value = serde_json::to_value(&frame).unwrap();
        assert_eq!(out["type"], "quoteRequest");
        assert_eq!(out["rfqId"], "rfq_123");
        assert_eq!(out["corridorId"], "cngn-usdc");
        assert_eq!(out["feeBps"], 1);
        let back: VenueFrame = serde_json::from_value(out).unwrap();
        let VenueFrame::QuoteRequest(req2) = back else {
            panic!("round trip changed the variant");
        };
        assert_eq!(req2.sell_amount, req.sell_amount);
        assert_eq!(req2.max_expires_at, req.max_expires_at);
    }

    #[test]
    fn quote_response_serializes_with_wire_field_names() {
        let frame = MakerFrame::QuoteResponse(QuoteResponseFrame {
            configured_spread_bps: Some(1.25),
            recall: None,
            rfq_id: "rfq_123".into(),
            sell_amount: "1000000000".into(),
            buy_amount: "722000000".into(),
            fee_amount: "99990".into(),
            expires_at: "2026-08-05T10:00:05.000Z".into(),
            encoded_order: "0xdead".into(),
            signature: "0xbeef".into(),
            signer: "0x3333333333333333333333333333333333333333".into(),
        });
        let v: serde_json::Value = serde_json::to_value(&frame).unwrap();
        assert_eq!(v["type"], "quoteResponse");
        assert_eq!(v["configuredSpreadBps"], 1.25);
        assert_eq!(v["sellAmount"], "1000000000");
        assert_eq!(v["buyAmount"], "722000000");
        assert_eq!(v["feeAmount"], "99990");
        assert_eq!(v["encodedOrder"], "0xdead");
        assert_eq!(v["signer"], "0x3333333333333333333333333333333333333333");

        let back: MakerFrame = serde_json::from_value(v).unwrap();
        let MakerFrame::QuoteResponse(r) = back else {
            panic!("round trip changed the variant");
        };
        assert_eq!(r.fee_amount, "99990");
    }

    #[test]
    fn reject_reasons_use_snake_case_on_the_wire() {
        let frame = MakerFrame::QuoteReject(QuoteRejectFrame {
            rfq_id: "rfq_9".into(),
            reason: RejectReason::ToxicTaker,
        });
        let v: serde_json::Value = serde_json::to_value(&frame).unwrap();
        assert_eq!(v["type"], "quoteReject");
        assert_eq!(v["reason"], "toxic_taker");
        for (reason, wire) in [
            (RejectReason::Inventory, "inventory"),
            (RejectReason::StaleFeed, "stale_feed"),
            (RejectReason::DegradedFeed, "degraded_feed"),
            (RejectReason::Size, "size"),
            (RejectReason::Busy, "busy"),
            (RejectReason::TakerNotAllowed, "taker_not_allowed"),
            (RejectReason::TakerLimit, "taker_limit"),
        ] {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::Value::String(wire.into())
            );
        }
        let back: MakerFrame = serde_json::from_value(v).unwrap();
        let MakerFrame::QuoteReject(r) = back else {
            panic!("round trip changed the variant");
        };
        assert_eq!(r.reason, RejectReason::ToxicTaker);
    }

    #[test]
    fn session_frames_parse_the_documented_handshake() {
        let challenge: VenueFrame = serde_json::from_str(
            r#"{
                "type": "challenge",
                "challenge": "0x2222222222222222222222222222222222222222222222222222222222222222",
                "expiresAt": "2026-08-05T10:00:30.000Z",
                "domain": { "name": "Textile Maker Session (LIVE)", "version": "1" }
            }"#,
        )
        .unwrap();
        let VenueFrame::Challenge(c) = challenge else {
            panic!("wrong variant");
        };
        assert_eq!(c.domain.name, "Textile Maker Session (LIVE)");

        let accepted: VenueFrame = serde_json::from_str(
            r#"{
                "type": "sessionAccepted",
                "makerId": "mk_test",
                "signingAddress": "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
                "heartbeatIntervalMs": 15000,
                "heartbeatTimeoutMs": 45000,
                "corridors": ["cngn-usdc"]
            }"#,
        )
        .unwrap();
        let VenueFrame::SessionAccepted(a) = accepted else {
            panic!("wrong variant");
        };
        assert_eq!(a.heartbeat_timeout_ms, 45_000);
        assert_eq!(a.corridors, vec!["cngn-usdc"]);

        // issuedAt must serialize as a JSON number, not a string.
        let session = MakerFrame::Session(SessionFrame {
            maker_id: "mk_test".into(),
            signing_address: "0x7099…".into(),
            challenge: "0x2222…".into(),
            issued_at: 1_754_388_000_000,
            signature: "0xsig".into(),
            instance_id: Some("bsc-cngn".into()),
            allowed_takers: Some(vec!["0x00000000000000000000000000000000000000ab".into()]),
        });
        let v = serde_json::to_value(&session).unwrap();
        assert!(v["issuedAt"].is_u64());
        assert_eq!(v["issuedAt"], 1_754_388_000_000u64);
        assert_eq!(v["instanceId"], "bsc-cngn");
        assert_eq!(
            v["allowedTakers"],
            serde_json::json!(["0x00000000000000000000000000000000000000ab"])
        );
    }

    #[test]
    fn corridor_pairs_carry_the_level_slack_when_the_venue_sends_it() {
        let accepted: VenueFrame = serde_json::from_str(
            r#"{
                "type": "sessionAccepted",
                "makerId": "mk_test",
                "signingAddress": "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
                "heartbeatIntervalMs": 15000,
                "heartbeatTimeoutMs": 45000,
                "corridors": ["cngn-usdt-bsc", "older"],
                "corridorPairs": [
                    {"slug": "cngn-usdt-bsc", "chainId": 56, "collateralToken": "0xc1",
                     "debtToken": "0xd1", "levelSlackBps": 8},
                    {"slug": "older", "chainId": 56, "collateralToken": "0xc2",
                     "debtToken": "0xd2"}
                ]
            }"#,
        )
        .unwrap();
        let VenueFrame::SessionAccepted(a) = accepted else {
            panic!("wrong variant");
        };
        assert_eq!(a.corridor_pairs[0].level_slack_bps, Some(8));
        assert_eq!(a.corridor_pairs[1].level_slack_bps, None);
    }

    #[test]
    fn a_bot_without_an_instance_id_omits_the_field() {
        // The venue reads a missing instanceId as "one session per credential
        // chain", which is what an older build got. Sending `null` instead
        // would be a different thing to have to interpret.
        let session = MakerFrame::Session(SessionFrame {
            maker_id: "mk_test".into(),
            signing_address: "0x7099…".into(),
            challenge: "0x2222…".into(),
            issued_at: 1,
            signature: "0xsig".into(),
            instance_id: None,
            allowed_takers: None,
        });
        let v = serde_json::to_value(&session).unwrap();
        assert!(v.get("instanceId").is_none());
        // Same for a bot that quotes every taker: no `allowedTakers`, never
        // `null` or `[]`, which the venue refuses as an empty restriction.
        assert!(v.get("allowedTakers").is_none());
    }

    #[test]
    fn attest_frames_round_trip_the_documented_shape() {
        let json = r#"{
            "type": "attestRequest",
            "requestId": "att_1",
            "chainId": 8453,
            "vault": "0x2222222222222222222222222222222222222222",
            "epochId": "7",
            "attestation": {
                "vault": "0x2222222222222222222222222222222222222222",
                "chainId": "8453",
                "epochId": "7",
                "corridorAssetPrice": "1500000000000000000",
                "nav": "16000000",
                "lastSettledNav": "12345",
                "freeSettlement": "10000000",
                "freeCorridor": "4000000000000000000",
                "validAfter": "1700000000",
                "validUntil": "1700003600"
            },
            "replyBy": "2026-08-05T10:00:04.000Z"
        }"#;
        let frame: VenueFrame = serde_json::from_str(json).unwrap();
        let VenueFrame::AttestRequest(req) = &frame else {
            panic!("wrong variant: {frame:?}");
        };
        assert_eq!(req.request_id, "att_1");
        assert_eq!(req.attestation.free_corridor, "4000000000000000000");
        assert_eq!(req.attestation.nav.as_deref(), Some("16000000"));

        // A v2 vault's attestation has no `nav`. It must still parse: a frame
        // that fails to parse is dropped without a reply.
        let v2 = json.replace(r#""nav": "16000000","#, "");
        assert_ne!(v2, json);
        let frame: VenueFrame = serde_json::from_str(&v2).unwrap();
        let VenueFrame::AttestRequest(req) = &frame else {
            panic!("wrong variant: {frame:?}");
        };
        assert_eq!(req.attestation.nav, None);
        assert_eq!(req.attestation.last_settled_nav, "12345");

        let reject = MakerFrame::AttestReject(AttestRejectFrame {
            request_id: "att_1".into(),
            reason: AttestRejectReason::WrongVault,
        });
        let out: serde_json::Value = serde_json::to_value(&reject).unwrap();
        assert_eq!(out["type"], "attestReject");
        assert_eq!(out["requestId"], "att_1");
        assert_eq!(out["reason"], "wrong_vault");
        assert_eq!(
            serde_json::to_value(AttestRejectReason::DegradedFeed).unwrap(),
            "degraded_feed"
        );

        let ok = MakerFrame::AttestResponse(AttestResponseFrame {
            request_id: "att_1".into(),
            signature: "0xabcd".into(),
            signer: "0x1111111111111111111111111111111111111111".into(),
        });
        let out: serde_json::Value = serde_json::to_value(&ok).unwrap();
        assert_eq!(out["type"], "attestResponse");
        assert_eq!(out["signature"], "0xabcd");
    }

    #[test]
    fn an_unknown_frame_type_is_a_parse_error_not_a_panic() {
        let err = serde_json::from_str::<VenueFrame>(r#"{"type":"somethingNew","x":1}"#);
        assert!(err.is_err(), "unknown tags surface as errors to skip");
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecallOffer {
    pub route: String,
    pub assignment_id: String,
    pub executor: String,
    pub created_at: u64,
    pub accept_by: String,
    pub settle_by: String,
    pub capacity_atoms: String,
    pub max_recall_price: String,
    pub revision: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecallAuthorization {
    pub route: String,
    pub authorization: String,
    pub max_debit: String,
}
