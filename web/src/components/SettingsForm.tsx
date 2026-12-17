import { PerpsFeature } from './PerpsFeature'
import type { PerpsState } from '../usePerps'

import { useEffect, useId, useRef, useState, type ReactNode } from 'react'
import { Link } from 'react-router-dom'
import { ApiError, api } from '../api'
import {
  Banner,
  Button,
  Card,
  ErrorState,
  Field,
  Input,
  Loading,
  Toggle,
} from './ui'
import { andList, shortAddress } from '../format'
import {
  MAX_RPC_FALLBACKS,
  addFallback,
  canAddFallback,
  removeFallback,
  setFallback,
} from '../rpcFallbacks'
import { botPath } from '../botRoutes'
import { useProfile } from '../profile'
import { useFeedMid } from './wizard/useFeedMid'
import {
  absoluteUnit,
  formatRate,
  pairSymbols,
  sideQuote,
  quoteWording,
  sideText,
  switchUnit,
  type Side,
} from '../spreadUnits'
import type {
  Bot,
  Corridor,
  Settings,
  Spread,
  VaultCheck,
  VaultCheckResult,
  VaultCheckStatus,
} from '../types'
import {
  CHECK_MARK,
  checksFromError,
  foldRepeatedDetails,
  isVaultAddress,
  sameAddress,
  savedMessage,
  vaultAddressError,
} from '../vault'

/**
 * The Corridors tab: every pool on this bot, its spreads and price feed, plus
 * a collapsed Experimental card for opt-in knobs (taker leg, TWAP,
 * inventory-lean). Quoting is always on; the venue flow owns the RFQ switch,
 * and the Textile overrides live under Tools. Sizing / tick stay on the Raw
 * config tab.
 *
 * Sends only the fields the operator touched — a partial patch means a concurrent
 * raw edit only loses what this form actually changed.
 */
