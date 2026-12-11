import { createElement as h } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { allowanceLine } from './allowanceLine'
import { TokenRow } from './components/wizard/FundingRows'
import type { FundingToken } from './types'

/** USDT with 6 decimals, the bot set to quote 1,000. */
function usdt(over: Partial<FundingToken> = {}): FundingToken {
  return {
    role: 'stable',
    symbol: 'USDT',
    token: '0xdac17f958d2ee523a2206206994597c13d831ec7',
    decimals: 6,
    balance: '20000000000',
    balanceText: '20000',
    price: 1,
    priceSource: 'fixed',
    priceError: null,
    unpriceable: false,
    usd: 20000,
    funded: true,
    approvalNeeded: true,
    permit2Allowance: '1000000000',
    permit2Required: '1000000000',
    usesMaxLiquidity: false,
    approved: true,
    ...over,
  }
}

describe('allowanceLine', () => {
  it('says the allowance covers what the bot quotes', () => {
    const line = allowanceLine(usdt())
    expect(line?.tone).toBe('muted')
    expect(line?.text).toContain('1,000 USDT, covers the 1,000 USDT the bot quotes')
  })

  it('warns that a restart would fail once fills spend it below the bot size', () => {
    const line = allowanceLine(usdt({ permit2Allowance: '400000000', approved: false }))
    expect(line?.tone).toBe('warning')
    expect(line?.text).toContain('400 USDT, below the 1,000 USDT the bot quotes')
    expect(line?.text).toContain('After a restart, reboot or update, the bot stays stopped')
  })

  it('keeps the verdict but drops the amounts when balances are hidden', () => {
    const line = allowanceLine(usdt({ permit2Allowance: '400000000', approved: false }), true)
    expect(line?.text.replaceAll('Permit2', '')).not.toMatch(/\d/)
    expect(line?.text).toContain('below what the bot quotes')
  })

  it('calls an effectively unlimited allowance unlimited', () => {
    const max = (2n ** 256n - 1n).toString()
    expect(allowanceLine(usdt({ permit2Allowance: max }))?.text).toBe('Permit2 allowance: unlimited.')
  })

  it("says so when the read failed, and says nothing for a token the bot doesn't spend", () => {
    const failed = allowanceLine(usdt({ permit2Allowance: null, approved: null }))
    expect(failed).toEqual({ tone: 'warning', text: "Permit2 allowance: couldn't read it." })
    expect(allowanceLine(usdt({ approvalNeeded: false }))).toBeNull()
  })

  it("warns that a side quoting its whole balance won't start on a capped allowance", () => {
    const line = allowanceLine(
      usdt({ usesMaxLiquidity: true, permit2Required: null, approved: false }),
    )
    expect(line?.tone).toBe('warning')
    expect(line?.text).toContain('quotes its whole balance')
  })
})

describe('TokenRow', () => {
  it('shows the allowance line only when asked', () => {
    expect(renderToStaticMarkup(h(TokenRow, { token: usdt() }))).not.toContain('Permit2')
    expect(renderToStaticMarkup(h(TokenRow, { token: usdt(), allowance: true }))).toContain(
      'Permit2 allowance',
    )
  })
})
