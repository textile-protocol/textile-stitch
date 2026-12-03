/**
 * Tell the framed data room whether anyone is looking at the panel.
 *
 * The stitch dashboard iframe polls the data room every 30s, and Render bills
 * the data room by the byte. A panel left open behind other windows all day
 * doesn't need that, but an iframe can't see whether its host window has
 * focus. So the panel posts it, and the dashboard slows to one read every
 * 5 minutes while unfocused (hostFocusAttention in the data room's
 * static/poll.js).
 */
export const HOST_FOCUS_SOURCE = 'textile-stitch-panel'
export const HOST_FOCUS_TYPE = 'host-focus'
/** Re-sent on a timer too, so a frame that loads late or misses an event catches up. */
export const HOST_FOCUS_RESEND_MS = 15_000

export type HostFocusMessage = {
  source: typeof HOST_FOCUS_SOURCE
  type: typeof HOST_FOCUS_TYPE
  focused: boolean
}

export function hostFocusMessage(focused: boolean): HostFocusMessage {
  return { source: HOST_FOCUS_SOURCE, type: HOST_FOCUS_TYPE, focused }
}

/** Focused means visible and the window holds focus. Focus inside the iframe still counts. */
export function panelFocused(doc: Pick<Document, 'hidden' | 'hasFocus'>): boolean {
  return !doc.hidden && doc.hasFocus()
}

type Win = Pick<Window, 'addEventListener' | 'removeEventListener' | 'setInterval' | 'clearInterval' | 'setTimeout'>
type Doc = Pick<Document, 'hidden' | 'hasFocus' | 'addEventListener' | 'removeEventListener'>

/**
 * Call `post` with the panel's focus state now, on every focus change, and
 * every HOST_FOCUS_RESEND_MS. Returns the cleanup.
 */
export function watchHostFocus(win: Win, doc: Doc, post: (m: HostFocusMessage) => void): () => void {
  const send = () => post(hostFocusMessage(panelFocused(doc)))
  // On blur, focus is still moving (possibly into the iframe), so read it once it has landed.
  const sendSoon = () => {
    win.setTimeout(send, 0)
  }
  win.addEventListener('focus', sendSoon)
  win.addEventListener('blur', sendSoon)
  doc.addEventListener('visibilitychange', sendSoon)
  const timer = win.setInterval(send, HOST_FOCUS_RESEND_MS)
  send()
  return () => {
    win.removeEventListener('focus', sendSoon)
    win.removeEventListener('blur', sendSoon)
    doc.removeEventListener('visibilitychange', sendSoon)
    win.clearInterval(timer)
  }
}
