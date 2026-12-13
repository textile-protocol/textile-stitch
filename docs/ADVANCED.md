# Stitch Advanced Guide

Configuration reference, tuning, and troubleshooting for operators who need more
than the [README](../README.md) quick start. If you installed with the AI prompt,
the primary settings are already filled in — this guide is for understanding and
changing them.

## Configuration Reference

Start from [stitch.example.toml](../stitch.example.toml). Stitch reads the config at
startup, so restart the process after any change.

### Price Feed

Each pool prices off an HTTP feed that returns JSON with a price and a Unix
timestamp:

```bash
curl -s "https://your-feed.example/cngn-usdc"
```

```json
{ "price": 0.000724, "timestamp": 1760000000 }
```

`price` is **debt per collateral** — the stable per soft, e.g. USDC per cNGN
(≈ 0.000724), **not** cNGN per USDC. Stitch quotes off it directly as the
bid/ask mid; publishing the inverted soft-per-stable number (e.g. 1382) makes the
bot post wildly mispriced orders. (The absolute spread below is the opposite
orientation — soft per stable — by design; only the feed `price` is debt per
collateral.)

Check:

- `price` is debt per collateral (stable per soft).
- `timestamp` is a Unix timestamp, and its age is less than `staleness_secs`.
- Each pool with a different price has its own `feed_url`; one shared feed can't
  price cNGN, COPM, and KES at once. The editors write it that way too: change a
  pool's feed in the desktop app or Stitch and, on a multi-pool config,
  you get a `feed_url` override on that pool instead of a new `[feed].url`.

A feed can also send `"degraded": true` to say the price is protected rather
than live. Textile's `/price` does this on the cNGN corridors when it serves a
frozen or move-clamped center, or falls back to raw Monierate because it has no
sample at all, and says which in `degradedReason`:

```json
{ "price": 0.000724, "timestamp": 1760000000, "degraded": true, "degradedReason": "held" }
```

The fields are optional. Leave them out, as the market-rate corridors on
`/price` do, and nothing changes. A `degraded` value other than `true` or
`false` fails the fetch.

If the feed is stale, or degraded for any reason other than `clamped`, Stitch
stops trading that pool rather than pricing off an old or held number. The
ladder, limit-order taker and closer skip the pool for the tick. RFQ publishes
no levels and rejects quote requests (`stale_feed` or `degraded_feed`), NAV
co-signing refuses, and modules block their decisions. Quoting resumes on the
first live print. A print that is both degraded and older than the window is
reported as stale. `degradedReason` values are `clamped`, `held` and
`fallback`; a degraded print without one (an older API), or with a value this
build doesn't know, counts as held.

#### Move-clamped prices

Textile's cNGN center may only move so far per sample (a minute). When the
market moves further, `/price` serves the center moved by that budget and flags
it `"degraded": true, "degradedReason": "clamped"`, with `clampGapBps`, how far
the clamp held it back from the market:

```json
{ "price": 0.000694, "timestamp": 1760000000, "degraded": true, "degradedReason": "clamped", "clampGapBps": 4.56 }
```

On a normal morning that happens several times in a few minutes, and each
lasts until the next sample. Stitch keeps quoting a clamped print instead of
going dark: the ladder, RFQ levels and RFQ firm quotes widen both sides by
`clamped_extra_bps` (per pool, default 10) of their own price, or by
`clampGapBps` rounded up when that's larger. Levels and firm quotes widen from
the same print, so the venue never routes to a level tighter than the reply.

```toml
[[pools]]
# ...
clamped_extra_bps = 10 # 0 widens by the feed's gap alone; at most 5000
```

The default is about one sample's whole move budget on cNGN (1.33 NGN, ~9 bps
at 1,440 NGN per USDT), so the market can move one more budget the same way
before the next sample lands. Everything that acts on the price itself rather
than quoting around it still sits a clamped print out: the limit-order taker
and the closer skip the pool for the tick, NAV co-signing refuses
(`degraded_feed`), spot rebalancing and manual sales wait for a live price, the
dynamic-spread window never samples it and profit unwind never marks its basis
at it. A signed order that was priced live doesn't go out once the feed
clamps, and one priced on a clamp doesn't once the gap has grown past its
extra. A `clampGapBps` that isn't a number between 0 and 500 keeps the pool
dark. The jump guard judges a clamped print like a live one.

#### Adjusted centers (`centerAdjustment=1`)

Textile's `/price` can serve a center that an admin moved by hand, but only to
a feed that asks for it with `centerAdjustment=1`. Without the flag the feed
serves the market, as before. On cNGN it adds the additional center
adjustment (NGN) on top of the live one every cNGN feed serves. On COPM it
moves the COPM per USDT center by the COPM adjustment (bps, set on
Price adjustment → COPM in the admin panel).

```toml
[[pools]]
feed_url = "https://api.textilecredit.com/price?pair=copm-usdt&chainId=42220&centerAdjustment=1"
```

The print carries the market price beside it as `unadjustedPrice`. Spreads
apply around the adjusted `price`, so both sides can sit on one side of the
market: with the COPM adjustment at -15 bps, `buy_offset_bps = 0` and
`sell_offset_bps = 5` buy COPM about 15 bps above the market price and sell it
about 20 bps above. The price guard checks orders against the print Stitch
reads, the adjusted one, and a saved change moves that print at once, well
inside the default jump guard. A Live inventory curve quotes around
`unadjustedPrice`, so the adjustment doesn't move it.

#### Off-hours quoting (session-bound feeds)

Some feeds price off a market that only trades in a session. Textile's
COPM/USDT feed prices off Colombia's SET-FX spot market, which trades Mon-Fri
08:00-13:00 Bogota. Outside that window the feed goes stale (503, or an old
`timestamp`) and Stitch stops quoting the pool, which is the default and
doesn't change.

