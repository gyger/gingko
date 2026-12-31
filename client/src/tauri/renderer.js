// Tauri port of src/electron/renderer.js — the document window.
// Also runs in a remote browser when served by the embedded web server.
import * as bridge from './bridge.js'
import commitTree from './commit.js'
import './math.js'

const Mousetrap = require('mousetrap')
const helpers = require('../shared/doc-helpers')

// Init Vars

window.elmMessages = []
let lastActivesScrolled = null
let lastColumnScrolled = null
let ticking = false
let DIRTY = false
let isUntitled = false
let closing = false
let saveWaiters = []
const savedImmutables = new Set()
const GIT_LIKE_DATA = Symbol.for('couchdb')
const getDataType = () => GIT_LIKE_DATA

const localStore = {
  isReady: () => { return true },
  set: (key, value) => {
    bridge.localStoreSet(key, value)
  }
}

let gingkoElectron

const objectsToElmData = (objs) => {
  const groups = {}
  for (const obj of objs) {
    const key = Object.prototype.hasOwnProperty.call(obj, 'type') ? obj.type : obj._id
    if (!groups[key]) { groups[key] = [] }
    groups[key].push(obj)
  }
  return groups
}

/* ==== Web-mode chrome (browser only, never rendered in Tauri window) ==== */

let desktopEditingBadgeEl = null
let wsDotEl = null

function syncWebTopbarTheme (themeName) {
  document.documentElement.classList.toggle('web-dark', themeName === 'dark')
}

function setupWebChrome (docState) {
  document.documentElement.classList.add('web-mode')
  syncWebTopbarTheme(docState.fileSettings && docState.fileSettings.theme)
  document.title = `${docState.name || docState.filePath} - Gingko Writer`

  // Keep #desktop-root and #mobile-buttons above the mobile soft keyboard.
  if (window.visualViewport) {
    const syncViewport = () => {
      document.documentElement.style.setProperty('--app-height', `${window.visualViewport.height}px`)
    }
    syncViewport()
    window.visualViewport.addEventListener('resize', syncViewport)
    window.visualViewport.addEventListener('scroll', syncViewport)
  }

  // Warn before closing tab with unsaved changes.
  window.addEventListener('beforeunload', (e) => {
    const editingActive = document.activeElement && document.activeElement.nodeName === 'TEXTAREA'
    if (DIRTY || editingActive) {
      e.preventDefault()
      e.returnValue = ''
    }
  })

  const bar = document.createElement('div')
  bar.id = 'web-topbar'

  const left = document.createElement('div')
  left.className = 'wt-left'

  const backBtn = document.createElement('a')
  backBtn.className = 'wt-btn'
  backBtn.href = '/'
  backBtn.textContent = '←'
  backBtn.title = 'Back to documents'
  left.appendChild(backBtn)

  const titleEl = document.createElement('span')
  titleEl.className = 'wt-title'
  titleEl.textContent = docState.name || docState.filePath
  left.appendChild(titleEl)

  const right = document.createElement('div')
  right.className = 'wt-right'

  desktopEditingBadgeEl = document.createElement('span')
  desktopEditingBadgeEl.className = 'wt-badge' + (docState.isDesktopEditing ? ' visible' : '')
  desktopEditingBadgeEl.textContent = 'Desktop editing'
  desktopEditingBadgeEl.title = 'A card is currently being edited in the desktop app'
  right.appendChild(desktopEditingBadgeEl)

  wsDotEl = document.createElement('span')
  wsDotEl.className = 'wt-ws-dot'
  wsDotEl.title = 'Live sync status'
  right.appendChild(wsDotEl)

  const undoBtn = document.createElement('button')
  undoBtn.className = 'wt-btn'
  undoBtn.type = 'button'
  undoBtn.textContent = '↺'
  undoBtn.title = 'Undo / Version History'
  undoBtn.addEventListener('click', () => bridge.emitWebMenu('menu:undo'))
  right.appendChild(undoBtn)

  const menuBtn = document.createElement('button')
  menuBtn.className = 'wt-btn'
  menuBtn.type = 'button'
  menuBtn.textContent = '⋯'
  menuBtn.title = 'Document menu'
  right.appendChild(menuBtn)

  bar.appendChild(left)
  bar.appendChild(right)

  const menu = document.createElement('div')
  menu.id = 'web-topbar-menu'

  const actionsLabel = document.createElement('div')
  actionsLabel.className = 'wt-menu-label'
  actionsLabel.textContent = 'Document'
  menu.appendChild(actionsLabel)

  const reloadBtn = document.createElement('button')
  reloadBtn.type = 'button'
  reloadBtn.textContent = 'Reload from disk'
  reloadBtn.addEventListener('click', async () => {
    menu.classList.remove('open')
    const fresh = await bridge.reloadFromServer()
    if (fresh && fresh.fileData !== null) {
      handleIncomingFileChange(fresh.fileData, fresh.hash)
    }
  })
  menu.appendChild(reloadBtn)

  const exportBtn = document.createElement('button')
  exportBtn.type = 'button'
  exportBtn.textContent = 'Export…'
  exportBtn.addEventListener('click', () => {
    menu.classList.remove('open')
    bridge.emitWebMenu('menu:export')
  })
  menu.appendChild(exportBtn)

  menu.appendChild(document.createElement('hr'))

  const themeLabel = document.createElement('div')
  themeLabel.className = 'wt-menu-label'
  themeLabel.textContent = 'Theme'
  menu.appendChild(themeLabel)

  for (const [id, label] of [
    ['default', 'Default'],
    ['classic', 'Classic'],
    ['gray', 'Gray'],
    ['green', 'Green'],
    ['turquoise', 'Turquoise'],
    ['dark', 'Dark']
  ]) {
    const tBtn = document.createElement('button')
    tBtn.type = 'button'
    tBtn.textContent = label
    tBtn.addEventListener('click', () => {
      menu.classList.remove('open')
      bridge.emitWebMenu(`theme:${id}`)
    })
    menu.appendChild(tBtn)
  }

  menuBtn.addEventListener('click', (e) => {
    e.stopPropagation()
    menu.classList.toggle('open')
  })
  document.addEventListener('click', (e) => {
    if (!menu.contains(e.target) && e.target !== menuBtn) {
      menu.classList.remove('open')
    }
  })

  // Mounted on <html> so Elm's Browser.document control of <body> is untouched.
  document.documentElement.appendChild(bar)
  document.documentElement.appendChild(menu)

  bridge.onDesktopEditMode((editing) => {
    if (desktopEditingBadgeEl) {
      desktopEditingBadgeEl.classList.toggle('visible', editing)
    }
  })

  bridge.onWsStatus((status) => {
    if (wsDotEl) {
      wsDotEl.className = 'wt-ws-dot ' + (status === 'connected' ? 'connected' : status === 'disconnected' ? 'disconnected' : '')
    }
  })
}

