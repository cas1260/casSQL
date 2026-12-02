// Janelas de consulta na casca: openQuery, activeQuery, arquivos (abrir/salvar/recentes) e recuperação automática.
import { studio } from '../studio.js';
import { api } from '../api.js';
import { confirmBox, showError, toast, errText, listBox, showDialog, h } from '../ui.js';
import { docApi } from './docs.js';
import { basename, dirname } from './pure.js';
import { rememberFile } from './files.js';

const queries = new Map();   // Document → QueryDocument
let qSeq = 0;
const RECOVER_KEY = 'casstudio.recover.v1';

export const activeQuery = () => queries.get(studio.activeDocument) || null;
export const queryDocs = () => [...queries.values()];
export const queryOfDoc = (d) => queries.get(d) || null;

/** Foco dentro de um painel (ex.: 'explorer')? */
export const focusIn = (panel) => !!document.activeElement?.closest?.(`[data-panel=${panel}]`);

export function explorerSelection() {
  try { return studio.explorer?.getSelection?.() || null; } catch { return null; }
}

/** Servidor/banco padrão de uma nova consulta: Pesquisador (se com foco ou sem consulta ativa), consulta ativa, único servidor. */
export function defaultTarget() {
  const sel = explorerSelection();
  const selTarget = sel?.server ? { server: sel.server, db: sel.db && sel.kind !== 'server' && sel.kind !== 'databases' ? sel.db : undefined } : null;
  const q = activeQuery();
  const qTarget = q?.server ? { server: q.server, db: q.db || undefined } : null;
  if (focusIn('explorer') && selTarget) return selTarget;
  if (qTarget && studio.activeDocument) return qTarget;
  if (selTarget) return selTarget;
  if (studio.servers.length === 1) return { server: studio.servers[0] };
  return null;
}

/** Escolhe um servidor entre os conectados (diálogo se houver vários; conexão se não houver nenhum). */
export async function pickServer(title = 'Selecionar Servidor') {
  if (!studio.servers.length) return studio.connectDialog();
  const t = defaultTarget();
  if (t || studio.servers.length === 1) return (t?.server) || studio.servers[0];
  const list = listBox(studio.servers.map((s) => ({ text: `${s.name} (${s.login})`, icon: 'server', value: s })), { height: 160, onDblClick: () => dlg.primaryButton.click() });
  list.select(0);
  const dlg = showDialog({ title, width: 380, content: h('div', { class: 'form' }, h('label', { class: 'lbl' }, 'Servidor:'), list),
    buttons: [{ text: 'OK', primary: true, onClick: () => list.selected()?.value || false }, { text: 'Cancelar', cancel: true }] });
  return dlg.result;
}

async function openQuery(opts = {}) {
  let { server, db } = opts;
  if (opts.path && !opts.id) {
    const existing = docApi.find('file:' + opts.path.toLowerCase());
    if (existing) { existing.focus(); return queries.get(existing) || null; }
  }
  if (server === undefined) {
    const t = defaultTarget();
    if (t) { server = t.server; db = db ?? t.db; } else server = (await studio.connectDialog({ attach: false })) || null;
  }
  let mountQuery;
  try { ({ mountQuery } = await import('../query.js')); } catch (e) { showError(e, 'Não foi possível carregar a janela de consulta'); return null; }
  const n = ++qSeq;
  const name = opts.path ? basename(opts.path) : (opts.title || `SQLQuery${n}.sql`);
  let qd = null;
  const id = opts.id || (opts.path ? 'file:' + opts.path.toLowerCase() : 'query' + n);
  const doc = docApi.openDocument({
    id, title: name, icon: 'sqlFile', path: opts.path,
    render: (container, d) => {
      qd = mountQuery(container, d, { ...opts, server: server || undefined, db: db || undefined, title: name, settings: studio.settings });
    },
  });
  if (!qd) return null;
  queries.set(doc, qd);
  doc.setConfirmSave(() => qd.save());
  doc.setPathGetter(() => qd.path || opts.path || '');
  if (opts.path) rememberFile(opts.path);
  return qd;
}

