<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/textile-protocol/textile-stitch/main/assets/stitch-readme-header-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/textile-protocol/textile-stitch/main/assets/stitch-readme-header-light.png">
  <img alt="Stitch README header" src="https://raw.githubusercontent.com/textile-protocol/textile-stitch/main/assets/stitch-readme-header-light.png">
</picture>

# Stitch

Stitch is the Textile operator bot for filler-network market making. It runs
as a single binary named `stitch`.

Stitch quotes Swap by default, plus an optional second job:

- **Swap quoting (RFQ)**: answer venue quote requests with firm, taker-bound
  orders for a configured soft-asset/stablecoin pair. Connect the bot to
  Textile before going live — a new bot will not Start without that. Connect
  from the panel's Settings, or with `stitch connect` on the CLI.
- **Limit-order taking** (opt-in): fill traders' resting limit orders on-chain
  when their price is at or beyond your own quote, priced by the same spreads
  as your Swap quotes.

First-party FX protection modules are available behind `modules_enabled = true` in `stitch.toml`. See [module configuration and spot rebalancing](docs/modules.md).

Assigned bots can also opt into the [FX hedge module](docs/fx-hedge.md) from Corridors → Experimental. It shows inventory, short exposure and pending recalls, with Preview, Live and Off controls.

Every change to a spread, size cap, the price guard or a feed setting is recorded in `change-log.jsonl` next to `stitch.toml`, including edits made outside the panel. Nothing leaves the machine unless `[change_log] ship = true`. See [the parameter change log](docs/parameter-change-log.md).

Optionally, a bot can register itself in the public ERC-8004 agent registry on its chain from Tools in the panel, or with `stitch register`. See [ERC-8004 agent identity](docs/erc8004.md).

## Contents

