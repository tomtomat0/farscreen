/** Tiny tolerant XML reader, enough for UPnP descriptions and SOAP answers. Namespace prefixes are dropped. */
export interface XmlNode {
  name: string
  text: string
  children: XmlNode[]
}

const ENTITIES: Record<string, string> = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'" }

export function decodeXml(s: string): string {
  return s.replace(/&(#x[0-9a-f]+|#\d+|[a-z]+);/gi, (whole, e: string) => {
    if (e[0] !== '#') return ENTITIES[e.toLowerCase()] ?? whole
    const code = /^#x/i.test(e) ? parseInt(e.slice(2), 16) : parseInt(e.slice(1), 10)
    return code > 0 && code <= 0x10ffff ? String.fromCodePoint(code) : ''
  })
}

export function escapeXml(s: string): string {
  // Control characters are illegal in XML 1.0 even when escaped.
  return s
    .replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f]/g, '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&apos;')
}

const local = (n: string): string => n.slice(n.indexOf(':') + 1)

/**
 * Single forward scan; every construct is found with indexOf or one pass over its own bytes, so
 * the cost stays linear even for hostile input (devices on the LAN are untrusted). Anything left
 * unterminated ends the document: nothing after it could be terminated either.
 */
export function parseXml(xml: string): XmlNode {
  const root: XmlNode = { name: '', text: '', children: [] }
  const stack: XmlNode[] = [root]
  const top = (): XmlNode => stack[stack.length - 1]!
  const n = xml.length
  let at = 0
  while (at < n) {
    const lt = xml.indexOf('<', at)
    if (lt < 0) {
      top().text += decodeXml(xml.slice(at))
      break
    }
    if (lt > at) top().text += decodeXml(xml.slice(at, lt))
    if (xml.startsWith('<!--', lt)) {
      const end = xml.indexOf('-->', lt + 4)
      if (end < 0) break
      at = end + 3
      continue
    }
    if (xml.startsWith('<![CDATA[', lt)) {
      const end = xml.indexOf(']]>', lt + 9)
      if (end < 0) break
      top().text += xml.slice(lt + 9, end)
      at = end + 3
      continue
    }
    if (xml[lt + 1] === '?' || xml[lt + 1] === '!') {
      const end = xml.indexOf('>', lt + 2)
      if (end < 0) break
      at = end + 1
      continue
    }
    const next = xml[lt + 1]
    if (next === undefined || next === '>' || /\s/.test(next) || (next === '/' && /^[\s>]?$/.test(xml[lt + 2] ?? ''))) {
      // Not markup ('a < b'): the '<' is dropped and reading goes on right after it.
      at = lt + 1
      continue
    }
    // A tag: its end is the first '>' outside quoted attribute values.
    let end = lt + 1
    let quote = ''
    for (; end < n; end++) {
      const c = xml[end]
      if (quote) {
        if (c === quote) quote = ''
      } else if (c === '"' || c === "'") quote = c
      else if (c === '>') break
    }
    if (end >= n) break
    const body = xml.slice(lt + 1, end)
    at = end + 1
    if (body[0] === '/') {
      // Pop to the matching element; ignore stray closing tags.
      const name = local(body.slice(1).trim().split(/\s/)[0] ?? '')
      for (let i = stack.length - 1; i > 0; i--) {
        if (stack[i]!.name === name) {
          stack.length = i
          break
        }
      }
      continue
    }
    const tag = /^[^\s/>]+/.exec(body)
    if (!tag) {
      // Not a tag ('< a>'): the '<' is dropped, the rest read as text.
      top().text += decodeXml(body + '>')
      continue
    }
    const node: XmlNode = { name: local(tag[0]), text: '', children: [] }
    top().children.push(node)
    if (!/\/\s*$/.test(body.slice(tag[0].length)) && stack.length < 64) stack.push(node)
  }
  return root
}

/** First descendant with that local name, depth first. */
export function find(node: XmlNode, name: string): XmlNode | undefined {
  for (const c of node.children) {
    if (c.name === name) return c
    const deep = find(c, name)
    if (deep) return deep
  }
  return undefined
}

export function findAll(node: XmlNode, name: string, out: XmlNode[] = []): XmlNode[] {
  for (const c of node.children) {
    if (c.name === name) out.push(c)
    findAll(c, name, out)
  }
  return out
}

/** Trimmed text of a direct child. */
export function childText(node: XmlNode, name: string): string {
  return node.children.find(c => c.name === name)?.text.trim() ?? ''
}
