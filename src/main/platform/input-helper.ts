/**
 * Pointer and keyboard input for the phone remote, without native modules: a long-lived hidden
 * Windows PowerShell (`powershell.exe -NoProfile -NonInteractive -Command -`) compiles a small C#
 * SendInput wrapper once with Add-Type and then reads one JSON event per line from stdin.
 *
 * Protocol
 *   us → helper  line 1: the bootstrap (a PowerShell one-liner that decodes and runs BOOTSTRAP)
 *                then, only after `ready`: {"i":<seq>,"t":"move"|"button"|"wheel"|"text"|"keys"|"ping",…}
 *                (pure ASCII; see input-map.ts for the event shapes)
 *   helper → us  {"ready":1,"v":1,"size":<sizeof INPUT>}   once, after compiling
 *                {"i":<seq>,"sent":n,"want":m,"err":<win32>}  one ack per event (pong for ping)
 *                {"fatal":"compile"}                          Add-Type failed (policy, AV)
 * Lines written before `ready` would be read by PowerShell itself as script, hence the queue.
 */
import type { Logger } from '../core/types.ts'
import { PointerAccel, WheelAccumulator, discreteEvents, encodeLine } from './input-map.ts'
import type { HelperEvent, InputCommand } from './input-map.ts'
import { defaultSpawn, powershellExe } from './powershell.ts'
import type { ChildLike, SpawnLike } from './powershell.ts'