/* ==== Startup: fetch document state from the backend ==== */

async function start () {
  let docState
  try {
    docState = await bridge.getDocState()
  } catch (e) {
    document.body.innerHTML =
      `<div style="font-family:system-ui;padding:2rem"><h2>Could not open document</h2><p>${String(e)}</p><p><a href="/">Back to documents</a></p></div>`
    return
  }

  DIRTY = docState.fileData === null
  isUntitled = docState.isUntitled

  const timestamp = Date.now()
  gingkoElectron = window.Elm.Electron.Electron.init({
    flags: {
      filePath: docState.filePath,
      fileData: docState.fileData,
      fileSettings: docState.fileSettings,
      undoData: objectsToElmData(docState.undoData),
      globalData: {
        seed: timestamp,
        currentTime: timestamp,
        isMac: navigator.platform.toUpperCase().indexOf('MAC') >= 0
      },
      isUntitled
    }
  })

  gingkoElectron.ports.infoForOutside.subscribe((elmdata) => {
    fromElm(elmdata.tag, elmdata.data)
  })

  if (bridge.isWebMode) {
    setupWebChrome(docState)
  }
}
start()

/* ==== Menu events from the backend ==== */

bridge.onMenuClicked(async (payload) => {
  switch (payload) {
    case 'menu:save':
    case 'menu:saveas':
      await saveThisAs()
      break

    case 'menu:export':
      toElm(null, 'docMsgs', 'ClickedExport')
      break

    case 'menu:undo':
      toElm('mod+z', 'docMsgs', 'Keyboard')
      break

    case 'menu:cut':
      toElm('mod+x', 'docMsgs', 'Keyboard')
      break

    case 'menu:copy':
      toElm('mod+c', 'docMsgs', 'Keyboard')
      break

    case 'menu:paste':
      toElm('mod+v', 'docMsgs', 'Keyboard')
      break

    case 'menu:pasteinto':
      toElm('mod+shift+v', 'docMsgs', 'Keyboard')
      break

    default:
      if (payload.startsWith('theme:')) {
        const themeName = payload.slice('theme:'.length)
        syncWebTopbarTheme(themeName)
        // Theme.decoder expects an object with a "theme" field.
        toElm({ theme: themeName }, 'docMsgs', 'ThemeChanged')
      }
  }
})