export default function SettingsForm({
  bot,
  onSaved,
  perps,
}: {
  bot: Bot
  onSaved: (message: string) => void
  perps: PerpsState
}) {
  const [loaded, setLoaded] = useState<Settings | null>(null)
  const [draft, setDraft] = useState<Settings | null>(null)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const hosted = useProfile() === 'hosted'
  // A pool add, remove or switch is in flight in CorridorsCard. It renumbers
  // pools, so a Save that raced it would PATCH this pool index against whatever
  // corridor ends up at it — the removed pool's spreads landing on the pool
  // that survived.
  const [poolsChanging, setPoolsChanging] = useState(false)
  const [pool, setPool] = useState(0)

  // Reload when the bot's first-pool corridor changes (switch replaces stitch.toml)
  // or when the operator picks a different pool to edit.
  const corridorId = bot.config?.corridorId ?? ''
  // SettingsForm is reused across bots. A leftover pool 1+ on a one-pool bot
  // 400s the load and leaves only ErrorState — no control to get back.
  const poolKey = `${bot.name}:${corridorId}`
  const [poolOwner, setPoolOwner] = useState(poolKey)
  if (poolOwner !== poolKey) {
    setPoolOwner(poolKey)
    setPool(0)
  }
  const activePool = poolOwner === poolKey ? pool : 0
  // Which pool the form is on *now*, readable from an in-flight request's
  // continuation. `activePool` is captured per render, so a promise started
  // before a switch can't see it moved.
  const activePoolRef = useRef(activePool)
  activePoolRef.current = activePool
  useEffect(() => {
    let cancelled = false
    setLoaded(null)
    setLoadError(null)
    api
      .settings(bot.name, activePool)
      .then((s) => {
        if (cancelled) return
        setLoaded(s)
        setDraft(s)
      })
      .catch((e) => {
        if (!cancelled) setLoadError(e instanceof ApiError ? e.message : String(e))
      })
    return () => {
      cancelled = true
    }
  }, [bot.name, corridorId, activePool])

  if (loadError) return <ErrorState error={loadError} />
  if (!loaded || !draft) return <Loading what="the settings" />

  const dirty = JSON.stringify(loaded) !== JSON.stringify(draft)
  // Functional update so two sets in one handler (e.g. clearing TWAP window +
  // deviation together) both land — a spread from a stale `draft` would drop the first.
  const set = <K extends keyof Settings>(key: K, value: Settings[K]) =>
    setDraft((prev) => (prev ? { ...prev, [key]: value } : prev))

  async function save() {
    const saving = activePool
    setBusy(true)
    setError(null)
    try {
      const res = await api.saveSettings(
        bot.name,
        changedFields(loaded!, draft!),
      )
      // A save carries a restart, so the pool picker can move before it
      // answers. Writing this response then would put another corridor's
      // settings in the form while the list still highlights the one we left,
      // and the reload for that pool has already been and gone.
      if (saving !== activePoolRef.current) {
        onSaved(res.message)
        return
      }
      setLoaded(res.settings)
      setDraft(res.settings)
      onSaved(res.message)
    } catch (e) {
      setError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  function applyPoolResult(res: { settings: Settings; message: string }) {
    setPool(res.settings.poolIndex)
    setLoaded(res.settings)
    setDraft(res.settings)
    onSaved(res.message)
  }

  return (
    <div className="space-y-4">
      <CorridorsCard
        bot={bot}
        settings={loaded}
        dirty={dirty}
        saving={busy}
        onBusyChange={setPoolsChanging}
        onSelectPool={(index) => {
          if (busy) return
          if (index === activePool) return
          if (
            dirty &&
            !window.confirm('Discard unsaved settings for this corridor?')
          ) {
            return
          }
          setPool(index)
        }}
        onPoolsChanged={applyPoolResult}
      />

      {/* No wallet change here: a bot is named after its wallet, and the
          wizard makes a new bot for a new wallet. Moving a bot between keys
          would leave the name, the venue registration and the approvals
          pointing at the old one. */}
      {/* Only while there is something to do here: not connected, waiting on
          Textile, or the old public-ladder mode to switch off. A seated bot
          says so in the state pill; Reconnect lives under Tools. */}
      {!hosted && loaded.rfqPanelUnlocked &&
        !(loaded.rfqEnabled && loaded.rfqApiKeySet && loaded.rfqMakerId.trim() !== '' && !loaded.bookEnabled) && (
        <RfqCard
          botName={bot.name}
          loaded={loaded}
          pendingPatch={changedFields(loaded, draft)}
          editable={loaded.editable}
          onConnected={(next, message) => {
            setPool(next.poolIndex)
            setLoaded(next)
            setDraft(next)
            onSaved(message)
          }}
        />
      )}

      <Card
        title="Spreads"
        action={
          <span className="text-xs text-faint">
            {loaded.pools.find((p) => p.index === loaded.poolIndex)?.pair ??
              `${shortAddress(loaded.pair.collateral)} / ${shortAddress(loaded.pair.debt)}`}
          </span>
        }
      >
        <div className="space-y-4">
          <SpreadSides botName={bot.name} loaded={loaded} draft={draft} set={set} />
          {loaded.bookEnabled && (
          <div className="grid gap-4 border-t border-line-soft pt-4 sm:grid-cols-2">
            <Field
              label="Order lifetime (seconds)"
              hint="How long each resting order stays live. Must be greater than 30 — shorter orders never show as fillable depth. Volatile pairs often use ~60. Book only — RFQ uses the venue TTL."
            >
              <Input
                type="number"
                min={31}
                step={1}
                value={draft.ttlSecs}
                disabled={!loaded.editable}
                onChange={(e) => {
                  const n = e.target.valueAsNumber
                  if (Number.isFinite(n) && n >= 0) set('ttlSecs', Math.trunc(n))
                }}
              />
            </Field>
            <Field
              label="Refresh threshold (bps)"
              hint="Re-quote a side when its price moves more than this. 0 re-posts every tick (usual with TWAP). A small deadband cuts signing churn on slow feeds."
            >
              <Input
                type="number"
                min={0}
                step={1}
                value={draft.refreshThresholdBps}
                disabled={!loaded.editable}
                onChange={(e) => {
                  const n = e.target.valueAsNumber
                  if (Number.isFinite(n) && n >= 0) {
                    set('refreshThresholdBps', Math.trunc(n))
                  }
                }}
              />
            </Field>
          </div>
          )}
        </div>
      </Card>

      {/* Hosted: RPCs, feed, vault, modules and the experimental switches are
          the host administrators', so only quoting fields are shown. */}
      {!hosted && (
      <Card title="Endpoints">
        <div className="space-y-4">
          <Field label="RPC URL" hint="Where the bot reads chain state and sends transactions.">
            <Input
              value={draft.rpcUrl}
              onChange={(e) => set('rpcUrl', e.target.value)}
              disabled={!loaded.editable}
            />
          </Field>
          <RpcFallbackFields
            urls={draft.rpcFallbackUrls}
            disabled={!loaded.editable}
            onChange={(urls) => set('rpcFallbackUrls', urls)}
          />
          <Field label="Price feed URL">
            <Input
              value={draft.feedUrl}
              onChange={(e) => set('feedUrl', e.target.value)}
              disabled={!loaded.editable}
            />
          </Field>
        </div>
      </Card>

      )}

      {/* TWAP and lean are not book-only: the taker leg prices its fills off
          the same center, deviation guard and lean decision, so these stay
          editable on an RFQ-only bot. */}
      {!hosted && (
      <ExperimentalCard
        draft={draft}
        editable={loaded.editable}
        onChange={set}
      >
        <VaultSubsection
          // One form serves every bot: an address typed for one must not be
          // checked, or connected, against the next.
          key={bot.name}
          bot={bot}
          settings={loaded}
          dirty={dirty}
          onChanged={(next, message) => {
            setPool(next.poolIndex)
            setLoaded(next)
            setDraft(next)
            onSaved(message)
          }}
        />
        {/* A vault bot gets the vault modules, a wallet bot the inventory
            curve: never both, since neither can run on the other's funds. */}
        {loaded.vaultAddress ? (
          <ModulesSubsection
            bot={bot}
            settings={loaded}
            dirty={dirty}
            onChanged={(next, message) => {
              setLoaded(next)
              setDraft(next)
              onSaved(message)
            }}
          />
        ) : (
          <CurveSubsection
            bot={bot}
            settings={loaded}
            dirty={dirty}
            onChanged={(next, message) => {
              setLoaded(next)
              setDraft(next)
              onSaved(message)
            }}
          />
        )}
        <PerpsFeature key={bot.name} bot={bot} dirty={dirty} perps={perps} />
      </ExperimentalCard>
      )}


      {error && <Banner tone="danger">{error}</Banner>}

      <div className="sticky bottom-4 flex items-center gap-3 rounded-xl border border-line-soft bg-surface p-3">
        <Button
          variant="primary"
          busy={busy}
          disabled={!dirty || !loaded.editable || poolsChanging}
          onClick={() => void save()}
        >
          {bot.running ? 'Save and restart' : 'Save'}
        </Button>
        <Button
          disabled={!dirty}
          onClick={() => setDraft(loaded)}
        >
          Discard
        </Button>
        <p className="text-xs text-faint">
          {!dirty
            ? 'No unsaved changes.'
            : bot.running
              ? loaded.bookEnabled
                ? 'Saving restarts the bot: it reads its config once at startup. Orders already signed stay on the book until they expire.'
                : 'Saving restarts the bot: it reads its config once at startup. In-flight RFQ quotes stay valid until they expire.'
              : 'The bot is stopped, so this only writes the file. It picks the change up when you start it.'}
        </p>
      </div>
    </div>
  )
}

/**
 * Every [[pools]] entry on this bot, plus add and remove.
 *
 * Add appends a same-chain catalog corridor so one process quotes two pairs.
 */
function CorridorsCard({
  bot,
  settings,
  dirty,
  saving,
  onBusyChange,
  onSelectPool,
  onPoolsChanged,
}: {
  bot: Bot
  settings: Settings
  dirty: boolean
  // A settings save is in flight, so the form is pinned to its pool.
  saving: boolean
  // Report add/remove/switch progress up, so the parent can lock Save while
  // the pool list is being renumbered underneath it.
  onBusyChange: (busy: boolean) => void
  onSelectPool: (index: number) => void
  onPoolsChanged: (res: { settings: Settings; message: string }) => void
}) {
  const hosted = useProfile() === 'hosted'
  const [corridors, setCorridors] = useState<Corridor[] | null>(null)
  const [busy, setBusy] = useState<'remove' | null>(null)
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    onBusyChange(busy !== null)
  }, [busy, onBusyChange])

  useEffect(() => {
    let cancelled = false
    api
      .corridors()
      .then((r) => {
        if (!cancelled) setCorridors(r.corridors)
      })
      .catch(() => {
        if (!cancelled) setCorridors([])
      })
    return () => {
      cancelled = true
    }
  }, [])

  const chainId = bot.config?.chainId
  const already = new Set(
    settings.pools.map((p) => p.corridorId).filter((id): id is string => !!id),
  )
  const live = (corridors ?? []).filter((c) => !c.pendingDeploy)
  const addable = live.filter(
    (c) => chainId != null && c.chainId === chainId && !already.has(c.id),
  )

  const selected =
    settings.pools.find((p) => p.index === settings.poolIndex) ?? settings.pools[0]

  function discardUnsavedOk() {
    return (
      !dirty || window.confirm('Discard unsaved settings for this corridor?')
    )
  }

  async function remove() {
    if (settings.poolCount < 2 || !selected) return
    if (!discardUnsavedOk()) return
    if (
      !window.confirm(
        `Remove ${selected.pair} from ${bot.name}?\n\nSpreads for that pair are dropped. A running bot restarts.`,
      )
    ) {
      return
    }
    setBusy('remove')
    setError(null)
    try {
      const res = await api.removePool(
        bot.name,
        selected.index,
        selected.collateral,
        selected.debt,
      )
      onPoolsChanged(res)
    } catch (e) {
      setError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setBusy(null)
    }
  }

  return (
    <Card title="Corridors">
      <p className="text-sm text-ink">
        {settings.poolCount === 1
          ? 'Corridors in a single bot share the same capital.'
          : `This bot quotes ${settings.poolCount} pairs from one wallet. Pick one to edit its spreads, sizing and feed.`}
      </p>
      <ul className="mt-3 space-y-2">
        {settings.pools.map((p) => {
          const selectedPool = p.index === settings.poolIndex
          return (
            <li key={`${p.index}-${p.corridorId ?? p.pair}`}>
              <button
                type="button"
                onClick={() => onSelectPool(p.index)}
                disabled={saving && !selectedPool}
                className={`flex w-full items-center justify-between rounded-lg border px-3 py-2 text-left text-sm disabled:cursor-not-allowed disabled:opacity-50 ${
                  selectedPool
                    ? 'border-accent bg-accent/10 font-bold'
                    : 'border-line-soft hover:bg-hover'
                }`}
              >
                <span>{p.pair}</span>
                {selectedPool && (
                  <span className="text-xs font-normal text-muted">editing</span>
                )}
              </button>
            </li>
          )
        })}
      </ul>

      {/* One add path, and it is the wizard's. This card used to call addPool
          on its own and then tell the operator, in a confirm dialog, to go and
          enroll the bot's maker key by hand: a pool with an empty
          `rfq_corridor` answers nothing while the fleet page shows the bot
          healthy. The wizard does the enrolment itself, so this hands over to
          it rather than offering a second, quieter way to get it wrong. */}
      {!hosted && settings.editable && addable.length > 0 && (
        <div className="mt-3">
          <Link
            to={`/add?bot=${encodeURIComponent(bot.name)}&chain=${chainId}`}
            className="inline-block"
          >
            <Button disabled={saving}>Add another corridor…</Button>
          </Link>
        </div>
      )}

      {!hosted && settings.editable && settings.poolCount > 1 && (
        <div className="mt-3">
          <Button
            variant="danger"
            busy={busy === 'remove'}
            disabled={!selected || saving}
            onClick={() => void remove()}
          >
            Remove {selected?.pair ?? 'this corridor'}
          </Button>
        </div>
      )}

      {error && <Banner tone="danger">{error}</Banner>}
    </Card>
  )
}