const CSHARP = String.raw`
using System;
using System.Collections;
using System.Collections.Generic;
using System.Globalization;
using System.Runtime.InteropServices;
using System.Web.Script.Serialization;

public static class FarscreenInput {
  [StructLayout(LayoutKind.Sequential)]
  public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
  [StructLayout(LayoutKind.Sequential)]
  public struct KEYBDINPUT { public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
  [StructLayout(LayoutKind.Explicit)]
  public struct INPUTUNION { [FieldOffset(0)] public MOUSEINPUT mi; [FieldOffset(0)] public KEYBDINPUT ki; }
  [StructLayout(LayoutKind.Sequential)]
  public struct INPUT { public uint type; public INPUTUNION u; }

  [DllImport("user32.dll", SetLastError = true)]
  static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);
  [DllImport("user32.dll")]
  static extern uint MapVirtualKey(uint uCode, uint uMapType);

  const uint MOVE = 0x0001, WHEEL = 0x0800, HWHEEL = 0x1000;
  const uint KEYUP = 0x0002, EXTENDED = 0x0001, UNICODE = 0x0004;
  const int CHUNK = 200;

  static INPUT Mouse(int dx, int dy, int data, uint flags) {
    INPUT i = new INPUT(); i.type = 0;
    i.u.mi.dx = dx; i.u.mi.dy = dy; i.u.mi.mouseData = unchecked((uint)data); i.u.mi.dwFlags = flags;
    return i;
  }
  static INPUT Key(ushort vk, ushort scan, uint flags) {
    INPUT i = new INPUT(); i.type = 1;
    i.u.ki.wVk = vk; i.u.ki.wScan = scan; i.u.ki.dwFlags = flags;
    return i;
  }
  static void VKey(List<INPUT> l, int vk, bool ext, bool up) {
    ushort scan = (ushort)MapVirtualKey((uint)vk, 0);
    l.Add(Key((ushort)vk, scan, (ext ? EXTENDED : 0u) | (up ? KEYUP : 0u)));
  }
  static int Num(object v, int lim) {
    if (v == null) return 0;
    double d;
    try { d = Convert.ToDouble(v, CultureInfo.InvariantCulture); } catch { return 0; }
    if (double.IsNaN(d) || double.IsInfinity(d)) return 0;
    if (d > lim) return lim;
    if (d < -lim) return -lim;
    return (int)d;
  }
  static object Get(Dictionary<string, object> o, string k) { object v; return o.TryGetValue(k, out v) ? v : null; }
  static void Reply(string s) { Console.Out.WriteLine(s); Console.Out.Flush(); }

  static void Button(List<INPUT> l, string b, string a) {
    uint down, up;
    if (b == "left") { down = 0x0002; up = 0x0004; }
    else if (b == "right") { down = 0x0008; up = 0x0010; }
    else if (b == "middle") { down = 0x0020; up = 0x0040; }
    else return;
    if (a == "down") l.Add(Mouse(0, 0, 0, down));
    else if (a == "up") l.Add(Mouse(0, 0, 0, up));
    else if (a == "click") { l.Add(Mouse(0, 0, 0, down)); l.Add(Mouse(0, 0, 0, up)); }
    else if (a == "double") { l.Add(Mouse(0, 0, 0, down)); l.Add(Mouse(0, 0, 0, up)); l.Add(Mouse(0, 0, 0, down)); l.Add(Mouse(0, 0, 0, up)); }
  }

  static void Text(List<INPUT> l, string s) {
    if (s.Length > 4000) s = s.Substring(0, 4000);
    for (int k = 0; k < s.Length; k++) {
      char c = s[k];
      if (c == '\r' || c == '\n') {
        if (c == '\r' && k + 1 < s.Length && s[k + 1] == '\n') k++;
        VKey(l, 0x0D, false, false); VKey(l, 0x0D, false, true);
        continue;
      }
      if (c == '\t') { VKey(l, 0x09, false, false); VKey(l, 0x09, false, true); continue; }
      if (c < 0x20 || c == 0x7f) continue;
      // Surrogate halves go out one after the other; each becomes a WM_CHAR and apps join them.
      l.Add(Key(0, c, UNICODE)); l.Add(Key(0, c, UNICODE | KEYUP));
    }
  }

  static void Keys(List<INPUT> l, object k) {
    ArrayList chord = k as ArrayList;
    if (chord == null || chord.Count == 0 || chord.Count > 6) return;
    int[] vks = new int[chord.Count]; bool[] ext = new bool[chord.Count];
    for (int n = 0; n < chord.Count; n++) {
      ArrayList pair = chord[n] as ArrayList;
      if (pair == null || pair.Count != 2) return;
      vks[n] = Num(pair[0], 255); ext[n] = Num(pair[1], 1) == 1;
      if (vks[n] < 1 || vks[n] > 254) return;
    }
    for (int n = 0; n < vks.Length; n++) VKey(l, vks[n], ext[n], false);
    for (int n = vks.Length - 1; n >= 0; n--) VKey(l, vks[n], ext[n], true);
  }

  static void Send(long id, List<INPUT> l) {
    int size = Marshal.SizeOf(typeof(INPUT));
    uint sent = 0; int err = 0;
    for (int start = 0; start < l.Count; start += CHUNK) {
      int n = Math.Min(CHUNK, l.Count - start);
      INPUT[] part = l.GetRange(start, n).ToArray();
      uint s = SendInput((uint)n, part, size);
      sent += s;
      if (s < n) { err = Marshal.GetLastWin32Error(); break; }
    }
    Reply("{\"i\":" + id + ",\"sent\":" + sent + ",\"want\":" + l.Count + ",\"err\":" + err + "}");
  }

  public static void Run() {
    JavaScriptSerializer js = new JavaScriptSerializer();
    js.MaxJsonLength = 65536;
    Reply("{\"ready\":1,\"v\":1,\"size\":" + Marshal.SizeOf(typeof(INPUT)) + "}");
    string line;
    while ((line = Console.In.ReadLine()) != null) {
      if (line.Length == 0) continue;
      long id = -1;
      try {
        if (line.Length > 32768) { Reply("{\"i\":-1,\"error\":\"too long\"}"); continue; }
        Dictionary<string, object> o = js.Deserialize<Dictionary<string, object>>(line);
        if (o == null) continue;
        object iv = Get(o, "i");
        if (iv != null) id = Convert.ToInt64(iv, CultureInfo.InvariantCulture);
        string t = Get(o, "t") as string;
        List<INPUT> l = new List<INPUT>();
        if (t == "ping") { Reply("{\"i\":" + id + ",\"pong\":1}"); continue; }
        else if (t == "move") {
          int dx = Num(Get(o, "dx"), 10000), dy = Num(Get(o, "dy"), 10000);
          l.Add(Mouse(dx, dy, 0, MOVE));
        }
        else if (t == "wheel") {
          int v = Num(Get(o, "v"), 24000), h = Num(Get(o, "h"), 24000);
          if (v != 0) l.Add(Mouse(0, 0, v, WHEEL));
          if (h != 0) l.Add(Mouse(0, 0, h, HWHEEL));
        }
        else if (t == "button") Button(l, Get(o, "b") as string, Get(o, "a") as string);
        else if (t == "text") { string s = Get(o, "s") as string; if (s != null) Text(l, s); }
        else if (t == "keys") Keys(l, Get(o, "k"));
        Send(id, l);
      } catch (Exception) {
        Reply("{\"i\":" + id + ",\"error\":\"bad event\"}");
      }
    }
  }
}
`