// The Edit menu offers text commands while a card is being edited, and card
// commands otherwise.
document.addEventListener('focusin', (e) => {
  if (e.target.nodeName === 'TEXTAREA') { bridge.setEditMode(true) }
})
document.addEventListener('focusout', (e) => {
  if (e.target.nodeName === 'TEXTAREA') { bridge.setEditMode(false) }
})

/* ==== External file changes (e.g. an agent or remote browser editing the .gkw) ==== */

function handleIncomingFileChange (content, hash) {
  const editingActive = document.activeElement && document.activeElement.nodeName === 'TEXTAREA'
  if (DIRTY || editingActive) {
    const reload = window.confirm(
      'This file was changed elsewhere.\nReload it and discard your unsaved changes?'
    )
    if (!reload) { return }
  }
  if (hash) {
    bridge.setCurrentHash(hash)
  }
  DIRTY = false
  toElm(content, 'docMsgs', 'FileChangedOnDisk')
}

bridge.onFileChanged((content, hash) => {
  handleIncomingFileChange(content, hash)
})

// Has Elm write the document as it stands (including the card being edited)
// and resolves with whether that write succeeded.
function requestSave () {
  const saved = new Promise((resolve) => saveWaiters.push(resolve))
  toElm(null, 'docMsgs', 'SaveRequested')
  return saved
}

async function saveThisAs () {
  const newPath = await bridge.saveFileDialog()
  if (!newPath) { return false }
  try {
    const [savedPath, timestamp, untitled] = await bridge.saveAs(newPath)
    DIRTY = false
    isUntitled = untitled
    toElm([savedPath, timestamp], 'docMsgs', 'SavedToFile')
  } catch (e) {
    console.error(e)
    toElm(String(e), 'docMsgs', 'SaveError')
    return false
  }
  // save_as copies the file as last saved; write the current content too.
  return requestSave()
}

/* ==== Window close handling ==== */

bridge.onWindowClose(async (event) => {
  if (closing) { return }
  if (isUntitled) {
    event.preventDefault()
    const answer = await bridge.askSaveChanges()
    switch (answer) {
      case 'discard':
        closing = true
        await bridge.closeDocument()
        break

      case 'save':
        if (await saveThisAs()) {
          closing = true
          await bridge.closeDocument()
        }
        break
    }
  } else if (DIRTY) {
    // Close once the latest changes are written; if that fails, stay open
    // with the error in the save indicator.
    event.preventDefault()
    if (await requestSave()) {
      closing = true
      await bridge.closeDocument()
    }
  }
  // Otherwise: let the close proceed; the backend cleans up on Destroyed.
})

window.checkboxClicked = (cardId, number) => {
  toElm([cardId, number], 'docMsgs', 'CheckboxClicked')
}

/* === Elm / JS Interop === */

