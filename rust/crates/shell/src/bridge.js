// Runs before the page's own script and provides `window.farscreen` (UiBridge in src/shared/ipc.ts).
(() => {
  const host = window.chrome?.webview
  if (!host || window.farscreen || window.top !== window) return

  const calls = new Map()
  const states = new Set()
  const signals = new Set()
  const paths = new WeakMap()
  let unheard = [] // signals that arrive before the page listens
  // The last one, for every listener that comes later: the settings start to listen after the rest of
  // the page, when the first state is there.
  let section
  let lastId = 0

  const ask = (t, body, files) =>
    new Promise(resolve => {
      const id = ++lastId
      calls.set(id, resolve)
      const message = { t, id, ...body }
      if (files) host.postMessageWithAdditionalObjects(message, files)
      else host.postMessage(message)
    })

  const subscribe = (set, listener) => {
    const own = value => listener(value) // the same function may subscribe twice
    set.add(own)
    return () => void set.delete(own)
  }

  const painted = () => host.postMessage({ t: 'painted' })

  host.addEventListener('message', ({ data }) => {
    switch (data.t) {
      case 'answer':
        calls.get(data.id)?.(data.v)
        calls.delete(data.id)
        break
      case 'state':
        for (const listener of [...states]) listener(data.v)
        break
      case 'signal':
        if (data.v.type === 'section') section = data.v
        else if (signals.size === 0) unheard.push(data.v)
        for (const listener of [...signals]) listener(data.v)
        break
      case 'shown':
        // The second frame starts after the first one was handed to the compositor.
        requestAnimationFrame(() => requestAnimationFrame(painted))
        break
    }
  })

  new PerformanceObserver(list => {
    if (list.getEntriesByName('first-contentful-paint').length > 0) painted()
  }).observe({ type: 'paint', buffered: true })

  // The path of a dropped file is only known to the host, and asking takes a round trip, while
  // pathForFile must answer at once. So the drop is held back, and repeated when the paths are known.
  window.addEventListener(
    'drop',
    event => {
      const files = host.droppedFiles?.(event) ?? [...(event.dataTransfer?.files ?? [])]
      if (!event.isTrusted || files.length === 0) return
      event.preventDefault()
      event.stopImmediatePropagation()
      const { target, clientX, clientY, screenX, screenY, ctrlKey, shiftKey, altKey } = event
      // The browser empties the original list once this handler returns.
      const dataTransfer = new DataTransfer()
      for (const file of files) dataTransfer.items.add(file)
      void ask('drop', {}, files).then(found => {
        files.forEach((file, i) => paths.set(file, found[i] ?? ''))
        const again = new DragEvent('drop', {
          bubbles: true, cancelable: true, composed: true, dataTransfer,
          clientX, clientY, screenX, screenY, ctrlKey, shiftKey, altKey,
        })
        ;(target instanceof Node && target.isConnected ? target : document.documentElement).dispatchEvent(again)
      })
    },
    true,
  )

  Object.defineProperty(window, 'farscreen', {
    value: Object.freeze({
      windowKind: new URLSearchParams(location.search).get('window') === 'settings' ? 'settings' : 'panel',
      getState: () => ask('state', {}),
      onState: listener => subscribe(states, listener),
      onSignal: listener => {
        const off = subscribe(signals, listener)
        const waiting = unheard
        unheard = []
        for (const signal of waiting) listener(signal)
        if (section) listener(section)
        return off
      },
      command: command => ask('command', { command }),
      pathForFile: file => paths.get(file) ?? '',
    }),
  })
})()
