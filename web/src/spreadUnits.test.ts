import { describe, expect, it } from 'vitest'
import {
  absoluteUnit,
  formatRate,
  pairSymbols,
  sideQuote,
  quoteWording,
  sideText,
  switchUnit,
} from './spreadUnits'

// The feed publishes USDT per cNGN; 1530 cNGN per USDT.
const MID = 1 / 1530

describe('pairSymbols', () => {
  it('reads catalog and stamped labels', () => {
    expect(pairSymbols('cNGN / USDT')).toEqual({ collateral: 'cNGN', debt: 'USDT' })
    expect(pairSymbols('cNGN → USDT')).toEqual({ collateral: 'cNGN', debt: 'USDT' })
  })
  it('reads the double arrow the newer registry rows use', () => {
    expect(pairSymbols('wCOP ↔ USDT')).toEqual({ collateral: 'wCOP', debt: 'USDT' })
    expect(absoluteUnit('wCOP ↔ USDT')).toBe('wCOP per USDT')
    // Collateral first, whichever side the dollar is on.
    expect(absoluteUnit('USDT ↔ cNGN')).toBe('USDT per cNGN')
  })
  it('takes every separator the panel backend does', () => {
    for (const separator of ['/', '↔', '⇄', '<->', '→', '->'])
      expect(pairSymbols(`wMXN ${separator} USDT`)).toEqual({ collateral: 'wMXN', debt: 'USDT' })
  })
  it('gives up on an address label', () => {
    expect(pairSymbols('0x1234…abcd / 0x5678…ef01')).toBeNull()
    expect(absoluteUnit('0x1234…abcd / 0x5678…ef01')).toBe('collateral per debt')
  })
})

describe('quoteWording', () => {
  const pair = { collateral: 'cNGN', debt: 'USDT' }
  it('prices the debt on a forward pool, where the feed reads under 1', () => {
    // 1,510.39 cNGN per USDT, published as USDT per cNGN.
    expect(quoteWording(pair, 1 / 1510.39)).toEqual({
      pricesDebt: true,
      priced: 'USDT',
      counted: 'cNGN',
      unit: 'cNGN per USDT',
    })
  })
  it('leaves a reversed pool the way its feed already reads', () => {
    // The same market as USDT / cNGN: collateral USDT, debt cNGN.
    expect(quoteWording({ collateral: 'USDT', debt: 'cNGN' }, 1510.39)).toEqual({
      pricesDebt: false,
      priced: 'USDT',
      counted: 'cNGN',
      unit: 'cNGN per USDT',
    })
  })
  it('falls back to the generic unit without symbols', () => {
    expect(quoteWording(null, 0.5).unit).toBe('collateral per debt')
    expect(quoteWording(null, 2).unit).toBe('debt per collateral')
  })
})

describe('sideText', () => {
  it('names the token the rate prices, and the bot\'s side of it', () => {
    // The rate is wCOP per USDT, so it prices USDT: the bot buying wCOP is
    // the bot selling USDT.
    expect(sideText('buy', 'USDT', true)).toEqual({
      label: 'Spread when the bot sells USDT',
      hint: 'A taker is buying USDT. How much more than the mid the bot charges for it.',
    })
    expect(sideText('sell', 'USDT', true)).toEqual({
      label: 'Spread when the bot buys USDT',
      hint: 'A taker is selling USDT. How much less than the mid the bot pays for it.',
    })
  })
  it('stays on the collateral when the rate prices that', () => {
    expect(sideText('buy', 'wCOP')).toEqual({
      label: 'Spread when the bot buys wCOP',
      hint: 'A taker is selling wCOP. How much less than the mid the bot pays for it.',
    })
    expect(sideText('sell', 'wCOP')).toEqual({
      label: 'Spread when the bot sells wCOP',
      hint: 'A taker is buying wCOP. How much more than the mid the bot charges for it.',
    })
  })
  it('still names the bot on a pool with no symbols', () => {
    expect(sideText('buy', null).label).toBe('Spread when the bot buys the collateral')
    expect(sideText('sell', null, true).label).toBe('Spread when the bot buys the debt token')
  })
})

