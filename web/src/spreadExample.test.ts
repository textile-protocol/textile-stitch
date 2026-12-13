import { describe, expect, it } from 'vitest'
import { parseBps } from './components/SpreadExample'

describe('parseBps', () => {
  it('reads whole and fractional bps', () => {
    expect(parseBps('2')).toBe(2)
    expect(parseBps(' 1.5 ')).toBe(1.5)
    expect(parseBps('0')).toBe(0)
    expect(parseBps('0.25')).toBe(0.25)
    expect(parseBps('4294967295')).toBe(4_294_967_295)
  })

  it('refuses what the backend refuses', () => {
    for (const v of ['', '-1', '-0', '1.', '.5', '1e3', 'inf', 'Infinity', 'NaN', '+1', '1,5', '1.2.3', '4294967296']) {
      expect(parseBps(v), v).toBeNull()
    }
  })
})