const BOOTSTRAP = `$ErrorActionPreference = 'Stop'
$src = @'
${CSHARP}
'@
try { Add-Type -TypeDefinition $src -ReferencedAssemblies System.Web.Extensions } catch { [Console]::Out.WriteLine('{"fatal":"compile"}'); [Console]::Out.Flush(); exit 3 }
[FarscreenInput]::Run()
exit 0
`

/** The first stdin line: decodes and runs the bootstrap (the -Command - host executes it). */
export function bootstrapLine(): string {
  const b64 = Buffer.from(BOOTSTRAP, 'utf8').toString('base64')
  // A blocked bootstrap (AMSI, Constrained Language) throws inside iex; without the catch the host
  // would print the error and wait on stdin until the ready timeout.
  return `try { $b='${b64}';iex ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($b))) } catch { [Console]::Out.WriteLine('{"fatal":"blocked"}'); exit 4 }\n`
}

export const HELPER_ARGS = ['-NoProfile', '-NonInteractive', '-Command', '-'] as const

export interface HelperAck {
  i: number
  sent?: number
  want?: number
  err?: number
  pong?: number
  error?: string
}

export interface InputHelperOptions {
  log: Logger
  spawn?: SpawnLike
  /** Executable; default Windows PowerShell 5.1. */
  exe?: string
  /** Give up waiting for `ready` after this long (Add-Type compiles C#: seconds on a cold PC). */
  readyTimeoutMs?: number
  /** Stop the helper after this long without input. */
  idleMs?: number
  /** Pointer and wheel motion is coalesced and sent at most this often. */
  flushMs?: number
  /** Give up for good after this many starts in a row that never got ready. */
  maxStartFailures?: number
  /** Restart delays after crashes, in order (the last one repeats). */
  backoffMs?: number[]
  /** Discrete events (clicks, keys, text) per second; bursts up to the same number. */
  eventsPerSecond?: number
  now?: () => number
  /** Input cannot work on this PC (helper never got ready). Called once. */
  onUnsupported?: (reason: string) => void
  /** Windows refused input (e.g. the focused window runs as administrator). */
  onBlocked?: () => void
}

type State = 'idle' | 'starting' | 'ready' | 'unsupported' | 'disposed'

const MAX_QUEUE = 32
const MAX_STDIN_BACKLOG = 64 * 1024
const STABLE_MS = 60_000
const HOLD_RELEASE_MS = 30_000