- [Quick Start](#quick-start)
- [Other ways to install](#other-ways-to-install)
- [How It Works](#how-it-works)
- [Source Layout](#source-layout)
- [Requirements](#requirements)
- [Configuration](#configuration)
- [Security Notes](#security-notes)

## Quick Start

Two recommended paths — pick by need:

1. **[Desktop app](#option-1--desktop-app)** — menu bar / system tray on your
   computer. No Docker, no terminal. Opens the Stitch panel in your browser.
2. **[Server / Docker](#option-2--server--docker)** — always-on host or Tailscale
   access from other devices. One command, then the same web UI.

### Option 1 — Desktop app

No Docker and no terminal. [Download the release for your OS](https://github.com/textile-protocol/textile-stitch/releases) and open Stitch:

- **macOS**: download `Stitch.dmg`, open it, drag Stitch into Applications, and
  launch it from there. It appears in the menu bar and Dock, opens a small
  control window, and starts the local panel (process runtime). On first launch
  you create a panel password (entered twice). Click **Open Stitch panel** when
  you want `http://127.0.0.1:8420` in the browser — it does not open a tab on
  launch. **Hide Dock icon** is available in Settings and is off by default.
- **Windows**: unzip the release and double-click `stitch-desktop.exe`. It sits
  in the system tray, opens the control window, and starts the same local panel.
  Use **Open Stitch panel** to open the browser UI.
- **Linux**: extract and run `stitch-desktop` (or the bundled `stitch.desktop`
  entry). For a headless server, prefer Option 2.

In the browser: sign in with the password you created, **Add corridor**, pick
one from the list, paste your operator wallet key, approve allowances, then **Connect**
the bot to Textile on Settings before Start. Use **Start at login** in Settings
if you want the panel (and any bots left running) to come back after a reboot
— login starts stay in the tray and skip the control window. Quit Stitch from
the menu / tray / window to stop the panel. For unattended 24/7 quoting on a
server, use Option 2.

### Option 2 — Server / Docker

For a server or any Docker host that should stay up — including AWS EC2 and
other Linux VPS hosts. Full walkthrough:
[Install on AWS or any server](docs/install-server.md). One command:

```bash
# macOS / Linux — prefer a release tag + checksum (see docs/install-panel.md). Quick path:
curl -fsSL https://raw.githubusercontent.com/textile-protocol/textile-stitch/main/install-panel.sh | sh
```

```powershell
# Windows PowerShell + Docker Desktop (local mode):
irm https://raw.githubusercontent.com/textile-protocol/textile-stitch/main/install-panel.ps1 | iex
```

It asks whether you're installing on a **local computer** (password login at
`http://127.0.0.1:8420`) or a **server** (Tailscale on Linux, so you can open it
from your other devices). Then it starts the web UI. Add a corridor with a
wizard, start and stop the bot, edit settings, approve allowances, tail logs —
all in the browser.

You need Docker with Compose v2. Server mode also needs a Tailscale account
(the free tier is enough) and a Linux Docker host. Nothing is compiled: it runs
the published image.

Then open the URL it prints, click **Add corridor**, pick one from the list,
paste your operator wallet key, and approve the router allowance from the bot's
page before starting it.

Already running bots from your own `docker-compose.yml`? Point Stitch at that
directory and it adopts them as they are — nothing is restarted or rewritten.

Everything else — custom reverse proxy, building from source — is in
[install-panel.md](docs/install-panel.md). You shouldn't need it for the above.

## Other ways to install

- [Install with an AI agent](#install-with-an-ai-agent) — your coding agent
  installs the panel; you finish bot setup in the web UI.
- [Install on AWS or any server](docs/install-server.md) — always-on Linux host
  (EC2, VPS, bare metal) with Docker + Tailscale.
- [Docker](docs/install-docker.md) — the Stitch on its own, without Stitch panel.
- [Stitch (web)](docs/install-panel.md) — the advanced and manual routes for
  Option 2 above.
- [Desktop app (menu bar / tray)](docs/install-desktop.md) — Option 1 in detail.
- [Manual install — macOS](docs/install-macos.md)
- [Manual install — Windows](docs/install-windows.md)
- [Manual install — Linux](docs/install-linux.md) — includes the systemd service setup.

Already running a bot on the public ladder?
[Migrating from the public ladder to Swap (RFQ)](docs/migrate-book-to-rfq.md)
covers both the panel and the
[standalone CLI](docs/migrate-book-to-rfq.md#standalone-cli).

### Install with an AI agent

Your coding agent installs the Stitch panel and opens the web UI. You finish
setup in the browser (add a corridor, wallet, approvals, dry run, start). Later the
agent can help operate an existing install on request.

- **Claude Code** — paste:

  > `curl -fsSL https://raw.githubusercontent.com/textile-protocol/textile-stitch/main/.claude/skills/stitch/SKILL.md --create-dirs -o ~/.claude/skills/stitch/SKILL.md` — run that as-is (don't WebFetch the URL). After it succeeds, tell me to run `/stitch`.

  Then run `/stitch`. With the repo checked out, Claude Code finds the skill
  automatically.

- **Codex** — paste:

  > Install the stitch skill from
  > https://github.com/textile-protocol/textile-stitch/tree/main/.codex/skills/stitch
  > After it succeeds, tell me to restart Codex and ask: `Use the stitch skill to install Stitch.`

  Restart Codex, then ask: `Use the stitch skill to install Stitch.`

<details>
<summary>Using a different agent?</summary>

Paste this into Claude, GPT, Gemini, or any agent with terminal access to the
machine where Stitch should run:

```text
Help me install Textile Stitch (the web UI panel only).

Read the full install prompt and follow it in full:
https://raw.githubusercontent.com/textile-protocol/textile-stitch/main/docs/AI_INSTALL_PROMPT.md
If you can't fetch that URL, read docs/AI_INSTALL_PROMPT.md directly from the
textile-protocol/textile-stitch repo (main branch) instead. Don't guess from
other sources.
Ask whether I'm installing on a local computer (password) or a server
(Tailscale), install the panel, open the web app, and stop. I configure bots
in the browser myself.
```

The full copyable prompt is in [AI_INSTALL_PROMPT.md](docs/AI_INSTALL_PROMPT.md).

</details>

Running the binary directly without the panel? `stitch init` writes `stitch.toml`,
`stitch.env` and an owner-only `stitch.key` for a chosen corridor, then
`stitch connect` registers the wallet with Textile so the bot can quote Swap.
The per-OS guides cover both.

## How It Works

Stitch reads `stitch.toml`, polls your configured price feed, and answers Swap
quote requests with firm, taker-bound UniswapX limit orders signed against the
operator wallet. Connect in the panel registers the maker and writes
`rfq-api.key`. The wallet private key is read from `STITCH_PRIVATE_KEY_FILE`,
or from `STITCH_PRIVATE_KEY` for compatibility. If both are set,
`STITCH_PRIVATE_KEY_FILE` takes precedence.

### Signer / wallet backend

By default Stitch signs with the local private key above (the hotwallet). You can
swap that for an MPC wallet by adding a `[signer]` section to `stitch.toml`.
Whichever signer you set handles every signature: the EIP-712 limit orders and
the on-chain fill/approve transactions. Pick one backend for the whole bot.
Secrets always come from the environment, never the config file, and each has a
`_FILE` variant (a path) that takes precedence over the raw value, the same as
`STITCH_PRIVATE_KEY_FILE` vs `STITCH_PRIVATE_KEY`.

The desktop / panel UI writes all of this for you: Add corridor and Settings have a
**Signer** dropdown (hot wallet / Turnkey / MPCVault / Fireblocks / Google Cloud
KMS / AWS KMS) that collects the fields
below, drops the secret in an owner-only file, and points `stitch.env` at it. The
manual `[signer]` fields below are for CLI and server operators editing
`stitch.toml` by hand.

- **Local hotwallet** (default): omit `[signer]`, or set `provider = "local"`.
  Uses `STITCH_PRIVATE_KEY` / `STITCH_PRIVATE_KEY_FILE`.
- **Turnkey** (`provider = "turnkey"`): a TEE-backed MPC wallet with no extra
  infra. One synchronous API call per signature, all inside the bot binary. Each
  operator uses their own Turnkey org and API key. Config fields:
  `organization_id`, `sign_with`, `operator_address`, optional `api_base_url` and
  `max_concurrent_signs`. Env vars: `TURNKEY_API_PUBLIC_KEY` (plain), and
  `TURNKEY_API_PRIVATE_KEY` / `TURNKEY_API_PRIVATE_KEY_FILE` (secret). Full setup
  walkthrough: [Turnkey signer setup](docs/signer-turnkey.md).
- **MPCVault** (`provider = "mpcvault"`): an MPC wallet that needs the MPCVault
  `client-signer` sidecar running next to the bot, one sidecar per operator.
  Config fields: `vault_uuid`, `client_signer_pubkey`, `operator_address`,
  optional `api_base_url`, `callback_listen_addr`, `poll_timeout_secs`, and
  `max_concurrent_signs`. Env var: `MPCVAULT_API_TOKEN` /
  `MPCVAULT_API_TOKEN_FILE` (secret). Full setup walkthrough (vault, API token,
  Client Signer, sidecar): [MPCVault signer setup](docs/signer-mpcvault.md).
- **Google Cloud KMS** (`provider = "gcpkms"`): an `EC_SIGN_SECP256K1_SHA256` key
  in Cloud KMS, normally Cloud HSM. One synchronous `asymmetricSign` call per
  signature, no sidecar. Config fields: `key_version` (the full key version
  resource name), `operator_address`, optional `api_base_url` and
  `max_concurrent_signs`. Credentials: `GCP_KMS_CREDENTIALS_FILE` /
  `GCP_KMS_CREDENTIALS` (a service-account JSON key), or none at all on GCP with
  a service account attached. Full setup walkthrough:
  [Google Cloud KMS signer setup](docs/signer-gcpkms.md).
- **AWS KMS** (`provider = "awskms"`): an `ECC_SECG_P256K1` key in AWS KMS. One
  `Sign` call per signature through the AWS SDK, no sidecar. Config fields:
  `key_id` (the key ARN), `operator_address`, optional `region`, `api_base_url`
  and `max_concurrent_signs`. Credentials: `AWS_KMS_CREDENTIALS_FILE` /
  `AWS_KMS_CREDENTIALS` (an AWS credentials file), else the SDK's default chain,
  so on AWS an attached IAM role is enough. Full setup walkthrough:
  [AWS KMS signer setup](docs/signer-awskms.md).

The operator wallet still needs a little native gas for Permit2 approvals
(`stitch approve`) no matter which signer you use. A Fireblocks wallet without
raw signing sets a capped allowance with `stitch allowance --token <symbol>
--cap <tokens>`, which sends it as a contract call for your approvers; see
[Permit2 approvals without raw signing](docs/signer-fireblocks.md#permit2-approvals-without-raw-signing).

For Swap quoting, each configured pool can have:

- a **buy side**, where Stitch spends the stable/debt asset to buy the
  soft/collateral asset below the feed price;
- a **sell side**, where Stitch spends the soft/collateral asset to sell above
  the feed price.

RFQ prices those quotes off the latest feed print plus your configured
spreads, capped by your liquidity — no TWAP smoothing and no inventory lean.
TWAP and lean apply to the public ladder and, when it's on, the limit-order
taker leg. TTL, refresh, and max-orders are ladder-only (`book_enabled`). New
bots ship with the book off.

With `limit_taker_enabled = true` on a pool, Stitch also checks the corridor's
resting trader limit orders every tick and fills the profitable ones on-chain:
a trader selling the soft asset fills at or below your bid, a trader buying it
at or above your ask, so your side spreads carry the margin. Each candidate's
signature is re-verified locally before anything executes, the protocol's
taker fee is read from the chain and priced into the decision, and fills cost
gas. See the
[limit-order taker reference in ADVANCED.md](docs/ADVANCED.md#limit-order-taker).

Stitch reads the config at startup. After changing `stitch.toml`, restart the
process.

## Source Layout

One crate, three binaries: `stitch` (the bot), `stitch-panel` (the local web
UI, `--features panel`) and `stitch-desktop` (the tray app, `--features
desktop`). Inside `src/`:

`pricing/` decides what a quote should be — feed, TWAP, spread, inventory lean
— as pure math with no I/O. `protocol/` holds the order types and the EIP-712 /
OperatorVault encodings ported from the contracts, and `chain/` is the JSON-RPC
client, transaction signing and Permit2 approvals. Those three feed the trading
legs: `rfq/` (firm quotes over the venue's maker stream, the main path today),
`book/` (the public ladder and the limit-order taker) and `closer/` (settlement
auctions), each of them signing through `signer/` — the local hot wallet or an
MPC backend. `venue/` is the Textile
indexer client and maker enrollment, `config.rs` the operator's TOML, `app/`
the CLI, banner and self-update, `setup/` the interactive installer, and
`panel/` the panel's HTTP API. The panel's React frontend lives in
[`web/`](web/README.md).


## Requirements

You need:

- an operator wallet private key;
- RPC access for the target chain;
- Textile indexer URL;
- a price feed endpoint returning fresh `{ "price": ..., "timestamp": ... }`,
  optionally with `"degraded": true` to pause quoting, or to quote wider when
  it adds `"degradedReason": "clamped"` (see
  [Price Feed](docs/ADVANCED.md#price-feed));
- the Permit2 and reactor addresses for the target chain;
- funded token balances for the sides you enable;
- Permit2 approvals for the tokens Stitch will spend (set up with
  `stitch approve` — see your platform's install guide above);
- a small native balance for gas (approvals and, for limit-order taking, the
  on-chain fill transactions).

## Configuration

Start from [stitch.example.toml](stitch.example.toml). A minimal default pool
configuration looks like this:

```toml
chain_id = 56
rpc_url = "https://bsc-dataseed.binance.org" # free public RPC; swap for your own if you have one
indexer_url = "https://api.textilecredit.com"
permit2 = "0x000000000022D473030F116dDEE9F6B43aC78BA3"
reactor = "0x0000000000000000000000000000000000000000"
tick_interval_secs = 5
book_enabled = false

[feed]
url = "https://your-feed.example/cngn-usdt"
staleness_secs = 30

[[pools]]
collateral = "0xcngn0000000000000000000000000000000000c0"
collateral_decimals = 6
debt = "0xusdc0000000000000000000000000000000000d7"
debt_decimals = 6

buy_offset_bps = 10
buy_total_liquidity_debt = "max"
buy_min_slice_debt = "10000000"
buy_max_orders = 40

sell_offset_bps = 10
sell_total_liquidity_collateral = "max"
sell_min_slice_debt = "10000000"
sell_max_orders = 40

ttl_secs = 120
refresh_threshold_bps = 10
```

Feed `timestamp` must be a nonzero integer in Unix **seconds**, at or before
the bot's current clock. The future-skew allowance is **zero seconds**, matching
the live module price policy. Milliseconds, fractional or string timestamps,
zero, overflow and future values are rejected, never converted or restamped.
Keep the feed host and bot clocks synchronized; a bot clock behind its feed
takes quoting and NAV co-signing dark while timestamps are ahead of its clock.
A failed or invalid HTTP fetch clears the RFQ cache; clock recovery cannot
restore that entry without another successful fetch. A previously accepted
sample held through a clock rollback can become usable again when the clock
recovers, provided it is still within the age limit. Each quote/level/NAV decision
also checks held samples: age equal to its configured staleness limit is accepted,
and age above it is rejected. The ladder uses `staleness_secs`; RFQ and NAV
retain their existing per-pool RFQ age limits. This rule applies with modules
off, shadow or live, and before any TWAP fallback. The same decisions refuse a
fresh print the feed flags `"degraded": true`, except that the ladder, RFQ
levels and firm quotes quote a merely move-clamped one wider (see
[Move-clamped prices](docs/ADVANCED.md#move-clamped-prices)).

Amounts are atomic token units (e.g. 50,000 of a 6-decimal token is
`50000000000`). The default `*_total_liquidity_*` value is `"max"`, which quotes
all currently funded wallet inventory for that side. Use a fixed numeric amount
instead when you want a hard cap below the wallet balance. The total liquidity
fields are targets; if `*_max_orders` is too low to express the full target with the
configured minimum slice, Stitch leaves the remainder unquoted instead of
posting an oversized live book. Configured liquidity is also a ceiling: on each
quote tick, Stitch caps the posted bid or ask size to the operator wallet's
current token balance and Permit2 allowance for that side, so normal fills or
inventory transfers reduce the next ladder instead of causing the indexer to
reject an unfunded batch.
Requotes reuse the same replacement slots, so Stitch can refresh funded depth
without double-counting the ladder it is replacing.
When several corridors spend the same token (for example two pools that both
buy with USDC) and more than one of them is set to `"max"`, Stitch splits the
token's funded balance into even target shares on every tick, so an existing
corridor can't keep the whole wallet after another max side is added. For
the price-feed orientation, spread options, TWAP quoting (centering the
spread on a rolling average of the feed instead of the instantaneous value —
recommended for volatile pairs like WETH), ladder sizing, and the limit-order
taker, see the
[configuration reference in ADVANCED.md](docs/ADVANCED.md#configuration-reference).

### Price guard

Two checks guard the feed and every order Stitch signs, for vault and EOA
makers alike.
They are on with no config; `[price_guard]` tunes them.

The **jump guard** watches each feed. RFQ and the ladder/taker/closer tick
loop share one live history, cached price and hold status per feed URL.
A hold or failed read in either loop removes the quote for both; a cache
read by another pool does not count as another confirming observation.
Recovery and the candidate's settling clock are shared too. Admission uses
the widest consumer window (`[feed].staleness_secs`); each consumer still
applies its own freshness limit. Even a sample too old for RFQ must pass
the jump guard if the ladder could use it. A print more than `max_jump_bps`
(default 1000, 10 %) away from the last one Stitch trusted is held back: RFQ
rejects quote requests as `stale_feed`, publishes no levels for the
corridor, and the ladder, taker and closer skip the pool, until the feed
comes back near the trusted price. If the feed instead holds the new level
for `settle_secs` (default 300) by its own timestamps, Stitch takes it as a
real move, logs a warning and quotes again. An older print from a lagging
replica is quotable if it is in line and never moves the reference back.
The last trusted print is saved in `price-guard/` beside `stitch.toml`, so
a restart judges the first print against it instead of starting over:
restarting does not make a held 10x print trusted. To take a new level at
once rather than wait `settle_secs`, delete that folder and restart. With
nothing saved (a first start, a dry run) the first print is not trusted
until a fetch started at least one second after the candidate's poll agrees
with it. Concurrent RFQ and tick fetches cannot confirm one another, even
if a response is delayed; the later poll may return the same cached sample.
If the feed gave two
prices more than `max_jump_bps` apart for the same timestamp, nothing at or
before that timestamp is trusted after a restart, and the first newer print
waits for a second read the same way. Nearer prices for one timestamp are
normal on live feeds (the price API reports whole seconds) and are judged
like any other print. This catches a 10x
print, a decimal slip and a swapped pair as they happen. It cannot catch a
feed that is wrong from the start, drifts in small steps, or stays wrong
past `settle_secs`; that needs a second source.

The **price band** is the last check on every order Stitch signs: a firm
quote, a ladder order, a module rebalance sale. The maker must receive at least `1 − max_loss_bps`
(default 1500, 15 %) of what it gives is worth at the feed print, computed
exactly on the signed amounts. Stitch's own spreads never get near it; it
is there for amount math that came out wrong, and a level that fails it is
not published; a ladder side with an order that fails it posts nothing that
tick. Once every ladder signature returns, Stitch re-fetches the feed and
checks freshness, degraded/jump status and the signed amounts again. A
refusal withholds the whole batch and skips the rest of that pool's tick.
Before starting the taker or closer, Stitch also checks that the tick's
price is still current and usable in the shared cache.
The taker and closer legs sign no order of their own (they take other
people's at prices through Stitch's quotes), so only the jump guard applies
to them. It judges with the pool's configured `*_decimals`, so it
cannot see a wrong decimals setting; Warp, which reads decimals on-chain,
can. For a vault maker keep it at or inside the vault's Warp band (also
1500 by default): Warp runs the same rule, and a quote Warp refuses reaches
the venue as an invalid reply.

```toml
[price_guard]
max_loss_bps = 1500
max_jump_bps = 1000
settle_secs = 300
```

With modules on, the panel's module status shows why a corridor is held.

### Quoting only some takers

Set `[rfq].allowed_takers` to a list of wallets and the bot quotes only those
takers over RFQ. Everyone else gets `taker_not_allowed`, and the venue keeps
the bot's book out of public prices. Leave it out to quote everyone. It can't
be combined with `book_enabled = true`. See
[Quoting only some takers](docs/ADVANCED.md#quoting-only-some-takers).

```toml
[rfq]
allowed_takers = ["0x1111111111111111111111111111111111111111"]
```

### Desk feeds

An OTC desk that sets its own price on a desk feed can trade with your normal
wallet. List the feed and the desk's wallets under `[[rfq.desk_feeds]]`: those
wallets get the desk's bid or ask when it beats the pool price, every quote to
them is capped by the desk's account on the feed, and everyone else is quoted
as before. It can't be combined with `book_enabled = true`. See
[Desk feeds](docs/ADVANCED.md#desk-feeds).

```toml
[[rfq.desk_feeds]]
feed_url = "https://api.textilecredit.com/price?otc=<key>&pair=cngn-usdt"
takers = ["0x1111111111111111111111111111111111111111"]
```

### Quoting a feed's own bid and ask

A feed may send `bid` and `ask` next to `price`. A pool with
`feed_sides = true` quotes those exactly over RFQ instead of spreads around
`price`, for a source that sets both sides itself, like Textile's OTC desk feed
(`/price?otc=<key>&pair=cngn-usdt`; keep the `pair` so cNGN gets its 240 s
RFQ window). Its spreads must be 0, and TWAP, the lean, the limit-order taker,
the closer, modules and the public ladder are refused alongside it. See
[Feeds that set their own bid and ask](docs/ADVANCED.md#feeds-that-set-their-own-bid-and-ask).

### Quoting a session-bound feed off-hours

A feed priced off a market with trading hours (COPM/USDT prices off SET-FX,
Mon-Fri 08:00-13:00 Bogota) goes stale outside them, and Stitch stops quoting.
An FX feed marked FX weekdays (JPYdf's Coinbase USD/JPY) keeps answering over
the FX weekend instead, and is labelled `held` from the Friday close.
A pool with a `[pools.off_hours]` block asks the feed for its off-hours price
(`offHours=1`) and keeps quoting it with extra spread on both sides and a
per-side size cap: `offshore_extra_bps`, `held_extra_bps`,
`held_extra_bps_per_hour`, `held_max_extra_bps`, `held_max_hours` and
`max_notional_debt`. It's off unless the block is there, and no shipped preset
turns it on. See
[Off-hours quoting](docs/ADVANCED.md#off-hours-quoting-session-bound-feeds).

### Quoting a move-clamped price

Textile's cNGN feed flags a center it held to its per-minute move budget with
`"degradedReason": "clamped"` and `clampGapBps`. Stitch keeps the ladder, RFQ
levels and firm quotes up through it, both sides wider by `clamped_extra_bps`
(per pool, default 10) or the feed's gap, whichever is larger. The taker,
closer, NAV co-signing and rebalancing wait for a live price, and held or
fallback prices still take the pool dark. See
[Move-clamped prices](docs/ADVANCED.md#move-clamped-prices).

## Security Notes

- Keep `STITCH_PRIVATE_KEY` out of `stitch.toml`, shell history, and process
  managers that expose command lines. Prefer `STITCH_PRIVATE_KEY_FILE` pointing
  at a 600-permission key file.
- Use a dedicated operator wallet.
- Fund only the inventory you intend Stitch to use.
- Review token balances, Permit2 approvals, spreads, and order sizes before
  running live. Set approvals with `stitch approve`; prefer a maximum allowance
  unless you have a specific reason to cap it.
- Use `--dry-run` after every config change that affects pricing or sizing.

## License

Stitch is free, open-source software licensed under the **GNU Affero General
Public License v3.0 or later** (`AGPL-3.0-or-later`). Copyright (c) 2026
Textile, Inc.

Copyleft: if you modify Stitch and distribute it — or run a modified version as
a network service — you must release your changes under the same license. See
[`LICENSE`](./LICENSE) for the full text.
