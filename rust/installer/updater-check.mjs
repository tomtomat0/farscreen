// Runs the update check of the Electron versions (electron-updater's own GitHubProvider, from
// node_modules) against a release feed and files on disk instead of GitHub. Nothing goes over the
// network: every request is answered from memory, an unknown one is a 404.
import { createRequire } from 'node:module'
import { createHash } from 'node:crypto'
import { join, resolve } from 'node:path'

export const OWNER = 'tomtomat0'
export const REPO = 'farscreen'

/** electron-updater's provider, semver and HttpError, from the project's node_modules. */
export function loadElectronUpdater(root) {
  const req = createRequire(join(resolve(root), 'node_modules', 'electron-updater', 'package.json'))
  return {
    version: req('./package.json').version,
    GitHubProvider: req('./out/providers/GitHubProvider.js').GitHubProvider,
    semver: req('semver'),
    HttpError: req('builder-util-runtime').HttpError,
  }
}

/** A releases.atom with one entry per tag, newest first, as GitHub writes it. */
export function atomFeed(tags) {
  const entries = tags.map(tag => `  <entry>
    <id>tag:github.com,2008:Repository/1/${tag}</id>
    <updated>2026-12-01T00:00:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/${OWNER}/${REPO}/releases/tag/${tag}"/>
    <title>${tag}</title>
    <content type="html">No content.</content>
  </entry>`)
  return `<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xml:lang="en-US">
  <id>tag:github.com,2008:https://github.com/${OWNER}/${REPO}/releases</id>
  <title>Release notes from ${REPO}</title>
${entries.join('\n')}
</feed>
`
}

/**
 * What an installed Electron copy of `currentVersion` does with `feed`: which release it picks,
 * the parsed update info, the files it would download, and whether it counts as newer.
 * `assets` maps `<tag>/<file name>` to file contents. Settings as in src/main/shell/updater.ts:
 * allowPrerelease when the current version has a pre-release part, no channel set.
 */
export async function electronUpdateCheck({ root, currentVersion, feed, assets }) {
  const { GitHubProvider, semver, HttpError } = loadElectronUpdater(root)
  const requests = []
  const executor = {
    async request(options) {
      const path = options.path ?? ''
      requests.push(`${options.hostname}${path}`)
      if (options.hostname === 'github.com' && path === `/${OWNER}/${REPO}/releases.atom`) return feed
      const m = new RegExp(`^/${OWNER}/${REPO}/releases/download/([^/]+)/([^/?]+)$`).exec(path)
      if (options.hostname === 'github.com' && m && assets.has(`${m[1]}/${m[2]}`)) return assets.get(`${m[1]}/${m[2]}`)
      throw new HttpError(404)
    },
  }
  const current = semver.parse(currentVersion)
  const updater = { allowPrerelease: currentVersion.includes('-'), currentVersion: current, channel: null, fullChangelog: false }
  const provider = new GitHubProvider({ provider: 'github', owner: OWNER, repo: REPO, releaseType: 'release' }, updater, {
    isUseMultipleRangeRequest: false,
    platform: 'win32',
    executor,
  })
  let info
  try {
    info = await provider.getLatestVersion()
  } catch (e) {
    return { error: e.code ?? e.message, requests }
  }
  const files = provider.resolveFiles(info)
  // AppUpdater.isUpdateAvailable without staging or minimum OS version: newer only, never back.
  const newer = semver.gt(info.version, current)
  return { tag: info.tag, info, files, newer, requests }
}

/** Base64 SHA-512, the form latest.yml and electron-updater use. */
export function sha512(bytes) {
  return createHash('sha512').update(bytes).digest('base64')
}
