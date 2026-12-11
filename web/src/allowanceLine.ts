// The Funds tab's read-only line about a token's Permit2 allowance, for a
// custody wallet whose allowance is capped. Fills spend a capped allowance
// down, and the bot won't start (restart, reboot, image update) while it is
// below what the bot quotes, so that is the one thing the line has to say.

import { formatAtomic } from './format'
import type { FundingToken } from './types'

export interface AllowanceLine {
  tone: 'muted' | 'warning'
  text: string
}

/** At or above this an allowance caps nothing: the bot's own preflight reads it as unlimited. */
const UNLIMITED = 2n ** 255n

function isUnlimited(atomic: string): boolean {
  return /^\d+$/.test(atomic) && BigInt(atomic) >= UNLIMITED
}

/**
 * What to say about `t`'s allowance, or null for a token no enabled side
 * spends. With `hidden`, the line keeps its verdict but drops the amounts, so
 * masking balances masks these too.
 */
export function allowanceLine(t: FundingToken, hidden = false): AllowanceLine | null {
  if (!t.approvalNeeded) return null
  const amount = (atomic: string) => `${formatAtomic(atomic, t.decimals)} ${t.symbol}`
  const allowance = t.permit2Allowance
  if (allowance === null) {
    return { tone: 'warning', text: "Permit2 allowance: couldn't read it." }
  }
  if (isUnlimited(allowance)) {
    return { tone: 'muted', text: 'Permit2 allowance: unlimited.' }
  }
  const current = hidden ? 'Permit2 allowance' : `Permit2 allowance ${amount(allowance)}`
  if (t.usesMaxLiquidity) {
    return {
      tone: 'warning',
      text: `${current}. This side quotes its whole balance, so the bot won't start with a capped allowance.`,
    }
  }
  const required = t.permit2Required
  const quotes = required === null || hidden ? 'what the bot quotes' : `the ${amount(required)} the bot quotes`
  if (t.approved === true) {
    return { tone: 'muted', text: `${current}, covers ${quotes}.` }
  }
  if (t.approved === false) {
    return {
      tone: 'warning',
      text: `${current}, below ${quotes}. After a restart, reboot or update, the bot stays stopped until it's raised.`,
    }
  }
  return { tone: 'warning', text: `${current}. Couldn't tell whether it covers ${quotes}.` }
}
