// Runs before bridge.js on Linux and gives it what it uses of WebView2: `window.chrome.webview`.
(() => {
  const host = window.webkit?.messageHandlers?.farscreen
  if (!host || window.chrome || window.top !== window) return

  const listeners = new Set()
  let names = [] // of the files above the window
  const postMessage = message => void host.postMessage(JSON.stringify(message))

  window.chrome = Object.freeze({
    webview: Object.freeze({
      postMessage,
      // The host knows the paths of the last drop, and finds them by name.
      postMessageWithAdditionalObjects: (message, files) => postMessage({ ...message, names: Array.from(files, f => f.name) }),
      addEventListener: (type, listener) => {
        if (type === 'message') listeners.add(listener)
      },
      // For bridge.js. WebKitGTK 2.52 tells a page only that addresses are dropped, not that they are
      // files, so files with their names stand in for them.
      droppedFiles: event => (standIn(event) ? names.map(name => new File([], name)) : undefined),
    }),
  })

  const standIn = ({ isTrusted, dataTransfer }) =>
    isTrusted && names.length > 0 && dataTransfer?.files.length === 0 && dataTransfer.types.includes('text/uri-list') && !dataTransfer.types.includes('Files')

  // The page looks for files while they are above it. It sees an event that has one, and its answer
  // goes to the real one.
  for (const type of ['dragenter', 'dragover']) {
    window.addEventListener(
      type,
      event => {
        if (!standIn(event)) return
        event.stopImmediatePropagation()
        const dataTransfer = new DataTransfer()
        dataTransfer.items.add(new File([], names[0]))
        const { clientX, clientY, screenX, screenY } = event
        const again = new DragEvent(type, { bubbles: true, cancelable: true, composed: true, dataTransfer, clientX, clientY, screenX, screenY })
        if (event.target.dispatchEvent(again)) return
        event.preventDefault()
        event.dataTransfer.dropEffect = 'copy'
      },
      true,
    )
  }

  // The host calls this with each message.
  Object.defineProperty(window, '__farscreen', {
    value: data => {
      if (data.t === 'names') names = data.v
      // The window has a title bar with a close button, so app.css leaves out the page's own.
      else if (data.t === 'titled') document.documentElement.classList.toggle('titled', data.v)
      else for (const listener of [...listeners]) listener({ data })
    },
  })

  // WebKit does not know `app-region: drag` of app.css, with which the pinned panel is moved.
  window.addEventListener('mousedown', event => {
    const at = event.target
    if (event.button !== 0 || !(at instanceof Element)) return
    if (at.closest('.bar.movable') && !at.closest('button, a, input, select')) postMessage({ t: 'drag' })
  })
})()
