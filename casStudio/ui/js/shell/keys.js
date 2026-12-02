// Atalhos globais de teclado (incluindo acordes como Ctrl+\ Ctrl+E). Comandos vêm do registro.
import { studio } from '../studio.js';
import { S } from './state.js';
import { commands, run, isEnabled, allKeyDefs } from './registry.js';
import { buildShortcutIndex, eventStep, stepKey, stepMatches } from './pure.js';

let index = new Map();
let pending = null;   // {steps, i, timer}

export function rebuildKeys() { index = buildShortcutIndex(allKeyDefs()); }

const modalOpen = () => !!document.querySelector('.dlg-overlay:not(.modeless)');
const isTyping = (t) => t && (t.tagName === 'INPUT' || t.tagName === 'SELECT' || (t.tagName === 'TEXTAREA' && !t.closest('.ed-root')));

function reset() { if (pending) { clearTimeout(pending.timer); pending = null; } }

function onKey(e) {
  if (e.isComposing || ['Control', 'Shift', 'Alt', 'Meta'].includes(e.key)) return;
  if (modalOpen()) { reset(); return; }
  const step = eventStep(e);

  if (pending) {
    const want = pending.steps[pending.i];
    const ok = want && stepMatches(e, want, true);
    const cand = pending;
    reset();
    if (ok) {
      e.preventDefault(); e.stopPropagation();
      if (cand.i + 1 < cand.steps.length) { pending = { ...cand, i: cand.i + 1, timer: setTimeout(reset, 2000) }; return; }
      run(cand.id);
      return;
    }
  }

  const list = index.get(stepKey(step));
  if (!list) return;
  const t = e.target;
  // campos de texto comuns: só teclas de função e acordes com Ctrl/Alt (Ctrl+N etc.), nunca letras soltas
  if (isTyping(t) && !step.ctrl && !step.alt && !/^f\d+$/.test(step.key)) return;
  const hit = list.find((x) => x.steps.length === 1 && isEnabled(commands.get(x.id)) ) || list.find((x) => x.steps.length === 1);
  if (hit) {
    // atalhos de consulta (Alt+F1, Ctrl+1...): sem janela de consulta ativa abrem uma nova (runShortcut decide);
    // o foco precisa estar fora de um campo de texto comum, que já tratou o Ctrl+número
    if (hit.id.startsWith('qshortcut.') && isTyping(t)) return;
    e.preventDefault(); e.stopPropagation();
    run(hit.id);
    return;
  }
  const chord = list.find((x) => x.steps.length > 1);
  if (chord) {
    e.preventDefault(); e.stopPropagation();
    pending = { id: chord.id, steps: chord.steps, i: 1, timer: setTimeout(reset, 2000) };
  }
}

export function installKeys() {
  rebuildKeys();
  document.addEventListener('keydown', onKey, true);
  // Último elemento com foco fora de menus/barras (alvo de Recortar/Copiar/Colar)
  document.addEventListener('focusin', (e) => {
    const t = e.target;
    if (!t || t.closest?.('.menu-popup, #menubar, #toolbars, .dlg-overlay')) return;
    S.lastFocus = t;
  }, true);
  document.addEventListener('mousedown', (e) => {
    const t = e.target;
    if (t?.closest?.('.menu-popup, #menubar, #toolbars')) return;
    // clique em área sem foco próprio (grade de resultados, painéis): guarda o contêiner focável mais próximo
    const f = t?.closest?.('[tabindex], textarea, input');
    if (f) S.lastFocus = f;
  }, true);
}