/**
 * Both sides' spreads, each in bps or in the pool's own rate (cNGN per USDT),
 * with what it quotes at the feed's mid right now. A unit switch converts the
 * value at that mid, so the quote stays where it was. Absolute sides get a
 * floor in bps: a fixed offset gets thinner the weaker the collateral is.
 */
function SpreadSides({
  botName,
  loaded,
  draft,
  set,
}: {
  botName: string
  loaded: Settings
  draft: Settings
  set: <K extends keyof Settings>(key: K, value: Settings[K]) => void
}) {
  const hosted = useProfile() === 'hosted'
  // Hosted panels don't fetch feed URLs for a preview (the route is refused).
  const feed = useFeedMid(hosted ? null : loaded.feedUrl)
  // An edited, unsaved feed is a different market: an absolute value
  // converted or previewed at the saved feed's mid would be wrong for it, and
  // whether the pool takes one can change with it (a reversed feed). So a
  // switch to absolute waits for the save, which the panel checks on the new
  // config. Back to bps stays open: bps mean the same on any feed, so the
  // side converts from what it quotes today, and a move to a reversed feed
  // can take its absolute side back to bps in the same save.
  const feedEdited = draft.feedUrl.trim() !== loaded.feedUrl.trim()
  const savedMid = feed.status === 'ok' ? feed.mid.price : null
  const mid = feedEdited ? null : savedMid
  const label =
    loaded.pools.find((p) => p.index === loaded.poolIndex)?.pair ?? ''
  const unit = absoluteUnit(label)
  const symbols = pairSymbols(label)
  const absolute = draft.buy.kind === 'abs' || draft.sell.kind === 'abs'
  const units = (side: Side) => ({
    absLabel: unit,
    refusal: hosted
      ? 'A hosted panel quotes in basis points, inside the agreed envelope.'
      : loaded.absoluteSpreadRefusal,
    pending: feedEdited
      ? `Save the new price feed before switching to ${unit}: the switch converts at its mid.`
      : null,
    onSwitch: () =>
      set(side, switchUnit(side, draft[side], savedMid, draft.minSpreadBps)),
  })
  // Nothing to quote without a mid or a number: the field shows its hint
  // instead, so the slot is never a blank line where the offer should be.
  const preview = (side: Side) =>
    mid !== null && draft[side].value.trim() !== '' ? (
      <SpreadPreview
        side={side}
        spread={draft[side]}
        mid={mid}
        minSpreadBps={draft.minSpreadBps}
        symbols={symbols}
      />
    ) : undefined
  // Which token the quote prices, and so which side of it each field sets.
  // On a forward pool (cNGN / USDT) the rate reads cNGN per USDT and prices
  // the DEBT, so the bot buying cNGN is the bot selling USDT; a reversed pool
  // (USDT / cNGN) is already quoted that way up and prices the collateral.
  // With no mid there is no rate on screen either, so the common shape (a
  // local currency against the dollar) is the safe guess.
  const quoted = quoteWording(symbols, mid ?? 0)
  const named = quoted.priced ?? (quoted.pricesDebt ? symbols?.debt : symbols?.collateral) ?? null
  const buyText = sideText('buy', named, quoted.pricesDebt)
  const sellText = sideText('sell', named, quoted.pricesDebt)
  const buyField = (
    <SpreadField
      label={buyText.label}
      hint={buyText.hint}
      value={draft.buy}
      disabled={!loaded.editable}
      onChange={(v) => set('buy', v)}
      units={units('buy')}
      preview={preview('buy')}
    />
  )
  const sellField = (
    <SpreadField
      label={sellText.label}
      hint={sellText.hint}
      value={draft.sell}
      disabled={!loaded.editable}
      onChange={(v) => set('sell', v)}
      units={units('sell')}
      preview={preview('sell')}
    />
  )
  return (
    <div className="space-y-4">
      {/* Bid first, then ask, so the two rates read low to high like any
          quote. On a forward pool the bot's buy-collateral side IS its ask
          for the debt, so it sits on the right; on a reversed pool it is the
          bid and leads. */}
      <div className="grid gap-4 sm:grid-cols-2">
        {quoted.pricesDebt ? sellField : buyField}
        {quoted.pricesDebt ? buyField : sellField}
      </div>
      {mid !== null && (
        <p className="text-xs text-faint">
          Mid now:{' '}
          <span className="tabular-nums text-muted">
            {formatRate(quoted.pricesDebt ? 1 / mid : mid)}
          </span>{' '}
          {quoted.unit}, from the pool's price feed.
        </p>
      )}
      {absolute && loaded.spreadFloorOwner && (
        <FloorOwnerNote owner={loaded.spreadFloorOwner} botName={botName} />
      )}
      {absolute && !loaded.spreadFloorOwner && (
        <div className="grid gap-4 sm:grid-cols-2">
          <Field
            label="Minimum spread (bps)"
            hint={`A fixed offset gets thinner in bps as ${symbols?.collateral ?? 'the collateral'} weakens. Below this, an absolute side quotes at this many bps instead. Empty = no floor.`}
          >
            <Input
              type="number"
              min={1}
              step={1}
              placeholder="e.g. 5"
              value={draft.minSpreadBps}
              disabled={!loaded.editable}
              onChange={(e) => set('minSpreadBps', e.target.value)}
            />
          </Field>
          {draft.minSpreadBps.trim() === '' && (
            <div className="self-start sm:mt-6">
              <Banner tone="warning">
                No floor set. An absolute spread has no lower limit in bps, so it
                gets tighter every time {symbols?.collateral ?? 'the collateral'}{' '}
                weakens.
              </Banner>
            </div>
          )}
        </div>
      )}
    </div>
  )
}

/**
 * Where an absolute side's floor is set when it isn't the minimum spread:
 * live lean and inventory balancing narrow spreads after it, each down to a
 * floor of its own, so that floor is the one that holds.
 */
function FloorOwnerNote({
  owner,
  botName,
}: {
  owner: 'lean' | 'inventory'
  botName: string
}) {
  return (
    <p className="text-xs text-faint">
      {owner === 'inventory' ? (
        <>
          Inventory balancing sets this pool's floor: Minimum quote margin, under
          Price adjustments in the{' '}
          <Link to={botPath(botName, 'modules')} className="underline">
            Modules tab
          </Link>
          .
        </>
      ) : (
        <>Live lean sets this pool's floor: its Lean floor, under Experimental below.</>
      )}
    </p>
  )
}

/** What the bot is offering right now, in plain words: the token the rate
 * prices, the side it quotes on that token, and the rate itself. No bps and
 * no distance from the mid here; the input above is the bps, and the mid has
 * its own line under the two fields. */
