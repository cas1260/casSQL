// Núcleo do singleton `studio`: barramento de eventos, invoke entre módulos, configurações, tema, status.
import { studio } from '../studio.js';
import { api } from '../api.js';
import { toast, errText } from '../ui.js';
import { mergeSettings, deepAssign } from './pure.js';

const listeners = new Map();
const BASE = new URL('../', import.meta.url);

function on(evt, cb) {
  if (!listeners.has(evt)) listeners.set(evt, new Set());
  listeners.get(evt).add(cb);
  return () => listeners.get(evt)?.delete(cb);
}

function emit(evt, payload) {
  for (const cb of [...(listeners.get(evt) || [])]) {
    try { const r = cb(payload); if (r?.catch) r.catch((e) => console.error(`[${evt}]`, e)); } catch (e) { console.error(`[${evt}]`, e); }
  }
}

/** Chamada entre módulos por import dinâmico. Módulo/função ausente → aviso, sem lançar. */
async function invoke(modulePath, fnName, ...args) {
  let mod;
  try { mod = await import(new URL(modulePath, BASE).href); }
  catch (e) {
    console.warn(`invoke ${modulePath}.${fnName}:`, e);
    toast(`Recurso indisponível: ${String(modulePath).replace(/^\.\//, '').replace(/\.js$/, '')}.${fnName}`, 'warning');
    return undefined;
  }
  const fn = mod[fnName];
  if (typeof fn !== 'function') {
    toast(`Recurso indisponível: ${String(modulePath).replace(/^\.\//, '').replace(/\.js$/, '')}.${fnName}`, 'warning');
    return undefined;
  }
  return fn(...args);
}

// ---- configurações ---------------------------------------------------------------------------
let saveChain = Promise.resolve();
function saveSettings() {
  const snapshot = JSON.parse(JSON.stringify(studio.settings));
  saveChain = saveChain.catch(() => {}).then(() => api.saveSettings(snapshot));
  return saveChain;
}

async function loadSettings() {
  let saved = {};
  try { saved = (await api.settings()).settings || {}; } catch (e) { console.warn('settings:', e); toast('Não foi possível ler as configurações: ' + errText(e), 'warning'); }
  studio.settings = mergeSettings(saved);
  applyTheme();
}

/** Substitui as configurações em memória (mantendo a identidade dos objetos), aplica o tema e avisa os módulos. */
function applySettings(next, { save = true } = {}) {
  deepAssign(studio.settings, mergeSettings(next));
  applyTheme();
  emit('settings-changed', studio.settings);
  return save ? saveSettings() : Promise.resolve();
}

function applyTheme() {
  const s = studio.settings;
  const root = document.documentElement;
  root.dataset.theme = s.general?.theme === 'dark' ? 'dark' : 'blue';
  const e = s.editor || {};
  root.style.setProperty('--editor-font-size', (Number(e.fontSize) || 13) + 'px');
  if (e.fontFamily) root.style.setProperty('--editor-font-family', e.fontFamily);
  root.style.setProperty('--grid-font-size', (Number(s.query?.gridFontSize) || 12) + 'px');
  document.getElementById('statusbar')?.classList.toggle('hidden', s.general?.showStatusBar === false);
}

// ---- status ----------------------------------------------------------------------------------
let statusTimer = 0;
function status(text, kind = 'info') {
  emit('status-message', { text: text || '', kind });
  clearTimeout(statusTimer);
  if (text && (kind === 'ok' || kind === 'info')) statusTimer = setTimeout(() => emit('status-message', { text: '', kind: 'info' }), 8000);
}

export function installCore() {
  Object.assign(studio, { on, emit, invoke, status, saveSettings, loadSettings, applySettings, applyTheme });
}
