import { test } from 'node:test'
import assert from 'node:assert/strict'
import type { NetworkInterfaceInfo } from 'node:os'
import { nullLogger } from '../../src/main/core/log.ts'
import { LanNetworkInfo, createNetworkInfo, rankInterfaces, sameSubnet } from '../../src/main/server/network.ts'
import type { InterfaceMap } from '../../src/main/server/network.ts'

const v4 = (address: string, netmask = '255.255.255.0', mac = 'a4:00:00:00:00:01', internal = false): NetworkInterfaceInfo => ({
  address, netmask, mac, internal, family: 'IPv4', cidr: null,
})

const interfaces: InterfaceMap = {
  'VMware Network Adapter VMnet1': [v4('192.168.40.1', undefined, '00:50:56:c0:00:01')],
  Tailscale: [v4('100.90.1.2', '255.255.255.255')],
  'Loopback Pseudo-Interface 1': [v4('127.0.0.1', '255.0.0.0', undefined, true)],
  'Ethernet 2': [v4('169.254.10.1', '255.255.0.0')],
  'Wi-Fi': [v4('192.168.1.23')],
  'Ethernet 3': [v4('10.0.0.5', '255.0.0.0')],
}

test('ranking prefers the default route and real adapters', () => {
  const list = rankInterfaces(interfaces, '192.168.1.23')
  assert.equal(list[0]!.address, '192.168.1.23')
  assert.equal(list.some(a => a.address.startsWith('169.254') || a.address.startsWith('127.')), false)
  assert.deepEqual(list.filter(a => a.virtual).map(a => a.address).sort(), ['100.90.1.2', '192.168.40.1'])
  assert.deepEqual(list.slice(-2).map(a => a.virtual), [true, true])
  // A full-tunnel VPN as default route still comes after real adapters.
  assert.equal(rankInterfaces(interfaces, '100.90.1.2').at(0)!.virtual, false)
  assert.ok(sameSubnet('10.1.2.3', '10.9.9.9', '255.0.0.0'))
  assert.equal(sameSubnet('192.168.1.1', '192.168.2.1', '255.255.255.0'), false)
})

test('localAddressFor and change events', async () => {
  let current = interfaces
  const net = new LanNetworkInfo(nullLogger, { interfaces: () => current, defaultRoute: async () => '192.168.1.23' })
  const changes: string[][] = []
  net.on('change', a => changes.push(a.map(x => x.address)))
  await net.refresh()
  assert.equal(net.localAddressFor('192.168.40.77'), '192.168.40.1')
  assert.equal(net.localAddressFor('10.200.0.1'), '10.0.0.5')
  assert.equal(net.localAddressFor('8.8.8.8'), '192.168.1.23')
  assert.equal(net.localAddressFor('127.0.0.1'), '127.0.0.1')
  assert.equal(net.localAddressFor('::ffff:192.168.1.5'), '192.168.1.23')
  assert.equal(net.localAddressFor(''), '192.168.1.23')
  changes.length = 0
  await net.refresh()
  assert.deepEqual(changes, [])
  current = { 'Wi-Fi': [v4('192.168.1.99')] }
  await net.refresh()
  assert.deepEqual(changes, [['192.168.1.99']])
  current = {}
  await net.refresh()
  assert.equal(net.localAddressFor('192.168.1.5'), '192.168.1.23') // route still known
  net.dispose()
  const offline = new LanNetworkInfo(nullLogger, { interfaces: () => ({}), defaultRoute: async () => null })
  assert.equal(offline.localAddressFor(null), '127.0.0.1')
  offline.dispose()
})

test('works with the real system and does not keep the process alive', async () => {
  const net = createNetworkInfo({ log: nullLogger }) as LanNetworkInfo
  await net.refresh()
  for (const a of net.addresses()) assert.match(a.address, /^\d+\.\d+\.\d+\.\d+$/)
  assert.equal(net.localAddressFor('127.0.0.1'), '127.0.0.1')
})