const fromElm = (msg, elmData) => {
  window.elmMessages.push({ tag: msg, data: elmData })
  window.elmMessages = window.elmMessages.slice(-10)

  const casesTauri = {
    Alert: () => {
      window.alert(elmData)
    },

    SaveThemeSetting: () => {
      localStore.set('theme', elmData)
    },

    SaveUserSetting: () => {
      localStore.set(elmData[0], elmData[1])
    },

    SetDirty: () => {
      DIRTY = elmData
    },

    DragStart: () => {
      const cardElement = elmData.target.parentElement
      const cardId = cardElement.id.replace(/^card-/, '')
      elmData.dataTransfer.setDragImage(cardElement, 0, 0)
      elmData.dataTransfer.setData('text', '')
      toElm(cardId, 'docMsgs', 'DragStarted')
    },

    DragDone: () => {},

    SendCollabState: () => {},

    ScrollFullscreenCards: () => {
      helpers.scrollFullscreen(elmData)
    },

    CommitData: async () => {
      const [commitSha, objects] = await commitTree(
        elmData.author, elmData.parents, elmData.workingTree, Date.now(), elmData.metadata
      )
      objects.push({ _id: 'heads/master', type: 'ref', value: commitSha, ancestors: [], _rev: '' })

      const toPersist = objects.filter((o) => !savedImmutables.has(o._id))
      try {
        await bridge.commitData(toPersist)
        toPersist.forEach((o) => {
          if (o._id !== 'heads/master') { savedImmutables.add(o._id) }
        })
        toElm(objectsToElmData(objects), 'docMsgs', 'DataSaved')
      } catch (e) {
        console.error(e)
      }
    },

    ExportToFile: async () => {
      const format = elmData[0]
      const content = elmData[1]
      try {
        await bridge.exportDocument(format, content)
      } catch (e) {
        window.alert('Failed to Export\n' + e.toString())
      }
    },

    SaveToFile: async () => {
      const waiters = saveWaiters
      saveWaiters = []
      let ok = true
      try {
        const [filePath, timestamp, untitled] = await bridge.saveFile(elmData[1])
        DIRTY = false
        isUntitled = untitled
        toElm([filePath, timestamp], 'docMsgs', 'SavedToFile')
      } catch (e) {
        if (e instanceof bridge.ConflictError) {
          const reload = window.confirm(
            'This document was modified elsewhere.\n\n' +
            'Press OK to reload the newer version (discarding this save), or Cancel to overwrite with your version.'
          )
          if (reload) {
            bridge.setCurrentHash(e.currentHash)
            DIRTY = false
            toElm(e.content, 'docMsgs', 'FileChangedOnDisk')
          } else {
            try {
              const [filePath, timestamp, untitled] = await bridge.saveFile(elmData[1], { force: true })
              DIRTY = false
              isUntitled = untitled
              toElm([filePath, timestamp], 'docMsgs', 'SavedToFile')
            } catch (e2) {
              console.error(e2)
              toElm(String(e2), 'docMsgs', 'SaveError')
              ok = false
            }
          }
        } else {
          console.error(e)
          toElm(String(e), 'docMsgs', 'SaveError')
          ok = false
        }
      }
      waiters.forEach((resolve) => resolve(ok))
    }
  }

  const params = { localStore, lastColumnScrolled, lastActivesScrolled, ticking, DIRTY }

  const cases = Object.assign(helpers.casesShared(elmData, params), casesTauri)

  try {
    cases[msg]()
  } catch (err) {
    console.error('Unexpected message from Elm : ', msg, elmData, err)
  }
}

function toElm (data, portName, tagName) {
  if (!gingkoElectron) { return }
  const portExists = Object.prototype.hasOwnProperty.call(gingkoElectron.ports, portName)
  const tagGiven = typeof tagName === 'string'

  if (portExists) {
    var dataToSend

    if (tagGiven) {
      dataToSend = { tag: tagName, data: data }
    } else {
      dataToSend = data
    }
    gingkoElectron.ports[portName].send(dataToSend)
  } else {
    console.error('Unknown port', portName, data)
  }
}

/* === Custom textareas === */

helpers.defineCustomTextarea(toElm, getDataType)

/* === Keyboard === */

const desktopShortcuts = helpers.shortcuts
  .filter((x) => x !== 'mod+s' && x !== 'mod+o')

Mousetrap.bind(desktopShortcuts, function (e, s) {
  switch (s) {
    case 'enter':
      if (document.activeElement.nodeName === 'TEXTAREA') {
        return
      } else {
        toElm('enter', 'docMsgs', 'Keyboard')
      }
      break

    case 'mod+c': {
      const exportPreview = document.getElementById('export-preview')
      if (exportPreview !== null) {
        return
      } else {
        toElm('mod+c', 'docMsgs', 'Keyboard')
      }
      break
    }

    case 'mod+v':
    case 'mod+shift+v': {
      const elmTag = s === 'mod+v' ? 'Paste' : 'PasteInto'

      navigator.clipboard.readText()
        .then(clipString => {
          try {
            const clipObj = JSON.parse(clipString)
            toElm(clipObj, 'docMsgs', elmTag)
          } catch {
            toElm(clipString, 'docMsgs', elmTag)
          }
        })
      break
    }

    case 'alt+0':
    case 'alt+1':
    case 'alt+2':
    case 'alt+3':
    case 'alt+4':
    case 'alt+5':
    case 'alt+6':
      if (document.activeElement.nodeName === 'TEXTAREA') {
        const num = Number(s[s.length - 1])
        const currentText = document.activeElement.value
        const newText = currentText.replace(/^(#{0,6}) ?(.*)/, num === 0 ? '$2' : '#'.repeat(num) + ' $2')
        document.activeElement.value = newText
        DIRTY = true
        toElm(newText, 'docMsgs', 'FieldChanged')

        const cardElementId = document.activeElement.id.replace(/^card-edit/, 'card')
        const card = document.getElementById(cardElementId)
        if (card !== null) {
          card.dataset.clonedContent = newText
        }
      }
      break

    default:
      toElm(s, 'docMsgs', 'Keyboard')
  }

  if (helpers.needOverride.includes(s)) {
    return false
  }
})
