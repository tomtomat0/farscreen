/**
 * Comparisons of file URLs made by Node with those Chromium reports. pathToFileURL keeps the drive
 * letter as given ('file:///c:/…', e.g. when started from a shell in 'c:\…'), Chromium writes it
 * in capitals ('file:///C:/…'). Windows paths ignore case anyway, so these do too.
 */
function pathKey(url: string): string | null {
  try {
    const parsed = new URL(url)
    return parsed.protocol === 'file:' ? `${parsed.host}${parsed.pathname}`.toLowerCase() : null
  } catch {
    return null
  }
}

/** True when `url` is the file `fileUrl`, whatever its query or fragment. */
export function isSameFile(url: string, fileUrl: string): boolean {
  const a = pathKey(url)
  return a !== null && a === pathKey(fileUrl)
}

/** True when `url` is a file inside the folder `dirUrl` (which ends with a slash). */
export function isInsideDir(url: string, dirUrl: string): boolean {
  const a = pathKey(url)
  const dir = pathKey(dirUrl)
  return a !== null && dir !== null && dir.endsWith('/') && a.startsWith(dir)
}
