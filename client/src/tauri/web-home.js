// Mobile-friendly document picker for the embedded Gingko web server.

const openListEl = document.getElementById('open-list')
const recentListEl = document.getElementById('recent-list')
const errorBannerEl = document.getElementById('error-banner')
const statusDotEl = document.getElementById('status-dot')
const statusTextEl = document.getElementById('status-text')

function formatRelative (ms) {
  if (!ms) { return '' }
  const diffSec = Math.max(0, Math.round((Date.now() - ms) / 1000))
  if (diffSec < 60) { return 'Just now' }
  const diffMin = Math.round(diffSec / 60)
  if (diffMin < 60) { return `${diffMin} min ago` }
  const diffHr = Math.round(diffMin / 60)
  if (diffHr < 24) { return `${diffHr} hr ago` }
  const diffDays = Math.round(diffHr / 24)
  if (diffDays < 7) { return `${diffDays} d ago` }
  return new Date(ms).toLocaleDateString()
}

function makeDocRow (doc) {
  const row = document.createElement('a')
  row.className = 'doc-row'
  row.href = `/doc?id=${encodeURIComponent(doc.id)}`

  const main = document.createElement('div')
  main.className = 'doc-main'

  const name = document.createElement('div')
  name.className = 'doc-name'
  name.textContent = doc.isUntitled ? `${doc.name} (Untitled)` : doc.name
  main.appendChild(name)

  const meta = document.createElement('div')
  meta.className = 'doc-meta'
  const rel = formatRelative(doc.isOpen ? doc.mtimeMs : doc.atimeMs)
  meta.textContent = doc.isOpen ? `Modified ${rel}` : `Opened ${rel}`
  main.appendChild(meta)

  const badges = document.createElement('div')
  badges.className = 'badges'

  if (doc.isDesktopEditing) {
    const b = document.createElement('span')
    b.className = 'badge badge-editing'
    b.textContent = 'Editing'
    badges.appendChild(b)
  } else if (doc.isOpen) {
    const b = document.createElement('span')
    b.className = 'badge badge-open'
    b.textContent = 'Open'
    badges.appendChild(b)
  }

  const chevron = document.createElement('span')
  chevron.className = 'chevron'
  chevron.textContent = '›'
  badges.appendChild(chevron)

  row.appendChild(main)
  row.appendChild(badges)
  return row
}

function renderList (container, docs, emptyText) {
  container.innerHTML = ''
  if (docs.length === 0) {
    const empty = document.createElement('div')
    empty.className = 'empty'
    empty.textContent = emptyText
    container.appendChild(empty)
    return
  }
  for (const doc of docs) {
    container.appendChild(makeDocRow(doc))
  }
}

async function refreshDocs () {
  try {
    const res = await fetch('/api/docs', { cache: 'no-store' })
    if (!res.ok) { throw new Error(`HTTP ${res.status}`) }
    const docs = await res.json()
    errorBannerEl.style.display = 'none'
    renderList(
      openListEl,
      docs.filter((d) => d.isOpen),
      'No documents currently open on desktop.'
    )
    renderList(
      recentListEl,
      docs.filter((d) => !d.isOpen),
      'No recent documents.'
    )
  } catch (e) {
    errorBannerEl.textContent = `Could not reach Gingko desktop: ${e.message}`
    errorBannerEl.style.display = 'block'
  }
}

function setStatus (state) {
  statusDotEl.className = 'status-dot ' + (state === 'online' ? 'online' : state === 'offline' ? 'offline' : '')
  statusTextEl.textContent =
    state === 'online' ? 'Live' : state === 'offline' ? 'Reconnecting…' : 'Connecting…'
}

let ws = null
let reconnectTimer = null

function connectEvents () {
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
    return
  }
  const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
  setStatus('connecting')
  const socket = new WebSocket(`${proto}//${window.location.host}/api/events/ws`)
  ws = socket

  socket.addEventListener('open', () => {
    setStatus('online')
    refreshDocs()
  })

  socket.addEventListener('message', () => {
    refreshDocs()
  })

  socket.addEventListener('close', () => {
    if (ws === socket) { ws = null }
    setStatus('offline')
    if (document.visibilityState !== 'hidden') {
      reconnectTimer = setTimeout(connectEvents, 2000)
    }
  })

  socket.addEventListener('error', () => {
    try { socket.close() } catch { /* ignore */ }
  })
}

document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'visible') {
    refreshDocs()
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      if (reconnectTimer) { clearTimeout(reconnectTimer) }
      connectEvents()
    }
  }
})

refreshDocs()
connectEvents()