/** Owns the helper process; every public method is synchronous-safe and never throws. */
export class InputHelper {
  private readonly o: Required<Omit<InputHelperOptions, 'onUnsupported' | 'onBlocked' | 'spawn' | 'exe'>> &
    Pick<InputHelperOptions, 'onUnsupported' | 'onBlocked'>
  private readonly spawn: SpawnLike
  private readonly exe: string
  private child: ChildLike | null = null
  private st: State = 'idle'
  private seq = 0
  private queue: HelperEvent[] = []
  private readonly accel = new PointerAccel()
  private readonly wheel = new WheelAccumulator()
  private moveX = 0
  private moveY = 0
  private wheelV = 0
  private wheelH = 0
  private flushTimer: ReturnType<typeof setTimeout> | null = null
  private readyTimer: ReturnType<typeof setTimeout> | null = null
  private idleTimer: ReturnType<typeof setTimeout> | null = null
  private holdTimer: ReturnType<typeof setTimeout> | null = null
  private readonly heldButtons = new Set<'left' | 'right' | 'middle'>()
  /** Buttons that were down when a helper died: Windows keeps them pressed until released. */
  private readonly staleButtons = new Set<'left' | 'right' | 'middle'>()
  private startFailures = 0
  private crashes = 0
  private nextStartAt = 0
  private readyAt = 0
  private tokens: number
  private tokensAt = 0
  private stdoutBuf = ''
  private stderrTail = ''
  private readonly waiters = new Map<number, (ack: HelperAck | null) => void>()
  private readyWaiters: Array<(ok: boolean) => void> = []
  private blockedReported = 0

  constructor(options: InputHelperOptions) {
    this.o = {
      log: options.log,
      readyTimeoutMs: options.readyTimeoutMs ?? 20_000,
      idleMs: options.idleMs ?? 5 * 60_000,
      flushMs: options.flushMs ?? 8,
      maxStartFailures: options.maxStartFailures ?? 4,
      backoffMs: options.backoffMs ?? [500, 1000, 2000, 5000, 10_000, 30_000],
      eventsPerSecond: options.eventsPerSecond ?? 40,
      now: options.now ?? Date.now,
      onUnsupported: options.onUnsupported,
      onBlocked: options.onBlocked,
    }
    this.spawn = options.spawn ?? defaultSpawn
    this.exe = options.exe ?? powershellExe()
    this.tokens = this.o.eventsPerSecond
  }

  get state(): State {
    return this.st
  }

  /** Handles one remote input command. Never throws. */
  handle(cmd: InputCommand): void {
    if (this.st === 'disposed' || this.st === 'unsupported') return
    try {
      this.touch()
      if (cmd.type === 'input.pointerMove' || cmd.type === 'input.scroll') {
        this.ensureStarted()
        // Motion made before the helper is ready would arrive as a sudden jump: drop it.
        if (this.st !== 'ready') return
        if (cmd.type === 'input.pointerMove') {
          const [x, y] = this.accel.apply(cmd.dx, cmd.dy)
          this.moveX = clampSum(this.moveX + x)
          this.moveY = clampSum(this.moveY + y)
        } else {
          const [v, h] = this.wheel.apply(cmd.dx, cmd.dy)
          this.wheelV = clampSum(this.wheelV + v, 2400)
          this.wheelH = clampSum(this.wheelH + h, 2400)
        }
        this.scheduleFlush()
        return
      }
      const events = discreteEvents(cmd)
      if (!events || events.length === 0) return
      if (!this.takeToken()) {
        this.o.log.debug('input rate limit reached; event dropped')
        return
      }
      for (const e of events) {
        if (e.t === 'button') {
          if (e.a === 'down') this.heldButtons.add(e.b)
          else if (e.a === 'up' || e.a === 'click' || e.a === 'double') this.heldButtons.delete(e.b)
        }
        this.enqueue(e)
      }
    } catch (err) {
      this.o.log.warn('input event failed', err)
    }
  }

  /** Sends one event and waits for the helper's ack (used by the smoke test and health checks). */
  async request(event: HelperEvent, timeoutMs = 25_000): Promise<HelperAck | null> {
    if (this.st === 'disposed' || this.st === 'unsupported') return null
    this.touch()
    const ok = await this.whenReady(timeoutMs)
    if (!ok) return null
    const i = ++this.seq
    return new Promise(resolve => {
      const timer = setTimeout(() => {
        this.waiters.delete(i)
        resolve(null)
      }, timeoutMs)
      this.waiters.set(i, ack => {
        clearTimeout(timer)
        resolve(ack)
      })
      if (!this.writeLine({ ...event, i } as HelperEvent & { i: number }, false)) {
        this.waiters.delete(i)
        clearTimeout(timer)
        resolve(null)
      }
    })
  }