describe('sideQuote', () => {
  it('moves the rate by the absolute offset on each side', () => {
    const buy = sideQuote('buy', { kind: 'abs', value: '1' }, MID, '')!
    const sell = sideQuote('sell', { kind: 'abs', value: '1' }, MID, '')!
    expect(buy.rate).toBeCloseTo(1531, 9)
    expect(sell.rate).toBeCloseTo(1529, 9)
    expect(buy.bps).toBeCloseTo(6.53, 2)
    expect(sell.bps).toBeCloseTo(6.54, 2)
    expect(buy.floored || sell.floored).toBe(false)
  })

  it('reads bps the way the bot does', () => {
    const buy = sideQuote('buy', { kind: 'bps', value: '5' }, MID, '')!
    expect(buy.bps).toBeCloseTo(5, 9)
    expect(buy.rate).toBeCloseTo(1530 / 0.9995, 6)
  })

  it('floors an absolute side once it gets thinner than the minimum', () => {
    const weak = 1 / 3000
    const quote = sideQuote('sell', { kind: 'abs', value: '1' }, weak, '5')!
    expect(quote.floored).toBe(true)
    expect(quote.bps).toBeCloseTo(5, 9)
    // At 1530 the offset is already wider than 5 bps, so it stands.
    expect(sideQuote('sell', { kind: 'abs', value: '1' }, MID, '5')!.floored).toBe(false)
  })

  it('never floors a bps side', () => {
    expect(sideQuote('buy', { kind: 'bps', value: '2' }, MID, '5')!.bps).toBeCloseTo(2, 9)
  })

  it('has nothing to show for an empty value, a bad mid or an ask past the mid', () => {
    expect(sideQuote('buy', { kind: 'abs', value: '' }, MID, '')).toBeNull()
    expect(sideQuote('buy', { kind: 'abs', value: '1' }, 0, '')).toBeNull()
    expect(sideQuote('sell', { kind: 'abs', value: '2000' }, MID, '5')).toBeNull()
  })
})

describe('switchUnit', () => {
  it('keeps the quote where it was', () => {
    const abs = switchUnit('sell', { kind: 'bps', value: '5' }, MID, '')
    expect(abs.kind).toBe('abs')
    const before = sideQuote('sell', { kind: 'bps', value: '5' }, MID, '')!
    const after = sideQuote('sell', abs, MID, '')!
    expect(after.rate).toBeCloseTo(before.rate, 2)
  })

  it('rounds bps up to a hundredth so the side is never tighter', () => {
    // 1 cNGN above 1530 is 6.5402 bps on the ask.
    const bps = switchUnit('sell', { kind: 'abs', value: '1' }, MID, '')
    expect(bps).toEqual({ kind: 'bps', value: '6.55' })
  })

  it('turns 0.224 cNGN at 1,493.3 into about 1.5 bps, rounded up', () => {
    const mid = 1 / 1493.3
    // Ask: 0.224 / (1493.3 - 0.224) = 1.50026 bps. Bid: 0.224 / (1493.3 + 0.224) = 1.49980.
    expect(switchUnit('sell', { kind: 'abs', value: '0.224' }, mid, '')).toEqual({
      kind: 'bps',
      value: '1.51',
    })
    expect(switchUnit('buy', { kind: 'abs', value: '0.224' }, mid, '')).toEqual({
      kind: 'bps',
      value: '1.5',
    })
  })

  it('brings a bps side back within a hundredth of a bp, never tighter', () => {
    // The absolute leg keeps four significant digits, so a round trip can
    // land a hair wide; rounding to whole bps used to turn 2 into 3.
    for (const value of ['2', '1.5', '25']) {
      for (const side of ['buy', 'sell'] as const) {
        const abs = switchUnit(side, { kind: 'bps', value }, MID, '')
        const back = switchUnit(side, abs, MID, '')
        expect(back.kind).toBe('bps')
        expect(Number(back.value)).toBeGreaterThanOrEqual(Number(value))
        expect(Number(back.value)).toBeLessThanOrEqual(Number(value) + 0.01)
      }
    }
  })

  it('converts a floored side from the floor it quotes at, not the bare offset', () => {
    // At 3000, 1 cNGN is 3.3 bps; the 5 bps floor is what the side quotes.
    const weak = 1 / 3000
    expect(switchUnit('sell', { kind: 'abs', value: '1' }, weak, '5')).toEqual({
      kind: 'bps',
      value: '5',
    })
    expect(switchUnit('buy', { kind: 'abs', value: '1' }, weak, '5')).toEqual({
      kind: 'bps',
      value: '5',
    })
  })

  it('clears the value with no mid to convert at', () => {
    expect(switchUnit('buy', { kind: 'bps', value: '5' }, null, '')).toEqual({ kind: 'abs', value: '' })
  })
})

describe('formatRate', () => {
  it('formats local-per-dollar rates with two decimals', () => {
    expect(formatRate(1531)).toBe('1,531.00')
    expect(formatRate(0.00065359)).toBe('0.00065359')
  })
})
