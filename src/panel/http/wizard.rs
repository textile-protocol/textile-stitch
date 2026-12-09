// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! Adding a bot.
//!
//! The corridor list comes from [`crate::panel::corridors`] — Textile's registry
//! when it answers, the presets compiled into this binary when it doesn't — and
//! the file writing from [`crate::setup`], the same code the desktop wizard
//! runs, so a config created here is byte-identical to one created there. This
//! module only translates JSON into a [`setup::SignerSetup`] and then creates
//! the container.
//!
//! Secrets are write-only. They arrive in the request body, go through the writer
//! into an owner-only file, and are never read back by any route.

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use super::{bots, network_name, ApiError, AppState};
use crate::panel::{naming, provision};
use crate::pricing::feed::{HttpFeed, PriceFeed};
use crate::pricing::tick::is_price_usable;
use crate::setup::{self, CorridorEntry, CustomCorridor, LocalKeyMaterial, SignerSetup};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CorridorBody {
    pub id: String,
    pub display_name: String,
    pub network_label: String,
    pub chain_id: u64,
    /// The `stitch.toml` this corridor writes, so the wizard can show exactly
    /// what it is about to do.
    pub toml_template: String,
    /// Listed for visibility, but not yet selectable: the corridor's contracts
    /// aren't deployed, so its template still carries a placeholder reactor and
    /// `create` refuses it.
    pub pending_deploy: bool,
}

impl From<CorridorEntry> for CorridorBody {
    fn from(c: CorridorEntry) -> Self {
        Self {
            id: c.id,
            display_name: c.display_name,
            network_label: c.network_label,
            chain_id: c.chain_id,
            toml_template: c.toml_template,
            pending_deploy: c.pending_deploy,
        }
    }
}

/// The corridors a new bot can be created for, in display order.
///
/// Textile's corridor registry decides the list; the presets compiled into this
/// binary are the offline fallback and fill in what the registry doesn't carry
/// (testnets). `source` says which one the operator is looking at, and `warning`
/// says why when it's the fallback — see [`crate::panel::corridors`].
pub async fn corridors(State(state): State<AppState>) -> Response {
    let listing = state.corridors.list().await;
    let list: Vec<CorridorBody> = listing
        .corridors
        .into_iter()
        .map(CorridorBody::from)
        .collect();
    Json(serde_json::json!({
        "corridors": list,
        "source": listing.source.as_str(),
        "warning": listing.warning,
    }))
    .into_response()
}

/// How long one feed read may take before the Spread step gives up on the
/// example and shows the notional one. A screen is waiting on this.
const FEED_MID_BUDGET: std::time::Duration = std::time::Duration::from_secs(6);

#[derive(Deserialize)]
pub struct FeedMidQuery {
    pub url: String,
}

/// The mid a price feed is publishing right now, read the way the bot reads it.
///
/// The Spread step's worked example wants real numbers rather than a made-up
/// notional, and the browser can't fetch the feed itself: Textile's `/price`
/// only answers cross-origin for the app. So the panel fetches on its behalf,
/// through [`HttpFeed`], the adapter the running bot uses, so what the example
/// shows is exactly what the bot would quote around and not a second parser's
/// opinion of the same JSON.
///
/// Any http(s) URL the operator can type into the Sources step is allowed
/// here, because the bot they are about to create will fetch that same URL on
/// its own. The panel adds no reach the bot doesn't already have.
pub async fn feed_mid(Query(q): Query<FeedMidQuery>) -> Result<Response, ApiError> {
    let url = q.url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(ApiError::bad_request(
            "feed URL must start with http:// or https://",
        ));
    }
    let quote = tokio::time::timeout(FEED_MID_BUDGET, HttpFeed::new(url).fetch())
        .await
        .map_err(|_| anyhow::anyhow!("no answer within {}s", FEED_MID_BUDGET.as_secs()))
        .and_then(|r| r)
        .map_err(|e| {
            ApiError::new(
                axum::http::StatusCode::BAD_GATEWAY,
                format!("price feed did not answer with a price: {e:#}"),
            )
        })?;
    if !is_price_usable(quote.price) {
        return Err(ApiError::new(
            axum::http::StatusCode::BAD_GATEWAY,
            format!("price feed published {}, not a usable price", quote.price),
        ));
    }
    Ok(Json(serde_json::json!({
        "price": quote.price,
        "timestamp": quote.timestamp,
    }))
    .into_response())
}

/// Generate a fresh hot wallet for the "Create wallet" step.
///
/// Returns the seed phrase once so the SPA can show a backup screen. The phrase
/// is not stored server-side — the client posts it back (as `seedPhrase`) on
/// create / change-signer, and the writer persists only the derived hex key.
pub async fn generate_wallet() -> Result<Response, ApiError> {
    let wallet = crate::signer::generate_local_wallet()?;
    Ok(Json(serde_json::json!({
        "address": format!("{:?}", wallet.address).to_lowercase(),
        "seedPhrase": wallet.seed_phrase,
    }))
    .into_response())
}

/// Fireblocks credentials, posted so the panel can discover what the operator
/// would otherwise have to copy out of the console by hand.
///
/// Both fields are write-only: they are used for the call and dropped. Nothing
/// here is stored, logged, or echoed back — the response carries vault names and
/// an address, never a credential. Fireblocks has no read-only mode (every
/// request is stamped with the RSA key), so the pair that will later sign is
/// necessarily the pair that reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FireblocksCredentials {
    pub api_key: String,
    pub api_private_key: String,
    #[serde(default)]
    pub api_base_url: Option<String>,
}

impl FireblocksCredentials {
    fn client(&self) -> Result<crate::signer::fireblocks::Discovery, ApiError> {
        crate::signer::fireblocks::Discovery::new(
            &self.api_key,
            &self.api_private_key,
            self.api_base_url.as_deref(),
        )
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))
    }
}