FX feeds are the other kind. Textile's custom HTTP feeds that price off
interbank FX (the JPYdf feed's Coinbase USD/JPY, for one) keep answering over
the FX weekend, Friday 17:00 to Sunday 17:00 New York, with the Friday close
and a fresh `timestamp`. On an `offHours=1` request a feed marked FX weekdays
on `/s/admin/price-sources` is labelled `held` over that window, with
`marketAt` at the Friday close, so the `held_*` settings below apply. It
never sends `offshore`. Feed-switch URLs (`feedSwitch=…`) get the label too.

A pool can opt in to quoting the feed's off-hours fallback instead, wider and
smaller, with an `off_hours` block:

```toml
[[pools]]
feed_url = "https://api.textilecredit.com/price?pair=copm-usdt&chainId=42220"
buy_offset_bps = 30
sell_offset_bps = 30
# sizes as usual ...

[pools.off_hours]
offshore_extra_bps = 40          # bps added to both sides while session = offshore
held_extra_bps = 60              # bps added to both sides as soon as session = held
held_extra_bps_per_hour = 10     # plus this per hour since marketAt while held
held_max_extra_bps = 200         # the held extra never exceeds this
held_max_hours = 72              # a price held longer than this isn't quoted
max_notional_debt = "5000000000" # most each side commits off-hours, debt atomic units (5,000 USDT)
```

All six fields are required, and the block applies to the `[[pools]]` entry
above it (or write it inline as `off_hours = { ... }` inside the pool).
`held_max_extra_bps` must be at least `held_extra_bps`, every bps field is at
most 5000, `held_max_hours` must be positive and `max_notional_debt` a
positive atomic integer, at least the pool's `buy_min_slice_debt` and
`sell_min_slice_debt`. A smaller cap would size that side's ladder to nothing,
and with nothing to post, its live-sized orders would stay up until they
expire.

An off-hours pool's `ttl_secs` must be at most 300. A signed order stays
fillable until its deadline even after a newer batch replaces it on the book,
so the TTL is how long an order can outlive the session it was priced for:
live orders after the close, held ones past `held_max_hours`. The inventory
curve and profit unwind can't run on an off-hours pool; they price quotes past
the off-hours size cap.

With the block, Stitch requests the feed with `offHours=1` appended (`&` or `?`
as the URL needs). The feed then labels each print with a `session`:

```json
{ "price": 0.000247, "timestamp": 1760000000, "session": "held",
  "marketAt": 1759950000, "marketSource": "icap-setfx" }
```

- `live`: an onshore print. Quoted exactly as configured.
- `offshore`: an offshore reference that has moved recently. Both sides get
  `offshore_extra_bps` more spread.
- `held`: nothing is moving, so the last market price is held. Both sides get
  `held_extra_bps + held_extra_bps_per_hour × hours since marketAt`, capped
  at `held_max_extra_bps`. Past `held_max_hours` the pool quotes nothing.

The extra is in bps of the quote's own price and only ever moves it away from
the mid: the bid becomes `bid × (1 − extra)` and the ask `ask × (1 + extra)`,
on top of whatever the spread, lean, TWAP guard or modules already chose. With
the extra capped at 5000 bps a bid never widens to zero, so a side that quoted
live always has something to replace its live orders with off-hours. A bps
spread is widened in bps, rounded up. While the session isn't live, each side also commits at most
`max_notional_debt`: the ladder's total per side, and an RFQ side's capacity
(the ask's in the collateral that sells for that much at the widened ask).
RFQ answers a larger request with what's left under the cap.

The other gates don't change. Staleness is still judged on `timestamp`, which
is when the API served an off-hours print, and the jump guard still holds a
print that jumps away from the last trusted one, including at the switch
between the onshore and offshore prices. During session hours the API still
answers 503 for a stale onshore print, so Stitch goes dark as before.

Some things wait for a live price regardless: the limit-order taker and the
closer (they fill on-chain and have no size the cap could bound), NAV
co-signing for a vault, spot rebalancing, and the dynamic-spreads volatility
window, which never samples an off-hours print.

A pool without the block requests the feed exactly as written, so its price,
cache entry and jump guard are separate from an off-hours pool's even on the
same URL. If such a pool is ever served an `offshore` or `held` print, the
fetch fails. A `session` value Stitch doesn't know is never quoted, on any
pool. A missing `session` is `live`, which is every feed that isn't
session-bound.

The bot logs each session change for the pool (`off-hours price: quoting wider
and smaller`, with the session, market age, source, extra and cap) and adds
`session`, `market_age_hours` and `extra_bps` to the `tick` heartbeat while
off-hours. When it refuses a print, the log line says why (no block, held too
long, unknown session), and with modules on the panel's module status shows
the same reason.

#### Feeds that set their own bid and ask

A feed can also send the source's own `bid` and `ask`, in the same units as
`price` (debt per collateral). Both or neither: a body with one of them, a
non-positive one, or a pair that doesn't satisfy `bid <= price <= ask` fails
the fetch, which RFQ treats as a stale feed.

```json
{ "price": 0.000650, "bid": 0.000645, "ask": 0.000655, "timestamp": 1760000000 }
```

Pools ignore them unless they set `feed_sides = true`. Such a pool quotes the
feed's bid and ask over RFQ exactly, instead of spreads around `price`, and
treats a print without them as stale (no levels, `stale_feed` on requests).
The spread keys still switch each side on, so set them to 0:

```toml
[[pools]]
feed_url = "https://api.textilecredit.com/price?otc=<key>&pair=cngn-usdt"
feed_sides = true
buy_offset_bps = 0
sell_offset_bps = 0
# sizes as usual: buy_total_liquidity_debt, sell_total_liquidity_collateral, ...
```

Nothing else may move the price on that pool, so the config refuses to load
with a non-zero spread, `twap_window_secs`, `lean_enabled`,
`limit_taker_enabled` or a closer on it, or with `book_enabled = true` or
`modules_enabled = true` on the bot. The price guard still applies: the jump
guard tracks `price` (1,000 bps by default) and the order band checks every
signed quote against it.

Textile's OTC desk feed is `/price?otc=<key>&pair=cngn-usdt` (the feed's admin
page shows the full URL to paste). It answers
`{ pair, chainId, price, bid, ask, timestamp, source: "otc", otc, revision }`,
with `price` the midpoint of the desk's two prices, and 503 while the feed is
stale, switched off or not set yet. Keep `pair=cngn-usdt` in the URL: Stitch
reads the pair to pick the RFQ freshness window, and cNGN gets 240 s. Without
it the window falls to 60 s and the bot goes dark between the reference
samples. Set `[feed].staleness_secs` to at least 240 too, since the RFQ window
can't be wider than it.

A `feed_sides` pool needs a wallet only the desk trades against (with
`[rfq].allowed_takers`). To quote the desk from the same wallet as everyone
else, use a desk feed instead: see [Desk feeds](#desk-feeds).

### Spreads

Each side needs one spread, either relative (basis points) or absolute (collateral
per debt). The two sides don't have to use the same one:

```toml
buy_offset_bps = 10        # 0.1% below the mid
sell_offset_bps = 10       # 0.1% above the mid
# or, absolute in collateral per debt (cNGN per USDC on a cNGN/USDC pool),
# added to the bid and subtracted from the ask so the bid always buys cheaper
# and the ask sells dearer. At a 1382 cNGN per USDC mid, buy_offset_abs = 5
# bids at 1387 and sell_offset_abs = 5 asks at 1377.
buy_offset_abs = 5.0
sell_offset_abs = 5.0
```

If both are set for a side, basis points win.

Basis points can have a fraction: `buy_offset_bps = 1.5` quotes 1.5 bps under
the mid. A whole number reads as it always has. Each side has to be a plain
number of bps, 0 or more (`nan`, `inf` and negative values don't load), and the
buy side stays under 10,000, where the bid would price at zero. A fraction
needs this release or later: an older bot refuses the file and doesn't start,
so update the bot before you save one. The panel saves a whole number as an
integer, so older bots keep loading a file it wrote. Off-hours and clamped-print
widening still round a widened spread up to a whole bp, and a vault running
inventory balancing or dynamic spreads in Live needs whole bps (see
[modules](modules.md#strategies)).

A mixed pool, buying 5 bps under the mid and selling cNGN 1 per USDT above it:

```toml
buy_offset_bps = 5
sell_offset_abs = 1.0
min_spread_bps = 5         # never tighter than 5 bps
```

A fixed absolute offset is fewer bps the weaker the collateral gets: 1 cNGN per
USDT is about 6.5 bps at 1530 and 3.3 bps at 3000, so a devaluation thins the
margin when the feed is noisiest. `min_spread_bps` floors every absolute side
at that many bps: below it, the side quotes at the floor instead. It only
applies to absolute sides, and the bot refuses it on a pool that has none. Set
it at or above the feed's measured error. The panel's Spreads card warns when
an absolute side has no floor. The floor holds where Stitch prices the side
from its spread, so it's refused with live lean and with inventory balancing in
Live: both narrow spreads on purpose, each down to its own floor
(`lean_floor_bps`, `modules.inventory.spread_floor_bps`). Set that floor
instead. Inventory balancing in Preview only records its decision, so the pool
floor still holds there; switching it to Live with a pool floor set is refused
until you clear the floor.

On a reversed pool (collateral USDT, feed with `invert=1`) collateral per debt
is USDT per cNGN, so an absolute offset there is in dollars per local unit. The
panel only offers the absolute unit on forward pools. The inventory curve,
profit unwind, issuer spreads and `feed_sides` all need bps (or zero) spreads
and refuse absolute ones at load.

### TWAP Quoting (Smoothed Center)

Scope: the public ladder and, when it's on, the limit-order taker leg. RFQ
answers off the latest feed print — it does not smooth.

By default each quote centers on the feed's instantaneous value. For a
volatile pair like WETH that means the book chases every tick: when the price
spikes for a few seconds and reverts, the quote either chases the spike (and
buys the top) or sits stale (and the resting side gets picked off). Setting
`twap_window_secs` centers the spread on a short rolling time-weighted average
of the feed instead:

```toml
twap_window_secs = 60         # ~1 min rolling TWAP; omit to quote off spot
# twap_max_deviation_bps = 50 # optional guard, default 50 — see below
refresh_threshold_bps = 0     # no deadband: stay pinned to the smoothed center
```

The average moves slowly, so a transient spike leaves the quote near the
settled mean: the ask sells *into* the spike above the reverting average and
keeps the spread when it snaps back. A move that persists flows into the
average, and the center fully converges within one window. The trade is
explicit — TWAP wins on noise (spikes that revert) and pays a lag on trend
(moves that persist) — so it's worth it exactly when short-term price action
is more noise than trend. Two knobs to tune:

- **The window** (`twap_window_secs`, ~60–300s is sensible): longer filters
  more noise but lags real moves more.
- **The spread** (`buy_offset_bps` / `sell_offset_bps`): what each fill earns
  around the center.

The TWAP weights each feed observation by how long it was actually live
(last observation carried forward), so it is correct for both a fast feed
(fresh sample every tick) and a slow one (the cNGN center re-samples every
~3 min — though for a feed that smoothed already, a TWAP on top adds little).
A feed gap longer than `staleness_secs` resets the average rather than
carrying a price across an outage the bot refused to quote through.

**The deviation guard.** The lag on trend needs a bound: with the book
re-posting every tick, an unguarded ask would keep selling further and further
below a market that keeps rising until the average catches up.
`twap_max_deviation_bps` (default 50) trails each side at most that far
through the instantaneous feed — the ask never posts more than the deviation
below spot, the bid never more than it above. The clamp only ever moves a
quote *away* from being picked off (ask up, bid down), which also makes it
glitch-safe: a single bad feed print lifts the ask out of reach (unfillable,
harmless) instead of dragging the bid toward the glitch. Inside the deviation
budget nothing is clamped, so ordinary spikes still get sold into.

**Drop the deadband with TWAP.** `refresh_threshold_bps` exists to skip
re-signing when the price barely moved, but a TWAP center *always* barely
moves — a deadband on top of it holds the book stale between threshold
crossings, which is the exact failure TWAP is meant to fix. Set it to 0 (or
remove it; 0 is the default) so the book re-posts every `tick_interval_secs`,
pinned to the current center. Posting is off-chain and free. The costs of
every-tick reposting are local: one batched balance/allowance read per input
token per tick against your RPC, and one signature per live order per tick — a full 40-slice
ladder on both sides is 80 signatures per tick, instant for the local
hotwallet but a round trip each for an MPC signer (raise
`max_concurrent_signs`, or lengthen `tick_interval_secs`, if your signing
backend rate-limits).

TWAP composes with the inventory lean: the lean's fair price becomes the
smoothed center, and the deviation guard clamps the lean's quotes the same as
the configured spreads. The auction closer deliberately keeps pricing off the
instantaneous feed — it values a one-shot on-chain fill at execution time,
where the current price is the right mark; the TWAP smooths standing quotes
that rest in the book waiting to be picked off.

### Fallback RPCs

`rpc_url` is the node Stitch uses for everything. You can list up to three
backups after it, in the order to try them:

```toml
rpc_url = "https://mainnet.base.org"
rpc_fallback_urls = ["https://base-rpc.publicnode.com", "https://base.llamarpc.com"]
```

Or in Fleet: **Corridors → Endpoints → Add fallback RPC**. Saving restarts the
bot, same as any other setting.

A call moves to the next endpoint when the current one can't give an answer:
the connection fails, it times out (15 seconds), or it answers with a non-2xx
status or a body that isn't JSON. A JSON-RPC error (a revert, "insufficient
funds", "nonce too low") is a real answer and is returned as is, never retried
somewhere else. That includes the rate-limit errors some public endpoints send
with a 200, so those don't fail over. Once a fallback answers, every client in
the bot starts there, and the primary gets one call a minute until it answers
again.

Before any endpoint serves its first call, the primary included, Stitch asks it
for `eth_chainId`, once per process. One that reports a different chain from
`chain_id` is never used, and the bot logs an error naming its host. If the
primary is the one on the wrong chain and no fallback serves the right one,
every call fails with "the RPC at … serves chain X, not chain Y" until the URL
is fixed. The bot quotes nothing rather than quoting off another network's
balances. The panel shows the same message.

Broadcasts are stricter. If the primary refuses a signed transaction, that's
final. If the primary's answer is lost (the connection drops after sending),
the same signed bytes go to the next endpoint, and on down the list until one
accepts them. They can only land once, so this is safe. But if none accepts
them, the bot still treats the outcome as unknown: the first node may already have the transaction, so a
"nonce too low" or "already known" proves nothing, and the nonce stays claimed
until the chain says what happened.

Before each send the bot asks every usable endpoint for its pending nonce
(waiting up to 3 seconds on the others) and takes the highest. A transaction
that went out through a fallback may not be in the primary's pool yet, and
reading the lower count would sign a different transaction at the same nonce.

If your primary is a private relay, a lost broadcast goes to the fallbacks
and so to the public mempool. Leave fallbacks off on a bot where that
matters.

Logs and errors name endpoints by host only (`fallback 1 base.llamarpc.com`),
since RPC URLs often carry an API key. The panel's own reads (balances on the
bot page, the vault card) use the fallbacks too, inside their 6-second budget.
A primary that hangs rather than refusing eats that budget before a fallback
gets its turn, so those cards can still show a timeout while the bot itself
has moved on. The same goes for the bot's own time-boxed reads (the vault
checks before a redeem close or attestation) during the one call a minute
that retries a hung primary.

### What Stitch Costs Your RPC

Two loops read the chain on a timer, and both batch through
[Multicall3](https://www.multicall3.com) when the chain has it — which every
chain Stitch quotes on does, at the same address.

The RFQ responder re-reads what it may pledge every 2 seconds: a balance and a
Permit2 allowance for each quotable token, or ten vault views for a vault
maker (plus the two module balances when modules are on, in the same batch).
That is one request per cycle — roughly 43k a day — however many corridors
the venue has seated you on. Every corridor on one chain can share one bot,
and so one loop; one bot per corridor pays for each. The ladder
(`book_enabled = true`) adds one request per input token per
`tick_interval_secs`.

The panel's funding view (the bot page, Fleet, and the setup wizard's funding
wait) polls every 5 seconds while the tab is visible and nothing while it is
hidden. For a running bot it answers from the reads the bot just made, which
the bot leaves in `chain-reads.json` next to `stitch.toml`, so an open tab costs
no RPC. For a bot that isn't running it reads the chain itself, one request a
poll.

Stitch probes for Multicall3 at startup and logs which way reads go
(`rfq inventory reads resolved batched=true`). On a chain without it, every
view is its own `eth_call` and the same work costs one request per view — a
bot on five corridors holds six tokens, so that is twelve requests a cycle and
about half a million a day on inventory alone. If you pay per request and that
line looks wrong, check the probe: a node that was down at startup is retried,
but a chain genuinely missing Multicall3 stays on the slow path.

Nothing above is tunable from `stitch.toml` on purpose. The 2-second cadence
is set by how long a reading may be trusted before a side goes dark, not by
how fresh it could be.

### Gas Ceilings

Stitch takes the tip, the fee cap and the gas limit for every transaction it
sends from your RPC's answers. It won't sign one that goes over either of two
ceilings, and a stuck transaction stops re-bidding once it reaches them:

| Chain | Fee cap per gas | Most one transaction may cost |
| --- | --- | --- |
| Ethereum | 500 gwei | 0.1 ETH |
| Base, Arbitrum, Robinhood Chain, OP (and testnets) | 50 gwei | 0.01 ETH |
| BNB Smart Chain | 100 gwei | 0.05 BNB |
| Celo | 500 gwei | 10 CELO |
| Polygon | 5000 gwei | 50 POL |
| anything else | 1000 gwei | 0.1 of the gas token |

"Most one transaction may cost" is gas limit x fee cap, the worst case, not
what it usually pays. Normal fees sit far below both. They're there so a
broken or hostile RPC can't have Stitch tip most of its gas balance away in one
send. If a send is refused, the error prints what the RPC answered: a number
wildly off the chain's usual fee means switch RPCs, not raise the cap. If fees
on your chain really are that high, override either ceiling with a `[gas]`
table in `stitch.toml` (the end of the file is fine). A key you leave out keeps
the default:

```toml
[gas]
max_fee_per_gas_gwei = 1000   # fee cap per gas, in gwei
max_tx_fee = 0.25             # whole units of the gas token
```

On Celo the gas coin is also an ERC-20 (CELO at
`0x471EcE3750Da237f93B8E339c536989b8978a438`), so a corridor that trades CELO
quotes the same coins Stitch pays gas with. Without a floor, one big fill could
leave the bot unable to send anything, withdraws included. So whenever a side's
token is that exact address, Stitch keeps 5 CELO out of what it quotes, on RFQ,
the ladder and the taker alike, and the panel shows those 5 as gas rather than
inventory. That's about eighty large transactions at a busy-day 200 gwei. A
token that merely calls itself CELO at another address gets no reserve. Change
the amount with `native_reserve` in whole CELO; `0` quotes every coin:

```toml
[gas]
native_reserve = 10
```

`stitch withdraw --token 0x471E… --amount all` keeps the reserve too. Use
`--token native --amount all` to empty the wallet completely.

### Vault fees on the signing key

An OperatorVault pays its management and performance fees by minting new
vault shares to its fee recipient, not by sending tokens. If the bot's own key
is the fee recipient, the fees pile up there as shares. The panel shows them on
the Funds tab under the signer wallet, valued at the vault's last settled NAV,
and Remove won't delete a key that holds them.

Send them to the vault owner, then redeem from there like any depositor:

```bash
stitch withdraw --config stitch.toml --token shares --amount all --to 0x<owner>
```

`--token` also takes the vault's address. In the panel, pick the vault shares in
the Withdraw form and use **Vault owner** to fill in the destination. This works
with every signer that can send a transaction, AWS and Google Cloud KMS
included. The bot doesn't have to stop: the shares aren't what it quotes, so
only another process sending from the same key (a taker or closer leg, or a
live liquidity schedule) has to stop first, so the two don't pick the same
nonce.

To stop fees landing on the key at all, have the vault owner call
`setFeeRecipient(<owner>)` on the vault. It pays out what's accrued to the old
recipient first, so send those last shares on afterwards.

### Liquidity And Order Sizing

Stitch can post one order per side or a ladder of smaller orders:

```toml
buy_total_liquidity_debt = "50000000000"
buy_min_slice_debt = "10000000"
buy_max_orders = 40

sell_total_liquidity_collateral = "50000000000"
sell_min_slice_debt = "10000000"
sell_max_orders = 40
```

- `*_total_liquidity_*` controls total depth for that side.
- Set `*_total_liquidity_* = "max"` to quote all currently funded wallet
  inventory for that side. Stitch resolves this at quote time from the wallet's
  token balance, Permit2 allowance, live committed input, and reusable
  same-slot replacement input.
- `*_min_slice_debt` controls the smallest order slice.
- `*_max_orders` caps the number of live slices. If the cap is too low to
  express the full target depth with the configured minimum slice, Stitch leaves
  the remainder unquoted instead of flooding the live book.
- Configured liquidity is a ceiling. Stitch reads the side's input token balance
  and Permit2 allowance every quote tick, then posts only the funded portion.
  If inventory falls below the target, the ladder shrinks until the wallet is
  rebalanced or the config is lowered.
- Requotes reuse stable replacement slots for each side. When a slot is
  refreshed, Stitch reuses the slot's nonce and treats that slot's previous
  input as replaceable, so funded checks reserve only the additional input
  needed by the new quote. If a fill spends a slot nonce, Stitch rotates only
  that slot on the next retry.
- The default `stitch approve` mode pairs naturally with `"max"` because it
  grants Permit2 a max allowance once. `stitch approve --exact` is only for
  fixed numeric liquidity amounts.

All amounts are atomic token units. For a 6-decimal token:

| Human amount | Atomic value |
| ---: | ---: |
| 10 | `10000000` |
| 100 | `100000000` |
| 1,000 | `1000000000` |
| 50,000 | `50000000000` |

The buy side spends the `debt` token; the sell side spends the `collateral`
token. Raising total liquidity increases total quoted depth; raising the minimum
slice usually increases individual order sizes.

A fixed numeric size also caps depth when the wallet later grows: top up the
wallet without raising `*_total_liquidity_*` and the extra inventory never
reaches the book. Stitch logs
`wallet can back more than the configured size` (info level) when this happens.
If you want the book to track the wallet, use `"max"`; keep a fixed size only
when you deliberately reserve part of the wallet's inventory for something
else.

### Limit-Order Taker

Traders can rest their own limit orders in the same book Stitch quotes into.
The taker leg fills those orders on-chain when their price is at or beyond
your own quote: a trader selling the soft asset fills at or below your bid, a
trader buying it at or above your ask. There is no separate pricing — the
side spreads above are the margin, so a side without a spread is never taken.
Off by default; enable per pool:

```toml
[[pools]]
limit_taker_enabled = true
# limit_taker_min_profit_debt = "50000"  # per-order profit floor, atomic debt units
# limit_taker_max_orders = 10            # most orders per fill transaction
```

What one tick does when the leg is on:

1. Fetch the corridor's resting trader limit orders from the indexer, both
   directions.
2. Re-verify each order locally: the EIP-712 digest is recomputed from the
   served fields and the signature must recover to the claimed maker, so the
   indexer is never trusted with fund-moving inputs. Own orders and orders
   near expiry are skipped.
3. Price each order against your bid or ask, including the protocol's taker
   fee — read once from the chain at startup (the fee controller caps it at
   5 bps). If the fee can't be read, the leg stays off for the run rather
   than guessing.
4. Fill the profitable batch (most profitable first, capped by
   `limit_taker_max_orders` and your live token balance) with one on-chain
   transaction per direction. A just-filled order is on cooldown for a few
   minutes so a pending transaction can't double-fill it.

Costs and flows to know:

- **Taking costs gas** — one transaction per batch, plus a one-time ERC20
  approval of each spent token to the reactor, sent automatically before the
  first fill. This is a direct reactor allowance, separate from the Permit2
  approvals that back your quotes.
- **You pay the taker fee** when filling (on top of the trader's price); the
  profitability check already accounts for it. `limit_taker_min_profit_debt`
  adds a per-order floor, valued in atomic debt units, so dust fills don't
  burn gas for nothing.
- **Fills spend quoting inventory.** The taker leg spends from the same
  wallet your ladders quote; a fill shrinks the next ladder like any other
  balance change, and the received tokens land as inventory.
- `--dry-run` logs the batches the leg would fill without sending anything.

### Inventory-Lean Quoting

Scope: the public ladder and, when it's on, the limit-order taker leg. RFQ
quotes off your configured spreads and liquidity — the lean does not reach
them yet.

A fixed symmetric spread has a failure mode: one side keeps filling until the
wallet is 100% soft asset (or 100% stable), and the book goes one-sided until
someone manually rebalances. The lean fixes that by pricing off the wallet's
own inventory — and only the inventory, never price momentum or recent flow.

The inventory share `x` is the soft asset's value share of the wallet
(`0` = all stable, `1` = all soft), valued at fair. The quote rule:

- **Balanced (`x` 0.40–0.60):** quote fair ± `lean_base_bps`, both sides.
- **Soft-heavy (`x` 0.60–0.85):** the ask tightens linearly toward the floor
  (unload faster) while the bid widens by up to `lean_wide_bps` (accumulate
  slower). Stable-heavy mirrors it.
- **Critical (`x` > 0.85 or < 0.15):** the unloading side quotes at the floor;
  the accumulating side stops quoting. Already-posted orders age out through
  their TTL — there is no on-chain cancel.

Three hard rules hold regardless of the lean:

1. **No quote ever crosses fair.** Every offset is clamped to
   `lean_floor_bps`, so every fill is at fair or better by construction.
2. **The lean can't be whipsawed.** `x` is recomputed on observed fills and at
   most once per 60s otherwise, and the smoothed offsets move at most 0.5 bps
   per update.
3. **A fair jump > 25 bps in one tick pulls both quotes** for that tick;
   quoting resumes on the next one. (Feed staleness already pulls quoting —
   see `staleness_secs`.)

`lean_floor_bps` is the tightest honest spread: the p95 of your feed's error
vs live Pyth (fair = Pyth XAUt/USD ÷ USDT/USD for the gold corridor).
**Measure it — don't assume it.** Stitch refuses a lean config without it. If
your feed is a cached endpoint (e.g. the 60s `/price`), the honest floor is
around 3 bps — likely wider than a sub-1bp fixed spread you may be quoting
today, which just means that spread was tighter than the feed could support.

Roll out in two steps:

```toml
[[pools]]
# Step 1 — shadow: compute and log the lean quotes next to the live ones each
# tick ("lean shadow" log lines). No behavior change. Run it a couple of days
# and check every lean quote is on the correct side of fair and the x
# trajectory is sane.
lean_shadow = true
lean_floor_bps = 3.0   # REQUIRED: measured p95 feed error vs live Pyth, bps

# Step 2 — live: quote the book off the lean prices. Flip back to false and
# restart to revert instantly.
lean_enabled = false

# Tunables (defaults shown):
# lean_base_bps = 1.0  # balanced-zone half-spread
# lean_wide_bps = 3.0  # extra widening at the heavy inventory edge
```

With the lean live, the taker leg prices off the same lean bid/ask, and a
pulled side takes nothing. The configured `buy_offset_*` / `sell_offset_*`
spreads still gate which sides run and are what shadow mode logs as the live
comparison, but live lean pricing replaces them.

Note the lean reaches the public ladder and the limit-order taker leg, **not**
Swap quoting (RFQ). Swap quoting has its own inventory mechanism, the quote
curve below.

### The inventory curve (Swap quoting)

A module that leans Swap quotes on the bot's own share of the corridor
currency (cNGN first): empty of it, the bot sells dollars at the reference mid;
full of it, it pays the reference buy. Every quote is priced at the average
lean across the stretch of holdings that trade moves through, so a round trip
always costs the taker the spread and never pays them. It is the one module
that also runs on a bot that trades from its own wallet; on a vault it reads
the vault's free balances and replaces inventory balancing. Off unless you turn
it on. Configuration, rules and the panel are in [modules.md](modules.md#inventory-curve);
the design and its decision log in [`cngn-quote-curve-spec.md`](cngn-quote-curve-spec.md).

### MPC Wallet Signers

By default Stitch signs with the local private key (the hotwallet). An optional
`[signer]` section swaps that for an MPC wallet. Whichever signer is configured
handles every signature the bot makes: the EIP-712 limit orders and the on-chain
fill/approve transactions. You pick one backend for the whole bot.

Six options:

- **Local hotwallet** (default): the bot signs with `STITCH_PRIVATE_KEY` /
  `STITCH_PRIVATE_KEY_FILE`. Omit `[signer]` entirely, or set
  `provider = "local"`.
- **Turnkey**: a TEE-backed MPC wallet. Use it when you want MPC custody with no
  extra infra. It's a single synchronous API call per signature, made from
  inside the bot binary, so there's no sidecar to run. Each operator uses their
  own Turnkey org and API key.
- **MPCVault**: an MPC wallet that runs through a separate `client-signer`
  sidecar. Use it when your custody is already on MPCVault. It can't be run as
  one shared service for many operators: MPCVault binds one client-signer per
  vault and each operator needs their own vault and funds, so it's one sidecar
  per operator.
- **Fireblocks**: MPC custody with no sidecar, since the API Co-Signer is part
  of the operator's own Fireblocks workspace. Signs EIP-712 **typed messages**,
  which needs a Typed Message policy rule the operator writes themselves (not the
  Raw Signing entitlement Fireblocks has to enable for you) and the Signing
  Guard, a co-signer callback handler that checks what gets signed. That covers
  RFQ quoting and the ladder. The on-chain legs need `raw_signing = true`, so on
  a default setup they don't run here: give that bot a hot wallet rather than
  going after the entitlement. Signing is create-then-poll rather than one call,
  so measure the latency before relying on it to quote.
- **Google Cloud KMS**: the key lives in Cloud KMS, normally at the HSM
  protection level, and every signature is one `asymmetricSign` call from inside
  the bot. It signs raw digests, so the on-chain legs work too. Run yourself on
  GCP, it needs no secret at all: the bot takes tokens from the metadata server.
  Bots the panel creates use a service-account JSON key.
- **AWS KMS**: the same idea on AWS. The key lives in AWS KMS's HSMs, and every
  signature is one `Sign` call through the AWS SDK. Run yourself on AWS, an IAM
  role is all it needs. Bots the panel creates use an IAM access key.

Secrets always come from the environment, never the config file (same rule as the
existing key). Each secret has a `_FILE` variant (a path) that takes precedence
over the raw value, exactly like `STITCH_PRIVATE_KEY_FILE` vs
`STITCH_PRIVATE_KEY`.

The operator wallet or vault still needs a little native gas for Permit2
approvals (`stitch approve`) regardless of the signer.

**Desktop / panel.** If you use `stitch-desktop` or the server panel, you don't
need to edit any of this by hand. Add corridor and Settings both have a **Signer**
dropdown (hot wallet / Turnkey / MPCVault / Fireblocks / Google Cloud KMS / AWS KMS) that collects the fields below, writes
the `[signer]` section, stores each secret in an owner-only file, and points
`stitch.env` at it. Changing the signer in Settings rewrites all three and
restarts a running bot. The rest of this section is the reference for CLI and
server operators editing `stitch.toml` directly. MPCVault still needs its sidecar
running (below) either way.

Local hotwallet (same as omitting the section):

```toml
[signer]
provider = "local"
```

Env vars: `STITCH_PRIVATE_KEY` / `STITCH_PRIVATE_KEY_FILE` (unchanged).

Turnkey:

```toml
[signer]
provider = "turnkey"
organization_id  = "<turnkey org id>"
sign_with        = "0x<wallet account address or private key id>"
operator_address = "0x<the EVM address sign_with resolves to>"
api_base_url     = "https://api.turnkey.com"   # optional, this is the default
max_concurrent_signs = 8                        # optional
```

Env vars: `TURNKEY_API_PUBLIC_KEY` (not secret, plain env), and
`TURNKEY_API_PRIVATE_KEY` / `TURNKEY_API_PRIVATE_KEY_FILE` (secret).

For the full walkthrough (org, wallet account, API key, and the signing policy),
see [Turnkey signer setup](signer-turnkey.md).

MPCVault:

```toml
[signer]
provider = "mpcvault"
api_base_url         = "https://api.mpcvault.com"   # optional, default
vault_uuid           = "<mpcvault vault uuid>"
client_signer_pubkey = "ssh-ed25519 AAAA... "       # the sidecar's public key
operator_address     = "0x<the vault wallet EVM address>"
callback_listen_addr = "0.0.0.0:8088"   # optional, default; where the bot serves the approval callback
poll_timeout_secs    = 30                # optional
max_concurrent_signs = 4                 # optional
```

Env var: `MPCVAULT_API_TOKEN` / `MPCVAULT_API_TOKEN_FILE` (secret).

For the full walkthrough (MPCVault vault, API token, Client Signer, the sidecar,
and validation), see [MPCVault signer setup](signer-mpcvault.md).

Fireblocks:

```toml
[signer]
provider         = "fireblocks"
vault_account_id = "<id>"                       # a vault account holding only the bot's inventory
operator_address = "0x<the EVM address that vault account resolves to>"
asset_id         = "ETH"                        # optional, default; picks the key format, not a network
api_base_url     = "https://api.fireblocks.io"  # optional, default
raw_signing      = false                        # optional, default
poll_interval_ms = 50                           # optional; signing is create-then-poll, so this is latency
poll_timeout_secs    = 30                       # optional
max_concurrent_signs = 4                        # optional
```

Env vars: `FIREBLOCKS_API_KEY` (an identifier, plain env), and
`FIREBLOCKS_API_PRIVATE_KEY` / `FIREBLOCKS_API_PRIVATE_KEY_FILE` (the RSA PEM,
secret).

On EVM chains one Fireblocks vault account has the same address on every
network, so one vault account covers every corridor.

With `raw_signing = false` (the default) the bot signs typed messages only. That
covers RFQ quoting *and* the ladder, since both only sign Permit2 orders, but not
the EIP-1559 transaction hash, so `limit_taker` and closer pools are rejected at
config time with a message saying so. Run those on a hot-wallet bot. The one
on-chain need left is the Permit2 approval, and that no longer needs raw signing:
the panel has Fireblocks send it as a contract call, which takes a Contract Call
policy rule and no entitlement.

The Typed Message rule has to auto-approve for the bot to quote, and an
auto-approving rule signs whatever typed message this key asks for. So before
this bot quotes real inventory it also needs the Signing Guard: a co-signer
callback handler that approves only the messages Stitch signs. And since a
Signer API user can start transfers like any console user, no Transfer rule may
let this one start a transfer: put a rule that blocks it at the top of the
Transfer policy. Have the workspace Owner pin the API user to the bot host's
fixed IP address with Fireblocks' per-user IP allowlist, since with an empty
list the key works from anywhere. And give the bot a vault account that holds
only its trading inventory, so nothing else sits within reach of its key.

For custodied inventory we also recommend a capped Permit2 allowance, since the
allowance is the most any order can pull. The panel's **Approve** only sends
unlimited ones and `stitch approve --exact` needs raw signing, so a capped
approval goes out as a contract call you send yourself, with fixed liquidity
instead of `"max"`. [Permit2 approvals without raw
signing](signer-fireblocks.md#permit2-approvals-without-raw-signing) has the
details. Once the bot is quoting, run the [revocation
drill](signer-fireblocks.md#revocation-drill) once, so you know you can stop it
from the Fireblocks side.

For the full walkthrough (API user and co-signer, the vault account, the Signing
Guard, the Typed Message and Transfer policy rules, and the panel's Verify
step), see [Fireblocks signer setup](signer-fireblocks.md).

Google Cloud KMS:

```toml
[signer]
provider         = "gcpkms"
key_version      = "projects/<project>/locations/<location>/keyRings/<ring>/cryptoKeys/<key>/cryptoKeyVersions/<n>"
operator_address = "0x<the EVM address the key version controls>"
api_base_url     = "https://cloudkms.googleapis.com"   # optional, default; or https://<location>-cloudkms.googleapis.com
max_concurrent_signs = 8                                # optional
```

Credentials, first hit wins: `GCP_KMS_CREDENTIALS_FILE` or `GCP_KMS_CREDENTIALS`
(a service-account JSON key, secret), `GOOGLE_APPLICATION_CREDENTIALS`, gcloud's
application-default file, then the GCP metadata server. The identity needs
`roles/cloudkms.signerVerifier` on the key. The bot checks the key's public key
against `operator_address` at startup and won't start on a mismatch.

For the full walkthrough (creating the HSM key, the service account and its IAM
grant, the panel's Verify step, quota, and key rotation), see [Google Cloud KMS
signer setup](signer-gcpkms.md).

AWS KMS:

```toml
[signer]
provider         = "awskms"
key_id           = "arn:aws:kms:<region>:<account>:key/<key id>"
operator_address = "0x<the EVM address the key controls>"
region           = "<region>"                             # optional; only when key_id isn't an ARN
api_base_url     = "https://kms-fips.<region>.amazonaws.com"  # optional FIPS or VPC endpoint
max_concurrent_signs = 8                                  # optional
```

Credentials, first hit wins: `AWS_KMS_CREDENTIALS_FILE` or `AWS_KMS_CREDENTIALS`
(an AWS credentials file, read from `[default]`, secret), then the SDK's default
chain (env keys, profiles, web identity, the ECS task role, the EC2 instance role).
The identity needs `kms:Sign` and `kms:GetPublicKey` on the key. The bot checks the
key's public key against `operator_address` at startup and won't start on a
mismatch.

For the full walkthrough (creating the key, the IAM policy, the panel's Verify
step, quota, and key rotation), see [AWS KMS signer setup](signer-awskms.md).

MPCVault is a two-process setup: the bot plus the sidecar on the same host. The
bot runs an HTTP "callback approval" server at `callback_listen_addr`; the
MPCVault `client-signer` Docker container calls that callback to approve each
signing request.

#### MPCVault sidecar

1. Generate an ed25519 key for the sidecar:

   ```bash
   ssh-keygen -t ed25519 -C "mpcvault-client-signer" -f ./client-signer-key -N ""
   ```

   No passphrase. The public key (`client-signer-key.pub`) goes in
   `client_signer_pubkey` in `stitch.toml`. Register it in the MPCVault console
   under the vault's Team & policies, then approve the resulting "Key grant
   access" request in the MPCVault app.

2. Write the sidecar `config.yml`:

   ```yaml
   http-health:
     listening-addr: 0.0.0.0:8080
   vault-uuid: "<vault uuid>"
   ssh:
     private-key: |
       -----BEGIN OPENSSH PRIVATE KEY-----
       ...contents of client-signer-key...
       -----END OPENSSH PRIVATE KEY-----
     password: ""
   callback-url: "http://<bot host or container>:8088/callback"   # must reach the bot's callback_listen_addr
   ```

3. Run the sidecar next to the bot:

   ```bash
   docker run -d --name mpcvault-signer --restart unless-stopped \
     -p 8080:8080 -v "$(pwd)/config.yml:/config.yml:ro" \
     ghcr.io/mpcvault/client-signer:latest --config-path=/config.yml
   ```

4. Make sure the bot's `callback_listen_addr` is reachable from the sidecar
   container. If both are containers, share a network or use host networking; the
   `callback-url` must resolve to the bot.

The bot's callback fails closed: it approves (HTTP 200) only when the request's
signed raw-message `content` is a digest the bot currently has in flight, and
rejects (403) otherwise. It correlates on that signed field specifically, not a
substring of the body, so a request the bot didn't create can't be signed. The
callback accepts both the protobuf `SigningRequest` (`application/octet-stream`)
the client-signer POSTs and JSON. The exact protobuf field numbers should still
be confirmed against a running sidecar; see [MPCVault signer setup](signer-mpcvault.md) for the
security model and known limitations.

#### Deployment notes

Local and Turnkey signers run in the same process as the bot, so any install
path works (desktop, panel, Docker, systemd). MPCVault needs the client-signer
sidecar co-located with the bot, so use Docker Compose, systemd, or another
host setup that can run both containers/processes side by side.

## Troubleshooting

### First Checks

Check the binary:

```bash
stitch --version
stitch --help
```

Run without posting live orders:

```bash
STITCH_PRIVATE_KEY_FILE=~/Stitch/stitch.key \
  stitch --config ~/Stitch/stitch.toml --dry-run
```

Increase log detail:

```bash
RUST_LOG=info,stitch=debug,stitch_bot=debug \
  STITCH_PRIVATE_KEY_FILE=~/Stitch/stitch.key \
  stitch --config ~/Stitch/stitch.toml --dry-run
```

If running under systemd:

```bash
journalctl -u stitch -f
systemctl status stitch
```

### Approve Times Out ("not mined within timeout")

```
Error: approving 0x55d3…7955 to Permit2
Caused by:
    tx 0x098f… (nonce 6) not mined within timeout
```

The transaction was accepted by the node — it is sitting in the mempool, not
rejected. On BNB Chain the base fee is zero, so the tip is the entire bid, and
the node's suggested tip is the chain floor (0.05 gwei) while the median
transaction pays 0.1. A floor-priced transaction only lands when a validator
that accepts the floor builds the block, which can take minutes.

Stitch now re-sends the same nonce at a 25% higher fee every 12 seconds until
the receipt arrives or the fee reaches its [gas ceiling](#gas-ceilings), so
this should clear itself. If you still see it:

- Re-run `stitch approve`. It reads the allowance first and skips tokens that
  are already approved, so re-running is free and tells you whether the earlier
  transaction landed after all.
- Check the pending transaction on the explorer. If it is still there, replace
  that nonce from your wallet with a higher gas price.
- Point `rpc_url` at your own node or a paid provider. The free public endpoints
  are fine for reads but give you no priority. Public endpoints work well as
  `rpc_fallback_urls`, see [Fallback RPCs](#fallback-rpcs).

### Approve Fails With "in-flight transaction limit reached"

```
Error: approving 0x55d3…7955 to Permit2
Caused by:
    rpc eth_sendRawTransaction error: {"code":-32000,"message":"in-flight transaction limit reached for delegated accounts"}
```

Your wallet has been upgraded to a smart account — MetaMask (and most wallets)
now offer this, and it writes an EIP-7702 delegation onto the EOA. Two things
break at once:

- Nodes let a delegated account keep only **one** transaction in the pool. If an
  earlier transaction is still pending, the next send is refused outright.
- Textile does not accept delegated wallets as makers. Permit2 verifies their
  signatures through EIP-1271, which the order book does not support yet, so
  orders from that wallet get rejected at submit.

Check it yourself:

```bash
cast code <your-address> --rpc-url <rpc>   # 0xef0100… means delegated
```

To fix it:

1. Clear the pending transaction first. Look up your address on the explorer,
   find the pending nonce, and re-send that **same nonce** from your wallet with
   a higher gas price (MetaMask: "speed up", or a 0-value self-transfer with the
   nonce set by hand under Advanced → custom nonce). A same-nonce replacement is
   the one send a delegated account is always allowed.
2. Revoke the delegation: MetaMask → Settings → switch the account back to a
   standard account. Or move to a fresh EOA that was never upgraded, and fund it.
3. Re-run `stitch approve`.

`stitch approve` and a live start both check this up front now and refuse to run
on a wallet with code.

### No Orders Are Posting

Check these in order:

1. The side is enabled. A side needs a spread plus a size.
2. The wallet has the token it spends.
3. The wallet has granted Permit2 approval for that token (`stitch approve`).
4. `permit2`, `reactor`, `indexer_url`, and `chain_id` match the target chain.
5. The feed is fresh and reachable.
6. The spread is not so wide that your orders are outside the expected fill
   range.
7. `refresh_threshold_bps` has not prevented an unchanged quote from being
   reposted (0 — the default — re-posts every tick; see
   [TWAP Quoting](#twap-quoting-smoothed-center)).

For the buy side, the wallet spends the pool's `debt` token. For the sell side,
the wallet spends the pool's `collateral` token.

### The Taker Leg Is Not Filling

The limit-order taker only acts when everything lines up; silence usually
means one of these:

1. `limit_taker_enabled = true` is missing on the pool, or the side that
   would price the fill has no spread configured (the taker prices with your
   bid/ask; no spread on a side means that direction is never taken).
2. Startup logged `could not read the reactor fee; taker leg disabled for
   this run` — the fee read failed, so the leg is off until a restart with a
   working RPC.
3. No resting order actually clears your spread after the taker fee, or
   `limit_taker_min_profit_debt` filters what does.
4. The wallet's balance of the spent token can't cover the order plus fee.
5. The order was just filled or attempted — it's on the resubmit cooldown.

`--dry-run` logs `would fill resting limit orders` with the batch it planned,
which pins down whether the problem is discovery, pricing, or funding.

### Update Does Not Work

`stitch --update` only works for binaries installed through the release
installer. A binary built with `cargo build` does not have an install receipt,
so it cannot self-update.

Use the release installer or download the latest binary from GitHub Releases.

### Build From Source

Source builds are useful for local verification:

```bash
cargo build --release
cargo test
```

The compiled binary is at:

```bash
target/release/stitch
```

Source-built binaries can run normally, but they do not support installer-based
self-updates.

### Corridor Catalog

The panel / desktop app and `stitch init` ship pre-filled configs for every
supported corridor:

- **cNGN / USDT on BNB Smart Chain** — the NGN stablecoin against USDT on BSC (chain 56).
- **XAUt / USDT on Ethereum** — Tether Gold against USDT on Ethereum (chain 1).
- **wARS / USDT on Celo** — the ARS stablecoin against USDT on Celo (chain 42220).
- **wBRL / USDT on Celo** — the BRL stablecoin against USDT on Celo (chain 42220).

Each config is embedded in the binary and written verbatim when you pick a
corridor during setup. The wallet key is never stored in the TOML. The RPC URL in
each template is a free public endpoint; swap it for your own if you have one.

If you are running a different corridor, copy `stitch.example.toml` and edit it
directly. The setup app and `stitch init` are convenience wrappers for the
supported corridors; any valid `stitch.toml` works with the bot.

### Swap quoting (RFQ)

`book_enabled` defaults to **off**. Swap does not read the public book, so
resting a ladder nobody can see just parks inventory behind live orders. Running
one is now an explicit `book_enabled = true` in the config — including for a
pre-existing bot that upgrades without the key set, which loses its ladder on
the first restart after the upgrade.

New bots are RFQ-only: `book_enabled = false`, Settings shows the RFQ card,
and Create/Start refuse to go live until you Connect. Connect registers the
funding wallet and writes `rfq-api.key`. It does **not** invent a corridor
slug. If Textile has not assigned one on this chain yet, `[rfq]` stays off
and the book stays off. After they enable you, press Reconnect.

Without the panel, `stitch connect --config <path>` does the same thing from
the terminal — same signature, same credential, same config edit. Moving an
existing ladder bot over is covered in
[Migrating from the public ladder to Swap (RFQ)](migrate-book-to-rfq.md).

Do not leave `book_enabled = true` on a bot that quotes Swap. The public
ladder is hidden from takers; those resting orders still consume inventory
and RFQ subtracts them before quoting, so Swap gets thinner books and more
`no_quote`. Limit fills do not need the public ladder — they need
`limit_taker_enabled`.

If you do need the ladder back — debugging, or a corridor you are running
off-venue — Settings has a collapsed **Legacy** card at the bottom of the bot
page with the `book_enabled` switch. It is closed by default and reads the
config, so a migrated or freshly created bot opens with it off. Saving restarts
the bot. The panel refuses the switch when no side has both a spread and a size
(`buy_total_liquidity_debt` + `buy_min_slice_debt`, or `buy_order_size_debt` —
same for the sell side): the ladder would rest nothing, and you would restart
into a bot quoting neither book nor RFQ. Sizing lives on the Raw config tab.

### Quoting only some takers

`[rfq].allowed_takers` limits the bot to the wallets you list. Leave the key
out to quote every taker, which is the default.

```toml
[rfq]
allowed_takers = [
  "0x1111111111111111111111111111111111111111",
  "0x2222222222222222222222222222222222222222",
]
```

The bot sends the list to the venue when it connects. The venue then only asks
this bot to quote those takers, keeps its book out of public prices (the
indicative quote, tickers and the `/v2/rfq/levels` ladder, none of which have a
taker), and doesn't credit it maker points, since nobody else can trade against
it. The bot also checks every request itself and answers anyone else with
`taker_not_allowed`, so the venue can't route around the list. The venue
doesn't count that answer as a missed quote. A manual sale goes through
whatever the list says: its buyer is the dealer you picked for that sale.

The check runs before the feed, so an unlisted taker gets `taker_not_allowed`
even when the feed is stale. Addresses are case-insensitive and duplicates are
dropped. An empty list, a malformed address or the zero address won't load,
and neither will `allowed_takers` with `book_enabled = true`: the public ladder
rests Permit2 orders any wallet can fill, so it can't honour the list. The bot
logs `RFQ restricted to N takers` or `RFQ open to every taker` at startup.
`[rfq]` ignores unknown keys, so check that line after editing: a misspelled
key quotes everyone.

The panel has no field for it. Settings saves keep the key as written, and the
change log records it as `rfq.allowed_takers`.

### Desk feeds

An OTC desk can set its own bid and ask on a desk feed
(`/price?otc=<key>&pair=cngn-usdt`) and trade with your wallet through a
virtual account the API keeps for it on that feed. `[[rfq.desk_feeds]]` lets
one bot quote the desk at the desk's price and everyone else at the pool
price, from one wallet. Without it you'd run a second bot with
`allowed_takers` and a `feed_sides` pool, on a wallet nobody else can use.

```toml
[[rfq.desk_feeds]]
feed_url = "https://api.textilecredit.com/price?otc=<key>&pair=cngn-usdt"
takers = ["0x1111111111111111111111111111111111111111"]
# max_deviation_bps = 200                      # desk midpoint vs the pool's feed price
# max_order_debt = "100000000000000000000000"  # per-trade ceiling, debt atomic units
```

Every answer from a shared desk feed, 200 or 503, carries a `desk` object:
its status (`live`, `stale`, `unset` or `disabled`), chain, collateral and debt
tokens, the desk's wallets, what its account holds on each side and its
per-trade cap `maxOrderDebt`. Stitch polls the feed every second with the
other feeds.

A request is the desk's when its taker is in your `takers` and in the feed's
`desk.takers`, on the pool whose collateral and debt token addresses and
chain match the feed's `desk`. Everything else is quoted as before: other
takers, and the desk's wallets on any other pool.

**Price.** The bot builds the public quote as it always does. When the desk is
`live`, its print has a bid and ask and is fresh (the same window a pool on
that URL gets: 240 s for cNGN), and the middle of the desk's bid and ask is
within `max_deviation_bps` (default 200) of the pool's own feed price, it also
builds a flat quote at the desk's bid or ask: no curve, profit unwind,
off-hours widening or modules. It sends whichever gives the taker more for
what it pays. A tie goes to the public quote. The reply is never worse for the
taker than the public one, so it can't sit past the levels the venue routed
on. The desk print goes through the jump guard like any feed print, and the
signed order still has to pass the price band against the pool's feed.

**Caps.** Every quote to a desk wallet counts against the desk's account,
whichever price it went out at, because every fill between your wallet and
that wallet lands on the account. On a bid the bot pays debt: the payout plus
what's already in flight on bids must fit `account.debt`. On an ask it pays
collateral, and the same goes for `account.collateral`. In flight means a signed
quote until a reading taken 120 s after its deadline (it may have filled right
at the deadline without the bot seeing it, as a recall fill does), or, once the
bot sees it fill, until a reading taken 120 s after that (the account shows a
fill up to a minute late). That's judged
on the reading, not the clock, so while the feed is down a fill keeps counting
on top of the last account it read. The debt leg (what the bot pays on a
bid, what it receives on an ask) must also be at most `maxOrderDebt` and, when
you set it, `max_order_debt`. A request over the room is sized down to what
fits, the way inventory sizes a quote down, so the venue can fill the rest
from other makers. Both the public and the desk-priced quote are sized first,
then the one better for the taker goes out, so the desk keeps its own price
on the part that fits. Only a side with no room left is refused, with
`taker_limit`, which the venue doesn't count against the bot. Every sized or
refused desk quote logs one `info` line with the room and what was asked.

The in-flight list is saved to `rfq-desk-claims.json` next to `stitch.toml`
before each desk quote goes out, so a restart doesn't forget a quote the desk
can still fill. Claims are kept per desk (endpoint and `otc` key), so editing
another parameter of the feed URL between restarts doesn't drop them. If the save fails the quote is withheld (`busy`). If a later update to the file
fails (a fill, a release), desk quotes stop with `busy` until a save goes
through; the bot retries every tick. If the file
can't be read the RFQ responder won't start, as with `rfq-reservations.json`,
and desk feeds don't run at all without a config directory to keep it in.

**After signing.** A desk-priced quote is checked again the way a
`feed_sides` quote is: the desk print must still be fresh and the side the bot
quoted must not have moved against it. Everything that allowed the desk price
must still hold on the current prints too: the desk `live`, its print sided,
and its midpoint within `max_deviation_bps` of the pool's price as it is now.
Every desk quote, desk-priced or not, has to fit the caps on the latest
reading.

The feed's `otc` key is a capability, so the change log records the URL with
the key fingerprinted (`otc=REDACTED#…`), like an API key in a pool feed, and
every log line that names a feed URL does the same. A failed fetch's error leaves the URL out.

**Feed problems.** If the feed can't be reached, answers an error that isn't
the feed's own (a 502 from a proxy, say), sends something unreadable, or
answers 200 without a `desk` (or with one that doesn't parse), the bot keeps the last good `desk` for 300 s: caps from it, public price. After
that the desk's wallets get `busy` on every pool until the feed is back (the
bot can't tell which pair the desk trades without a reading). A wallet with no
reading yet (right after start) gets `busy` too. Only a 404, meaning
the feed was removed, turns those wallets into ordinary customers, with one
warning in the log. A 200 that merely lost its `desk` doesn't: every fill with
a desk wallet still lands on the desk's account.

The config won't load with `book_enabled = true` (resting ladder orders can't
tell a desk wallet from anyone else), a wallet listed under two desk feeds, two
entries for the same desk (the same `otc` key on the same endpoint, however the
URL is spelled: the bot keeps one in-flight count per desk), an empty or
malformed `takers`, a `feed_url` without
`pair=` or on remote `http://`, a `max_order_debt` that isn't a positive
decimal, or a `max_deviation_bps` over 10000. With `allowed_takers` set, every
desk wallet has to be on it. Unlike the rest of `[rfq]`, a misspelled key in a
desk feed refuses to load, since it would otherwise drop a cap. As with
`feed_sides`, keep `[feed].staleness_secs` at 240 or more.

At startup the bot logs one `desk feed` line per feed with its pair and how
many wallets it lists. The panel has no field for desk feeds: settings saves
keep the block as written, and the change log records it as
`rfq.desk_feeds`.

### Production cutover (ops)

Web Swap is RFQ. Corridor mode stays `RFQ_BETA` until Limit is deleted —
`RFQ` calls `ladderRetired()` and kills the v1 book Limit still uses. The
venue flip does **not** change stitch-bot config.

Before flipping the UI live:

1. Every pair in the public picker has an `RfqCorridor` at `RFQ_BETA`, not
   `BOOK`.
2. At least one `ACTIVE` maker is enabled and online on `/v2/maker/stream`
   per corridor.
3. Spot-check quote → execute → fill on the live corridors.
4. Watch `no_quote` rate and `/v2` latency.

Same release window, every production stitch bot on a public pair:

1. Connect (or Reconnect) so `[rfq].enabled = true` and
   `book_enabled = false`.
2. Leave `limit_taker_enabled` on if that operator should still fill Limit.
3. Confirm the maker is `ACTIVE`, corridor-enabled, and online on
   `/v2/maker/stream`.

Admin `/s/admin/rfq` mode flips do not do this. They do not write stitch
toml.

**Inventory when both channels are on.** Keep `book_enabled = true` beside a
live `[rfq]` and the corridor runs both. Neither one shrinks the other: the
ladder is sized off `min(balance, allowance)` as if no firm quote existed, and a
firm quote is priced off the same balance as if the book were empty. Only RFQ's
own in-flight quotes are netted off, so a `"max"` side really does quote your
whole wallet twice.

That is deliberate. Reserving half the wallet for each channel halves the depth
of both, and a taker who hits a corridor where the split guessed wrong sees a
size nobody can fill. The cost is over-commitment: if a limit order fills at the
same moment a firm quote does, and together they need more than the wallet holds,
whichever lands second reverts on the Permit2 pull. The taker broadcasts that
transaction, so the taker eats the failed swap and its gas — your side is a
signature that never executed, and you pay nothing. Cheap for you, not for them:
a maker whose quotes revert is one takers route around.

If you would rather cap the exposure than the depth, give the pool exact sizes
instead of `"max"` — configured amounts are honoured per channel, so
`buy_total_liquidity_debt` at half your balance leaves the other half to RFQ.

### Several bots on one wallet

You can point as many bots at the venue as you like from one funding wallet: one
per chain, several splitting a chain's corridors, or several on the same
corridor. The venue identifies a session by the *bot*, not the wallet, so they
do not evict each other.

Each bot needs its own config directory, which is what the panel already gives
them. On first connect a bot writes `rfq-instance-id` beside its `stitch.toml`
and reuses it forever after — that stable id is what lets a restart reclaim its
own venue session immediately instead of waiting out the heartbeat timeout.
Name them yourself if you would rather read `bsc-cngn` than a random id in the
venue's logs:

```toml
[rfq]
instance_id = "bsc-cngn"
```

**Never share a config directory between two running bots.** They would share
the instance id, the venue would treat the second connect as the first one
restarting, and the two would take the session off each other about once a
second — each looking healthy from its own side while the corridor goes dark.
The bot says so directly after a few cycles:

```
ERROR another process keeps taking this RFQ session over — check for a second
Stitch running the same maker id and funding wallet on this chain
```

The venue picks one bot per RFQ, so two bots on one corridor are a live/standby
pair rather than two counterparties: the freshest book wins, and if it goes dark
the sibling answers the next request.

**What splitting costs.** Bots sharing a wallet share its balance, its Permit2
allowance and its nonce bitmap, and each nets only *its own* in-flight quotes.
So together they can publish more indicative depth than the wallet backs; the
venue rejects the surplus when the quote is admitted rather than filling it, and
you will see the odd extra spent-nonce rotation. Nothing overspends — the venue
checks funding and reserves nonces per wallet under one lock — but the quality
of your quoting is better with fewer bots.

If your only reason to split is quoting two pairs on one chain, put both in one
bot as two `[[pools]]` blocks instead: one nonce ledger, one reservation ledger,
none of the above. Separate processes earn their keep when you want independent
risk limits, separate restarts, separate feeds, or a staged rollout of a new
pair.

In the Stitch panel, open the bot → Settings → Corridors → **Add corridor…**.
The picker only offers live catalog pairs on this bot's chain. It copies that
corridor's `[[pools]]` block and stamps `feed_url` on it so the new pair does
not inherit the bot-level `[feed]` (which still prices the first corridor).
A running bot restarts. Add pulls the current stitch image and refuses if this
bot is still on an older digest (use **Update**) — a restart keeps the old
binary, which still reserves RFQ per corridor and can double-sign a shared
token. Approve Permit2 on the new tokens, and enroll the maker key on that
corridor or RFQ will ignore it.

By hand, leave `[rfq]`, `chain_id`, `rpc_url`, and `reactor` alone and append
a second block. This is a Celo cNGN bot picking up wBRL:

```toml
[[pools]]
collateral = "0xD76f5Faf6888e24D9F04Bf92a0c8B921FE4390e0"  # wBRL, 18dp
collateral_decimals = 18
debt = "0x48065fbBE25f71C9282ddf5e1cD6D6A887483D5e"        # USDT on Celo, 6dp
debt_decimals = 6
feed_url = "https://api.textilecredit.com/price?chainId=42220&pair=wbrl-usdt"

buy_offset_bps = 1
buy_total_liquidity_debt = "max"
buy_min_slice_debt = "10000000"
buy_max_orders = 40
sell_offset_bps = 1
sell_total_liquidity_collateral = "max"
sell_min_slice_debt = "10000000"
sell_max_orders = 40
ttl_secs = 120
refresh_threshold_bps = 10
```

The Raw config tab enforces the same image check as **Add corridor…**: a save
that grows the pool list is refused unless the panel can prove this bot's
container is on the current stitch image. That is the same restart-keeps-the-old
-binary problem, so the by-hand path does not get to skip it.

Check `[feed].staleness_secs` before you add a pair whose feed is sampled rather
than fetched live. That window is bot-wide — the ladder tick applies it to every
pool, and the RFQ window is the tighter of it and the pool's own
`rfq_staleness_secs`. A bot on 30 seconds cannot host cNGN, which publishes
every four minutes: the pair would sit dark between marks. **Add corridor…**
refuses that combination rather than writing a pool that never quotes.

Do not start a second process on the same wallet for this. The venue can host
two maker sessions; the chain cannot host two broadcasters on one nonce.

### Safe Restart Checklist

Before restarting live:

1. Run `stitch --config ~/Stitch/stitch.toml --dry-run`.
2. Confirm the feed price is current.
3. Confirm balances and Permit2 approvals.
4. Confirm order sizes are in atomic units.
5. Restart the process or systemd service.

For systemd:

```bash
sudo systemctl restart stitch
journalctl -u stitch -f
```