  /** Stops the helper (not a failure: it starts again on the next input). */
  stop(): void {
    if (this.st === 'disposed') return
    this.releaseHeld()
    this.endChild()
    if (this.st !== 'unsupported') this.st = 'idle'
  }

  /** Re-allows starting after the helper was given up on (e.g. the user switched input on again). */
  reset(): void {
    if (this.st === 'unsupported') this.st = 'idle'
    this.startFailures = 0
    this.crashes = 0
    this.nextStartAt = 0
  }

  dispose(): void {
    if (this.st === 'disposed') return
    this.stop()
    this.st = 'disposed'
    if (this.idleTimer) clearTimeout(this.idleTimer)
    this.idleTimer = null
    if (this.holdTimer) clearTimeout(this.holdTimer)
    this.holdTimer = null
  }

  // ---- internals ----------------------------------------------------------------------------

  private whenReady(timeoutMs: number): Promise<boolean> {
    this.ensureStarted()
    if (this.st === 'ready') return Promise.resolve(true)
    if (!this.child) return Promise.resolve(false)
    return new Promise(resolve => {
      const timer = setTimeout(() => done(false), timeoutMs)
      const done = (ok: boolean): void => {
        clearTimeout(timer)
        this.readyWaiters = this.readyWaiters.filter(w => w !== done)
        resolve(ok)
      }
      this.readyWaiters.push(done)
    })
  }

  private settleReadyWaiters(ok: boolean): void {
    const waiters = this.readyWaiters
    this.readyWaiters = []
    for (const w of waiters) w(ok)
  }

  private touch(): void {
    if (this.idleTimer) clearTimeout(this.idleTimer)
    this.idleTimer = setTimeout(() => {
      this.idleTimer = null
      this.o.log.debug('input helper idle; stopping it')
      this.stop()
    }, this.o.idleMs)
    this.idleTimer.unref?.()
    // A remote that vanished mid-drag must not leave a button pressed.
    if (this.holdTimer) clearTimeout(this.holdTimer)
    this.holdTimer = setTimeout(() => {
      this.holdTimer = null
      this.releaseHeld()
    }, HOLD_RELEASE_MS)
    this.holdTimer.unref?.()
  }

  private takeToken(): boolean {
    const now = this.o.now()
    const rate = this.o.eventsPerSecond
    this.tokens = Math.min(rate, this.tokens + ((now - this.tokensAt) / 1000) * rate)
    this.tokensAt = now
    if (this.tokens < 1) return false
    this.tokens -= 1
    return true
  }

  private enqueue(e: HelperEvent): void {
    if (this.st === 'ready') {
      this.flushMotion()
      this.writeLine({ ...e, i: ++this.seq } as HelperEvent & { i: number }, false)
      return
    }
    this.ensureStarted()
    // While waiting out a restart backoff, input is dropped rather than replayed late.
    if (!this.child || this.queue.length >= MAX_QUEUE) return
    this.queue.push(e)
  }

  private scheduleFlush(): void {
    if (this.flushTimer) return
    this.flushTimer = setTimeout(() => {
      this.flushTimer = null
      this.flushMotion()
    }, this.o.flushMs)
  }

  private flushMotion(): void {
    if (this.flushTimer) {
      clearTimeout(this.flushTimer)
      this.flushTimer = null
    }
    if (this.st !== 'ready') return
    if (this.moveX !== 0 || this.moveY !== 0) {
      this.writeLine({ t: 'move', dx: this.moveX, dy: this.moveY, i: ++this.seq }, true)
      this.moveX = 0
      this.moveY = 0
    }
    if (this.wheelV !== 0 || this.wheelH !== 0) {
      this.writeLine({ t: 'wheel', v: this.wheelV, h: this.wheelH, i: ++this.seq }, true)
      this.wheelV = 0
      this.wheelH = 0
    }
  }