/// The workspace's vault accounts, for the signer form's dropdown.
pub async fn fireblocks_vaults(
    Json(body): Json<FireblocksCredentials>,
) -> Result<Response, ApiError> {
    let vaults = body
        .client()?
        .vaults()
        .await
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(serde_json::json!({ "vaults": vaults })).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FireblocksVerifyRequest {
    #[serde(flatten)]
    pub credentials: FireblocksCredentials,
    pub vault_account_id: String,
    #[serde(default)]
    pub asset_id: Option<String>,
}

/// Sign one throwaway message for real, and report the address it proves plus
/// how long it took.
///
/// This is what lets the form fill in `operator_address` instead of asking for
/// it: the address is not merely read back from the API, it is the address a
/// signature actually recovered to. The latency is the other half — signing is a
/// create-then-poll round trip, and an operator deserves to know before they
/// start quoting whether it fits the venue's reply budget.
pub async fn fireblocks_verify(
    Json(body): Json<FireblocksVerifyRequest>,
) -> Result<Response, ApiError> {
    let verified = body
        .credentials
        .client()?
        .verify(&body.vault_account_id, body.asset_id.as_deref())
        .await
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(verified).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcpKmsVerifyRequest {
    pub key_version: String,
    pub credentials_json: String,
    #[serde(default)]
    pub api_base_url: Option<String>,
}

/// Read the key version's public key, sign one throwaway message with it, and
/// report the address that signature recovers to, the key's protection level
/// and how long the sign took.
///
/// Cloud KMS shows a PEM, not an Ethereum address, so this is what fills in
/// `operator_address` on the form instead of asking the operator to derive it.
pub async fn gcpkms_verify(Json(body): Json<GcpKmsVerifyRequest>) -> Result<Response, ApiError> {
    let verified = crate::signer::gcpkms::verify(
        &body.key_version,
        &body.credentials_json,
        body.api_base_url.as_deref(),
    )
    .await
    .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(verified).into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AwsKmsVerifyRequest {
    pub key_id: String,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub api_base_url: Option<String>,
    pub access_key_id: String,
    pub secret_access_key: String,
}

/// Read the key's public key, sign one throwaway message with it, and report
/// the address that signature recovers to and how long the sign took.
///
/// AWS KMS shows a public key, not an Ethereum address, so this is what fills
/// in `operator_address` on the form instead of asking the operator to derive
/// it.
pub async fn awskms_verify(Json(body): Json<AwsKmsVerifyRequest>) -> Result<Response, ApiError> {
    let verified = crate::signer::awskms::verify(
        &body.key_id,
        body.region.as_deref(),
        body.api_base_url.as_deref(),
        &body.access_key_id,
        &body.secret_access_key,
    )
    .await
    .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(verified).into_response())
}

/// The signer half of the wizard payload.
///
/// Tagged on `kind` so the shape and the backend can't disagree, and so a missing
/// field for the chosen backend is a deserialization error with the field name in
/// it rather than a silently empty string.
#[derive(Deserialize)]
// `rename_all` picks the variant tags (`local`, `turnkey`, `mpcvault`);
// `rename_all_fields` picks the field names inside every variant. Both are needed:
// without the second, `privateKey` silently doesn't bind and a valid request looks
// like a missing key.
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SignerRequest {
    /// Hot wallet. Exactly one of the two key forms.
    Local {
        #[serde(default)]
        private_key: Option<String>,
        #[serde(default)]
        seed_phrase: Option<String>,
    },
    Turnkey {
        organization_id: String,
        sign_with: String,
        operator_address: String,
        #[serde(default)]
        api_base_url: Option<String>,
        api_public_key: String,
        api_private_key: String,
    },
    Mpcvault {
        vault_uuid: String,
        client_signer_pubkey: String,
        operator_address: String,
        #[serde(default)]
        api_base_url: Option<String>,
        #[serde(default)]
        callback_listen_addr: Option<String>,
        api_token: String,
    },
    Fireblocks {
        vault_account_id: String,
        operator_address: String,
        #[serde(default)]
        asset_id: Option<String>,
        #[serde(default)]
        api_base_url: Option<String>,
        #[serde(default)]
        raw_signing: bool,
        api_key: String,
        api_private_key: String,
    },
    Gcpkms {
        key_version: String,
        operator_address: String,
        #[serde(default)]
        api_base_url: Option<String>,
        credentials_json: String,
    },
    Awskms {
        key_id: String,
        operator_address: String,
        #[serde(default)]
        region: Option<String>,
        #[serde(default)]
        api_base_url: Option<String>,
        access_key_id: String,
        secret_access_key: String,
    },
}

impl SignerRequest {
    /// The validated backend + secret material. Shared with the signer-change route.
    pub(crate) fn into_setup(self) -> Result<SignerSetup, ApiError> {
        match self {
            SignerRequest::Local {
                private_key,
                seed_phrase,
            } => {
                let key = private_key.filter(|s| !s.trim().is_empty());
                let phrase = seed_phrase.filter(|s| !s.trim().is_empty());
                let material = match (key, phrase) {
                    (Some(_), Some(_)) => {
                        return Err(ApiError::bad_request(
                            "send either a private key or a seed phrase, not both",
                        ))
                    }
                    (Some(k), None) => LocalKeyMaterial::PrivateKey(k),
                    (None, Some(p)) => LocalKeyMaterial::SeedPhrase(p),
                    (None, None) => {
                        return Err(ApiError::bad_request(
                            "a hot wallet needs a private key or a seed phrase",
                        ))
                    }
                };
                Ok(SignerSetup::Local { material })
            }
            SignerRequest::Turnkey {
                organization_id,
                sign_with,
                operator_address,
                api_base_url,
                api_public_key,
                api_private_key,
            } => Ok(SignerSetup::Turnkey {
                organization_id,
                sign_with,
                operator_address,
                api_base_url: blank_to_none(api_base_url),
                api_public_key,
                api_private_key,
            }),
            SignerRequest::Mpcvault {
                vault_uuid,
                client_signer_pubkey,
                operator_address,
                api_base_url,
                callback_listen_addr,
                api_token,
            } => Ok(SignerSetup::Mpcvault {
                vault_uuid,
                client_signer_pubkey,
                operator_address,
                api_base_url: blank_to_none(api_base_url),
                callback_listen_addr: blank_to_none(callback_listen_addr),
                api_token,
            }),
            SignerRequest::Fireblocks {
                vault_account_id,
                operator_address,
                asset_id,
                api_base_url,
                raw_signing,
                api_key,
                api_private_key,
            } => Ok(SignerSetup::Fireblocks {
                vault_account_id,
                operator_address,
                asset_id: blank_to_none(asset_id),
                api_base_url: blank_to_none(api_base_url),
                raw_signing,
                api_key,
                api_private_key,
            }),
            SignerRequest::Gcpkms {
                key_version,
                operator_address,
                api_base_url,
                credentials_json,
            } => Ok(SignerSetup::Gcpkms {
                key_version,
                operator_address,
                api_base_url: blank_to_none(api_base_url),
                credentials_json,
            }),
            SignerRequest::Awskms {
                key_id,
                operator_address,
                region,
                api_base_url,
                access_key_id,
                secret_access_key,
            } => Ok(SignerSetup::Awskms {
                key_id,
                region: blank_to_none(region),
                operator_address,
                api_base_url: blank_to_none(api_base_url),
                access_key_id,
                secret_access_key,
            }),
        }
    }
}

fn blank_to_none(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The operator address a signer selects, lowercased the way discovery formats it.
fn operator_address_of(setup: &SignerSetup) -> Result<String, ApiError> {
    match setup {
        SignerSetup::Local { material } => {
            let addr = material.operator_address().map_err(ApiError::bad_request)?;
            Ok(format!("{addr:?}").to_lowercase())
        }
        SignerSetup::Turnkey {
            operator_address, ..
        }
        | SignerSetup::Mpcvault {
            operator_address, ..
        }
        | SignerSetup::Fireblocks {
            operator_address, ..
        }
        | SignerSetup::Gcpkms {
            operator_address, ..
        }
        | SignerSetup::Awskms {
            operator_address, ..
        } => Ok(operator_address.trim().to_lowercase()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignerCheckRequest {
    /// Chain the new bot (or the bot being re-signed) will trade on.
    pub chain_id: u64,
    pub signer: SignerRequest,
    /// When re-signing an existing bot, exclude it — it already uses this wallet.
    #[serde(default)]
    pub exclude_bot: Option<String>,
}

/// Dry-run: which other bots in the fleet already use this wallet on this chain.
///
/// Sharing one operator wallet across two bots on the same chain is unsafe (nonce
/// collisions, competing quotes). The UI warns before create / change-signer.
/// Config writes are still allowed when the conflict is soft, but a *live*
/// sibling with taker/closer on (`blocksLiveSwitch`) makes change-signer /
/// Start refuse — the response marks those so the UI doesn't offer a confirm
/// that can only 409.
pub async fn check_signer(
    State(state): State<AppState>,
    Json(body): Json<SignerCheckRequest>,
) -> Result<Response, ApiError> {
    let setup = body.signer.into_setup()?;
    let address = operator_address_of(&setup)?;
    let wallet = crate::panel::inventory::WalletId {
        chain_id: body.chain_id,
        address: address.clone(),
    };
    let exclude = body
        .exclude_bot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let fleet = state.fleet().await?;
    let conflicts: Vec<serde_json::Value> = fleet
        .bots()
        .iter()
        .filter(|b| exclude != Some(b.name.as_str()))
        .filter(|b| b.wallet().as_ref() == Some(&wallet))
        .map(|b| {
            // Same predicate change_signer / Start use via no_live_sibling_on_wallet_id.
            let blocks_live_switch = super::logs::already_transacting(b);
            serde_json::json!({
                "name": b.name,
                "chainId": b.config.as_ref().map(|c| c.chain_id),
                "operatorAddress": b.config.as_ref().and_then(|c| c.operator_address.clone()),
                "blocksLiveSwitch": blocks_live_switch,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "operatorAddress": address,
        "chainId": body.chain_id,
        "conflicts": conflicts,
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRequest {
    /// Bot name. Becomes the config directory and part of the container name.
    /// Optional: the wizard leaves it out and the bot is named after its wallet
    /// (see [`naming::bot_id_for_wallet`]); an explicit name is still honoured
    /// for the API and for tests.
    #[serde(default)]
    pub name: Option<String>,
    /// A catalog corridor's id. Required unless `custom` is given.
    #[serde(default)]
    pub corridor_id: Option<String>,
    /// Operator-supplied corridor details, for a pair the catalog doesn't ship.
    /// When present it takes precedence over `corridor_id`.
    #[serde(default)]
    pub custom: Option<CustomCorridor>,
    /// A full `stitch.toml` to write as-is (admin-generated or hand-edited).
    /// Mutually exclusive with `custom`. Validated through the same parser the
    /// bot uses; `[signer]` and other secret keys are refused.
    #[serde(default)]
    pub toml: Option<String>,
    pub signer: SignerRequest,
    /// Start the bot immediately. Off by default: the recommended path is to
    /// approve Permit2 (costs a little gas) and dry-run first.
    #[serde(default)]
    pub start: bool,
    /// The wizard's Spread and Sources steps, folded into the corridor's
    /// template before it is written so a bot is created fully configured in
    /// one step. Every field is optional: absent keeps the template's value.
    /// Spreads are in bps.
    #[serde(default)]
    pub buy_spread_bps: Option<String>,
    #[serde(default)]
    pub sell_spread_bps: Option<String>,
    #[serde(default)]
    pub rpc_url: Option<String>,
    #[serde(default)]
    pub feed_url: Option<String>,
}

/// Where a new bot's `stitch.toml` comes from — a shipped preset or the custom
/// form — resolved to the toml body plus the bits the create handler needs to
/// label the container and word its response.
struct ResolvedCorridor {
    /// The rendered `stitch.toml` body.
    toml: String,
    /// The corridor's id — a shipped preset's slug, or a row id from Textile's
    /// registry — used as the container's corridor label. `None` for a custom
    /// corridor, which is in neither list (the panel then shows it as "Custom
    /// corridor", derived from the config, not this label).
    container_label: Option<String>,
    /// Human strings for the response message ("set up for {display} on {network}").
    display_name: String,
    network_label: String,
}

impl CreateRequest {
    /// Resolve the corridor source. No filesystem work — it runs before the
    /// directory is claimed, so a bad corridor (unknown id, pending preset, or
    /// invalid custom details) is refused before anything is written.
    ///
    /// Takes the catalog because a corridor id can now name a row in Textile's
    /// registry rather than a preset compiled in here.
    async fn resolve_corridor(
        &self,
        catalog: &crate::panel::CorridorCatalog,
    ) -> Result<ResolvedCorridor, ApiError> {
        if self.custom.is_some() && self.toml.as_ref().is_some_and(|s| !s.trim().is_empty()) {
            return Err(ApiError::bad_request(
                "send either custom corridor fields or a stitch.toml, not both",
            ));
        }

        if let Some(raw) = self
            .toml
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let toml = setup::validate_imported_toml(raw)
                .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
            let cfg = crate::config::Config::from_toml(&toml)
                .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
            return Ok(ResolvedCorridor {
                toml,
                container_label: None,
                display_name: "a custom corridor".to_string(),
                network_label: network_name(cfg.chain_id),
            });
        }

        if let Some(custom) = &self.custom {
            let toml = custom
                .render()
                .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
            return Ok(ResolvedCorridor {
                toml,
                container_label: None,
                display_name: "a custom corridor".to_string(),
                network_label: network_name(custom.chain_id),
            });
        }

        let id = self
            .corridor_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::bad_request(
                    "pick a corridor, or send custom corridor details. Ask /api/corridors for the \
                     list.",
                )
            })?;
        let corridor = catalog.find(id).await.ok_or_else(|| {
            ApiError::bad_request(format!(
                "there is no corridor called \"{id}\". Ask /api/corridors for the list."
            ))
        })?;

        // A pending corridor's template still points at a zero reactor, so a bot
        // built from it would post orders that can never be filled — and it would
        // look healthy the whole time. Refuse here rather than let the operator
        // find out by funding a wallet.
        if corridor.pending_deploy {
            return Err(ApiError::bad_request(format!(
                "the {} corridor on {} isn't deployed yet, so a bot can't quote it. Pick a live \
                 corridor from /api/corridors.",
                corridor.display_name, corridor.network_label
            )));
        }

        Ok(ResolvedCorridor {
            toml: corridor.toml_template,
            container_label: Some(corridor.id),
            display_name: corridor.display_name,
            network_label: corridor.network_label,
        })
    }
}

/// Fold the wizard's Spread and Sources choices into a corridor template.
///
/// Pure string-to-string, validated by `apply_settings` (which re-parses the
/// result through the bot's own config parser), so a bad spread or URL is
/// refused before the create claims a directory. No override returns the
/// template untouched, byte for byte — which is also what every pre-wizard
/// client (the desktop app, older panels) gets.
///
/// Only the pool's spreads and the top-level RPC / feed URLs are touched:
/// `to_patch` leaves every `[rfq]` field and `book_enabled` as "don't touch",
/// so this can neither write a half-empty `[rfq]` block nor fight the
/// RFQ-only stamp that runs after the write.
fn apply_wizard_overrides(toml: &str, req: &CreateRequest) -> Result<String, ApiError> {
    let none = req.buy_spread_bps.is_none()
        && req.sell_spread_bps.is_none()
        && req.rpc_url.is_none()
        && req.feed_url.is_none();
    if none {
        return Ok(toml.to_string());
    }
    fn bad(e: anyhow::Error) -> ApiError {
        ApiError::bad_request(format!("{e:#}"))
    }
    let view = setup::read_settings(toml).map_err(bad)?;
    let mut patch = view.to_patch();
    let bps = |value: &str| setup::SpreadEdit {
        kind: setup::SpreadKind::Bps,
        value: value.trim().to_string(),
    };
    if let Some(v) = &req.buy_spread_bps {
        patch.buy = bps(v);
    }
    if let Some(v) = &req.sell_spread_bps {
        patch.sell = bps(v);
    }
    if let Some(v) = &req.rpc_url {
        patch.rpc_url = v.trim().to_string();
    }
    if let Some(v) = &req.feed_url {
        patch.feed_url = v.trim().to_string();
    }
    setup::apply_settings(toml, &patch).map_err(bad)
}

/// Create a bot: write its config, then create its container.
///
/// Ordering matters. The name is checked against the live fleet before anything is
/// written, and the config is written before the container is created — so a
/// failure at the Docker step leaves a valid config the operator can retry from,
/// not a container pointing at files that don't exist.
pub async fn create(
    State(state): State<AppState>,
    axum::Extension(identity): axum::Extension<crate::panel::auth::Identity>,
    Json(body): Json<CreateRequest>,
) -> Result<Response, ApiError> {
    let explicit_name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    if let Some(name) = &explicit_name {
        naming::validate_bot_id(name).map_err(ApiError::bad_request)?;
    }

    // A listed corridor, a shipped preset, or the custom form — either way this
    // resolves to the toml to write, and refuses an unknown/pending/invalid
    // corridor before the directory is claimed.
    let corridor = body.resolve_corridor(&state.corridors).await?;

    // The wizard's Spread and Sources steps, folded into that template here:
    // before the signer moves out of `body`, and before anything touches the
    // filesystem, so a bot is written fully configured in one step and a bad
    // value fails with nothing on disk.
    let toml = apply_wizard_overrides(&corridor.toml, &body)?;

    let fleet = state.fleet().await?;
    // Validated before the directory is claimed, not after. This is pure request-body
    // checking with no filesystem in it, and every early return between the claim and
    // the writer's cleanup would leave an empty directory behind that makes the
    // corrected retry fail with `AlreadyExists` until someone rmdir's it by hand.
    let signer = body.signer.into_setup()?;

    // No name given: the bot is its wallet. The fleet snapshot decides what is
    // taken; the directory claim below is still the arbiter of a race.
    let name = match explicit_name {
        Some(name) => name,
        None => {
            let address = signer.operator_address().map_err(ApiError::bad_request)?;
            naming::bot_id_for_wallet(&address, |candidate| {
                fleet.contains(candidate) || state.cfg.bot_dir(candidate).exists()
            })
        }
    };
    if fleet.contains(&name) {
        return Err(ApiError::conflict(format!(
            "there is already a bot called \"{name}\". Pick another name, or remove that one \
             first."
        )));
    }
    // Claim the directory by creating it, and treat "it already exists" as the
    // refusal. `create_dir` is atomic, which is the point: the fleet snapshot above
    // and a `has_operator_files` probe are both reads, so two requests for the same
    // name could each pass their own checks and then write through the same temp
    // filenames, one clobbering the other's config or key. Whoever gets the mkdir
    // owns the name; the loser is told, before either has written a byte.
    //
    // It also means the panel only ever hands the bot a directory it created, so the
    // handover below can't reach an operator's README, backup or recovered ledger —
    // there is nothing else in there.
    let dir = state.cfg.bot_dir(&name);
    if let Err(e) = std::fs::create_dir(&dir) {
        return Err(match e.kind() {
            std::io::ErrorKind::AlreadyExists => ApiError::conflict(format!(
                "{} already exists. The wizard only writes into a directory it creates, so move \
                 that one aside or pick another name.",
                dir.display()
            )),
            _ => ApiError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("creating {}: {e}", dir.display()),
            ),
        });
    }

    // The writer validates every secret before it touches the filesystem, so a
    // bad key fails here with its own message rather than half a config on disk.
    // Surfaced verbatim: it is the most useful thing we can say.
    //
    // The directory goes with it on failure. We created it, so nothing else can be in
    // there — and leaving an empty one behind would make the `create_dir` above refuse
    // every retry of the name the operator just got wrong.
    if let Err(e) = setup::write_config_signer_from_toml(&dir, &toml, &signer) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(ApiError::bad_request(format!("{e:#}")));
    }

    // Fleet RFQ-default: new bots start RFQ-only (ladder off, card unlocked).
    // Existing book bots are left alone until the operator migrates them.
    let rfq_default = crate::config::rfq_default_flag_in_dir(&state.cfg.bots_dir);
    if rfq_default {
        let path = dir.join("stitch.toml");
        if let Err(e) = setup::stamp_rfq_default_preset(&path) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(ApiError::bad_request(format!("{e:#}")));
        }
    }

    // The bot's starting values, attributed to whoever created it. Otherwise
    // the first record would be an anonymous baseline at its first start.
    let config_file = dir.join("stitch.toml");
    if let Ok(written) = std::fs::read_to_string(&config_file) {
        let origin =
            super::changes::origin(&identity, crate::changelog::Source::PanelCreate, &name);
        if let Some(warning) =
            super::changes::record_written(&state, &config_file, None, &written, &origin)
        {
            tracing::warn!(bot = %name, "{warning}");
        }
    }

    // The panel writes as root; the bot runs as `stitch` and can't even chmod its
    // own run directory unless it owns these files. Without this every bot the
    // wizard creates exits on startup.
    provision::hand_over_to_bot(&dir, state.cfg.bot_uid).map_err(|e| {
        ApiError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("{e:#}"),
        )
    })?;

    let runtime = provision::signer_runtime(&dir)?;
    let spec = provision::bot_container_spec(
        &state.cfg,
        &name,
        &state.cfg.bot_image,
        &runtime,
        corridor.container_label.as_deref(),
    );
    // Docker's create endpoint doesn't pull, so on a host that has never run a
    // bot this is what actually fetches the image. Both failures land on the same
    // message: the config is on disk, so Recreate is the way back in.
    // Before the daemon is asked to mount anything: a source file that isn't there
    // gets created as a directory rather than refused, which would put a folder where
    // the config this wizard just wrote is supposed to be.
    provision::check_file_mounts(&spec.binds, &state.cfg).map_err(ApiError::conflict)?;
    let created = match state.docker.ensure_image(&spec.image, false).await {
        Ok(()) => state.docker.create(&spec).await,
        Err(e) => Err(e),
    };
    created.map_err(|e| {
        ApiError::new(
            axum::http::StatusCode::BAD_GATEWAY,
            format!(
                "{name}'s config was written to {}, but creating its container failed: {e:#}. \
                 Fix the cause and use Recreate — the config is already there.",
                dir.display()
            ),
        )
    })?;

    // Starting a brand-new bot is a launch like any other, and its signer is one the
    // caller just supplied — quite possibly the same key an approval is running
    // against, or that another bot already quotes with. So it goes through the same
    // config-lock / read / claim / start sequence as the Start handler, not a bare
    // `docker.start`: a concurrent raw save could move the wallet between the read and
    // the start, leaving the container signing from a wallet nothing claimed.
    let mut started = false;
    let mut start_error = None;
    // RFQ-only has no credential yet. Starting now would launch a bot that
    // quotes nothing until Connect. Create succeeds; Start waits.
    if body.start && !rfq_default {
        let (_config, bot) = bots::lock_config(&name, &state).await?;
        match bots::claim_for_launch(&bot, &state).await {
            Ok(wallet) => match state.docker.start(&spec.name).await {
                Ok(()) => started = true,
                // The start can fail after the daemon already brought the container up on
                // the claimed wallet; settle it (stop, then release the claim, or hold it
                // until the stop lands) so a sibling can't launch on a live-but-unclaimed
                // wallet — the same guard the Start handler uses.
                Err(e) => {
                    let settled = bots::settle_ambiguous_launch(
                        &state,
                        &spec.name,
                        wallet,
                        ApiError::internal(&e),
                    )
                    .await;
                    start_error = Some(settled.message.clone());
                }
            },
            // The bot exists and its config is right; only the start is refused. Told
            // rather than failed, because undoing the create would be worse than
            // leaving a stopped bot the operator can start in a moment.
            Err(e) => start_error = Some(e.message.clone()),
        }
        // `_config` and the claim are held across `docker.start`, then dropped here.
    }
    if let Some(reason) = &start_error {
        tracing::warn!(bot = %name, "created but not started: {reason}");
    }
    tracing::info!(
        bot = %name,
        corridor = %corridor.container_label.as_deref().unwrap_or("custom"),
        started,
        "created"
    );

    // Re-read for the response — the wallet comes from the config just written, and the
    // state changed if the start took.
    let (bot, fleet) = state.bot_and_fleet(&name).await?;
    // Create never checks on-chain Permit2 allowances. `docker.start` succeeding
    // only means the container launched — the bot's own preflight can still fail
    // and restart-loop if approvals are missing. Always tell the UI to surface
    // the Permit2 handoff; Approve is a no-op when allowances are already set.
    let needs_permit2_approval = true;
    Ok((
        axum::http::StatusCode::CREATED,
        Json(serde_json::json!({
            "bot": bots::to_body(&bot, &state, &fleet),
            "needsPermit2Approval": needs_permit2_approval,
            "message": format!(
                "{name} is set up for {} on {}. {}",
                corridor.display_name,
                corridor.network_label,
                match (&start_error, started) {
                    (Some(reason), _) => format!(
                        "It was created but not started: {reason} Start it from its page once that \
                         clears. Approve Permit2 first if that was the blocker (needs a little gas)."
                    ),
                    (None, true) => {
                        "It's running — check its logs. If it restart-loops, approve Permit2 \
                         (Tools → Approve allowances — needs a little gas)."
                            .to_string()
                    },
                    (None, false) if rfq_default => {
                        "It's RFQ-only and not started. Connect it to Textile on Settings \
                         before Start — until then it quotes nothing."
                            .to_string()
                    }
                    (None, false) => {
                        "Next: approve Permit2 for its input tokens (Tools → Approve \
                         allowances — needs a little gas), then dry-run before starting."
                            .to_string()
                    }
                }
            ),
        })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{
        harness, harness_with_corridor_api, keep_book_on, Harness, TEST_KEY,
    };
    use crate::panel::docker::fake::Call;
    use axum::http::StatusCode;
    use axum::{routing::post, Json, Router};
    use serde_json::json;

    fn local(key: &str) -> serde_json::Value {
        json!({ "kind": "local", "privateKey": key })
    }

    /// A corridor on a market the shipped catalog doesn't have — the case the
    /// whole feature exists for: listed on the site, unknown to this binary.
    /// Carries the `corridor_*` identity Textile's renderer stamps in, because
    /// that is the only thing that can tell this binary what the pair is.
    const NOVEL_TEMPLATE: &str = r#"
chain_id = 42220
rpc_url = "https://forno.celo.org"
indexer_url = "https://api.textilecredit.com"
permit2 = "0x000000000022D473030F116dDEE9F6B43aC78BA3"
reactor = "0xa9AA0a64769cBed4d3B1Ceb4Df01CdE915C235b3"
tick_interval_secs = 5

[feed]
url = "https://api.textilecredit.com/price?chainId=42220&pair=aaa-usdt"
staleness_secs = 900

[[pools]]
collateral = "0x1111111111111111111111111111111111111111"
collateral_decimals = 6
debt = "0x2222222222222222222222222222222222222222"
debt_decimals = 6
corridor_id = "cmnovelcorridor"
corridor_name = "AAA / USDT"
corridor_network = "Celo"
buy_offset_bps = 5
buy_total_liquidity_debt = "max"
buy_min_slice_debt = "10000000"
buy_max_orders = 40
sell_offset_bps = 5
sell_total_liquidity_collateral = "max"
sell_min_slice_debt = "10000000"
sell_max_orders = 40
ttl_secs = 60
refresh_threshold_bps = 0
"#;

    /// Textile's GraphQL, listing exactly one corridor the catalog doesn't ship.
    async fn mock_corridor_api() -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/graphql",
            post(|| async {
                Json(json!({ "data": { "stitchCorridors": [{
                    "id": "cmnovelcorridor",
                    "displayName": "AAA → USDT",
                    "networkLabel": "Celo",
                    "chainId": 42220,
                    "tomlTemplate": NOVEL_TEMPLATE,
                }]}}))
            }),
        );
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (format!("http://{addr}"), handle)
    }

    /// A price feed shaped like Textile's `/price`, or one that is down.
    async fn mock_feed(
        body: serde_json::Value,
        status: u16,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::routing::get;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/price",
            get(move || {
                let body = body.clone();
                async move {
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        Json(body),
                    )
                }
            }),
        );
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (format!("http://{addr}/price"), handle)
    }

    #[tokio::test]
    async fn the_feed_mid_is_what_the_bot_would_read() {
        let (url, server) = mock_feed(
            json!({ "pair": "cngn-usdt", "price": 0.00073, "timestamp": 1789377908, "degraded": false }),
            200,
        )
        .await;
        let h = harness("feed-mid");
        let (status, body) = h.get(&format!("/api/feed/mid?url={}", url)).await;
        server.abort();
        assert_eq!(status, 200, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["price"], 0.00073);
        assert_eq!(body["timestamp"], 1789377908);
    }

    #[tokio::test]
    async fn a_feed_that_is_down_is_reported_not_invented() {
        let (url, server) = mock_feed(json!({ "error": "nope" }), 503).await;
        let h = harness("feed-mid-down");
        let (status, body) = h.get(&format!("/api/feed/mid?url={}", url)).await;
        server.abort();
        assert_eq!(status, 502, "{body}");
        assert!(body.contains("did not answer with a price"), "{body}");
    }

    #[tokio::test]
    async fn a_feed_publishing_a_zero_price_is_refused() {
        let (url, server) = mock_feed(json!({ "price": 0.0, "timestamp": 1 }), 200).await;
        let h = harness("feed-mid-zero");
        let (status, body) = h.get(&format!("/api/feed/mid?url={}", url)).await;
        server.abort();
        assert_eq!(status, 502, "{body}");
    }

    #[tokio::test]
    async fn a_feed_url_that_is_not_http_is_refused_before_any_fetch() {
        let h = harness("feed-mid-scheme");
        let (status, _) = h.get("/api/feed/mid?url=file:///etc/passwd").await;
        assert_eq!(status, 400);
    }

    #[tokio::test]
    async fn the_corridor_list_carries_its_templates() {
        let h = harness("corridors");
        let (status, body) = h.get("/api/corridors").await;
        assert_eq!(status, StatusCode::OK);
        let v = Harness::parse(&body);
        let list = v["corridors"].as_array().unwrap();
        assert!(list.len() >= 8, "the shipped catalog");
        assert_eq!(list[0]["id"], "cngn-usdt-bsc");
        assert!(list[0]["tomlTemplate"]
            .as_str()
            .unwrap()
            .contains("[[pools]]"));
        // cNGN/USDT on Celo is a first-class panel preset (Add Bot + Switch).
        let celo_cngn = list
            .iter()
            .find(|c| c["id"] == "cngn-usdt-celo")
            .expect("cngn-usdt-celo preset");
        assert_eq!(celo_cngn["displayName"], "cNGN / USDT");
        assert_eq!(celo_cngn["networkLabel"], "Celo");
        assert_eq!(celo_cngn["chainId"], 42220);
        assert!(celo_cngn["tomlTemplate"]
            .as_str()
            .unwrap()
            .contains("0xF6829D7393dAe24509eb1E52eE8e572e2E271a4f"));
        // USDC/USDT on Celo is a first-class panel preset too.
        let celo_usdc = list
            .iter()
            .find(|c| c["id"] == "usdc-usdt-celo")
            .expect("usdc-usdt-celo preset");
        assert_eq!(celo_usdc["displayName"], "USDC / USDT");
        assert_eq!(celo_usdc["networkLabel"], "Celo");
        assert_eq!(celo_usdc["chainId"], 42220);
        assert!(celo_usdc["tomlTemplate"]
            .as_str()
            .unwrap()
            .contains("0xcebA9300f2b948710d2653dD7B07f33A8B32118C"));
        // NVDA/USDG on Robinhood Chain — the first tokenized-equity preset.
        let robinhood_nvda = list
            .iter()
            .find(|c| c["id"] == "nvda-usdg-robinhood")
            .expect("nvda-usdg-robinhood preset");
        assert_eq!(robinhood_nvda["displayName"], "NVDA / USDG");
        assert_eq!(robinhood_nvda["networkLabel"], "Robinhood Chain");
        assert_eq!(robinhood_nvda["chainId"], 4663);
        // Mirrors the catalog rather than hard-coding a value: pending_deploy is
        // a transient state, and pinning the literal here made this test fail
        // the moment the corridor went live — which says nothing about whether
        // the field serializes. What matters is that the panel reports the
        // catalog's answer, whatever it currently is.
        assert_eq!(
            robinhood_nvda["pendingDeploy"],
            crate::setup::find_corridor("nvda-usdg-robinhood")
                .unwrap()
                .pending_deploy
        );
        assert!(robinhood_nvda["tomlTemplate"]
            .as_str()
            .unwrap()
            .contains("0xd0601CE157Db5bdC3162BbaC2a2C8aF5320D9EEC"));
    }

    #[tokio::test]
    async fn the_corridor_list_comes_from_textile_when_it_answers() {
        let (api, _server) = mock_corridor_api().await;
        let h = harness_with_corridor_api("corridors-api", &api);

        let (status, body) = h.get("/api/corridors").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["source"], "api");
        assert!(v["warning"].is_null(), "nothing went wrong: {body}");

        let list = v["corridors"].as_array().unwrap();
        // A corridor listed on the site but not shipped in this binary — the
        // whole point — and it arrives ready to write.
        let novel = list
            .iter()
            .find(|c| c["id"] == "cmnovelcorridor")
            .expect("the API's corridor is offered");
        assert_eq!(novel["displayName"], "AAA → USDT");
        assert_eq!(novel["chainId"], 42220);
        assert!(novel["tomlTemplate"]
            .as_str()
            .unwrap()
            .contains("[[pools]]"));
        // Nothing else. A preset the API doesn't list is not offered: the
        // registry is the venue, and a corridor missing from it has no feed we
        // serve, so a bot built on it would 404 every tick. This mock lists one
        // corridor, so one corridor is what the operator can pick.
        assert_eq!(list.len(), 1, "only what Textile listed: {body}");
    }

    #[tokio::test]
    async fn an_unreachable_textile_falls_back_to_the_shipped_list() {
        let h = harness_with_corridor_api("corridors-offline", "http://127.0.0.1:1");

        let (status, body) = h.get("/api/corridors").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["source"], "embedded");
        assert!(
            v["warning"].as_str().unwrap().contains("built-in"),
            "the operator is told the list may be stale: {body}"
        );
        assert!(!v["corridors"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_bot_can_be_created_on_a_corridor_only_the_api_knows() {
        let (api, _server) = mock_corridor_api().await;
        let h = harness_with_corridor_api("create-api-corridor", &api);

        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cmnovelcorridor",
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // The config written is the one the API rendered, not a preset that
        // happened to share the chain.
        let written = std::fs::read_to_string(h.root.join("bot-a").join("stitch.toml")).unwrap();
        assert!(
            written.contains("0x1111111111111111111111111111111111111111"),
            "{written}"
        );
        let cfg = crate::config::Config::from_toml(&written).unwrap();
        assert_eq!(cfg.chain_id, 42220);

        // And it can still say which corridor it is afterwards. The catalog
        // compiled into this binary has never heard of this pair, so without the
        // identity in the file the bot would report a null corridor id — taking
        // its Fleet label and the corridor on its access request with it.
        let identity =
            crate::setup::config_identity(&written).expect("the bot knows its own corridor");
        assert_eq!(identity.id, "cmnovelcorridor");
        assert_eq!(identity.display_name, "AAA / USDT");
        assert_eq!(identity.network_label, "Celo");
    }

    #[tokio::test]
    async fn a_corridor_id_the_api_does_not_list_is_still_refused() {
        let (api, _server) = mock_corridor_api().await;
        let h = harness_with_corridor_api("create-unknown-corridor", &api);

        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cmnotathing",
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("there is no corridor called"), "{body}");
        assert!(!h.root.join("bot-a").exists(), "nothing was written");
    }

    #[tokio::test]
    async fn a_shipped_preset_still_resolves_while_textile_answers() {
        // Ids the panel handed out before are still ids the panel must accept —
        // switch and add-pool send them back, and a preset market keeps its
        // preset id even when the API lists the same pair.
        let (api, _server) = mock_corridor_api().await;
        let h = harness_with_corridor_api("create-preset-with-api", &api);

        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-celo",
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let written = std::fs::read_to_string(h.root.join("bot-a").join("stitch.toml")).unwrap();
        assert!(
            written.contains("0xF6829D7393dAe24509eb1E52eE8e572e2E271a4f"),
            "the preset's cNGN: {written}"
        );
    }

    #[tokio::test]
    async fn generate_wallet_returns_a_phrase_and_matching_address() {
        let h = harness("gen-wallet");
        let (status, body) = h.post_json("/api/wallets/generate", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        let phrase = v["seedPhrase"].as_str().expect("seedPhrase");
        assert_eq!(phrase.split_whitespace().count(), 12);
        let address = v["address"].as_str().expect("address");
        assert!(address.starts_with("0x"));
        assert_eq!(address.len(), 42);
        // Round-trip through create so the derived key is what the fleet sees.
        let (status, _) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "fresh",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": { "kind": "local", "seedPhrase": phrase },
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "create with generated phrase");
        let (_, show) = h.get("/api/bots/fresh").await;
        let shown = Harness::parse(&show);
        let shown_addr = shown["config"]["operatorAddress"]
            .as_str()
            .or_else(|| shown["operatorAddress"].as_str())
            .expect("operator address on bot");
        assert_eq!(shown_addr.to_lowercase(), address.to_lowercase());
        // Secrets stay write-only — the generate response is the only place the
        // phrase appears, and the bot detail never echoes key material.
        assert!(!show.contains(phrase));
    }

    #[tokio::test]
    async fn signer_check_warns_when_another_bot_shares_the_wallet_on_the_chain() {
        let h = harness("signer-check");
        // Existing bot on BSC with TEST_KEY.
        h.post_json(
            "/api/bots",
            json!({
                "name": "bot-a",
                "corridorId": "cngn-usdt-bsc",
                "signer": local(TEST_KEY),
            }),
        )
        .await;

        // Same key + same chain → conflict.
        let (status, body) = h
            .post_json(
                "/api/signer/check",
                json!({
                    "chainId": 56,
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(v["conflicts"][0]["name"], "bot-a");
        // Fresh create is stopped / maker-only — soft conflict, not a live-switch block.
        assert_eq!(v["conflicts"][0]["blocksLiveSwitch"], false);
        assert!(!body.contains(TEST_KEY));

        // Same key on a different chain is fine.
        let (status, body) = h
            .post_json(
                "/api/signer/check",
                json!({
                    "chainId": 1,
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(Harness::parse(&body)["conflicts"]
            .as_array()
            .unwrap()
            .is_empty());

        // Re-signing bot-a itself excludes it.
        let (status, body) = h
            .post_json(
                "/api/signer/check",
                json!({
                    "chainId": 56,
                    "signer": local(TEST_KEY),
                    "excludeBot": "bot-a",
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(Harness::parse(&body)["conflicts"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn signer_check_marks_a_live_transacting_sibling_as_blocking() {
        // change_signer refuses a restart onto a wallet a live taker already spends.
        // The check has to surface that so the UI doesn't offer "Switch anyway".
        let h = harness("signer-check-block");
        h.post_json(
            "/api/bots",
            json!({
                "name": "bot-a",
                "corridorId": "cngn-usdt-bsc",
                "signer": local(TEST_KEY),
            }),
        )
        .await;
        // Leftover book + taker, then Start — that's what can_transact keys on.
        // New bots are RFQ-only and refuse Start without Connect. The taker
        // leg is already on: create stamps it.
        let path = h.root.join("bot-a/stitch.toml");
        keep_book_on(&path);
        let (status, body) = h.post_json("/api/bots/bot-a/start", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = h
            .post_json(
                "/api/signer/check",
                json!({
                    "chainId": 56,
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(v["conflicts"][0]["blocksLiveSwitch"], true, "{body}");
    }

    #[tokio::test]
    async fn a_bot_created_without_a_name_is_named_after_its_wallet() {
        // TEST_KEY is Hardhat account #0: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266.
        let h = harness("create-unnamed");
        let body = json!({ "corridorId": "cngn-usdt-bsc", "signer": local(TEST_KEY) });
        let (status, first) = h.post_json("/api/bots", body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        assert_eq!(Harness::parse(&first)["bot"]["name"], "0xf39fd6e5");
        assert!(h.root.join("0xf39fd6e5/stitch.toml").exists());
        assert!(h.docker.exists("stitch-0xf39fd6e5"));

        // The same wallet again (a second chain, in real life) is not a refusal.
        let (status, second) = h.post_json("/api/bots", body).await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        assert_eq!(Harness::parse(&second)["bot"]["name"], "0xf39fd6e5-2");
    }

    #[tokio::test]
    async fn an_explicit_name_still_wins_over_the_wallet() {
        let h = harness("create-named");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "desk-one", "corridorId": "cngn-usdt-bsc", "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(Harness::parse(&body)["bot"]["name"], "desk-one");
    }

    #[tokio::test]
    async fn creating_a_bot_writes_the_config_and_the_container() {
        let h = harness("create");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // Config on disk, with the key owner-only.
        assert!(h.root.join("bot-a/stitch.toml").exists());
        assert!(h.root.join("bot-a/stitch.key").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(h.root.join("bot-a/stitch.key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the key must be owner-only");
        }

        // Container created but not started, because `start` defaulted to false.
        assert!(h.docker.exists("stitch-bot-a"));
        let v = Harness::parse(&body);
        assert_eq!(v["bot"]["running"], false);
        assert!(
            v["message"].as_str().unwrap().contains("Connect"),
            "create message should say Connect before Start: {body}"
        );
        let toml = std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap();
        assert!(
            toml.contains("book_enabled = false"),
            "create must stamp RFQ-only: {toml}"
        );
        assert_eq!(
            v["needsPermit2Approval"], true,
            "create must hand off Permit2 regardless of container state: {body}"
        );
        // The response must not echo the key back.
        assert!(!body.contains(TEST_KEY));
    }

    #[tokio::test]
    async fn a_created_bot_gets_the_layout_that_keeps_its_ledger() {
        let h = harness("create-layout");
        h.post_json(
            "/api/bots",
            json!({ "name": "bot-a", "corridorId": "cngn-usdt-bsc", "signer": local(TEST_KEY) }),
        )
        .await;
        let (_, body) = h.get("/api/bots/bot-a").await;
        let v = Harness::parse(&body);
        assert_eq!(v["layout"], "directory");
        assert_eq!(v["origin"], "panel");
        let kinds: Vec<_> = v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["kind"].as_str().unwrap().to_string())
            .collect();
        assert!(
            !kinds.contains(&"ledgerNotPersisted".to_string()),
            "a panel-created bot must never have the flat layout: {kinds:?}"
        );
    }

    #[tokio::test]
    async fn starting_on_create_is_opt_in() {
        let h = harness("create-start");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                    "start": true,
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["bot"]["running"], false);
        assert!(v["message"].as_str().unwrap().contains("Connect"), "{body}");
        assert!(
            !h.docker
                .calls()
                .iter()
                .any(|c| matches!(c, Call::Start(n) if n == "stitch-bot-a")),
            "{:?}",
            h.docker.calls()
        );
    }

    #[tokio::test]
    async fn start_on_create_goes_through_the_reservation_protocol() {
        // The signer comes from the request body, so it can be the very key an approval
        // is already running against. This path called Docker directly and skipped the
        // exclusion every other launch goes through.
        let h = harness("create-start-reserved");
        // Work out the wallet the new bot will have by creating one first, then reuse
        // the same key for the bot under test.
        h.post_json(
            "/api/bots",
            json!({
                "name": "probe",
                "corridorId": "cngn-usdt-bsc",
                "signer": local(TEST_KEY),
            }),
        )
        .await;
        let wallet = h
            .state
            .bot("probe")
            .await
            .unwrap()
            .wallet()
            .expect("a hot wallet has an address");
        let _approval = h
            .state
            .wallet_locks
            .try_claim(wallet)
            .expect("nothing else holds it");

        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                    "start": true,
                }),
            )
            .await;
        // The bot is created — undoing that would be worse than leaving it stopped —
        // but it is not started, and the response says why.
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["bot"]["running"], false, "{body}");
        assert!(
            v["message"].as_str().unwrap().contains("not started"),
            "{body}"
        );
        assert!(
            v["message"].as_str().unwrap().contains("Connect"),
            "start on create is refused until Connect, not a wallet race: {body}"
        );
        assert!(
            !h.docker
                .calls()
                .iter()
                .any(|c| matches!(c, Call::Start(n) if n == "stitch-bot-a")),
            "{:?}",
            h.docker.calls()
        );
    }

    #[tokio::test]
    async fn an_existing_directory_is_refused_rather_than_written_into() {
        // The wizard only writes into a directory it creates. That is what makes the
        // ownership handover safe — there is nothing in there but its own files, so it
        // cannot chown an operator's README, backup or recovered ledger to the bot's
        // uid. It is also the atomic claim on the name.
        let h = harness("create-existing-dir");
        let dir = h.root.join("bot-a");
        std::fs::create_dir_all(&dir).unwrap();
        let theirs = dir.join("NOTES.md");
        std::fs::write(&theirs, "mine").unwrap();

        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("already exists"), "{body}");
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "mine");
        // And nothing was written next to it.
        assert!(
            !dir.join("stitch.toml").exists(),
            "no config may be written"
        );
    }

    #[tokio::test]
    async fn a_rejected_signer_does_not_brick_the_name() {
        // The claim is a real directory, so a bad key that fails the writer has to
        // take it back with it — otherwise the operator's typo would make that name
        // permanently unusable.
        let h = harness("create-badkey-retry");
        let bad = json!({
            "name": "bot-a", "corridorId": "cngn-usdt-bsc",
            "signer": local("0xnot-a-key"),
        });
        let (status, body) = h.post_json("/api/bots", bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            !h.root.join("bot-a").exists(),
            "the claimed directory must be released"
        );

        // The same name works once the key is right.
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn a_signer_rejected_before_the_writer_also_releases_the_name() {
        // The sibling of the bad-key case above, and the one that regressed when the
        // directory claim moved ahead of validation: `into_setup` rejects "both a key
        // and a phrase" with a plain `?`, which skipped the writer's cleanup entirely
        // and left an empty directory that failed every corrected retry.
        let h = harness("create-bothkeys-retry");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": {
                        "kind": "local",
                        "privateKey": TEST_KEY,
                        "seedPhrase": "test test test test test test test test test test test junk",
                    },
                }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("not both"), "{body}");
        assert!(
            !h.root.join("bot-a").exists(),
            "the name must be free for the retry"
        );

        // And the corrected request goes through.
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn a_duplicate_name_is_refused_before_anything_is_written() {
        let h = harness("create-dupe");
        let payload = json!({
            "name": "bot-a", "corridorId": "cngn-usdt-bsc", "signer": local(TEST_KEY)
        });
        h.post_json("/api/bots", payload.clone()).await;
        let before = std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap();

        let (status, body) = h.post_json("/api/bots", payload).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        // The existing config is untouched.
        let after = std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn a_bad_name_is_refused_with_the_rule_that_broke() {
        let h = harness("create-badname");
        for name in ["../escape", "Bot A", "-lead", "stitch-panel"] {
            let (status, body) = h
                .post_json(
                    "/api/bots",
                    json!({ "name": name, "corridorId": "cngn-usdt-bsc", "signer": local(TEST_KEY) }),
                )
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name} must be refused");
            assert!(!body.is_empty());
        }
        // Nothing was created for any of them.
        assert!(!h
            .docker
            .calls()
            .iter()
            .any(|c| matches!(c, crate::panel::docker::fake::Call::Create(_))));
    }

    #[tokio::test]
    async fn an_unknown_corridor_is_refused() {
        let h = harness("create-badcorridor");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "corridorId": "moon-usdt", "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("no corridor"), "{body}");
    }

    /// The custom-corridor equivalent of the shipped payload above.
    fn custom_body() -> serde_json::Value {
        json!({
            "chainId": 42220,
            "rpcUrl": "https://forno.celo.org",
            "reactor": "0xa9AA0a64769cBed4d3B1Ceb4Df01CdE915C235b3",
            "collateral": "0xF6829D7393dAe24509eb1E52eE8e572e2E271a4f",
            "collateralDecimals": 6,
            "debt": "0x48065fbBE25f71C9282ddf5e1cD6D6A887483D5e",
            "debtDecimals": 6,
            "feedUrl": "https://api.textilecredit.com/price?chainId=42220&pair=cngn-usdt",
        })
    }

    #[tokio::test]
    async fn a_custom_corridor_writes_the_operator_supplied_config() {
        let h = harness("create-custom");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "custom": custom_body(), "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // The tokens and reactor the operator typed are in the written config.
        let toml = std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap();
        assert!(
            toml.contains("0xa9AA0a64769cBed4d3B1Ceb4Df01CdE915C235b3"),
            "{toml}"
        );
        assert!(
            toml.contains("0xF6829D7393dAe24509eb1E52eE8e572e2E271a4f"),
            "{toml}"
        );
        assert!(toml.contains("chain_id        = 42220"), "{toml}");
        // Permit2 and the indexer defaulted rather than being asked for.
        assert!(
            toml.contains("0x000000000022D473030F116dDEE9F6B43aC78BA3"),
            "{toml}"
        );

        // It loads and the container was created, same as a preset bot.
        assert!(crate::config::Config::from_toml(&toml).is_ok());
        assert!(h.docker.exists("stitch-bot-a"));
        // A custom corridor has no catalog id, so the message calls it that.
        let v = Harness::parse(&body);
        assert!(
            v["message"]
                .as_str()
                .unwrap()
                .contains("custom corridor on Celo"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_custom_corridor_with_a_zero_reactor_is_refused() {
        let h = harness("create-custom-zero-reactor");
        let mut custom = custom_body();
        custom["reactor"] = json!("0x0000000000000000000000000000000000000000");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "custom": custom, "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("reactor"), "{body}");
        // Nothing half-written, and the name stays free for a corrected retry.
        assert!(
            !h.root.join("bot-a").exists(),
            "the claimed directory must be released"
        );
    }

    fn imported_toml() -> String {
        r#"
chain_id        = 42220
rpc_url         = "https://forno.celo.org"
indexer_url     = "https://api.textilecredit.com"
permit2         = "0x000000000022D473030F116dDEE9F6B43aC78BA3"
reactor         = "0xa9AA0a64769cBed4d3B1Ceb4Df01CdE915C235b3"
tick_interval_secs = 5

[feed]
url            = "https://api.textilecredit.com/price?chainId=42220&pair=cngn-usdt"
staleness_secs = 900

[[pools]]
collateral = "0x1111111111111111111111111111111111111111"
collateral_decimals = 6
debt = "0x2222222222222222222222222222222222222222"
debt_decimals = 6
buy_offset_bps = 5
sell_offset_bps = 5
ttl_secs = 60
"#
        .to_string()
    }

    #[tokio::test]
    async fn an_imported_toml_writes_the_file_verbatim() {
        let h = harness("create-import-toml");
        let toml_body = imported_toml();
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "toml": toml_body, "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(
            Harness::parse(&body)["message"]
                .as_str()
                .unwrap()
                .contains("custom corridor on Celo"),
            "{body}"
        );
        let written = std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap();
        assert!(
            written.contains("0x1111111111111111111111111111111111111111"),
            "{written}"
        );
        assert!(crate::config::Config::from_toml(&written).is_ok());
    }

    #[tokio::test]
    async fn an_imported_toml_with_a_signer_is_refused() {
        let h = harness("create-import-signer");
        let toml_body =
            imported_toml() + "\n[signer]\nbackend = \"local\"\nprivate_key = \"0xabc\"\n";
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "toml": toml_body, "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("signer"), "{body}");
        assert!(!h.root.join("bot-a").exists());
    }

    #[tokio::test]
    async fn custom_fields_and_toml_together_are_refused() {
        let h = harness("create-import-both");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "custom": custom_body(),
                    "toml": imported_toml(),
                    "signer": local(TEST_KEY)
                }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("not both"), "{body}");
    }

    #[tokio::test]
    async fn a_custom_corridor_with_a_garbage_token_is_refused() {
        let h = harness("create-custom-bad-token");
        let mut custom = custom_body();
        custom["collateral"] = json!("not-an-address");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "custom": custom, "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("collateral token address"), "{body}");
    }

    #[tokio::test]
    async fn a_create_with_neither_corridor_nor_custom_is_refused() {
        let h = harness("create-no-corridor");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("pick a corridor"), "{body}");
    }

    #[tokio::test]
    async fn a_bad_private_key_surfaces_the_writers_own_message() {
        let h = harness("create-badkey");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "corridorId": "cngn-usdt-bsc", "signer": local("0xnope") }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!body.is_empty(), "{body}");
        // Nothing half-written.
        assert!(!h.root.join("bot-a/stitch.toml").exists());
    }

    #[tokio::test]
    async fn a_seed_phrase_is_accepted_and_never_persisted() {
        let h = harness("create-seed");
        let phrase = "test test test test test test test test test test test junk";
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": { "kind": "local", "seedPhrase": phrase },
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        // Only the derived key lands on disk; the phrase itself never does.
        let key = std::fs::read_to_string(h.root.join("bot-a/stitch.key")).unwrap();
        assert!(key.starts_with("0x"));
        assert!(!key.contains("junk"));
        let env = std::fs::read_to_string(h.root.join("bot-a/stitch.env")).unwrap();
        assert!(!env.contains("junk"));
    }

    #[tokio::test]
    async fn sending_both_key_forms_is_refused_rather_than_guessed() {
        let h = harness("create-both");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": { "kind": "local", "privateKey": TEST_KEY, "seedPhrase": "a b c" },
                }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("not both"), "{body}");
    }

    #[tokio::test]
    async fn a_hot_wallet_with_no_key_at_all_is_refused() {
        let h = harness("create-nokey");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": { "kind": "local" },
                }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("seed phrase"), "{body}");
    }

    #[tokio::test]
    async fn a_failed_container_create_leaves_a_recoverable_config() {
        let h = harness("create-dockerfail");
        h.docker.fail_next("daemon out of disk");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "corridorId": "cngn-usdt-bsc", "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert!(body.contains("Recreate"), "{body}");
        // The config survived, so the operator can retry without re-entering the key.
        assert!(h.root.join("bot-a/stitch.toml").exists());
        let (_, listed) = h.get("/api/bots").await;
        let v = Harness::parse(&listed);
        assert_eq!(v["bots"][0]["name"], "bot-a");
        assert_eq!(v["bots"][0]["container"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn create_always_stamps_rfq_only() {
        let h = harness("create-rfq-default");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({ "name": "bot-a", "corridorId": "cngn-usdt-bsc", "signer": local(TEST_KEY) }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let toml = std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap();
        assert!(toml.contains("book_enabled = false"), "{toml}");
        assert!(
            toml.contains("limit_taker_enabled = true"),
            "create must switch the taker leg on: {toml}"
        );
        let (status, body) = h.get("/api/bots/bot-a/settings").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["bookEnabled"], false);
        assert_eq!(v["takerEnabled"], true);
        assert_eq!(v["rfqDefaultUnlocked"], true);
        assert_eq!(v["rfqPanelUnlocked"], true);
    }

    #[tokio::test]
    async fn create_applies_wizard_overrides() {
        let h = harness("create-wizard-overrides");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                    "buySpreadBps": "7",
                    "sellSpreadBps": "9",
                    "rpcUrl": "https://rpc.example.test/bsc",
                    "feedUrl": "https://feed.example.test/price"
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = h.get("/api/bots/bot-a/settings").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["buy"]["value"], "7");
        assert_eq!(v["sell"]["value"], "9");
        assert_eq!(v["rpcUrl"], "https://rpc.example.test/bsc");
        assert_eq!(v["feedUrl"], "https://feed.example.test/price");
        // The overrides don't disturb the RFQ-only stamp that runs after the write.
        assert_eq!(v["bookEnabled"], false);
    }

    #[tokio::test]
    async fn create_refuses_a_bad_wizard_override_before_writing() {
        let h = harness("create-wizard-bad-override");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                    "rpcUrl": "not a url"
                }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        // Refused before the directory was claimed, so a corrected retry can't
        // hit AlreadyExists on a half-made bot.
        assert!(!h.root.join("bot-a").exists());
    }

    #[tokio::test]
    async fn create_does_not_start_before_connect() {
        let h = harness("create-rfq-default-nostart");
        let (status, body) = h
            .post_json(
                "/api/bots",
                json!({
                    "name": "bot-a",
                    "corridorId": "cngn-usdt-bsc",
                    "signer": local(TEST_KEY),
                    "start": true,
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let v = Harness::parse(&body);
        assert_eq!(v["bot"]["running"], false, "{body}");
        let message = v["message"].as_str().unwrap();
        assert!(message.contains("not started"), "{body}");
        assert!(message.contains("Connect"), "{body}");
    }
}
