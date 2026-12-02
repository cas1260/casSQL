// Ações de edição sobre o editor da consulta ativa (ou o campo de texto com foco).
import { studio } from '../studio.js';
import { promptBox, toast, showDialog, h, field, input, checkbox, simpleTable, icon, errText, showError } from '../ui.js';
import { activeQuery } from './queries.js';
import { S } from './state.js';
import { findInText, basename } from './pure.js';
import { formatSql } from '../editor.js';
import { api } from '../api.js';

export const ed = () => activeQuery()?.editor || null;
const textarea = () => ed()?.el?.querySelector?.('textarea') || null;

/** Elemento que tinha o foco antes do clique no menu. */
function target() {
  const el = S.lastFocus;
  return el && el.isConnected ? el : null;
}
const isField = (el) => el && (el.tagName === 'TEXTAREA' || (el.tagName === 'INPUT' && !/^(checkbox|radio|button)$/.test(el.type)));
const inEditor = (el) => !!el?.closest?.('.ed-root');

/** Tecla sintética no alvo (editor/grade tratam o atalho por conta própria). */
export function sendKey(el, key, mods = {}) {
  if (!el) return false;
  el.focus?.();
  return el.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true, ...mods }));
}

export function editorKey(key, mods) { return sendKey(textarea(), key, mods); }

export const edit = {
  undo() { const e = ed(); if (e) { e.undo(); e.focus(); } else document.execCommand('undo'); },
  redo() { const e = ed(); if (e) { e.redo(); e.focus(); } else document.execCommand('redo'); },
  selectAll() {
    const t = target();
    if (inEditor(t) || (!t && ed())) { ed()?.selectAll(); ed()?.focus(); return; }
    if (isField(t)) { t.focus(); t.select(); return; }
    if (t) sendKey(t, 'a', { ctrlKey: true });
  },
  copy(cut = false) {
    const t = target();
    if (isField(t)) { t.focus(); document.execCommand(cut ? 'cut' : 'copy'); return; }
    if (!t && ed()) { ed().focus(); document.execCommand(cut ? 'cut' : 'copy'); return; }
    if (t) sendKey(t, cut ? 'x' : 'c', { ctrlKey: true });
  },
  async paste() {
    const t = target();
    let text;
    try { text = await navigator.clipboard.readText(); } catch { toast('Permita o acesso à área de transferência ou use Ctrl+V.', 'warning'); return; }
    if (inEditor(t) || (!t && ed())) { ed().replaceSelection(text); ed().focus(); return; }
    if (isField(t)) { t.focus(); t.setRangeText(text, t.selectionStart, t.selectionEnd, 'end'); t.dispatchEvent(new Event('input', { bubbles: true })); }
  },
  delete() {
    const t = target();
    if (inEditor(t) || (!t && ed())) { ed().replaceSelection(''); ed().focus(); return; }
    if (isField(t)) { t.focus(); document.execCommand('delete'); }
  },
  async goToLine() {
    const e = ed();
    if (!e) return;
    if (typeof e.goToLineDialog === 'function') { e.goToLineDialog(); return; }
    const total = e.getValue().split('\n').length;
    const cur = e.getCursor?.().line || 1;
    const r = await promptBox(`Número da linha (1 - ${total}):`, String(cur), 'Ir Para Linha');
    if (r == null) return;
    const n = Number(r);
    if (!Number.isInteger(n) || n < 1 || n > total) return showError(`Digite um número de linha entre 1 e ${total}.`, 'Ir Para Linha');
    e.goToLine(n);
    e.focus();
  },
  formatSelection() {
    const e = ed();
    if (!e) return;
    if (typeof e.formatSelection === 'function') { e.formatSelection(); e.focus(); return; }
    const sel = e.getSelectionText();
    if (sel) e.replaceSelection(formatSql(sel));
    else { e.selectAll(); e.replaceSelection(formatSql(e.getValue())); }
    e.focus();
  },
  refreshIntellisense() {
    const e = ed();
    if (!e) return;
    if (!e.refreshIntellisense) { toast('Atualização do cache do IntelliSense indisponível neste editor.', 'warning'); return; }
    return e.refreshIntellisense();
  },
};