async function openFilesWithServer(files) {
  let target;
  for (const f of files) {
    if (target === undefined) {
      const t = defaultTarget();
      target = t || { server: (await studio.connectDialog({ attach: false })) || null };
    }
    await openQuery({ server: target.server, db: target.db, path: f.path, text: f.text, title: f.name });
  }
}

async function openFile() {
  const r = await studio.openFileDialog({ title: 'Abrir Arquivo', filters: [['Arquivos SQL', '.sql'], ['Arquivos de texto', '.txt', '.rpt'], ['Todos os arquivos', '*']] });
  if (r) await openFilesWithServer([{ path: r.path, text: r.text, name: basename(r.path) }]);
}

async function openPath(path) {
  try { const text = await studio.readFile(path); await openFilesWithServer([{ path, text, name: basename(path) }]); rememberFile(path); }
  catch (e) { showError(e, 'Não foi possível abrir o arquivo'); }
}

async function saveAll() {
  for (const q of queryDocs()) if (q.dirty && !(await q.save())) return false;
  return true;
}

function newQueryLike(docApiObj) {
  const q = queries.get(docApiObj);
  return openQuery(q?.server ? { server: q.server, db: q.db || undefined } : {});
}

// ---------------------------------------------------------------------------------------------
// Recuperação automática
// ---------------------------------------------------------------------------------------------
const readDrafts = () => { try { return JSON.parse(localStorage.getItem(RECOVER_KEY) || '[]'); } catch { return []; } };
const writeDrafts = (list) => { try { if (list.length) localStorage.setItem(RECOVER_KEY, JSON.stringify(list)); else localStorage.removeItem(RECOVER_KEY); } catch { /* sem storage */ } };

function saveDrafts() {
  const out = [];
  for (const [doc, q] of queries) {
    if (!q.dirty) continue;
    const text = q.getText();
    if (!text.trim() && !q.path) continue;
    out.push({ id: doc.id, path: q.path || null, text, host: q.server?.host, port: q.server?.port, user: q.server?.user, db: q.db || null, time: Date.now() });
  }
  writeDrafts(out);
}

let draftTimer = 0;
function armAutoRecover() {
  clearInterval(draftTimer);
  const min = Number(studio.settings.general?.autoRecoverMinutes);
  if (min > 0) draftTimer = setInterval(saveDrafts, Math.max(1, min) * 60000);
}

async function recoverDrafts() {
  const list = readDrafts().filter((d) => d && typeof d.text === 'string');
  if (!list.length) return;
  const r = await confirmBox(`Foram encontradas ${list.length} janela(s) de consulta não salva(s) de uma sessão anterior.\nDeseja recuperá-las?`, 'Recuperação Automática', ['Sim', 'Não']);
  writeDrafts([]);
  if (r !== 'Sim') return;
  for (const d of list) {
    const server = studio.servers.find((s) => s.host === d.host && s.port === d.port && s.user === d.user) || null;
    const q = await openQuery({ server, db: d.db || undefined, path: d.path || undefined, text: '', id: 'rec' + (++qSeq) });
    q?.setText(d.text);
  }
  toast('Consultas recuperadas. Conecte cada janela ao servidor (Consulta > Conexão).', 'info', 6000);
}

function onDocumentClosed(doc) {
  const q = queries.get(doc);
  if (!q) return;
  queries.delete(doc);
  try { q.dispose?.(); } catch { /* já liberado */ }
  saveDrafts();
  studio.reapDetached?.();
}

export function installQueries() {
  Object.assign(studio, {
    openQuery, activeQuery, queryDocs, newQueryLike,
    openDocument: docApi.openDocument,
    openContainingFolder: async (p) => {
      try { const r = await api.fsList(dirname(p)); const { copyText } = await import('../ui.js'); await copyText(r.path); toast(`Pasta copiada para a área de transferência: ${r.path}`, 'info', 5000); }
      catch (e) { toast(errText(e), 'error'); }
    },
  });
  studio.on('document-closed', onDocumentClosed);
  studio.on('settings-changed', armAutoRecover);
}

export { openQuery, openFile, openPath, openFilesWithServer, saveAll, saveDrafts, armAutoRecover, recoverDrafts };
