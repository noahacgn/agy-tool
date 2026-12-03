'use strict';
const fs = require('fs');
const os = require('os');
const path = require('path');

const HUD_PREF_MSG_PREFIX = '__AGY_HUD_PREF__:';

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

function getHudPrefsPath() {
  return path.join(os.homedir(), '.gemini', 'agy-hud.json');
}

function readSavedShowCtxText() {
  try {
    const p = getHudPrefsPath();
    if (!fs.existsSync(p)) return null;
    const obj = JSON.parse(fs.readFileSync(p, 'utf8'));
    return typeof obj?.showCtxText === 'boolean' ? obj.showCtxText : null;
  } catch {
    return null;
  }
}

function writeSavedShowCtxText(val) {
  try {
    const p = getHudPrefsPath();
    fs.mkdirSync(path.dirname(p), { recursive: true });
    let obj = {};
    try {
      if (fs.existsSync(p)) {
        const parsed = JSON.parse(fs.readFileSync(p, 'utf8'));
        if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) obj = parsed;
      }
    } catch {}
    obj.showCtxText = !!val;
    const serialized = JSON.stringify(obj, null, 2) + '\n';
    const tmp = `${p}.tmp`;
    fs.writeFileSync(tmp, serialized, 'utf8');
    try {
      fs.renameSync(tmp, p);
    } catch {
      fs.writeFileSync(p, serialized, 'utf8');
      try { fs.unlinkSync(tmp); } catch {}
    }
  } catch {}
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

function syncShowCtxTextToOtherWindows(sourceWc, show) {
  try {
    const { webContents } = require('electron');
    if (!webContents || typeof webContents.getAllWebContents !== 'function') return;
    const strVal = show ? '1' : '0';
    const boolVal = show ? 'true' : 'false';
    const js = `try{localStorage.setItem('agy-hud-show-ctx-text','${strVal}');globalThis.__AGY_HUD__?.setShowContextText?.(${boolVal});}catch{}`;
    for (const other of webContents.getAllWebContents()) {
      if (!other || other === sourceWc || other.isDestroyed?.()) continue;
      const u = other.getURL?.() || '';
      if (/^https:\/\/127\.0\.0\.1:\d+\//.test(u)) {
        void other.executeJavaScript(js).catch(() => {});
      }
    }
  } catch {}
}

exports.installAgyHud = function (win) {
  const wc = win && win.webContents;
  if (!win || !wc || wc.__agyHudInstalled) return;
  wc.__agyHudInstalled = true;

  if (process.platform === 'win32') {
    try {
      if (typeof win.setMenuBarVisibility === 'function') win.setMenuBarVisibility(false);
      win.autoHideMenuBar = true;
    } catch {}
  }

  wc.on('console-message', (...args) => {
    try {
      const first = args[0];
      const msg = typeof first?.message === 'string'
        ? first.message
        : (typeof args[2] === 'string' ? args[2] : '');
      if (!msg.startsWith(HUD_PREF_MSG_PREFIX)) return;
      const payload = JSON.parse(msg.slice(HUD_PREF_MSG_PREFIX.length));
      if (typeof payload?.showCtxText === 'boolean') {
        writeSavedShowCtxText(payload.showCtxText);
        syncShowCtxTextToOtherWindows(wc, payload.showCtxText);
      }
    } catch {}
  });

  const inject = (forcePrefSeed) => {
    try {
      if (win.isDestroyed?.() || wc.isDestroyed?.()) return;
      const url = wc.getURL() || '';
      if (!/^https:\/\/127\.0\.0\.1:\d+\//.test(url)) return;
      const src = getHudSource();
      if (src) {
        const cap = readConfiguredContextCap();
        const savedShow = readSavedShowCtxText();
        let showBoot = '';
        if (typeof savedShow === 'boolean') {
          const strVal = savedShow ? '1' : '0';
          showBoot = forcePrefSeed
            ? `localStorage.setItem('agy-hud-show-ctx-text','${strVal}');`
            : `if(localStorage.getItem('agy-hud-show-ctx-text')===null)localStorage.setItem('agy-hud-show-ctx-text','${strVal}');`;
        }
        const boot = `try{if(${cap}>0)localStorage.setItem('agy-hud-ctx-cap','${cap}');else localStorage.removeItem('agy-hud-ctx-cap');${showBoot}}catch{};\n`;
        void wc.executeJavaScript(boot + src).catch(() => {});
      }
    } catch {}
  };
  wc.on('did-finish-load', () => inject(true));
  wc.on('did-navigate-in-page', () => inject(false));
};