// ---------------------------------------------------------------------------------------------
// Localizar nos Arquivos (Ctrl+Shift+F fora de uma consulta): busca nos .sql de uma pasta
// ---------------------------------------------------------------------------------------------
export async function findInFiles() {
  const start = localStorage.getItem('casstudio.findfiles.dir') || '';
  const what = input('', { spellcheck: false, autofocus: true });
  const dir = input(start, { spellcheck: false });
  const recurse = checkbox('Incluir subpastas', true);
  const matchCase = checkbox('Diferenciar maiúsculas de minúsculas', false);
  const ext = input('.sql', { spellcheck: false });
  const table = simpleTable([
    { title: 'Arquivo', width: 240, render: (r) => r.name },
    { title: 'Linha', width: 60, class: 'num', render: (r) => r.line },
    { title: 'Texto', render: (r) => r.text },
  ], [], { height: 240, onDblClick: (r) => studio.openQuery({ server: undefined, path: r.path }).catch(showError) });
  let dlg;
  const pick = h('button', { class: 'btn', onclick: async () => { const p = await studio.pickFolderDialog({ startPath: dir.value || undefined }); if (p) dir.value = p; } }, 'Procurar...');
  const walk = async (path, exts, depth, out) => {
    const r = await api.fsList(path);
    for (const e of r.entries) {
      if (out.stop) return;
      if (e.dir) { if (recurse.checked && depth < 8) await walk(e.path, exts, depth + 1, out); continue; }
      if (exts.length && !exts.some((x) => e.name.toLowerCase().endsWith(x))) continue;
      if (e.size > 5 * 1024 * 1024) continue;
      out.files.push(e);
    }
  };
  const search = async () => {
    const needle = what.value;
    if (!needle) throw new Error('Digite o texto a localizar.');
    if (!dir.value.trim()) throw new Error('Informe a pasta.');
    localStorage.setItem('casstudio.findfiles.dir', dir.value.trim());
    dlg.setBusy(true); dlg.setStatus('Procurando...', 'busy');
    const exts = ext.value.split(/[;,\s]+/).filter(Boolean).map((x) => (x.startsWith('.') ? x : '.' + x).toLowerCase());
    const out = { files: [] };
    const rows = [];
    try {
      await walk(dir.value.trim(), exts, 0, out);
      for (const f of out.files) {
        let text;
        try { text = await studio.readFile(f.path); } catch { continue; }
        for (const m of findInText(text, needle, { matchCase: matchCase.checked })) { rows.push({ name: basename(f.path), path: f.path, ...m }); if (rows.length >= 2000) break; }
        if (rows.length >= 2000) break;
      }
    } finally { dlg.setBusy(false); }
    table.setRows(rows);
    dlg.setStatus(`${rows.length}${rows.length >= 2000 ? '+' : ''} ocorrência(s) em ${out.files.length} arquivo(s) pesquisado(s).`, rows.length ? 'ok' : 'info');
    return false;
  };
  dlg = showDialog({
    title: 'Localizar nos Arquivos', icon: 'find', width: 720, class: 'no-enter',
    content: h('div', { class: 'form' }, field('Localizar:', what), field('Pasta:', h('div', { class: 'combo grow' }, dir, pick)), field('Tipos de arquivo:', ext),
      h('div', { class: 'row' }, recurse, matchCase), table),
    buttons: [{ text: 'Localizar', primary: true, onClick: search }, { text: 'Fechar', cancel: true }],
  });
  dlg.el.querySelector('.dlg-body')?.classList.add('no-enter');
  what.addEventListener('keydown', (e) => { if (e.key === 'Enter') dlg.primaryButton.click(); });
  return dlg.result;
}

export { icon, errText };