  /** Motion is dropped when the helper falls behind; discrete events still go through. */
  private writeLine(event: HelperEvent & { i: number }, droppable: boolean): boolean {
    const stdin = this.child?.stdin
    if (!stdin || stdin.destroyed || !stdin.writable) return false
    if (droppable && stdin.writableLength > MAX_STDIN_BACKLOG) return false
    if (stdin.writableLength > MAX_STDIN_BACKLOG * 4) return false
    try {
      stdin.write(encodeLine(event))
      return true
    } catch {
      return false
    }
  }

  private ensureStarted(): void {
    if (this.child || this.st === 'disposed' || this.st === 'unsupported') return
    if (this.o.now() < this.nextStartAt) return
    let child: ChildLike
    try {
      child = this.spawn(this.exe, [...HELPER_ARGS], { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] })
    } catch (err) {
      this.o.log.warn('could not start the input helper', err)
      this.onChildGone(null, false)
      return
    }
    this.child = child
    this.st = 'starting'
    this.stdoutBuf = ''
    this.stderrTail = ''
    let gone = false
    const onGone = (code: number | null): void => {
      if (gone) return
      gone = true
      if (this.child === child) this.onChildGone(code, true)
    }
    child.stdin?.on('error', () => undefined)
    child.stdout?.setEncoding('utf8')
    child.stderr?.setEncoding('utf8')
    child.stdout?.on('data', (d: string) => {
      if (this.child === child) this.onStdout(d)
    })
    child.stdout?.on('error', () => undefined)
    child.stderr?.on('data', (d: string) => {
      this.stderrTail = (this.stderrTail + d).slice(-4096)
    })
    child.stderr?.on('error', () => undefined)
    child.on('error', err => {
      this.o.log.warn(`input helper error: ${err.message}`)
      onGone(null)
    })
    child.on('exit', code => onGone(code))
    this.readyTimer = setTimeout(() => {
      this.readyTimer = null
      if (this.child === child && this.st === 'starting') {
        this.o.log.warn('input helper did not get ready in time')
        try {
          child.kill()
        } catch {
          /* gone */
        }
        onGone(null)
      }
    }, this.o.readyTimeoutMs)
    this.readyTimer.unref?.()
    try {
      child.stdin?.write(bootstrapLine())
    } catch {
      /* the exit handler takes over */
    }
  }

  private onStdout(chunk: string): void {
    this.stdoutBuf += chunk
    if (this.stdoutBuf.length > 256 * 1024) this.stdoutBuf = this.stdoutBuf.slice(-1024)
    let nl: number
    while ((nl = this.stdoutBuf.indexOf('\n')) >= 0) {
      const line = this.stdoutBuf.slice(0, nl).trim()
      this.stdoutBuf = this.stdoutBuf.slice(nl + 1)
      if (line.startsWith('{') && line.length < 4096) this.onLine(line)
    }
  }

  private onLine(line: string): void {
    let msg: Record<string, unknown>
    try {
      msg = JSON.parse(line) as Record<string, unknown>
    } catch {
      return
    }
    if (!msg || typeof msg !== 'object') return
    if (msg.ready === 1) {
      if (this.readyTimer) clearTimeout(this.readyTimer)
      this.readyTimer = null
      this.st = 'ready'
      this.readyAt = this.o.now()
      this.startFailures = 0
      this.o.log.info(`input helper ready (INPUT size ${String(msg.size)})`)
      for (const b of this.staleButtons) this.writeLine({ t: 'button', b, a: 'up', i: ++this.seq }, false)
      this.staleButtons.clear()
      const queued = this.queue
      this.queue = []
      for (const e of queued) this.writeLine({ ...e, i: ++this.seq } as HelperEvent & { i: number }, false)
      this.settleReadyWaiters(true)
      return
    }
    if (typeof msg.fatal === 'string') {
      // Policy or antivirus refused the helper: retrying would only repeat that (and its alerts).
      const reason = msg.fatal === 'compile' ? 'Windows refused to compile the input helper' : 'Windows blocked the input helper script'
      this.o.log.warn(`input helper failed: ${msg.fatal}`)
      this.endChild()
      this.st = 'unsupported'
      this.o.onUnsupported?.(reason)
      return
    }
    const i = typeof msg.i === 'number' ? msg.i : -1
    const ack = msg as unknown as HelperAck
    if (typeof ack.sent === 'number' && typeof ack.want === 'number' && ack.sent < ack.want) {
      this.o.log.debug(`SendInput delivered ${ack.sent} of ${ack.want} (error ${String(ack.err)})`)
      const now = this.o.now()
      if (now - this.blockedReported > 5 * 60_000) {
        this.blockedReported = now
        this.o.onBlocked?.()
      }
    }
    const waiter = this.waiters.get(i)
    if (waiter) {
      this.waiters.delete(i)
      waiter(ack)
    }
  }

  private releaseHeld(): void {
    if (this.st !== 'ready') return
    for (const b of new Set([...this.staleButtons, ...this.heldButtons])) this.writeLine({ t: 'button', b, a: 'up', i: ++this.seq }, false)
    this.heldButtons.clear()
    this.staleButtons.clear()
  }

  /** Graceful end: EOF ends the helper's read loop; kill if it lingers. */
  private endChild(): void {
    const child = this.child
    if (!child) return
    this.child = null
    this.clearChildTimers()
    this.queue = []
    this.moveX = this.moveY = this.wheelV = this.wheelH = 0
    this.accel.reset()
    this.wheel.reset()
    this.settleReadyWaiters(false)
    this.failWaiters()
    try {
      child.stdin?.end()
    } catch {
      /* already closed */
    }
    const killTimer = setTimeout(() => {
      try {
        child.kill()
      } catch {
        /* gone */
      }
    }, 1500)
    killTimer.unref?.()
    child.on('exit', () => clearTimeout(killTimer))
  }

  private onChildGone(code: number | null, spawned: boolean): void {
    const wasReady = this.st === 'ready'
    if (wasReady) for (const b of this.heldButtons) this.staleButtons.add(b)
    this.heldButtons.clear()
    this.child = null
    this.clearChildTimers()
    this.settleReadyWaiters(false)
    this.failWaiters()
    this.queue = []
    this.moveX = this.moveY = this.wheelV = this.wheelH = 0
    if (this.st === 'disposed' || this.st === 'unsupported') return
    const now = this.o.now()
    if (wasReady && now - this.readyAt > STABLE_MS) this.crashes = 0
    this.crashes++
    if (!wasReady) this.startFailures++
    const backoff = this.o.backoffMs
    this.nextStartAt = now + backoff[Math.min(this.crashes - 1, backoff.length - 1)]!
    const detail = this.stderrTail.trim().split(/\r?\n/).slice(-2).join(' ').slice(0, 300)
    this.o.log.warn(`input helper exited (code ${String(code)})${spawned && detail ? `: ${detail}` : ''}`)
    if (this.startFailures >= this.o.maxStartFailures) {
      this.st = 'unsupported'
      this.o.onUnsupported?.(detail || 'the input helper never started')
      return
    }
    this.st = 'idle'
  }

  private failWaiters(): void {
    const waiters = [...this.waiters.values()]
    this.waiters.clear()
    for (const w of waiters) w(null)
  }

  private clearChildTimers(): void {
    if (this.readyTimer) clearTimeout(this.readyTimer)
    this.readyTimer = null
    if (this.flushTimer) clearTimeout(this.flushTimer)
    this.flushTimer = null
  }
}

const clampSum = (n: number, limit = 4000): number => Math.max(-limit, Math.min(limit, n))
