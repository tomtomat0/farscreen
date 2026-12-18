/** Security predicates: which pages may talk to us and which links we open. */

/** Hosts the app links to for help. Exact host names only. */
export const HELP_HOSTS: ReadonlySet<string> = new Set([
  'support.microsoft.com', 'learn.microsoft.com', 'ffmpeg.org', 'www.ffmpeg.org', 'www.gyan.dev', 'github.com',
  'support.google.com', 'support.apple.com',
])

/** Normalised URL when `url` may be opened in the default browser, else null. */
export function allowedExternalUrl(url: unknown): string | null {
  if (typeof url !== 'string' || url.length > 2048) return null
  let parsed: URL
  try {
    parsed = new URL(url)
  } catch {
    return null
  }
  if (parsed.protocol !== 'https:' || parsed.username || parsed.password || parsed.port) return null
  return HELP_HOSTS.has(parsed.hostname) ? parsed.href : null
}

/** True when `url` is our own UI page (`pageUrl` without query), whatever its query or fragment. */
export function isOwnPage(url: string | undefined, pageUrl: string): boolean {
  if (!url) return false
  try {
    const a = new URL(url)
    const b = new URL(pageUrl)
    return a.protocol === b.protocol && a.host === b.host && a.pathname.toLowerCase() === b.pathname.toLowerCase()
  } catch {
    return false
  }
}
