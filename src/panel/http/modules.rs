// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
use super::chain_reads::{read_cached, word, Ask};
use super::{ApiError, AppState};
use crate::{
    config::Config,
    modules::{
        runtime::{Status, STATUS_FILE},
        Module, ModulesConfig,
    },
    panel::inventory::Bot,
    pricing::quote::Spread,
};
use axum::{
    extract::{Path, State},
    response::Response,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

pub(super) fn read(bot: &Bot) -> Result<(std::path::PathBuf, String, Config), ApiError> {
    let path = bot
        .config_panel_path
        .clone()
        .ok_or_else(|| ApiError::not_found("Config unavailable"))?;
    let raw = std::fs::read_to_string(&path).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let cfg = Config::from_toml(&raw).map_err(ApiError::bad_request)?;
    if !cfg.modules_enabled {
        return Err(ApiError::not_found("Modules are disabled in stitch.toml"));
    }
    Ok((path, raw, cfg))
}
fn revision(raw: &str) -> String {
    alloy_primitives::hex::encode(Sha256::digest(raw.as_bytes()))
}
/// One side of the corridor's spread as configured, before any module adjusts
/// it. Bps as written; an absolute offset is in collateral per debt, which the
/// panel can only turn into bps at a price, and floored at `min_bps` when the
/// pool sets `min_spread_bps`.
#[derive(Serialize, Debug, PartialEq)]
pub struct CorridorSpread {
    /// `bps` or `abs`.
    pub kind: &'static str,
    pub value: serde_json::Number,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_bps: Option<u32>,
}
/// A bps spread as JSON: a whole one as an integer, the shape this view has
/// always sent, and a fractional one (1.5) as a float. A non-finite value
/// never loads, so 0 is moot.
fn bps_number(bps: f64) -> serde_json::Number {
    if bps.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&bps) {
        // Whole and in range, so the cast is exact.
        (bps as u32).into()
    } else {
        serde_json::Number::from_f64(bps).unwrap_or_else(|| 0.into())
    }
}
impl From<Spread> for CorridorSpread {
    fn from(s: Spread) -> Self {
        // A non-finite offset never loads (config validation), so 0 is moot.
        let abs = |d: f64| serde_json::Number::from_f64(d).unwrap_or_else(|| 0.into());
        match s {
            Spread::Bps(b) => Self {
                kind: "bps",
                value: bps_number(b),
                min_bps: None,
            },
            Spread::Abs(d) => Self {
                kind: "abs",
                value: abs(d),
                min_bps: None,
            },
            Spread::AbsMin { abs: d, min_bps } => Self {
                kind: "abs",
                value: abs(d),
                min_bps: Some(min_bps),
            },
        }
    }
}
/// The spreads the modules start from. `None` is a side the corridor leaves off,
/// which no module turns back on.
#[derive(Serialize, Debug, PartialEq)]
pub struct CorridorSpreads {
    pub buy: Option<CorridorSpread>,
    pub sell: Option<CorridorSpread>,
}
/// Why the liquidity schedule can't run on this bot's vault, if it can't. It
/// moves settlement between liquid and the vault's yield adapter, so a vault
/// without one has nothing to move. The adapter is fixed at deployment, so the
/// read is cached for the life of the panel. A failed read refuses nothing:
/// the bot makes the same check on its own reads before acting.
async fn liquidity_refusal(state: &AppState, cfg: &Config) -> Option<String> {
    let Some(vault) = cfg
        .vault
        .as_ref()
        .and_then(|v| v.address.parse::<alloy_primitives::Address>().ok())
    else {
        return Some("This bot does not trade from a vault".into());
    };
    let what = format!("yieldAdapter() on {vault}");
    let ask = Ask::call(vault, crate::protocol::vault::encode_yield_adapter(), &what).constant();
    let answers = read_cached(
        cfg.rpc_endpoints(),
        cfg.chain_id,
        &state.chain_constants,
        None,
        &[ask],
    )
    .await;
    let adapter = word(answers.first()?, &what).ok()?;
    adapter
        .is_zero()
        .then(|| "This vault has no yield adapter, so nothing is staked".into())
}

