/**
 * Streaming stereo resampler for a fixed rational ratio (48 kHz -> 44.1 kHz = 147/160), as a
 * polyphase windowed-sinc filter. Pure and allocation-light: it runs inside the audio worklet.
 */

const TAPS = 48

function gcd(a: number, b: number): number {
  return b === 0 ? a : gcd(b, a % b)
}

/** Zeroth-order modified Bessel function, for the Kaiser window. */
function bessel0(x: number): number {
  let sum = 1
  let term = 1
  for (let k = 1; k < 32; k++) {
    term *= (x / (2 * k)) ** 2
    sum += term
  }
  return sum
}

export class StereoResampler {
  private readonly up: number
  private readonly down: number
  /** `up` filters of TAPS coefficients each. */
  private readonly bank: Float32Array
  private readonly history: [Float32Array, Float32Array] = [new Float32Array(TAPS), new Float32Array(TAPS)]
  private scratch: [Float32Array, Float32Array] = [new Float32Array(0), new Float32Array(0)]
  /** Position of the next output sample, in 1/up input samples relative to the next input block. */
  private phase = 0

  constructor(inputRate: number, outputRate: number) {
    const g = gcd(inputRate, outputRate)
    this.up = outputRate / g
    this.down = inputRate / g
    this.bank = new Float32Array(this.up * TAPS)
    const cutoff = 0.5 * Math.min(1, outputRate / inputRate) * 0.955
    const beta = 8
    const norm = bessel0(beta)
    for (let p = 0; p < this.up; p++) {
      let sum = 0
      for (let t = 0; t < TAPS; t++) {
        const x = t - TAPS / 2 + 1 - p / this.up
        const r = x / (TAPS / 2)
        const window = Math.abs(r) >= 1 ? 0 : bessel0(beta * Math.sqrt(1 - r * r)) / norm
        const sinc = x === 0 ? 2 * cutoff : Math.sin(2 * Math.PI * cutoff * x) / (Math.PI * x)
        const value = sinc * window
        this.bank[p * TAPS + t] = value
        sum += value
      }
      for (let t = 0; t < TAPS; t++) this.bank[p * TAPS + t]! /= sum // unity gain at DC for every phase
    }
  }

  /** Consumes one block and calls `out` for every output frame produced. */
  process(left: Float32Array, right: Float32Array, out: (l: number, r: number) => void): void {
    const n = left.length
    if (this.scratch[0].length !== n + TAPS) this.scratch = [new Float32Array(n + TAPS), new Float32Array(n + TAPS)]
    const [sl, sr] = this.scratch
    sl.set(this.history[0], 0)
    sl.set(left, TAPS)
    sr.set(this.history[1], 0)
    sr.set(right, TAPS)
    const { up, down, bank } = this
    let phase = this.phase
    const end = n * up
    while (phase < end) {
      const base = Math.floor(phase / up) + 1
      const row = (phase % up) * TAPS
      let l = 0
      let r = 0
      for (let t = 0; t < TAPS; t++) {
        const c = bank[row + t]!
        l += c * sl[base + t]!
        r += c * sr[base + t]!
      }
      out(l, r)
      phase += down
    }
    this.phase = phase - end
    this.history[0].set(sl.subarray(n, n + TAPS))
    this.history[1].set(sr.subarray(n, n + TAPS))
  }
}