function SpreadPreview({
  side,
  spread,
  mid,
  minSpreadBps,
  symbols,
}: {
  side: Side
  spread: Spread
  mid: number
  minSpreadBps: string
  /** The pool's two symbols, or null on a pool labelled by addresses. */
  symbols: { collateral: string; debt: string } | null
}) {
  const quote = sideQuote(side, spread, mid, minSpreadBps)
  if (!quote)
    return (
      <span className="text-warning">This spread doesn't price at the current mid.</span>
    )
  const { pricesDebt, priced, counted, unit } = quoteWording(symbols, mid)
  // `sideQuote` returns collateral per debt. Said the way the pool is quoted,
  // the bot's buy-COLLATERAL side is where it sells the priced token on a
  // forward pool (buying cNGN is selling USDT) and where it buys it on a
  // reversed one. Worded the other way round it sat next to a rate above the
  // mid and read upside down.
  const verb = (side === 'buy') === pricesDebt ? 'sell' : 'buy'
  const rate = (
    <span className="tabular-nums">
      {formatRate(pricesDebt ? quote.rate : 1 / quote.rate)}
    </span>
  )
  return (
    <>
      {priced && counted ? (
        <>
          You now offer to {verb} {priced} for {rate} {counted}
        </>
      ) : (
        <>
          You now offer to {verb} at {rate} {unit}
        </>
      )}
      {quote.floored && ' (minimum spread)'}
    </>
  )
}

// Exported so the add-bot wizard's Spread step is literally this field.
export function SpreadField({
  label,
  hint,
  value,
  disabled,
  onChange,
  units,
  preview,
}: {
  label: string
  hint: string
  value: Spread
  disabled: boolean
  onChange: (v: Spread) => void
  /** The bps / absolute switch. Without it the field keeps its unit.
   * `refusal` and `pending` each lock a switch to absolute; going back to
   * bps is always open. */
  units?: {
    absLabel: string
    refusal: string | null
    pending: string | null
    onSwitch: () => void
  }
  /** What the side quotes, under the input. */
  preview?: ReactNode
}) {
  const name = useId()
  const unit = value.kind === 'bps' ? 'bps' : (units?.absLabel ?? 'abs')
  // A side that is absolute already can always go back to bps.
  const reason =
    value.kind === 'bps' ? (units?.pending ?? units?.refusal ?? null) : null
  const locked = reason !== null
  const input = (
    <Input
      value={value.value}
      disabled={disabled}
      inputMode="decimal"
      aria-label={`${label} (${unit})`}
      // "3" is the wizard's Normal quick pick, so the empty field and the
      // chips suggest the same scale.
      placeholder={value.kind === 'bps' ? '3' : units ? '1' : '0.0015'}
      onChange={(e) => onChange({ ...value, value: e.target.value })}
    />
  )
  if (!units) {
    return (
      <Field label={`${label} (${unit})`} hint={hint}>
        {input}
      </Field>
    )
  }
  const options = [
    { kind: 'bps' as const, label: 'bps' },
    { kind: 'abs' as const, label: units.absLabel },
  ]
  return (
    <div>
      <div className="mb-1 flex flex-wrap items-center justify-between gap-2">
        <span className="text-sm font-bold">{label}</span>
        <div
          role="radiogroup"
          aria-label={`${label} unit`}
          title={reason ?? undefined}
          className="inline-flex rounded-lg bg-active p-0.5"
        >
          {options.map((option) => {
            const active = value.kind === option.kind
            const off = disabled || (option.kind === 'abs' && locked)
            return (
              <label
                key={option.kind}
                className={`inline-flex items-center rounded-md px-2 py-0.5 text-xs font-bold transition has-[:focus-visible]:outline has-[:focus-visible]:outline-2 has-[:focus-visible]:outline-offset-2 has-[:focus-visible]:outline-accent ${
                  active
                    ? 'bg-canvas text-ink shadow-sm ring-1 ring-line-soft'
                    : off
                      ? 'cursor-not-allowed text-faint opacity-60'
                      : 'cursor-pointer text-muted hover:text-ink'
                }`}
              >
                <input
                  type="radio"
                  name={name}
                  value={option.kind}
                  checked={active}
                  disabled={off}
                  onChange={() => !active && units.onSwitch()}
                  className="sr-only"
                />
                {option.label}
              </label>
            )
          })}
        </div>
      </div>
      {input}
      {/* The offer is the line the operator reads, so it is the big one. The
          hint only explains the input, and stands in when there is no live
          mid to quote against. */}
      {preview ? (
        <span className="mt-1.5 block text-base font-bold text-ink">{preview}</span>
      ) : (
        <span className="mt-1 block text-xs text-faint">{hint}</span>
      )}
      {reason && <span className="mt-1 block text-xs text-faint">{reason}</span>}
    </div>
  )
}

/**
 * Opt-in knobs that aren't part of the everyday settings surface. Closed by
 * default so the main form stays short; each feature group is its own
 * subsection so later experiments can drop in beside TWAP / lean.
 */
function ExperimentalCard({
  draft,
  editable,
  onChange,
  children,
}: {
  draft: Settings
  editable: boolean
  onChange: <K extends keyof Settings>(key: K, value: Settings[K]) => void
  /** More subsections, after the built-in ones. */
  children?: ReactNode
}) {
  const [open, setOpen] = useState(false)
  const leanOn = draft.leanEnabled || draft.leanShadow
  return (
    <Card>
      <button
        type="button"
        className={`-m-1 flex w-full items-center gap-2 rounded-lg p-1 text-left hover:bg-hover ${open ? 'mb-4' : ''}`}
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
      >
        <span
          aria-hidden
          className={`inline-block text-xs text-muted transition-transform ${open ? 'rotate-90' : ''}`}
        >
          ▸
        </span>
        <h2 className="text-base font-bold">Experimental</h2>
        <span className="rounded bg-hover px-1.5 py-0.5 text-[10px] font-bold uppercase tracking-wide text-muted">
          optional
        </span>
      </button>
      {open && (
        <div className="space-y-6">
          <p className="text-xs text-faint">
            Features here are opt-in and may change. Leave them alone unless you
            know you want them.
          </p>

          <ExperimentalSubsection
            title="Taker leg"
            description="On for every bot the panel creates. The bot fills users' resting limit orders when their price crosses your quote; fills are priced off the buy/sell spreads above, so a side with no spread is never taken. Each fill is an on-chain transaction from the wallet, which is why Approve and Withdraw need the bot stopped."
          >
            <Toggle
              checked={draft.takerEnabled}
              disabled={!editable}
              onChange={(v) => onChange('takerEnabled', v)}
              label="Take resting orders that cross this bot's quote"
            />
          </ExperimentalSubsection>

          <ExperimentalSubsection
            title="TWAP / lean"
            description={`Center quotes on a rolling TWAP and/or lean spreads against the wallet's own inventory. These price the public ladder and the taker leg. ${draft.modulesEnabled ? 'Swap quotes (RFQ) follow your modules instead.' : 'Swap quotes (RFQ) answer off the latest feed print and your spreads.'} Useful on volatile pairs; leave blank unless you want them.`}
          >
            <div className="space-y-4">
              <div className="grid gap-4 sm:grid-cols-2">
                <Field
                  label="TWAP window (seconds)"
                  hint="Rolling average of the feed. Empty = quote the instantaneous mid."
                >
                  <Input
                    value={draft.twapWindowSecs}
                    placeholder="e.g. 60"
                    disabled={!editable}
                    onChange={(e) => {
                      const next = e.target.value
                      onChange('twapWindowSecs', next)
                      // Deviation only applies with a window. Clearing the window while
                      // leaving a populated deviation fails the loader; clear both so
                      // "turn TWAP off" is one field and one save.
                      if (
                        next.trim() === '' &&
                        draft.twapMaxDeviationBps.trim() !== ''
                      ) {
                        onChange('twapMaxDeviationBps', '')
                      }
                    }}
                  />
                </Field>
                <Field
                  label="TWAP max deviation (bps)"
                  hint="Never post a side more than this through spot. Empty = 50. Only applies with a TWAP window."
                >
                  <Input
                    value={draft.twapMaxDeviationBps}
                    placeholder="50"
                    disabled={!editable || draft.twapWindowSecs.trim() === ''}
                    onChange={(e) =>
                      onChange('twapMaxDeviationBps', e.target.value)
                    }
                  />
                </Field>
              </div>

              <div className="space-y-3 border-t border-line-soft pt-4">
                <Toggle
                  checked={draft.leanShadow}
                  disabled={!editable}
                  onChange={(v) => onChange('leanShadow', v)}
                  label="Lean shadow — log lean quotes next to the live ones (no behavior change)"
                />
                <Toggle
                  checked={draft.leanEnabled}
                  disabled={!editable}
                  onChange={(v) => onChange('leanEnabled', v)}
                  label="Lean enabled — price live quotes and taker fills off inventory-lean prices"
                />
                {leanOn && (
                  <Banner tone="warning">
                    Lean needs a measured <code>lean_floor_bps</code> (p95 feed
                    error vs live Pyth). Measure it first; don&apos;t assume a
                    number.
                  </Banner>
                )}
                <div className="grid gap-4 sm:grid-cols-3">
                  <Field
                    label="Lean floor (bps)"
                    hint="Required when lean is on. Measured p95 feed error."
                  >
                    <Input
                      value={draft.leanFloorBps}
                      placeholder="e.g. 3.0"
                      disabled={!editable}
                      onChange={(e) => onChange('leanFloorBps', e.target.value)}
                    />
                  </Field>
                  <Field
                    label="Lean base (bps)"
                    hint="Balanced-zone half-spread. Empty = 1.0."
                  >
                    <Input
                      value={draft.leanBaseBps}
                      placeholder="1.0"
                      disabled={!editable}
                      onChange={(e) => onChange('leanBaseBps', e.target.value)}
                    />
                  </Field>
                  <Field
                    label="Lean wide (bps)"
                    hint="Extra widening at the heavy edge. Empty = 3.0."
                  >
                    <Input
                      value={draft.leanWideBps}
                      placeholder="3.0"
                      disabled={!editable}
                      onChange={(e) => onChange('leanWideBps', e.target.value)}
                    />
                  </Field>
                </div>
              </div>
            </div>
          </ExperimentalSubsection>

          {children}
        </div>
      )}
    </Card>
  )
}

