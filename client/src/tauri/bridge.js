// Transport bridge for renderer.js:
// Uses Tauri IPC inside the desktop app, and HTTP + WebSocket in a remote browser.
import { invoke as tauriInvoke } from '@tauri-apps/api/core'
import { getCurrentWindow } from '@tauri-apps/api/window'

export const isTauri = typeof window !== 'undefined' && Boolean(window.__TAURI_INTERNALS__)
export const isWebMode = !isTauri

export class ConflictError extends Error {
  constructor (currentHash, content) {
    super('File changed on disk since last load')
    this.name = 'ConflictError'
    this.currentHash = currentHash
    this.content = content
  }
}

export function getDocId () {
  return new URLSearchParams(window.location.search).get('id') || ''
}

const CLIENT_ID = Math.random().toString(36).slice(2) + Date.now().toString(36)

let currentHash = null
let currentDocName = 'export'
let lastWsStatus = 'connecting'
let menuListeners = []
let fileChangedListeners = []
let desktopEditListeners = []
let wsStatusListeners = []
let ws = null
let wsReconnectTimer = null
let wsClosedManually = false

export function setCurrentHash (hash) {
  currentHash = hash
}

export function getCurrentHash () {
  return currentHash
}

export function emitWebMenu (payload) {
  for (const fn of menuListeners) {
    fn(payload)
  }
}

export async function getDocState () {
  if (isTauri) {
    return tauriInvoke('get_doc_state')
  }
  const id = getDocId()
  if (!id) {
    throw new Error('Missing document id')
  }
  const res = await fetch(`/api/docs/${encodeURIComponent(id)}`, { cache: 'no-store' })
  if (!res.ok) {
    throw new Error(`Could not load document (${res.status})`)
  }
  const state = await res.json()
  currentHash = state.hash || null
  currentDocName = state.name || 'export'
  return state
}

export async function saveFile (data, { force = false } = {}) {
  if (isTauri) {
    return tauriInvoke('save_file', { data })
  }
  const id = getDocId()
  const res = await fetch(`/api/docs/${encodeURIComponent(id)}/save`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ data, baseHash: currentHash, force, clientId: CLIENT_ID })
  })
  if (res.status === 409) {
    const body = await res.json()
    throw new ConflictError(body.currentHash, body.content)
  }
  if (!res.ok) {
    const body = await res.json().catch(() => ({}))
    throw new Error(body.error || `Save failed (${res.status})`)
  }
  const body = await res.json()
  currentHash = body.hash
  return [body.filePath, body.timestamp, body.isUntitled]
}

export async function commitData (objects) {
  if (isTauri) {
    return tauriInvoke('commit_data', { objects })
  }
  const id = getDocId()
  const res = await fetch(`/api/docs/${encodeURIComponent(id)}/commit`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ objects })
  })
  if (!res.ok) {
    throw new Error(`Commit failed (${res.status})`)
  }
}

export function localStoreSet (key, value) {
  if (isTauri) {
    tauriInvoke('local_store_set', { key, value })
    return
  }
  const id = getDocId()
  fetch(`/api/docs/${encodeURIComponent(id)}/settings`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ key, value })
  }).catch((e) => console.error('Setting update failed:', e))
}

export function setEditMode (isEditMode) {
  if (isTauri) {
    tauriInvoke('set_edit_mode', { isEditMode })
  }
}

export async function saveFileDialog () {
  if (!isTauri) { return null }
  return tauriInvoke('save_file_dialog')
}

export async function saveAs (newPath) {
  if (!isTauri) { throw new Error('Save As is only available in the desktop app') }
  return tauriInvoke('save_as', { newPath })
}

export async function askSaveChanges () {
  if (!isTauri) { return 'cancel' }
  return tauriInvoke('ask_save_changes')
}

export async function closeDocument () {
  if (isTauri) {
    await tauriInvoke('close_document')
  }
}

