// install.sh in the root of the repository, against a pretend release: curl, apt-get and the others
// are small stand-ins on a PATH of their own, so nothing is downloaded or installed.
import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const script = fileURLToPath(new URL('../../../install.sh', import.meta.url))
const skip = process.platform !== 'linux' && 'needs a Linux shell'
const version = '9.8.7-alpha.1'
const deb = `farscreen_${version}_amd64.deb`
const rpm = `farscreen-${version}-1.x86_64.rpm`
const tar = `farscreen-${version}-linux-x86_64.tar.gz`
const tools = ['sh', 'awk', 'base64', 'od', 'tr', 'sed', 'head', 'cut', 'sha512sum', 'mktemp', 'chmod', 'mkdir', 'tar', 'gzip', 'cat', 'cp', 'grep']

function setup(t, { managers = [], machine = 'x86_64', damage = '', manifest } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'farscreen-install-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const dir = name => (mkdirSync(join(root, name), { recursive: true }), join(root, name))
  const release = dir('release')
  const bin = dir('bin')
  const log = join(root, 'log')
  writeFileSync(log, '')
  const inner = dir(`make/farscreen-${version}`)
  writeFileSync(join(inner, 'install.sh'), 'echo "tar-install" >> "$LOG"\n')
  execFileSync('tar', ['-czf', join(release, tar), '-C', join(root, 'make'), `farscreen-${version}`])
  writeFileSync(join(release, deb), 'the deb')
  writeFileSync(join(release, rpm), 'the rpm')
  const entry = name => {
    const data = readFileSync(join(release, name))
    return `  - url: ${name}\n    sha512: ${createHash('sha512').update(data).digest('base64')}\n    size: ${data.length}\n`
  }
  writeFileSync(join(release, 'latest-linux.yml'), manifest ?? `version: ${version}\nfiles:\n${entry(deb)}${entry(rpm)}${entry(tar)}`)
  if (damage) writeFileSync(join(release, damage), 'something else')

  for (const tool of tools) symlinkSync(execFileSync('sh', ['-c', `command -v ${tool}`], { encoding: 'utf8' }).trim(), join(bin, tool))
  const fake = (name, body) => {
    writeFileSync(join(bin, name), `#!/bin/sh\n${body}\n`)
    chmodSync(join(bin, name), 0o755)
  }
  // Whatever rm this computer uses, found the way it is found outside.
  fake('rm', `PATH='${process.env.PATH}' exec rm "$@"`)
  fake('uname', `[ "$1" = -m ] && echo ${machine} || echo Linux`)
  fake('id', 'echo 1000')
  fake('sudo', 'echo "sudo $*" >> "$LOG"')
  fake('curl', 'while [ $# -gt 1 ]; do [ "$1" = -o ] && out=$2; shift; done; echo "get $1" >> "$LOG"; cp "$RELEASE/${1##*/}" "$out" 2>/dev/null || exit 22')
  for (const name of managers) fake(name, 'exit 1')
  return {
    release,
    run(...args) {
      const done = spawnSync(join(bin, 'sh'), [script, ...args], {
        encoding: 'utf8',
        env: { PATH: bin, HOME: root, LOG: log, RELEASE: release, TMPDIR: dir('tmp') }
      })
      const lines = readFileSync(log, 'utf8').split('\n').filter(Boolean)
      return { ...done, commands: lines.filter(l => !l.startsWith('get ')), urls: lines.filter(l => l.startsWith('get ')) }
    },
    left: () => execFileSync('ls', ['-A', dir('tmp')], { encoding: 'utf8' }).trim()
  }
}

test('apt gets the .deb, from the address of that version', { skip }, t => {
  const box = setup(t, { managers: ['apt-get', 'dpkg'] })
  const r = box.run()
  assert.equal(r.status, 0, r.stderr)
  assert.equal(r.commands[0], 'sudo apt-get update')
  assert.match(r.commands[1], new RegExp(`^sudo apt-get install -y /.*/${deb}$`))
  assert.match(r.urls[0], /releases\/latest\/download\/latest-linux\.yml$/)
  assert.match(r.urls[1], new RegExp(`releases/download/v${version}/${deb}$`))
  assert.equal(box.left(), '')
})

test('dnf and zypper get the .rpm', { skip }, t => {
  assert.match(setup(t, { managers: ['dnf'] }).run().commands[0], new RegExp(`^sudo dnf install -y --nogpgcheck /.*/${rpm}$`))
  assert.match(setup(t, { managers: ['zypper'] }).run().commands[0], new RegExp(`^sudo zypper .*install --allow-unsigned-rpm /.*/${rpm}$`))
})

test('other systems and --user get the .tar.gz without root', { skip }, t => {
  assert.deepEqual(setup(t).run().commands, ['tar-install'])
  assert.deepEqual(setup(t, { managers: ['apt-get', 'dpkg'] }).run('--user').commands, ['tar-install'])
})

test('a damaged file is not installed', { skip }, t => {
  const box = setup(t, { managers: ['apt-get', 'dpkg'], damage: deb })
  const r = box.run()
  assert.equal(r.status, 1)
  assert.match(r.stderr, /checksum is wrong/)
  assert.deepEqual(r.commands, [])
  assert.equal(box.left(), '')
})

test('a file without a checksum, or a strange version, is refused', { skip }, t => {
  const none = setup(t, { managers: ['dnf'], manifest: `version: ${version}\nfiles:\n` }).run()
  assert.equal(none.status, 1)
  assert.match(none.stderr, /no checksum/)
  const odd = setup(t, { manifest: 'version: ../../x\nfiles:\n' }).run()
  assert.equal(odd.status, 1)
  assert.equal(odd.urls.length, 1)
})

test('--dry-run installs nothing, --version asks for that one', { skip }, t => {
  const box = setup(t, { managers: ['apt-get', 'dpkg'] })
  const r = box.run('--dry-run', '--version', `v${version}`)
  assert.equal(r.status, 0, r.stderr)
  assert.deepEqual(r.commands, [])
  assert.match(r.urls[0], new RegExp(`releases/download/v${version}/latest-linux\\.yml$`))
  assert.equal(setup(t).run('--version', '1.0.0').status, 1)
})

test('no Linux release, another processor and an unknown option are told', { skip }, t => {
  const box = setup(t)
  rmSync(join(box.release, 'latest-linux.yml'))
  assert.match(box.run().stderr, /no Linux version was found/)
  const arm = setup(t, { machine: 'aarch64' }).run()
  assert.match(arm.stderr, /only for x86_64/)
  assert.equal(arm.urls.length, 0)
  assert.equal(setup(t).run('--nonsense').status, 1)
})

test('--uninstall uses the package manager or the copy below ~/.local', { skip }, t => {
  assert.match(setup(t).run('--uninstall').stderr, /not installed/)
  const box = setup(t)
  const own = join(box.release, '..', '.local', 'share', 'farscreen')
  mkdirSync(own, { recursive: true })
  writeFileSync(join(own, 'uninstall.sh'), 'echo "tar-uninstall" >> "$LOG"\n')
  assert.deepEqual(box.run('--uninstall').commands, ['tar-uninstall'])
  assert.ok(existsSync(own))
})

test('a download that breaks off runs nothing', { skip }, () => {
  const half = readFileSync(script, 'utf8').split('\nmain "$@"')[0]
  const done = spawnSync('/bin/sh', ['-s'], { input: half, encoding: 'utf8', env: { PATH: '/nonexistent' } })
  assert.equal(done.stdout + done.stderr, '')
})
