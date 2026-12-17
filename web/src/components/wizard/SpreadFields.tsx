// The body of the Spread step: the two spread fields, the quick picks and the
// worked example. No footer, so both wizard paths can put their own buttons
// under it and neither can drift from the other's wording.
//
// Spreads are per corridor. On a bot that already quotes something else, the
// numbers here apply to the new corridor alone.

import { SpreadField } from '../SettingsForm'
import { BPS_LIMIT, SPREAD_BANDS, SpreadExample, parseBps } from '../SpreadExample'
import { sideText } from '../../spreadUnits'
import type { Spread } from '../../types'
import { useFeedMid } from './useFeedMid'

export interface Spreads {
  buy: Spread
  sell: Spread
}

// Same parser as the worked example, plus the backend's own bound: a buy
// spread at or above 10,000 bps prices the bid at zero and the write is
// refused. Both checks here so the operator finds out on this step.
export function spreadsOk(s: Spreads): boolean {
  const buy = parseBps(s.buy.value)
  return buy !== null && buy < BPS_LIMIT && parseBps(s.sell.value) !== null
}

export default function SpreadFields({
  spreads,
  symbols,
  feedUrl,
  onChange,
}: {
  spreads: Spreads
  /** The pair's symbols, when they are known. Null for a custom corridor. */
  symbols: { base: string; quote: string } | null
  /**
   * The price feed the Sources step settled on, so the example can show the
   * real mid. Null keeps the example on its round notional.
   */
  feedUrl: string | null
  onChange: (next: Spreads) => void
}) {
  const feed = useFeedMid(feedUrl)
  // Which token the rate prices, the same rule the settings form uses: on a
  // forward corridor (cNGN / USDT) the readable rate is cNGN per USDT, so it
  // prices the quote and the bot buying the base IS the bot selling the
  // quote. A reversed corridor is already quoted that way up and prices the
  // base. Before the feed answers, the common shape is the safe guess.
  const pricesQuote = feed.status === 'ok' ? feed.mid.price <= 1 : true
  const named = (pricesQuote ? symbols?.quote : symbols?.base) ?? null
  const buyText = sideText('buy', named, pricesQuote)
  const sellText = sideText('sell', named, pricesQuote)
  return (
    <>
      {/* Bid first, then ask, so the two rates read low to high. On a forward
          corridor the bot's sell-base side is its bid for the quote and
          leads; on a reversed one its buy-base side is. */}
      <div className="mt-4 grid grid-cols-1 gap-4 sm:grid-cols-2">
        {[pricesQuote ? 'sell' : 'buy', pricesQuote ? 'buy' : 'sell'].map((key) => {
          const side = key as 'buy' | 'sell'
          const text = side === 'buy' ? buyText : sellText
          return (
            <SpreadField
              key={side}
              label={text.label}
              hint={text.hint}
              value={spreads[side]}
              disabled={false}
              onChange={(v) => onChange({ ...spreads, [side]: v })}
            />
          )
        })}
      </div>
      {/* Quick picks: a word instead of a number, for an operator who doesn't
          think in bps. Each sets both sides to the same per-side value; the
          example below adds the two up. */}
      <div className="mt-3 flex flex-wrap items-center gap-2 text-xs text-muted">
        <span>Quick pick:</span>
        {SPREAD_BANDS.map((band) => {
          const active =
            parseBps(spreads.buy.value) === band.bps &&
            parseBps(spreads.sell.value) === band.bps
          return (
            <button
              key={band.name}
              type="button"
              onClick={() =>
                onChange({
                  buy: { kind: 'bps', value: String(band.bps) },
                  sell: { kind: 'bps', value: String(band.bps) },
                })
              }
              className={`rounded-full px-3 py-1 text-sm ${
                active ? 'bg-accent text-on-accent' : 'bg-hover text-muted'
              }`}
            >
              {band.name} · {band.bps} bps each side
            </button>
          )
        })}
      </div>
      <SpreadExample
        buy={spreads.buy}
        sell={spreads.sell}
        base={symbols?.base ?? null}
        quote={symbols?.quote ?? null}
        feed={feed}
      />
    </>
  )
}
