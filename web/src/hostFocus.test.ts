import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { HOST_FOCUS_RESEND_MS, hostFocusMessage, panelFocused, watchHostFocus } from './hostFocus'

function fakeWindow(state: { hidden: boolean; focused: boolean }) {
  const winListeners = new Map<string, Set<() => void>>()
  const docListeners = new Map<string, Set<() => void>>()
  const on = (m: Map<string, Set<() => void>>) => (type: string, fn: () => void) => {
    if (!m.has(type)) m.set(type, new Set())
    m.get(type)!.add(fn)
  }
  const off = (m: Map<string, Set<() => void>>) => (type: string, fn: () => void) => {
    m.get(type)?.delete(fn)
  }
  const win = {
    addEventListener: on(winListeners),
    removeEventListener: off(winListeners),
    setInterval: (fn: () => void, ms: number) => setInterval(fn, ms),
    clearInterval: (id: number) => clearInterval(id),
    setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms),
  } as unknown as Parameters<typeof watchHostFocus>[0]
  const doc = {
    get hidden() {
      return state.hidden
    },
    hasFocus: () => state.focused,
    addEventListener: on(docListeners),
    removeEventListener: off(docListeners),
  } as unknown as Parameters<typeof watchHostFocus>[1]
  const fire = (type: string) => {
    winListeners.get(type)?.forEach((fn) => fn())
    docListeners.get(type)?.forEach((fn) => fn())
  }
  const count = () =>
    [...winListeners.values(), ...docListeners.values()].reduce((n, s) => n + s.size, 0)
  return { win, doc, fire, count }
}

describe('panelFocused', () => {
  it('needs the window visible and focused', () => {
    expect(panelFocused({ hidden: false, hasFocus: () => true })).toBe(true)
    expect(panelFocused({ hidden: false, hasFocus: () => false })).toBe(false)
    expect(panelFocused({ hidden: true, hasFocus: () => true })).toBe(false)
  })
})

describe('watchHostFocus', () => {
  beforeEach(() => vi.useFakeTimers())
  afterEach(() => vi.useRealTimers())

  it('posts the state at once, on blur and focus, and on a timer', async () => {
    const state = { hidden: false, focused: true }
    const page = fakeWindow(state)
    const post = vi.fn()
    const stop = watchHostFocus(page.win, page.doc, post)
    expect(post).toHaveBeenLastCalledWith(hostFocusMessage(true))

    state.focused = false
    page.fire('blur')
    await vi.advanceTimersByTimeAsync(0)
    expect(post).toHaveBeenLastCalledWith(hostFocusMessage(false))

    state.focused = true
    page.fire('focus')
    await vi.advanceTimersByTimeAsync(0)
    expect(post).toHaveBeenLastCalledWith(hostFocusMessage(true))

    const before = post.mock.calls.length
    await vi.advanceTimersByTimeAsync(HOST_FOCUS_RESEND_MS)
    expect(post.mock.calls.length).toBe(before + 1)
    stop()
  })

  it('reads focus after a blur settles, so clicking into the frame stays focused', async () => {
    const state = { hidden: false, focused: true }
    const page = fakeWindow(state)
    const post = vi.fn()
    watchHostFocus(page.win, page.doc, post)
    page.fire('blur') // focus moved into the iframe; the document still has it
    await vi.advanceTimersByTimeAsync(0)
    expect(post).toHaveBeenLastCalledWith(hostFocusMessage(true))
  })

  it('cleans up every listener and the timer', async () => {
    const page = fakeWindow({ hidden: false, focused: true })
    const post = vi.fn()
    const stop = watchHostFocus(page.win, page.doc, post)
    stop()
    expect(page.count()).toBe(0)
    const calls = post.mock.calls.length
    await vi.advanceTimersByTimeAsync(HOST_FOCUS_RESEND_MS * 3)
    expect(post.mock.calls.length).toBe(calls)
  })
})
