/**
 * Runs short Windows PowerShell 5.1 scripts (never pwsh) without a console window, with a hard
 * timeout and bounded output. Scripts travel as -EncodedCommand so no quoting can break them.
 */
import { spawn as nodeSpawn } from 'node:child_process'
import type { Readable, Writable } from 'node:stream'

/** The part of a ChildProcess this module and the input helper rely on (fakes implement it in tests). */
export interface ChildLike {
  readonly stdin: Writable | null
  readonly stdout: Readable | null
  readonly stderr: Readable | null
  readonly pid?: number | undefined
  kill(signal?: NodeJS.Signals | number): boolean
  on(event: 'exit', listener: (code: number | null, signal: NodeJS.Signals | null) => void): this
  on(event: 'error', listener: (err: Error) => void): this
  on(event: 'spawn', listener: () => void): this
  unref?(): void
}

export type SpawnLike = (
  command: string,
  args: readonly string[],
  options: { windowsHide: boolean; stdio: Array<'pipe' | 'ignore'>; detached?: boolean },
) => ChildLike

export const defaultSpawn: SpawnLike = (command, args, options) => nodeSpawn(command, args, options) as unknown as ChildLike

export interface ScriptResult {
  code: number | null
  stdout: string
  stderr: string
  timedOut: boolean
}

export type RunScript = (script: string, timeoutMs: number) => Promise<ScriptResult>

const MAX_OUTPUT = 1024 * 1024

export function powershellExe(): string {
  const root = process.env.SystemRoot || process.env.windir || 'C:\\Windows'
  return `${root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe`
}

export function encodeCommand(script: string): string {
  return Buffer.from(script, 'utf16le').toString('base64')
}

/** Single-quoted PowerShell literal. */
export function psQuote(s: string): string {
  return `'${s.replace(/'/g, "''")}'`
}

/** Never rejects: spawn failures resolve with code null and the reason in stderr. */
export function makeScriptRunner(spawn: SpawnLike = defaultSpawn): RunScript {
  return (script, timeoutMs) =>
    new Promise(resolve => {
      let child: ChildLike
      try {
        child = spawn(
          powershellExe(),
          ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-EncodedCommand', encodeCommand(script)],
          { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] },
        )
      } catch (err) {
        resolve({ code: null, stdout: '', stderr: String(err), timedOut: false })
        return
      }
      let out = ''
      let errText = ''
      let done = false
      let timedOut = false
      const finish = (code: number | null): void => {
        if (done) return
        done = true
        clearTimeout(timer)
        resolve({ code, stdout: out, stderr: errText.slice(-4096), timedOut })
      }
      const timer = setTimeout(() => {
        timedOut = true
        try {
          child.kill()
        } catch {
          /* already gone */
        }
        finish(null)
      }, timeoutMs)
      child.stdout?.setEncoding('utf8')
      child.stderr?.setEncoding('utf8')
      child.stdout?.on('data', (d: string) => {
        if (out.length < MAX_OUTPUT) out += d
      })
      child.stderr?.on('data', (d: string) => {
        errText = (errText + d).slice(-8192)
      })
      child.stdout?.on('error', () => undefined)
      child.stderr?.on('error', () => undefined)
      child.on('error', err => {
        errText += String(err)
        finish(null)
      })
      child.on('exit', code => {
        // Give the pipes a moment to deliver what is left.
        setTimeout(() => finish(code), 20)
      })
    })
}

/** Takes the last JSON object line of a script's output. */
export function lastJsonLine(stdout: string): unknown {
  const lines = stdout.split(/\r?\n/).map(l => l.trim()).filter(l => l.startsWith('{') || l.startsWith('['))
  for (let i = lines.length - 1; i >= 0; i--) {
    try {
      return JSON.parse(lines[i]!)
    } catch {
      /* try the previous line */
    }
  }
  return null
}

export type ElevatedResult = 'ok' | 'cancelled' | 'failed'

/**
 * Runs one program elevated through the UAC prompt (only ever on an explicit user action).
 * `argumentLine` is the whole command line after the program name.
 */
export async function runElevated(run: RunScript, program: string, argumentLine: string): Promise<ElevatedResult> {
  const script =
    `try { $p = Start-Process -FilePath ${psQuote(program)} -ArgumentList ${psQuote(argumentLine)} ` +
    `-Verb RunAs -WindowStyle Hidden -Wait -PassThru; Write-Output ('{"code":' + $p.ExitCode + '}') } ` +
    `catch { if ($_.Exception.NativeErrorCode -eq 1223) { Write-Output '{"code":1223}' } else { Write-Output '{"code":-1}' } }`
  const result = await run(script, 120_000)
  const parsed = lastJsonLine(result.stdout) as { code?: unknown } | null
  const code = typeof parsed?.code === 'number' ? parsed.code : -1
  // 3010 = success, restart required.
  if (code === 0 || code === 3010) return 'ok'
  if (code === 1223 || /cancel/i.test(result.stderr)) return 'cancelled'
  return 'failed'
}