/** One feature group inside the Experimental card. Add siblings for new experiments. */
function ExperimentalSubsection({
  title,
  description,
  children,
}: {
  title: string
  description: string
  children: ReactNode
}) {
  return (
    <section className="space-y-3 border-t border-line-soft pt-4 first:border-t-0 first:pt-0">
      <header className="space-y-1">
        <h3 className="text-sm font-bold">{title}</h3>
        <p className="text-xs text-faint">{description}</p>
      </header>
      {children}
    </section>
  )
}

/** How long typing has to pause before the panel is asked to check a vault. */
const VAULT_CHECK_DEBOUNCE_MS = 600

const CHECK_TONE: Record<VaultCheckStatus, string> = {
  ok: 'text-success',
  fail: 'text-danger',
  warn: 'text-warning',
  skipped: 'text-faint',
}

/**
 * Point the bot at an OperatorVault, or back at its own wallet.
 *
 * The panel runs every check and the Textile re-connect. This asks it for a
 * dry run once the box holds a well-formed address, and offers Save only when
 * a dry run passed for exactly that address. Moving onto or off a vault
 * changes the maker Textile knows the bot as, which is why it isn't part of
 * the form's own Save.
 */
function VaultSubsection({
  bot,
  settings,
  dirty,
  onChanged,
}: {
  bot: Bot
  settings: Settings
  dirty: boolean
  onChanged: (settings: Settings, message: string) => void
}) {
  const [input, setInput] = useState('')
  const [checked, setChecked] = useState<{
    address: string
    result: VaultCheckResult
  } | null>(null)
  const [checking, setChecking] = useState(false)
  const [checkError, setCheckError] = useState<string | null>(null)
  // Bumped by "Check again", so the same address can be asked twice.
  const [recheck, setRecheck] = useState(0)
  const [busy, setBusy] = useState<'link' | 'unlink' | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [refusedChecks, setRefusedChecks] = useState<VaultCheck[] | null>(null)

  const address = input.trim()
  const wellFormed = isVaultAddress(address)
  const formatError = vaultAddressError(input)
  const linked = settings.vaultAddress
  const editable = settings.editable
  const name = bot.displayName ?? bot.name

  useEffect(() => {
    if (!wellFormed) {
      setChecked(null)
      setCheckError(null)
      return
    }
    const controller = new AbortController()
    const timer = window.setTimeout(() => {
      setChecking(true)
      setCheckError(null)
      api
        .checkVault(bot.name, address, controller.signal)
        .then((result) => setChecked({ address, result }))
        .catch((e) => {
          if (!controller.signal.aborted) {
            setCheckError(e instanceof ApiError ? e.message : String(e))
          }
        })
        .finally(() => {
          if (!controller.signal.aborted) setChecking(false)
        })
    }, VAULT_CHECK_DEBOUNCE_MS)
    return () => {
      window.clearTimeout(timer)
      controller.abort()
      setChecking(false)
    }
  }, [bot.name, address, wellFormed, recheck])

  // A result only counts for the address it was run on.
  const result = checked?.address === address ? checked.result : null
  const shownChecks = refusedChecks ?? result?.checks ?? null
  const canLink =
    editable && busy === null && !checking && result?.ok === true
  const relink = sameAddress(address, linked)
  const explorerUrl = sameAddress(bot.config?.vaultAddress, linked)
    ? bot.config?.vaultExplorerUrl
    : null

  function edit(next: string) {
    setInput(next)
    setError(null)
    setRefusedChecks(null)
  }

  function confirmText(lines: string[]): string {
    const discard = dirty ? ['', 'Unsaved changes on this page are discarded.'] : []
    return [...lines, ...discard].join('\n')
  }

  async function link() {
    if (!canLink) return
    const restart = bot.running ? ' and restarts it' : ''
    if (
      !window.confirm(
        confirmText([
          `Connect vault ${shortAddress(address)} to ${name}?`,
          '',
          `The panel re-connects the bot to Textile with the vault as its funding wallet, turns the public ladder and the taker leg off (the taker fills from the bot's own wallet, not the vault)${restart}.`,
        ]),
      )
    ) {
      return
    }
    setBusy('link')
    setError(null)
    setRefusedChecks(null)
    try {
      const res = await api.linkVault(bot.name, address)
      setInput('')
      setChecked(null)
      onChanged(res.settings, savedMessage(res))
    } catch (e) {
      setError(e instanceof ApiError ? e.message : String(e))
      setRefusedChecks(checksFromError(e))
    } finally {
      setBusy(null)
    }
  }

  async function unlink() {
    const restart = bot.running ? ' and restarts it' : ''
    if (
      !window.confirm(
        confirmText([
          `Disconnect vault ${shortAddress(linked)}?`,
          '',
          `${name} goes back to trading from its own wallet. The panel re-connects it to Textile with that wallet as the funding wallet${restart}. The wallet then needs funds and Permit2 approvals (Funds tab) before it can quote.`,
        ]),
      )
    ) {
      return
    }
    setBusy('unlink')
    setError(null)
    setRefusedChecks(null)
    try {
      const res = await api.unlinkVault(bot.name)
      onChanged(res.settings, savedMessage(res))
    } catch (e) {
      setError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setBusy(null)
    }
  }

  return (
    <ExperimentalSubsection
      title="Trade from a vault"
      description="Quote Swap from an OperatorVault's balances instead of this bot's wallet. The vault has to trade this bot's pair, and its strategy signer has to be this bot. Connecting turns the taker leg off: it fills from the bot's own wallet, not the vault."
    >
      <div className="space-y-3">
        <p className="text-sm">
          {linked ? (
            <>
              Trades from vault{' '}
              {explorerUrl ? (
                <a
                  href={explorerUrl}
                  target="_blank"
                  rel="noreferrer"
                  className="font-mono underline"
                  title={linked}
                >
                  {shortAddress(linked)}
                </a>
              ) : (
                <span className="font-mono" title={linked}>
                  {shortAddress(linked)}
                </span>
              )}
              .
            </>
          ) : (
            'Trades from its own wallet.'
          )}
        </p>

        <Field
          label={linked ? 'Switch to another vault' : 'Vault address'}
          hint={
            formatError ? (
              <span className="text-danger">{formatError}</span>
            ) : (
              'Checked as you type. Nothing changes until you save.'
            )
          }
        >
          <Input
            value={input}
            placeholder="0x…"
            spellCheck={false}
            autoComplete="off"
            aria-invalid={formatError !== null}
            className="font-mono"
            disabled={!editable || busy !== null}
            onChange={(e) => edit(e.target.value)}
          />
        </Field>

        {checking && (
          <p className="text-xs text-faint">Checking the vault…</p>
        )}
        {checkError && <Banner tone="danger">{checkError}</Banner>}
        {result?.summary && !refusedChecks && (
          <p className="text-xs text-muted">
            {result.summary.settlementSymbol ?? '?'} ↔{' '}
            {result.summary.corridorSymbol ?? '?'}
            {result.summary.yieldEnabled != null &&
              ` · yield ${result.summary.yieldEnabled ? 'on' : 'off'}`}
            {result.summary.orderExecutor &&
              ` · fills through executor ${shortAddress(result.summary.orderExecutor)}`}
          </p>
        )}
        {shownChecks && <VaultChecklist checks={shownChecks} />}

        <div className="flex flex-wrap gap-2">
          <Button
            variant="primary"
            busy={busy === 'link'}
            disabled={!canLink}
            onClick={() => void link()}
          >
            {relink ? 'Reconnect this vault' : 'Save and connect'}
          </Button>
          <Button
            busy={checking}
            disabled={!wellFormed || busy !== null}
            onClick={() => {
              setError(null)
              setRefusedChecks(null)
              setRecheck((n) => n + 1)
            }}
          >
            Check again
          </Button>
          {linked && (
            <Button
              variant="danger"
              busy={busy === 'unlink'}
              disabled={!editable || busy !== null}
              onClick={() => void unlink()}
            >
              Disconnect vault
            </Button>
          )}
        </div>
        {busy && (
          <p className="text-xs text-faint">
            {busy === 'link'
              ? 'Checking the vault, connecting to Textile and saving. This takes a few seconds.'
              : 'Connecting to Textile with the bot\'s own wallet and saving.'}
          </p>
        )}
        {error && <Banner tone="danger">{error}</Banner>}
      </div>
    </ExperimentalSubsection>
  )
}