export async function exportDocument (format, content) {
  if (isTauri) {
    const filePath = await tauriInvoke('export_file_dialog', { format })
    if (!filePath) { return }
    if (format === 'docx') {
      await tauriInvoke('export_docx', { path: filePath, content })
    } else {
      await tauriInvoke('export_file', { path: filePath, content })
    }
    return
  }

  // Browser download
  let blob
  if (format === 'docx') {
    const id = getDocId()
    const res = await fetch(`/api/docs/${encodeURIComponent(id)}/export/docx`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ content })
    })
    if (!res.ok) {
      const err = await res.json().catch(() => ({}))
      throw new Error(err.error || `DOCX export failed (${res.status})`)
    }
    blob = await res.blob()
  } else {
    const mime = format === 'json' ? 'application/json;charset=utf-8' : 'text/plain;charset=utf-8'
    blob = new Blob([content], { type: mime })
  }

  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `${currentDocName}.${format}`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

export function onMenuClicked (handler) {
  if (isTauri) {
    getCurrentWindow().listen('menu-clicked', (e) => handler(e.payload))
    return
  }
  menuListeners.push(handler)
}

export function onFileChanged (handler) {
  if (isTauri) {
    getCurrentWindow().listen('file-changed', (e) => handler(e.payload))
    return
  }
  fileChangedListeners.push(handler)
  ensureWebSocket()
}

export function onDesktopEditMode (handler) {
  if (isTauri) { return }
  desktopEditListeners.push(handler)
  ensureWebSocket()
}

export function onWsStatus (handler) {
  if (isTauri) { return }
  wsStatusListeners.push(handler)
  handler(lastWsStatus)
}

export function onWindowClose (handler) {
  if (isTauri) {
    getCurrentWindow().onCloseRequested(handler)
  }
}

export async function reloadFromServer () {
  if (isTauri) { return null }
  const id = getDocId()
  const res = await fetch(`/api/docs/${encodeURIComponent(id)}`, { cache: 'no-store' })
  if (!res.ok) { return null }
  const state = await res.json()
  for (const fn of desktopEditListeners) {
    fn(Boolean(state.isDesktopEditing))
  }
  return state
}

function notifyWsStatus (status) {
  lastWsStatus = status
  for (const fn of wsStatusListeners) {
    fn(status)
  }
}

let visibilityBound = false

function ensureWebSocket () {
  if (isTauri || ws) { return }
  const id = getDocId()
  if (!id) { return }

  if (!visibilityBound) {
    visibilityBound = true
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible') {
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ type: 'sync' }))
        } else {
          connectWs(id)
        }
      }
    })
    window.addEventListener('beforeunload', () => {
      wsClosedManually = true
      if (ws) { ws.close() }
    })
  }
  connectWs(id)
}

function connectWs (id) {
  if (wsClosedManually) { return }
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
    return
  }
  if (wsReconnectTimer) {
    clearTimeout(wsReconnectTimer)
    wsReconnectTimer = null
  }
  const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
  const url = `${proto}//${window.location.host}/api/docs/${encodeURIComponent(id)}/ws`
  notifyWsStatus('connecting')
  const socket = new WebSocket(url)
  ws = socket

  socket.addEventListener('open', () => {
    notifyWsStatus('connected')
  })

  socket.addEventListener('message', async (ev) => {
    let msg
    try {
      msg = JSON.parse(ev.data)
    } catch {
      return
    }
    if (msg.type === 'fileChanged') {
      if (msg.originClientId && msg.originClientId === CLIENT_ID) {
        if (msg.hash) { currentHash = msg.hash }
        return
      }
      if (msg.hash && msg.hash === currentHash) {
        return
      }
      for (const fn of fileChangedListeners) {
        fn(msg.content, msg.hash || null)
      }
    } else if (msg.type === 'desktopEditMode') {
      for (const fn of desktopEditListeners) {
        fn(Boolean(msg.editing))
      }
    } else if (msg.type === 'head') {
      for (const fn of desktopEditListeners) {
        fn(Boolean(msg.isDesktopEditing))
      }
      if (msg.hash && currentHash && msg.hash !== currentHash) {
        const fresh = await reloadFromServer()
        if (fresh && fresh.fileData !== null) {
          for (const fn of fileChangedListeners) {
            fn(fresh.fileData, fresh.hash || null)
          }
        }
      }
    }
  })

  socket.addEventListener('close', () => {
    if (ws === socket) { ws = null }
    notifyWsStatus('disconnected')
    if (!wsClosedManually && document.visibilityState !== 'hidden') {
      wsReconnectTimer = setTimeout(() => connectWs(id), 2000)
    }
  })

  socket.addEventListener('error', () => {
    try { socket.close() } catch { /* ignore */ }
  })
}