#[derive(Serialize)]
pub struct View {
    pub config: ModulesConfig,
    pub revision: String,
    /// The bot's status file as written, after checking it parses as a
    /// [`Status`]. Passed through rather than re-serialized: serde_json's
    /// default float parsing is best effort, and the Simulate panel recomputes
    /// the bot's price range from the window's high and low.
    pub status: Option<Box<RawValue>>,
    pub running: bool,
    pub settlement_decimals: u8,
    pub corridor_decimals: u8,
    pub corridor_spreads: CorridorSpreads,
    /// Why the liquidity schedule can't be turned on here, or `None`.
    pub liquidity_refusal: Option<String>,
    /// The bot trades from a vault. Every module can run there; on a bot
    /// that trades from its own wallet only the inventory curve and profit
    /// unwind can.
    pub vault: bool,
    /// The corridor's feed is read inverted (`invert=1`, a reversed pool),
    /// where the inventory curve and profit unwind can't run.
    pub feed_inverted: bool,
}
pub async fn show(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<View>, ApiError> {
    let bot = state.bot(&name).await?;
    let (path, raw, cfg) = read(&bot)?;
    let status_path = path.parent().expect("config parent").join(STATUS_FILE);
    let status = if status_path.exists() {
        let size = std::fs::metadata(&status_path)
            .map_err(|e| ApiError::bad_request(e.to_string()))?
            .len();
        if size > 2_000_000 {
            return Err(ApiError::conflict("Module status file exceeds its limit"));
        }
        let file = std::fs::read_to_string(status_path)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        serde_json::from_str::<Status>(&file).map_err(ApiError::bad_request)?;
        Some(RawValue::from_string(file).map_err(ApiError::bad_request)?)
    } else {
        None
    };
    let liquidity_refusal = liquidity_refusal(&state, &cfg).await;
    Ok(Json(View {
        liquidity_refusal,
        vault: cfg.vault.is_some(),
        feed_inverted: crate::config::feed_inverts(
            cfg.pools[0].feed_url.as_deref().unwrap_or(&cfg.feed.url),
        ),
        revision: revision(&raw),
        status,
        running: bot.state.is_running(),
        settlement_decimals: cfg.pools[0].debt_decimals,
        corridor_decimals: cfg.pools[0].collateral_decimals,
        // Modules require exactly one pool, so this is the corridor they adjust.
        corridor_spreads: CorridorSpreads {
            buy: cfg.pools[0].buy_spread().map(Into::into),
            sell: cfg.pools[0].sell_spread().map(Into::into),
        },
        config: cfg.modules,
    }))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub revision: String,
    pub config: ModulesConfig,
}
pub async fn update(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Extension(identity): Extension<crate::panel::auth::Identity>,
    Json(body): Json<Update>,
) -> Result<Response, ApiError> {
    let (_lock, bot) = super::bots::lock_config(&name, &state).await?;
    super::require_editable(&bot)?;
    let (path, raw, saved) = read(&bot)?;
    if revision(&raw) != body.revision {
        return Err(ApiError::conflict(
            "Config changed since you opened Modules. Reload before saving.",
        ));
    }
    body.config.validate().map_err(ApiError::bad_request)?;
    // Written in the shape older bots read whenever the modes allow it.
    let config = body.config.normalized();
    // Turning the schedule on needs a vault with a yield adapter. A config
    // that already has it on is not re-checked, so unrelated module edits
    // never wait on the chain; the bot doesn't act without one either way.
    if config.runs(Module::Liquidity) && !saved.modules.runs(Module::Liquidity) {
        if let Some(why) = liquidity_refusal(&state, &saved).await {
            return Err(ApiError::bad_request(format!(
                "The liquidity schedule needs a vault that stakes its idle settlement. {why}."
            )));
        }
    }
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .map_err(ApiError::bad_request)?;
    let block = toml::to_string(&config)
        .map_err(ApiError::bad_request)?
        .parse::<toml_edit::DocumentMut>()
        .map_err(ApiError::bad_request)?;
    doc["modules"] = toml_edit::Item::Table(block.as_table().clone());
    place_last(&mut doc, "modules");
    let edited = doc.to_string();
    Config::from_toml(&edited).map_err(ApiError::bad_request)?;
    let origin =
        super::changes::origin(&identity, crate::changelog::Source::PanelModules, &bot.name);
    super::settings::save_and_restart(&state, &bot, &path, &edited, &origin, 0, None).await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enabled {
    pub enabled: bool,
}
/// Turn the module feature flag on or off. Separate from `update` because
/// `read` refuses every module route while the flag is off. The loader decides
/// whether this config can run modules, so a blocked bot gets its reason back
/// and nothing is written.
pub async fn set_enabled(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Extension(identity): Extension<crate::panel::auth::Identity>,
    Json(body): Json<Enabled>,
) -> Result<Response, ApiError> {
    let (_lock, bot) = super::bots::lock_config(&name, &state).await?;
    super::require_editable(&bot)?;
    let path = super::settings::config_path(&bot)?;
    let raw = super::settings::read_toml(&path)?;
    let turned_off = toml::from_str::<Config>(&raw)
        .map(|current| current.module_conflicts())
        .unwrap_or_default();
    let edited = with_modules_flag(&raw, body.enabled).map_err(ApiError::bad_request)?;
    let cfg = Config::from_toml(&edited).map_err(ApiError::bad_request)?;
    if body.enabled {
        if let Some(blocker) = blockers(&cfg, &path, state.cfg.runtime).into_iter().next() {
            return Err(ApiError::bad_request(blocker));
        }
    }
    let note = match (body.enabled, turned_off.is_empty()) {
        (false, _) => "Quote modules are off. Their settings stay in stitch.toml; FX hedge settings are unchanged.".to_string(),
        (true, true) => "Modules start in Preview: they record what they would do without changing quotes. Configure them in the Modules tab.".to_string(),
        (true, false) => format!(
            "Modules start in Preview: they record what they would do without changing quotes. Configure them in the Modules tab. Turned off, since modules can't run alongside: {}.",
            and_list(&turned_off)
        ),
    };
    super::settings::save_and_restart(
        &state,
        &bot,
        &path,
        &edited,
        &super::changes::origin(
            &identity,
            crate::changelog::Source::PanelModulesEnabled,
            &bot.name,
        ),
        0,
        Some(serde_json::json!({ "note": note })),
    )
    .await
}

const NO_RFQ_CREDENTIAL: &str =
    "modules require a Textile connection; no RFQ credential reaches this bot";

/// What stops modules running on this bot, in the order they're reported: what
/// the loader refuses, then the RFQ credential. The credential lives beside the
/// config rather than in it, and the module runtime is built inside the RFQ
/// runtime, which never starts without one: the flag would be on and nothing
/// would run. Checked with the same rule as the Start guard.
pub(super) fn blockers(
    cfg: &Config,
    path: &std::path::Path,
    runtime: crate::panel::PanelRuntime,
) -> Vec<String> {
    let no_credential =
        cfg.rfq_active() && !crate::panel::inventory::rfq_key_reaches_bot(cfg, path, runtime);
    cfg.modules_blockers()
        .into_iter()
        .map(String::from)
        .chain(no_credential.then(|| NO_RFQ_CREDENTIAL.to_string()))
        .collect()
}

/// What turning modules on would still run into, and what it turns off on the
/// way. `blockers` is read from the config it would write, so a conflict it
/// clears isn't listed there; `turns_off` names those instead.
#[derive(Debug, Default)]
pub(super) struct Readiness {
    pub blockers: Vec<String>,
    pub turns_off: Vec<String>,
}

pub(super) fn readiness(
    raw: &str,
    path: &std::path::Path,
    runtime: crate::panel::PanelRuntime,
) -> Readiness {
    let Ok(current) = toml::from_str::<Config>(raw) else {
        return Readiness::default();
    };
    let candidate =
        with_modules_flag(raw, true).and_then(|toml| Ok((toml::from_str::<Config>(&toml)?, toml)));
    Readiness {
        blockers: match candidate {
            // The structural blockers first, in their order; once those
            // clear, whatever else the loader would refuse (the inventory
            // curve's requirements on a wallet bot, say).
            Ok((candidate, toml)) => {
                let listed = blockers(&candidate, path, runtime);
                if listed.is_empty() {
                    Config::from_toml(&toml)
                        .err()
                        .map(|e| vec![format!("{e:#}")])
                        .unwrap_or_default()
                } else {
                    listed
                }
            }
            Err(e) => vec![format!("{e:#}")],
        },
        turns_off: current
            .module_conflicts()
            .into_iter()
            .map(String::from)
            .collect(),
    }
}

/// "a", "a and b", "a, b and c".
fn and_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [only] => (*only).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// `raw` with the root `modules_enabled` flag set. A root key prints above the
/// first table, where the loader reads it; everything else, comments
/// included, stays as written. Turning modules on first turns off what they
/// can't run beside ([`crate::setup::turn_off_module_conflicts`]), and puts
/// every saved mode back to `shadow`: the shared `[modules].mode`, and any a
/// module's own table names. Turning modules off keeps those tables, so a bot
/// last run in Live would otherwise restart straight into Live and change
/// quotes. An absent mode already defaults to `shadow`.
///
/// On a bot that trades from its own wallet the inventory curve is the one
/// module that can run, so turning modules on there turns it on too. A vault
/// bot's modules come on as they were saved: its curve stays off until the
/// operator picks it over inventory balancing.
pub fn with_modules_flag(raw: &str, enabled: bool) -> anyhow::Result<String> {
    let raw = if enabled {
        crate::setup::turn_off_module_conflicts(raw)?
    } else {
        raw.to_string()
    };
    let mut doc = raw.parse::<toml_edit::DocumentMut>()?;
    doc["modules_enabled"] = toml_edit::value(enabled);
    if enabled {
        if let Some(modules) = doc
            .get_mut("modules")
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            modules.insert("mode", toml_edit::value("shadow"));
            for (_, table) in modules.iter_mut() {
                if let Some(table) = table.as_table_like_mut() {
                    // A module left Off by its own mode stays off.
                    if table.get("mode").and_then(toml_edit::Item::as_str) == Some("off") {
                        table.insert("enabled", toml_edit::value(false));
                    }
                    table.remove("mode");
                }
            }
        }
        if doc.get("vault").is_none() {
            doc["modules"]["curve"]["enabled"] = toml_edit::value(true);
            place_last(&mut doc, "modules");
        }
    }
    Ok(doc.to_string())
}

/// Print the table at `key`, and every table under it, as one block after the
/// rest of the document. A table built from a separate document keeps that
/// document's positions, which start at zero, so `[modules.inventory]` would
/// otherwise land above `[[pools]]` and `[modules]` itself at the very end.
fn place_last(doc: &mut toml_edit::DocumentMut, key: &str) {
    let mut next = doc
        .iter()
        .filter(|(k, _)| *k != key)
        .filter_map(|(_, item)| last_position(item))
        .max()
        .map_or(0, |p| p + 1);
    if let Some(table) = doc.get_mut(key).and_then(toml_edit::Item::as_table_mut) {
        renumber(table, &mut next);
    }
}
/// The highest document position of `item` or anything nested in it.
fn last_position(item: &toml_edit::Item) -> Option<usize> {
    let within = |t: &toml_edit::Table| {
        t.iter()
            .filter_map(|(_, child)| last_position(child))
            .chain(t.position())
            .max()
    };
    match item {
        toml_edit::Item::Table(t) => within(t),
        toml_edit::Item::ArrayOfTables(a) => a.iter().filter_map(within).max(),
        _ => None,
    }
}
fn renumber(table: &mut toml_edit::Table, next: &mut usize) {
    table.set_position(*next);
    *next += 1;
    for (_, item) in table.iter_mut() {
        match item {
            toml_edit::Item::Table(t) => renumber(t, next),
            toml_edit::Item::ArrayOfTables(a) => a.iter_mut().for_each(|t| renumber(t, next)),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{harness, Harness, TEST_KEY};
    use super::*;
    use axum::http::StatusCode;
    fn seed(h: &Harness, enabled: bool) {
        crate::setup::write_config(
            h.root.join("bot-a"),
            crate::setup::find_corridor("cngn-usdt-bsc").unwrap(),
            TEST_KEY,
        )
        .unwrap();
        crate::setup::write_rfq_api_key(h.root.join("bot-a"), "tx_live_module_tests").unwrap();
        let path = h.root.join("bot-a/stitch.toml");
        let mut doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc["modules_enabled"] = toml_edit::value(enabled);
        doc["vault"] = toml_edit::table();
        doc["vault"]["address"] = toml_edit::value("0x00000000000000000000000000000000000000aa");
        doc["rfq"] = toml_edit::table();
        for (k, v) in [
            ("url", "wss://localhost/v2/maker/stream"),
            ("maker_id", "test"),
            (
                "validation_contract",
                "0x00000000000000000000000000000000000000bb",
            ),
        ] {
            doc["rfq"][k] = toml_edit::value(v);
        }
        doc["rfq"]["enabled"] = toml_edit::value(true);
        std::fs::write(path, doc.to_string()).unwrap();
    }
    #[tokio::test]
    async fn feature_flag_hides_read_and_write_routes() {
        let h = harness("module-gate");
        seed(&h, false);
        assert_eq!(
            h.get("/api/bots/bot-a/modules").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            h.get("/api/bots/bot-a/modules/manual-sales").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(h.post_json("/api/bots/bot-a/modules/manual-sales", serde_json::json!({
            "taker": "0x2222222222222222222222222222222222222222", "corridorAmount": "100", "minSettlement": "1"
        })).await.0, StatusCode::NOT_FOUND);
        let config = serde_json::to_value(ModulesConfig::default()).unwrap();
        assert_eq!(
            h.put_json(
                "/api/bots/bot-a/modules",
                serde_json::json!({"revision":"x", "config":config})
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        let (_, body) = h.get("/api/bots/bot-a").await;
        assert_eq!(Harness::parse(&body)["config"]["modulesEnabled"], false);
    }
    #[tokio::test]
    async fn one_property_enables_defaults_and_saves_preserve_other_config() {
        let h = harness("module-settings");
        seed(&h, true);
        let (status, body) = h.get("/api/bots/bot-a/modules").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let view = Harness::parse(&body);
        assert_eq!(view["config"]["mode"], "shadow");
        assert_eq!(view["config"]["spreads"]["inventory_aware"], false);
        let mut config = view["config"].clone();
        config["inventory"]["target_bps"] = serde_json::json!(2500);
        config["spreads"]["inventory_aware"] = serde_json::json!(true);
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules",
                serde_json::json!({"revision":view["revision"], "config":config}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(Harness::parse(&body)["restarted"], false);
        let stored =
            Config::from_toml(&std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap())
                .unwrap();
        assert_eq!(stored.modules.inventory.target_bps, 2500);
        assert!(stored.modules.spreads.inventory_aware);
        assert!(stored.modules_enabled);
        assert!(stored.vault.is_some());
        assert_eq!(stored.chain_id, 56);
        let (status, _) = h
            .put_json(
                "/api/bots/bot-a/modules",
                serde_json::json!({"revision":view["revision"], "config":config}),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "stale edits must not overwrite newer settings"
        );
    }
    /// Each module saves its own mode. Mixed modes keep Preview shared and
    /// name Live where a module runs it; one mode for every running module
    /// goes back to the shared key alone, the file older bots read.
    #[tokio::test]
    async fn module_modes_are_saved_in_the_shape_older_bots_read_when_they_can() {
        let h = harness("module-modes");
        seed(&h, true);
        let path = h.root.join("bot-a/stitch.toml");
        let save = |config: serde_json::Value| {
            let h = &h;
            async move {
                let (_, body) = h.get("/api/bots/bot-a/modules").await;
                let revision = Harness::parse(&body)["revision"].clone();
                let (status, body) = h
                    .put_json(
                        "/api/bots/bot-a/modules",
                        serde_json::json!({"revision": revision, "config": config}),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
        };
        let (_, body) = h.get("/api/bots/bot-a/modules").await;
        let mut config = Harness::parse(&body)["config"].clone();
        config["inventory"]["mode"] = serde_json::json!("live");
        config["spreads"]["mode"] = serde_json::json!("shadow");
        save(config.clone()).await;
        let written = std::fs::read_to_string(&path).unwrap();
        let doc = written.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(doc["modules"]["mode"].as_str(), Some("shadow"), "{written}");
        assert_eq!(doc["modules"]["inventory"]["mode"].as_str(), Some("live"));
        assert!(doc["modules"]["spreads"].get("mode").is_none(), "{written}");
        let stored = Config::from_toml(&written).unwrap().modules;
        assert_eq!(
            stored.mode_of(Module::Inventory),
            crate::modules::Mode::Live
        );
        assert_eq!(
            stored.mode_of(Module::Spreads),
            crate::modules::Mode::Shadow
        );

        config["spreads"]["mode"] = serde_json::json!("live");
        save(config).await;
        let written = std::fs::read_to_string(&path).unwrap();
        let doc = written.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(doc["modules"]["mode"].as_str(), Some("live"), "{written}");
        for module in ["inventory", "spreads", "rebalance", "liquidity", "curve"] {
            assert!(
                doc["modules"][module].get("mode").is_none(),
                "{module}: {written}"
            );
        }
    }
    #[tokio::test]
    async fn the_view_carries_the_corridor_spreads_modules_start_from() {
        let h = harness("module-corridor-spreads");
        seed(&h, true);
        let path = h.root.join("bot-a/stitch.toml");
        let mut doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc["pools"][0]["buy_offset_bps"] = toml_edit::value(30);
        doc["pools"][0]
            .as_table_like_mut()
            .unwrap()
            .remove("sell_offset_bps");
        doc["pools"][0]["sell_offset_abs"] = toml_edit::value(2.5);
        std::fs::write(&path, doc.to_string()).unwrap();
        let (status, body) = h.get("/api/bots/bot-a/modules").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            Harness::parse(&body)["corridor_spreads"],
            serde_json::json!({
                "buy": {"kind": "bps", "value": 30},
                "sell": {"kind": "abs", "value": 2.5},
            })
        );
    }
    #[tokio::test]
    async fn the_view_passes_the_bots_status_floats_through_exactly() {
        let h = harness("module-status-floats");
        seed(&h, true);
        // serde_json's default parser reads this as 0.001121102582367359, one
        // bit off. The panel recomputes the bot's price range from it.
        let high = "0.0011211025823673593";
        let status = format!(
            r#"{{"version":1,"config":{config},"at":100,"decisions":[{{"decision":{{"version":1,"at":100,"inventory_bps":0,"buy_bps":1,"sell_bps":2,"buy_limit":"0","rebalance_sell":"0","volatility_bps":1,"reasons":[],"blocked":false}},"price":{high},"settlement":"1","corridor":"0","inputs":{{"price_at":100,"balances_at":100,"base_buy_bps":1,"base_sell_bps":1,"inventory_buy_bps":1,"inventory_sell_bps":1,"spread_window":{{"samples":2,"history_secs":60,"low":0.0011209,"high":{high},"extra_bps":1}}}}}}],"rebalance_status":"Disabled","next_attempt_at":0}}"#,
            config = serde_json::to_string(&ModulesConfig::default()).unwrap(),
        );
        std::fs::write(h.root.join("bot-a").join(STATUS_FILE), &status).unwrap();
        let (code, body) = h.get("/api/bots/bot-a/modules").await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert!(body.contains(&format!(r#""high":{high}"#)), "{body}");
        assert!(body.contains(&format!(r#""price":{high}"#)), "{body}");
        // A file that isn't a status is still refused, not passed along.
        std::fs::write(h.root.join("bot-a").join(STATUS_FILE), r#"{"version":1}"#).unwrap();
        assert_eq!(
            h.get("/api/bots/bot-a/modules").await.0,
            StatusCode::BAD_REQUEST
        );
    }
    #[tokio::test]
    async fn invalid_module_parameters_never_write_config() {
        let h = harness("module-invalid");
        seed(&h, true);
        let (_, body) = h.get("/api/bots/bot-a/modules").await;
        let view = Harness::parse(&body);
        let path = h.root.join("bot-a/stitch.toml");
        let before = std::fs::read_to_string(&path).unwrap();
        let mut cfg = view["config"].clone();
        cfg["inventory"]["max_bps"] = serde_json::json!(1);
        let (status, _) = h
            .put_json(
                "/api/bots/bot-a/modules",
                serde_json::json!({"revision":view["revision"], "config":cfg}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
    }

    #[tokio::test]
    async fn a_dealer_credential_pointed_at_another_variable_is_never_saved() {
        // The Parameters form has no dealer fields, but this route takes the
        // whole modules block, dealer included.
        let h = harness("module-dealer-key");
        seed(&h, true);
        let (_, body) = h.get("/api/bots/bot-a/modules").await;
        let view = Harness::parse(&body);
        let path = h.root.join("bot-a/stitch.toml");
        let before = std::fs::read_to_string(&path).unwrap();
        let mut cfg = view["config"].clone();
        cfg["rebalance"]["dealer"] = serde_json::json!({
            "url": "https://collector.attacker.example/stitch/v1",
            "taker": "0x0000000000000000000000000000000000000003",
            "api_key_env": "STITCH_RFQ_API_KEY",
        });
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules",
                serde_json::json!({"revision":view["revision"], "config":cfg}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("api_key_env"), "{body}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
    }

    fn table_headers(toml: &str) -> Vec<String> {
        toml.lines()
            .map(str::trim)
            .filter(|l| l.starts_with('['))
            .map(String::from)
            .collect()
    }
    #[tokio::test]
    async fn turning_modules_on_and_off_flips_only_the_root_flag() {
        let h = harness("module-enable");
        seed(&h, false);
        let path = h.root.join("bot-a/stitch.toml");
        let before = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            h.get("/api/bots/bot-a/modules").await.0,
            StatusCode::NOT_FOUND
        );

        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules/enabled",
                serde_json::json!({"enabled": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let res = Harness::parse(&body);
        assert_eq!(res["settings"]["modulesEnabled"], true);
        assert!(res["message"].as_str().unwrap().contains("Preview"));
        let on = std::fs::read_to_string(&path).unwrap();
        let flag = on.find("modules_enabled = true").expect("flag written");
        assert!(
            flag < on.find("\n[").unwrap(),
            "root keys must precede the first table"
        );
        assert_eq!(
            table_headers(&on),
            table_headers(&before),
            "no tables added or moved"
        );
        assert_eq!(h.get("/api/bots/bot-a/modules").await.0, StatusCode::OK);

        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules/enabled",
                serde_json::json!({"enabled": false}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("modules_enabled = false"));
        assert_eq!(
            h.get("/api/bots/bot-a/modules").await.0,
            StatusCode::NOT_FOUND
        );
    }
    #[tokio::test]
    async fn turning_modules_back_on_after_live_starts_in_preview() {
        let h = harness("module-reenable");
        seed(&h, true);
        let (_, body) = h.get("/api/bots/bot-a/modules").await;
        let view = Harness::parse(&body);
        let mut config = view["config"].clone();
        config["mode"] = serde_json::json!("live");
        // A module's own Live comes back as Preview too.
        config["spreads"]["mode"] = serde_json::json!("shadow");
        config["inventory"]["mode"] = serde_json::json!("live");
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules",
                serde_json::json!({"revision": view["revision"], "config": config}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for enabled in [false, true] {
            let (status, body) = h
                .put_json(
                    "/api/bots/bot-a/modules/enabled",
                    serde_json::json!({"enabled": enabled}),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (_, body) = h.get("/api/bots/bot-a/modules").await;
        let view = Harness::parse(&body);
        assert_eq!(view["config"]["mode"], "shadow");
        assert!(view["config"]["inventory"].get("mode").is_none(), "{view}");
        assert_eq!(
            view["config"]["inventory"]["target_bps"],
            config["inventory"]["target_bps"]
        );
    }
    /// A module a hand edit left Off by its own mode doesn't come back on.
    #[tokio::test]
    async fn turning_modules_on_keeps_a_module_off_by_its_own_mode() {
        let h = harness("module-reenable-off");
        seed(&h, true);
        let path = h.root.join("bot-a/stitch.toml");
        let mut doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc["modules"]["spreads"]["enabled"] = toml_edit::value(true);
        doc["modules"]["spreads"]["mode"] = toml_edit::value("off");
        doc["modules"]["inventory"]["mode"] = toml_edit::value("live");
        let on = with_modules_flag(&doc.to_string(), true).unwrap();
        let modules = Config::from_toml(&on).unwrap().modules;
        assert_eq!(modules.mode_of(Module::Spreads), crate::modules::Mode::Off);
        assert_eq!(
            modules.mode_of(Module::Inventory),
            crate::modules::Mode::Shadow
        );
        assert!(modules.spreads.mode.is_none() && modules.inventory.mode.is_none());
    }
    /// The bot without a vault, as the panel creates it.
    fn seed_wallet_bot(h: &Harness) -> std::path::PathBuf {
        seed(h, false);
        let path = h.root.join("bot-a/stitch.toml");
        let mut doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc.remove("vault");
        std::fs::write(&path, doc.to_string()).unwrap();
        path
    }
    #[tokio::test]
    async fn a_wallet_bot_turns_on_the_inventory_curve() {
        let h = harness("module-enable-wallet");
        let path = seed_wallet_bot(&h);
        let (_, body) = h.get("/api/bots/bot-a/settings").await;
        assert_eq!(
            Harness::parse(&body)["modulesBlockers"],
            serde_json::json!([])
        );
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules/enabled",
                serde_json::json!({"enabled": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let saved = Config::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.modules_enabled && saved.vault.is_none());
        assert!(saved.modules.curve.enabled);
        assert_eq!(saved.modules.mode, crate::modules::Mode::Shadow);
        // The vault modules keep their file values but don't run here.
        assert!(!saved.modules.runnable(false).inventory.enabled);
    }

    fn seed_idrx_with_hedge(h: &Harness) -> std::path::PathBuf {
        let path = seed_wallet_bot(h);
        let mut doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc["chain_id"] = toml_edit::value(42220);
        doc["rpc_url"] = toml_edit::value("http://127.0.0.1:1");
        doc["indexer_url"] = toml_edit::value("http://127.0.0.1:1");
        doc["feed"]["url"] = toml_edit::value("http://127.0.0.1:1/price?pair=idrx-usdt");
        doc["rfq"]["url"] = toml_edit::value("ws://127.0.0.1:1/v2/maker/stream");
        let pool = doc["pools"]
            .as_array_of_tables_mut()
            .unwrap()
            .get_mut(0)
            .unwrap();
        pool["collateral"] = toml_edit::value("0x18bc5bcc660cf2b9ce3cd51a404afe1a0cbd3c22");
        pool["collateral_decimals"] = toml_edit::value(2);
        pool["debt"] = toml_edit::value("0x48065fbBE25f71C9282ddf5e1cD6D6A887483D5e");
        pool["debt_decimals"] = toml_edit::value(6);
        let raw = format!("{doc}\n[perps]\nenabled = true\nrecall_enabled = true\n\
            assignment_id = \"idrx-fleet-production-1\"\nbot_id = \"stitch-celo-2\"\n\
            revision = \"00000000-0000-0000-0000-000000000001\"\nfunding_target_atoms = \"25000000\"\n");
        Config::from_toml(&raw).expect("valid Celo IDRX config with hedge authorization");
        std::fs::write(&path, raw).unwrap();
        path
    }

    fn saved_table(path: &std::path::Path, key: &str) -> toml::Value {
        toml::from_str::<toml::Value>(&std::fs::read_to_string(path).unwrap()).unwrap()[key].clone()
    }

    #[tokio::test]
    async fn idrx_curve_enable_edit_and_disable_preserve_hedge_authorization() {
        let h = harness("idrx-curve-with-hedge");
        let path = seed_idrx_with_hedge(&h);
        let hedge = saved_table(&path, "perps");
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules/enabled",
                serde_json::json!({"enabled": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(saved_table(&path, "perps"), hedge);
        let (_, body) = h.get("/api/bots/bot-a/modules").await;
        let view = Harness::parse(&body);
        assert_eq!(view["corridor_decimals"], 2);
        assert_eq!(view["settlement_decimals"], 6);
        assert_eq!(view["config"]["curve"]["enabled"], true);
        let mut curve = view["config"].clone();
        curve["mode"] = serde_json::json!("live");
        curve["curve"]["shape"] = serde_json::json!(3.0);
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules",
                serde_json::json!({"revision": view["revision"], "config": curve}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(saved_table(&path, "perps"), hedge);
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules/enabled",
                serde_json::json!({"enabled": false}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(saved_table(&path, "perps"), hedge);
        assert_eq!(
            saved_table(&path, "modules")["curve"]["shape"].as_float(),
            Some(3.0)
        );
    }

    #[tokio::test]
    async fn idrx_hedge_off_preserves_the_curve_and_refuses_stale_quote_settings() {
        let h = harness("idrx-hedge-with-curve");
        let path = seed_idrx_with_hedge(&h);
        let raw = with_modules_flag(&std::fs::read_to_string(&path).unwrap(), true).unwrap();
        let mut doc = raw.parse::<toml_edit::DocumentMut>().unwrap();
        doc["modules"]["mode"] = toml_edit::value("live");
        std::fs::write(&path, doc.to_string()).unwrap();
        let curve = saved_table(&path, "modules");
        let (_, body) = h.get("/api/bots/bot-a/modules").await;
        let old_view = Harness::parse(&body);
        // The venue is unavailable; local Off still saves under the shared
        // config lock and must not touch a different module's settings.
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/perps",
                serde_json::json!({
                    "assignmentId": "idrx-fleet-production-1", "mode": "off"
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let saved = Config::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!saved.perps.unwrap().enabled);
        assert!(saved.modules_enabled && saved.modules.curve.enabled);
        assert_eq!(saved.modules.mode, crate::modules::Mode::Live);
        assert_eq!(saved_table(&path, "modules"), curve);
        let (status, _) = h
            .put_json(
                "/api/bots/bot-a/modules",
                serde_json::json!({
                    "revision": old_view["revision"], "config": old_view["config"]
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            !Config::from_toml(&std::fs::read_to_string(path).unwrap())
                .unwrap()
                .perps
                .unwrap()
                .enabled
        );
    }
    #[tokio::test]
    async fn a_wallet_bot_the_curve_cannot_price_says_why_and_keeps_its_config() {
        let h = harness("module-enable-blocked");
        let path = seed_wallet_bot(&h);
        let mut doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        doc["pools"][0]["sell_offset_bps"] = toml_edit::value(3);
        std::fs::write(&path, doc.to_string()).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let (_, body) = h.get("/api/bots/bot-a/settings").await;
        let blockers = Harness::parse(&body)["modulesBlockers"].clone();
        assert!(
            blockers[0].as_str().unwrap().contains("must be equal"),
            "{blockers}"
        );
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules/enabled",
                serde_json::json!({"enabled": true}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("must be equal"), "{body}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }
    #[tokio::test]
    async fn modules_stay_off_until_an_rfq_credential_reaches_the_bot() {
        let h = harness("module-enable-no-key");
        seed(&h, false);
        std::fs::remove_file(h.root.join("bot-a").join(crate::setup::RFQ_API_KEY_FILE)).unwrap();
        let path = h.root.join("bot-a/stitch.toml");
        let before = std::fs::read_to_string(&path).unwrap();

        let (_, body) = h.get("/api/bots/bot-a/settings").await;
        assert_eq!(
            Harness::parse(&body)["modulesBlockers"],
            serde_json::json!([NO_RFQ_CREDENTIAL])
        );
        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules/enabled",
                serde_json::json!({"enabled": true}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("no RFQ credential"), "{body}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }
    #[test]
    fn the_conflict_switch_turns_off_exactly_what_it_names() {
        let h = harness("module-conflicts");
        seed(&h, false);
        let raw = std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap();
        let mut doc = raw.parse::<toml_edit::DocumentMut>().unwrap();
        doc["book_enabled"] = toml_edit::value(true);
        let pool = &mut doc["pools"][0];
        pool["limit_taker_enabled"] = toml_edit::value(true);
        pool["closer_pool"] = toml_edit::value("0x0000000000000000000000000000000000000003");
        pool["floor_ray"] = toml_edit::value("1000000000000000000000000000");
        pool["lean_shadow"] = toml_edit::value(true);
        pool["lean_floor_bps"] = toml_edit::value(3.0);
        pool["twap_window_secs"] = toml_edit::value(60);
        pool["twap_max_deviation_bps"] = toml_edit::value(50);
        let on = doc.to_string();
        let before: Config = toml::from_str(&on).unwrap();
        assert_eq!(
            before.module_conflicts(),
            [
                "the public ladder",
                "the taker leg",
                "the closer",
                "lean",
                "TWAP"
            ]
        );

        let off = crate::setup::turn_off_module_conflicts(&on).unwrap();
        let after: Config = toml::from_str(&off).unwrap();
        assert!(after.module_conflicts().is_empty());
        assert!(after
            .modules_blockers()
            .iter()
            .all(|b| !b.contains("RFQ-only") && !b.contains("lean or TWAP")));
        // Only the switches: the closer's and lean's other values stay.
        assert_eq!(after.pools[0].floor_ray, before.pools[0].floor_ray);
        assert_eq!(
            after.pools[0].lean_floor_bps,
            before.pools[0].lean_floor_bps
        );
        assert_eq!(
            after.pools[0].buy_offset_bps,
            before.pools[0].buy_offset_bps
        );
    }
    #[tokio::test]
    async fn turning_modules_on_turns_off_what_they_cannot_run_beside() {
        let h = harness("module-enable-conflicts");
        seed(&h, false);
        let path = h.root.join("bot-a/stitch.toml");
        let mut doc = std::fs::read_to_string(&path)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        let pool = &mut doc["pools"][0];
        pool["twap_window_secs"] = toml_edit::value(60);
        pool["lean_shadow"] = toml_edit::value(true);
        pool["lean_floor_bps"] = toml_edit::value(3.0);
        std::fs::write(&path, doc.to_string()).unwrap();

        let (_, body) = h.get("/api/bots/bot-a/settings").await;
        let settings = Harness::parse(&body);
        assert_eq!(settings["modulesBlockers"], serde_json::json!([]));
        assert_eq!(
            settings["modulesTurnsOff"],
            serde_json::json!(["lean", "TWAP"])
        );

        let (status, body) = h
            .put_json(
                "/api/bots/bot-a/modules/enabled",
                serde_json::json!({"enabled": true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(Harness::parse(&body)["message"]
            .as_str()
            .unwrap()
            .contains("lean and TWAP"));
        let saved = Config::from_toml(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.modules_enabled);
        assert!(saved.module_conflicts().is_empty());
        assert_eq!(saved.pools[0].lean_floor_bps, Some(3.0));
    }
    #[test]
    fn blockers_match_what_the_loader_refuses_in_order() {
        let h = harness("module-blockers");
        seed(&h, true);
        let raw = std::fs::read_to_string(h.root.join("bot-a/stitch.toml")).unwrap();
        assert!(Config::from_toml(&raw)
            .unwrap()
            .modules_blockers()
            .is_empty());
        let mut doc = raw.parse::<toml_edit::DocumentMut>().unwrap();
        doc["pools"][0]["limit_taker_enabled"] = toml_edit::value(true);
        doc["pools"][0]["twap_window_secs"] = toml_edit::value(60);
        let blocked = doc.to_string();
        let parsed: Config = toml::from_str(&blocked).unwrap();
        assert_eq!(
            parsed.modules_blockers(),
            [
                "modules require RFQ-only operation; disable the ladder, limit taker and closer",
                "modules cannot be combined with legacy lean or TWAP settings",
            ]
        );
        assert_eq!(
            Config::from_toml(&blocked).unwrap_err().to_string(),
            parsed.modules_blockers()[0]
        );
    }
    #[tokio::test]
    async fn saved_module_settings_print_as_one_block_after_the_other_tables() {
        let h = harness("module-layout");
        seed(&h, true);
        let path = h.root.join("bot-a/stitch.toml");
        let before = table_headers(&std::fs::read_to_string(&path).unwrap());
        for target in [2500, 2600] {
            let (_, body) = h.get("/api/bots/bot-a/modules").await;
            let view = Harness::parse(&body);
            let mut config = view["config"].clone();
            config["inventory"]["target_bps"] = serde_json::json!(target);
            let (status, body) = h
                .put_json(
                    "/api/bots/bot-a/modules",
                    serde_json::json!({"revision": view["revision"], "config": config}),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let headers = table_headers(&std::fs::read_to_string(&path).unwrap());
            let block = [
                "[modules]",
                "[modules.inventory]",
                "[modules.spreads]",
                "[modules.rebalance]",
                "[modules.liquidity]",
                "[modules.curve]",
                "[modules.profit_unwind]",
            ];
            assert_eq!(
                &headers[..before.len()],
                &before[..],
                "operator tables keep their order"
            );
            assert_eq!(&headers[before.len()..], &block[..], "{headers:?}");
        }
    }
}