/**
 * The module feature flag, for a bot that trades from a vault. Turning it on
 * adds the Modules tab and starts every module in Preview, so quotes don't
 * change until the operator switches to Live there. It also turns off what
 * modules can't run alongside (the server names it), and says so first. What
 * it can't fix for the operator is listed up front, in the server's words,
 * instead of as an error after the click.
 */
function ModulesSubsection({
  bot,
  settings,
  dirty,
  onChanged,
}: {
  bot: Bot
  settings: Settings
  dirty: boolean
  onChanged: (settings: Settings, message: string) => void
}) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const on = settings.modulesEnabled
  const blockers = on ? [] : settings.modulesBlockers
  const turnsOff = on ? [] : settings.modulesTurnsOff
  const name = bot.displayName ?? bot.name

  async function toggle() {
    const restart = bot.running ? ` ${name} restarts to apply it.` : ''
    const lines = on
      ? [
          `Turn off modules for ${name}?`,
          '',
          `Quotes go back to your corridor spreads. FX hedge settings are unchanged. Quote module settings stay in stitch.toml, and orders already signed stay valid until they expire.${restart}`,
        ]
      : [
          `Turn on modules for ${name}?`,
          '',
          `Modules start in Preview: they record what they would do without changing quotes. Switch to Live in the Modules tab when you're ready.${restart}`,
          ...(turnsOff.length > 0
            ? [
                '',
                `This also turns off ${andList(turnsOff)}, which modules can't run alongside. They stay off if you turn modules off later.`,
              ]
            : []),
        ]
    const discard = dirty ? ['', 'Unsaved changes on this page are discarded.'] : []
    if (!window.confirm([...lines, ...discard].join('\n'))) return
    setBusy(true)
    setError(null)
    try {
      const res = await api.setModulesEnabled(bot.name, !on)
      onChanged(res.settings, res.message)
    } catch (e) {
      setError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <ExperimentalSubsection
      title="FX protection modules"
      description="Inventory balancing, dynamic spreads, spot rebalancing, the liquidity schedule and the inventory curve for a bot that trades from a vault. They steer corridor holdings, widen Swap margins when prices move, and lean quotes on what the vault holds."
    >
      <div className="space-y-3">
        <p className="text-sm">
          {on ? (
            <>
              On. Configure them in the{' '}
              <Link to={botPath(bot.name, 'modules')} className="underline">
                Modules tab
              </Link>
              .
            </>
          ) : (
            'Off.'
          )}
        </p>
        {blockers.length > 0 && (
          <div className="rounded-lg bg-hover p-3">
            <p className="text-sm font-bold">Before you can turn them on</p>
            <ul className="mt-1 list-disc space-y-1 pl-5 text-xs text-muted">
              {blockers.map((blocker) => (
                <li key={blocker} className="first-letter:uppercase">
                  {blocker}
                </li>
              ))}
            </ul>
          </div>
        )}
        {blockers.length === 0 && turnsOff.length > 0 && (
          <p className="text-xs text-muted">
            Turning them on also turns off {andList(turnsOff)}, which modules
            can&apos;t run alongside.
          </p>
        )}
        <Button
          variant={on ? 'secondary' : 'primary'}
          busy={busy}
          disabled={!settings.editable || busy || blockers.length > 0}
          onClick={() => void toggle()}
        >
          {on ? 'Turn off modules' : 'Turn on modules'}
        </Button>
        {error && <Banner tone="danger">{error}</Banner>}
      </div>
    </ExperimentalSubsection>
  )
}

/**
 * The inventory curve, for a bot that trades from its own wallet: the first
 * module that doesn't need a vault. Adding it shows the Modules tab and starts
 * it in Preview, so Swap quotes don't change until the operator switches to
 * Live there. What stops it is listed up front in the server's words.
 */
