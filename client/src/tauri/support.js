const config = require('../../config.js')

const supportModal = window.Elm.Electron.SupportModal.init()

supportModal.ports.copyEmail.subscribe((isUrgent) => {
  navigator.clipboard.writeText(isUrgent ? config.SUPPORT_URGENT_EMAIL : config.SUPPORT_EMAIL)
})
