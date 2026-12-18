/**
 * DLNA "fourth field" of protocolInfo, also sent as the `contentFeatures.dlna.org` HTTP header.
 * DLNA.ORG_PN is left out on purpose: a wrong profile name makes TVs refuse a file they could play.
 */
export function dlnaContentFeatures(options: { seekable: boolean; live: boolean; converted?: boolean; image?: boolean }): string {
  // OP: first digit time seek, second digit byte seek (Range).
  const op = options.seekable && !options.live ? '01' : '00'
  const ci = options.converted || options.live ? '1' : '0'
  // Bits: 27 moving start (S0), 24 streaming, 23 interactive, 22 background, 21 connection stalling, 20 DLNA 1.5.
  const value = options.live ? 0x09500000 : options.image ? 0x00d00000 : 0x01700000
  return `DLNA.ORG_OP=${op};DLNA.ORG_CI=${ci};DLNA.ORG_FLAGS=${value.toString(16).padStart(8, '0')}${'0'.repeat(24)}`
}