function CurveSubsection({
  bot,
  settings,
  dirty,
  onChanged,
}: {
  bot: Bot
  settings: Settings
  dirty: boolean
  onChanged: (settings: Settings, message: string) => void
}) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  // On a wallet bot this quote-policy flag enables the curve. The hedge has
  // its own independent flag and keeps the Modules tab available when needed.
  const on = settings.modulesEnabled
  const blockers = on ? [] : settings.modulesBlockers
  const turnsOff = on ? [] : settings.modulesTurnsOff
  const name = bot.displayName ?? bot.name

  async function toggle() {
    const restart = bot.running ? ` ${name} restarts to apply it.` : ''
    const lines = on
      ? [
          `Turn off the inventory curve for ${name}?`,
          '',
          `Swap quotes go back to your corridor spread. FX hedge settings are unchanged. Curve settings stay in stitch.toml, and orders already signed stay valid until they expire.${restart}`,
        ]
      : [
          `Turn on the inventory curve for ${name}?`,
          '',
          `It starts in Preview: the bot records what the curve would quote without changing quotes. Switch to Live in the Modules tab when you're ready.${restart}`,
          ...(turnsOff.length > 0
            ? [
                '',
                `This also turns off ${andList(turnsOff)}, which modules can't run alongside. They stay off if you turn the curve off later.`,
              ]
            : []),
        ]
    const discard = dirty ? ['', 'Unsaved changes on this page are discarded.'] : []
    if (!window.confirm([...lines, ...discard].join('\n'))) return
    setBusy(true)
    setError(null)
    try {
      const res = await api.setModulesEnabled(bot.name, !on)
      onChanged(res.settings, res.message)
    } catch (e) {
      setError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <ExperimentalSubsection
      title="Inventory curve"
      description="Leans Swap quotes on this wallet's own share of the corridor currency, so a wallet filling up with it quotes to shed it. Each quote pays the average lean across the holdings it moves, so a round trip always costs the taker the spread. Works alongside FX hedging, with separate enable and mode controls."
    >
      <div className="space-y-3">
        <p className="text-sm">
          {on ? (
            <>
              On. Configure it in the{' '}
              <Link to={botPath(bot.name, 'modules')} className="underline">
                Modules tab
              </Link>
              .
            </>
          ) : (
            'Off.'
          )}
        </p>
        {blockers.length > 0 && (
          <div className="rounded-lg bg-hover p-3">
            <p className="text-sm font-bold">Before you can turn it on</p>
            <ul className="mt-1 list-disc space-y-1 pl-5 text-xs text-muted">
              {blockers.map((blocker) => (
                <li key={blocker} className="first-letter:uppercase">
                  {blocker}
                </li>
              ))}
            </ul>
          </div>
        )}
        {blockers.length === 0 && turnsOff.length > 0 && (
          <p className="text-xs text-muted">
            Turning it on also turns off {andList(turnsOff)}, which modules
            can&apos;t run alongside.
          </p>
        )}
        <Button
          variant={on ? 'secondary' : 'primary'}
          busy={busy}
          disabled={!settings.editable || busy || blockers.length > 0}
          onClick={() => void toggle()}
        >
          {on ? 'Turn off inventory curve' : 'Turn on inventory curve'}
        </Button>
        {error && <Banner tone="danger">{error}</Banner>}
      </div>
    </ExperimentalSubsection>
  )
}

/** The vault checks as a compact list: a mark, the check, and why. */
function VaultChecklist({ checks }: { checks: VaultCheck[] }) {
  return (
    <ul className="space-y-1.5 rounded-lg border border-line-soft p-3">
      {foldRepeatedDetails(checks).map((c) => (
        <li key={c.id} className="flex gap-2 text-sm">
          <span
            aria-hidden
            className={`w-4 shrink-0 text-center font-bold ${CHECK_TONE[c.status]}`}
          >
            {CHECK_MARK[c.status].icon}
          </span>
          <span className="min-w-0">
            <span className="sr-only">{CHECK_MARK[c.status].words}: </span>
            <span className={c.status === 'skipped' ? 'text-faint' : ''}>
              {c.label}
            </span>
            {c.showDetail && (
              <span className="block break-words text-xs text-faint">
                {c.detail}
              </span>
            )}
          </span>
        </li>
      ))}
    </ul>
  )
}

/**
 * How often the Textile card re-checks an unconfirmed email, and the ceiling
 * it backs off to while the venue can't be reached.
 */
const RFQ_POLL_MS = 5_000
const RFQ_POLL_MAX_MS = 120_000

