/**
 * Which Electron display a `screen:…` source id stood for when it was last enumerated. Source ids
 * are positional: after a display is unplugged the same id can mean another one, which must never
 * be captured in its place.
 */
const displayIds = new Map<string, string>()

export function rememberDisplays(sources: Array<{ id: string; display_id: string }>): void {
  displayIds.clear()
  for (const source of sources) if (source.display_id) displayIds.set(source.id, source.display_id)
}

/** The display `sourceId` stands for now, if it is a known screen. */
export function displayOf(sourceId: string): string | undefined {
  return displayIds.get(sourceId)
}

/**
 * `pinned`: the displays that running captures of `sourceId` were started on. Reopening such a
 * capture (after a mode change, say) is only right while the id still means one of them: the
 * latest enumeration alone cannot tell, it may already have moved the id to the next display.
 */
export function isDisplayGone(sourceId: string, attachedDisplayIds: string[], pinned: string[] = []): boolean {
  const known = displayIds.get(sourceId)
  if (pinned.length > 0) {
    return !pinned.some(pin => attachedDisplayIds.includes(pin) && (known === undefined || known === pin))
  }
  return known !== undefined && !attachedDisplayIds.includes(known)
}
