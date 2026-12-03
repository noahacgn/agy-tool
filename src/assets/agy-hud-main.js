'use strict';
const fs = require('fs');
const os = require('os');
const path = require('path');

try {
  const { app } = require('electron');
  if (app && typeof app.isReady === 'function' && !app.isReady()) {
    if (!app.commandLine.hasSwitch('remote-debugging-port')) {
      app.commandLine.appendSwitch('remote-debugging-port', '0');
    }
  }
} catch {}

function getHudSource() {
  try {
    return fs.readFileSync(path.join(__dirname, 'agy-hud.js'), 'utf8');
  } catch {
    return '';
  }
}

function readConfiguredContextCap() {
  try {
    const cfgPath = path.join(os.homedir(), '.gemini', 'config', 'config.json');
    if (!fs.existsSync(cfgPath)) return 0;
    const obj = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
    const cw = String(obj.contextWindow || '').toUpperCase();
    if (cw === '900K' || cw === '1M') return 983040;
    if (cw === '512K') return 512000;
    return 0;
  } catch {
    return 0;
  }
}

exports.installAgyHud = function (win) {
  const wc = win && win.webContents;
  if (!win || !wc) return;
  if (process.platform === 'win32') {
    try {
      if (typeof win.setMenuBarVisibility === 'function') win.setMenuBarVisibility(false);
      win.autoHideMenuBar = true;
    } catch {}
  }
  const inject = () => {
    try {
      if (win.isDestroyed?.() || wc.isDestroyed?.()) return;
      const url = wc.getURL() || '';
      if (!/^https:\/\/127\.0\.0\.1:\d+\//.test(url)) return;
      const src = getHudSource();
      if (src) {
        const cap = readConfiguredContextCap();
        const boot = `try{if(${cap}>0)localStorage.setItem('agy-hud-ctx-cap','${cap}');else localStorage.removeItem('agy-hud-ctx-cap');}catch{};\n`;
        void wc.executeJavaScript(boot + src).catch(() => {});
      }
    } catch {}
  };
  wc.on('did-finish-load', inject);
  wc.on('did-navigate-in-page', inject);
};