function RfqCard({
  botName,
  loaded,
  pendingPatch,
  editable,
  onConnected,
}: {
  botName: string
  loaded: Settings
  pendingPatch: Record<string, unknown>
  editable: boolean
  onConnected: (settings: Settings, message: string) => void
}) {
  const [connecting, setConnecting] = useState(false)
  const [migrating, setMigrating] = useState(false)
  const [connectError, setConnectError] = useState<string | null>(null)
  const [enrollment, setEnrollment] = useState<{
    makerSlug: string
    environment: string
    corridors: string[]
    flagged?: boolean
  } | null>(null)
  const [contactEmail, setContactEmail] = useState('')
  const [sending, setSending] = useState(false)
  const [checking, setChecking] = useState(false)
  const [emailVerified, setEmailVerified] = useState<boolean | null>(null)
  const [venueMessage, setVenueMessage] = useState<string | null>(null)
  const [pollMs, setPollMs] = useState(RFQ_POLL_MS)
  const [polls, setPolls] = useState(0)
  const checkInFlight = useRef(false)

  const ga = loaded.rfqDefaultUnlocked
  const connected = loaded.rfqApiKeySet && loaded.rfqMakerId.trim() !== ''
  const onBook = loaded.bookEnabled

  async function connect() {
    setConnecting(true)
    setConnectError(null)
    try {
      const res = await api.enrollRfq(botName)
      setEnrollment(res.enrollment ?? null)
      onConnected(res.settings, res.message)
    } catch (e) {
      setConnectError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setConnecting(false)
    }
  }

  // Connect writes rfq_enabled=false when the venue returned no corridor
  // (flagged, or no RFQ pair on this chain). Token match is enough once live.
  const live = connected && loaded.rfqEnabled
  const waiting = connected && !live
  const makerFlagged = enrollment?.flagged === true

  async function sendVerifyEmail() {
    setSending(true)
    setConnectError(null)
    setVenueMessage(null)
    try {
      const res = await api.verifyRfqEmail(botName, {
        contactEmail: contactEmail.trim(),
      })
      setEmailVerified(res.emailVerified)
      setVenueMessage(res.message)
    } catch (e) {
      setConnectError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setSending(false)
    }
  }

  /**
   * Ask the panel what Textile says. `background` is the poll: no spinner, and
   * it neither clears nor raises the banner, so a send error the operator is
   * reading stays put and a venue blip only stretches the next wait.
   * One check at a time: two landing after the click would both seat the bot.
   */
  async function checkStatus(background = false) {
    if (checkInFlight.current) return
    checkInFlight.current = true
    if (!background) {
      setChecking(true)
      setConnectError(null)
      setVenueMessage(null)
    }
    try {
      const res = await api.checkRfqStatus(botName)
      setEmailVerified(res.emailVerified)
      setVenueMessage(res.message)
      setPollMs(RFQ_POLL_MS)
      if (res.contactEmail && !contactEmail.trim()) {
        setContactEmail(res.contactEmail)
      }
      if (res.enrollment) setEnrollment(res.enrollment)
      if (res.settings) onConnected(res.settings, res.message)
    } catch (e) {
      if (background) setPollMs((ms) => Math.min(ms * 2, RFQ_POLL_MAX_MS))
      else setConnectError(e instanceof ApiError ? e.message : String(e))
    } finally {
      checkInFlight.current = false
      if (!background) setChecking(false)
      setPolls((n) => n + 1)
    }
  }

  // Poll while the only thing missing is the click on the email link, so the
  // card flips to live without a Check status press. Never once Textile says
  // confirmed: from there rfq/status seats the bot, which rewrites the config
  // and restarts a running bot, so that call happens once, not on a timer.
  // A blocked maker has nothing to wait for. Re-armed after every check.
  const awaitingEmail = waiting && !makerFlagged && emailVerified !== true && editable
  useEffect(() => {
    if (!awaitingEmail || sending || checking) return
    const timer = window.setTimeout(() => void checkStatus(true), pollMs)
    return () => clearTimeout(timer)
    // checkStatus is recreated every render; `polls` re-arms after each check.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [awaitingEmail, sending, checking, pollMs, polls])

  async function switchToRfqOnly() {
    setMigrating(true)
    setConnectError(null)
    try {
      // Same patch the Save button would send, plus the book off. Replacing
      // draft from the server response would otherwise drop unsaved edits.
      const res = await api.saveSettings(botName, {
        ...pendingPatch,
        bookEnabled: false,
      })
      onConnected(res.settings, res.message)
    } catch (e) {
      setConnectError(e instanceof ApiError ? e.message : String(e))
    } finally {
      setMigrating(false)
    }
  }

  return (
    <Card title="Textile connection">
      <div className="space-y-4">
        {ga && onBook && (
          <Banner tone="warning">
            This bot still posts a public ladder nobody sees on Swap. Switch to
            RFQ only — it will stop resting unused book orders and quote Swap
            with its full inventory.
            {live ? (
              <span className="mt-3 block">
                <Button
                  variant="primary"
                  busy={migrating}
                  disabled={!editable}
                  onClick={() => void switchToRfqOnly()}
                >
                  Switch to RFQ only
                </Button>
              </span>
            ) : (
              <span className="mt-2 block text-xs">
                {waiting
                  ? makerFlagged
                    ? 'Textile has blocked this maker. You will not receive Swap quotes until they unblock you.'
                    : 'Confirm your email address below to finish the switch.'
                  : 'Connect below to finish the switch.'}
              </span>
            )}
          </Banner>
        )}

        {/* No on/off switch: answering quote requests is what a bot is for.
            `rfq_enabled` still exists in the config, but the venue flow owns
            it (Connect and the email confirmation turn it on; a flagged maker
            turns it off), never a click here. Stop the bot to stop quoting. */}
        {waiting ? (
          <Banner tone="warning">
            Registered
            {enrollment
              ? ` as ${enrollment.makerSlug} (${enrollment.environment})`
              : ''}
            .{' '}
            {makerFlagged
              ? 'Textile has blocked this maker. You will not receive Swap quotes.'
              : emailVerified
                ? 'Your address is confirmed. Press Check status to pick the seats up.'
                : 'Confirm your email address below. That is the only step left — no Swap quotes until you do.'}
          </Banner>
        ) : live ? null : (
          <Banner tone="warning">
            {ga
              ? 'Not connected. This bot will not quote until you connect to Textile.'
              : 'Not connected. Connect to start answering Swap quote requests.'}
          </Banner>
        )}

        {connectError && <Banner tone="danger">{connectError}</Banner>}
        {venueMessage && !connectError && (
          <Banner tone={emailVerified ? 'success' : 'info'}>
            {venueMessage}
          </Banner>
        )}

        {waiting && !makerFlagged && (
          <div className="space-y-3 rounded-lg border border-line-soft p-3">
            <p className="text-sm font-bold">Confirm your email</p>
            <p className="text-xs text-faint">
              Use an address you own. Clicking the link we send seats this bot
              on every Swap pair, on every chain, including pairs Textile lists
              later. Sending again to the same address resends the link.
            </p>
            <Field label="Email">
              <Input
                type="email"
                value={contactEmail}
                disabled={!editable || sending}
                placeholder="you@desk.com"
                autoComplete="email"
                onChange={(e) => setContactEmail(e.target.value)}
              />
            </Field>
            <div className="flex flex-wrap gap-2">
              <Button
                variant="primary"
                busy={sending}
                disabled={!editable || !contactEmail.trim()}
                onClick={() => void sendVerifyEmail()}
              >
                Send the confirmation link
              </Button>
              <Button
                variant="secondary"
                busy={checking}
                disabled={!editable}
                onClick={() => void checkStatus()}
              >
                Check status
              </Button>
            </div>
          </div>
        )}

        {!connected && (
          <Button
            variant="primary"
            busy={connecting}
            disabled={!editable}
            onClick={() => void connect()}
          >
            {ga && onBook ? 'Connect and switch to RFQ' : 'Connect to Textile'}
          </Button>
        )}

      </div>
    </Card>
  )
}

/**
 * Optional backup RPCs under the primary. The bot tries them in this order
 * when the one before can't be reached, and only uses one that serves the
 * bot's chain. Blank rows are dropped on save.
 */
function RpcFallbackFields({
  urls,
  disabled,
  onChange,
}: {
  urls: string[]
  disabled: boolean
  onChange: (urls: string[]) => void
}) {
  return (
    <div>
      <span className="mb-1 block text-sm font-bold">Fallback RPC URLs</span>
      {urls.length > 0 && (
        <ol className="mb-2 space-y-2">
          {urls.map((url, i) => (
            <li key={i} className="flex items-center gap-2">
              <span className="w-5 shrink-0 text-right text-xs text-faint">{i + 1}.</span>
              <Input
                aria-label={`Fallback RPC ${i + 1}`}
                placeholder="https://"
                value={url}
                disabled={disabled}
                onChange={(e) => onChange(setFallback(urls, i, e.target.value))}
              />
              <Button
                variant="ghost"
                disabled={disabled}
                aria-label={`Remove fallback RPC ${i + 1}`}
                onClick={() => onChange(removeFallback(urls, i))}
              >
                Remove
              </Button>
            </li>
          ))}
        </ol>
      )}
      {canAddFallback(urls) && (
        <Button
          variant="secondary"
          disabled={disabled}
          onClick={() => onChange(addFallback(urls))}
        >
          Add fallback RPC
        </Button>
      )}
      <span className="mt-1 block text-xs text-faint">
        Optional, up to {MAX_RPC_FALLBACKS}. Used in order when the RPC above stops answering.
        Each must be on this bot's chain.
      </span>
    </div>
  )
}

/**
 * Only the fields that changed, plus the pool index the API needs. Shared with
 * the Textile overrides under Tools, which edit the `rfq*` keys the same way.
 */
export function changedFields(
  loaded: Settings,
  draft: Settings,
  rfqApiKey = '',
): Record<string, unknown> {
  // The pair goes with the index: the panel refuses a multi-corridor write
  // whose index has been renumbered by someone else's add or remove.
  const editing = loaded.pools.find((p) => p.index === loaded.poolIndex)
  const patch: Record<string, unknown> = {
    pool: loaded.poolIndex,
    collateral: editing?.collateral ?? loaded.pair.collateral,
    debt: editing?.debt ?? loaded.pair.debt,
  }
  const keys: (keyof Settings)[] = [
    'rpcUrl',
    'rpcFallbackUrls',
    'feedUrl',
    'buy',
    'sell',
    'minSpreadBps',
    'takerEnabled',
    'ttlSecs',
    'refreshThresholdBps',
    'twapWindowSecs',
    'twapMaxDeviationBps',
    'leanEnabled',
    'leanShadow',
    'leanFloorBps',
    'leanBaseBps',
    'leanWideBps',
    'rfqEnabled',
    'rfqUrl',
    'rfqMakerId',
    'rfqValidationContract',
    'rfqCorridor',
    'bookEnabled',
    // Not `vaultAddress`: moving onto or off a vault re-enrolls the bot with
    // Textile, so it goes through Trade from a vault, never a plain save.
  ]
  for (const key of keys) {
    if (JSON.stringify(loaded[key]) !== JSON.stringify(draft[key])) {
      patch[key] = draft[key]
    }
  }
  const key = rfqApiKey.trim()
  if (key) patch.rfqApiKey = key
  return patch
}
