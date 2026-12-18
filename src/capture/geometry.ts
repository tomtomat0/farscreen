/** Picture size arithmetic. Pure, so it is unit-tested under Node. */

export interface Size {
  width: number
  height: number
}

export interface Rect extends Size {
  x: number
  y: number
}

/** Encoders reject or mangle very small pictures; smaller sources are padded with black. */
const MIN_EDGE = 128

/** Encoders need even sizes (4:2:0 chroma). */
export function even(value: number): number {
  return Math.max(2, Math.floor(value / 2) * 2)
}

function roundEven(value: number): number {
  return Math.max(2, Math.round(value / 2) * 2)
}

/** Factor (<= 1) that makes `source` fit into `max`. Nothing is ever enlarged. */
export function fitScale(source: Size, max: Size): number {
  if (source.width <= 0 || source.height <= 0) return 1
  return Math.min(1, Math.max(2, max.width) / source.width, Math.max(2, max.height) / source.height)
}

/** Output size for a source: same shape, within `max`, never larger than the source, even. */
export function outputSize(source: Size, max: Size): Size {
  const scale = fitScale(source, max)
  const limitW = Math.max(MIN_EDGE, even(max.width))
  const limitH = Math.max(MIN_EDGE, even(max.height))
  // At scale 1 an odd edge loses one pixel instead of gaining a resampled one.
  const size = scale === 1 ? even : roundEven
  return {
    width: Math.min(limitW, Math.max(MIN_EDGE, size(source.width * scale))),
    height: Math.min(limitH, Math.max(MIN_EDGE, size(source.height * scale))),
  }
}

/** Where `source` goes inside `output`: centred, shrunk by `underscanPercent`, black around it. */
export function layoutInside(source: Size, output: Size, underscanPercent: number): Rect {
  const shrink = 1 - Math.min(10, Math.max(0, underscanPercent)) / 100
  const scale = Math.min(1, output.width / source.width, output.height / source.height)
  let width = source.width * scale
  let height = source.height * scale
  // Rounding to even sizes leaves slivers of less than two pixels; fill them.
  if (output.width - width < 2) width = output.width
  if (output.height - height < 2) height = output.height
  width = Math.round(width * shrink)
  height = Math.round(height * shrink)
  return {
    x: Math.round((output.width - width) / 2),
    y: Math.round((output.height - height) / 2),
    width,
    height,
  }
}

/** True when two output sizes differ so much that keeping the old one would look bad. */
export function sizeDrifted(current: Size, ideal: Size): boolean {
  const off = (a: number, b: number): boolean => Math.abs(a - b) / Math.max(a, b) > 0.12
  return off(current.width, ideal.width) || off(current.height, ideal.height)
}
