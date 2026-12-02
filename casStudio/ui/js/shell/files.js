// Diálogos de arquivo próprios (sobre /api/fs/*) e leitura/gravação. Usado por app.js.
import { studio } from '../studio.js';
import { api } from '../api.js';
import { h, icon, clear, showDialog, confirmBox, promptBox, contextMenu, toast, errText } from '../ui.js';
import { basename, dirname, joinPath, matchFilter, ensureExt, fmtDate, fmtSizeKb, sortEntries, recentAdd } from './pure.js';

const LAST_DIR = 'casstudio.lastdir';
const ALL = [['Todos os arquivos', '*']];
const isAbs = (p) => /^([A-Za-z]:[\\/]|[\\/]{1,2}|~)/.test(p);

async function listDir(path) {
  try { return await api.fsList(path); } catch (e) { return { error: errText(e) }; }
}

/** mode: 'open' | 'save' | 'folder'. Retorna o caminho escolhido ou null. */
function fileDialog({ mode, title, filters, startPath, defaultName = '' }) {
  filters = filters?.length ? filters : ALL;
  const st = { path: '', sep: '\\', roots: [], entries: [], sortKey: 'name', desc: false, filter: 0, sel: null };
  const extsOf = () => filters[st.filter].slice(1);

  const pathInput = h('input', { class: 'inp fd-path', spellcheck: false });
  const nameInput = h('input', { class: 'inp', value: defaultName, spellcheck: false, autofocus: true });
  const typeSel = h('select', { class: 'inp fd-type', onchange: () => { st.filter = typeSel.selectedIndex; render(); } },
    filters.map(([label, ...ex]) => h('option', null, `${label} (${ex.map((x) => (x === '*' ? '*.*' : '*' + x)).join(';')})`)));
  const rootSel = h('select', { class: 'inp fd-roots', title: 'Unidades', onchange: () => { if (rootSel.value) go(rootSel.value); } });
  const tbody = h('tbody');
  const heads = [['name', 'Nome'], ['modified', 'Data de modificação'], ['size', 'Tamanho']].map(([k, t]) =>
    h('th', { class: 'fd-th', onclick: () => { st.desc = st.sortKey === k ? !st.desc : false; st.sortKey = k; render(); } }, t));
  const wrap = h('div', { class: 'stable-wrap fd-list', tabIndex: 0 }, h('table', { class: 'stable fd-table' }, h('thead', null, h('tr', null, heads)), tbody));
  const status = h('div', { class: 'hint fd-info' });
  let dlg;

  async function go(path, selectName) {
    const r = await listDir(path);
    if (r.error) { dlg.setStatus(r.error, 'error'); return false; }
    dlg.setStatus('');
    Object.assign(st, { path: r.path, sep: r.sep || st.sep, roots: r.roots || st.roots, entries: r.entries || [], parent: r.parent, home: r.home || st.home });
    pathInput.value = r.path;
    try { localStorage.setItem(LAST_DIR, r.path); } catch { /* sem storage */ }
    clear(rootSel);
    for (const p of st.roots) rootSel.append(h('option', { value: p, selected: r.path.toLowerCase().startsWith(p.toLowerCase()) }, p));
    render(selectName);
    return true;
  }

  function visible() {
    const exts = extsOf();
    return sortEntries(st.entries.filter((e) => (e.dir ? true : mode !== 'folder' && matchFilter(e.name, exts))), st.sortKey, st.desc);
  }

  function select(e, tr) {
    st.sel = e;
    tbody.querySelectorAll('tr.sel').forEach((x) => x.classList.remove('sel'));
    tr?.classList.add('sel');
    if (e && (mode === 'folder' ? e.dir : !e.dir)) nameInput.value = e.name;
  }

  function render(selectName) {
    clear(tbody);
    heads.forEach((th, i) => th.dataset.sort = ['name', 'modified', 'size'][i] === st.sortKey ? (st.desc ? '▼' : '▲') : '');
    const list = visible();
    if (st.parent && st.parent !== st.path) {
      tbody.append(h('tr', { ondblclick: () => go(st.parent) }, h('td', { colSpan: 3 }, icon('up'), ' ..')));
    }
    for (const e of list) {
      const tr = h('tr', { class: e.dir ? 'fd-dir' : '', onclick: () => select(e, tr), ondblclick: () => (e.dir ? go(e.path) : accept()) },
        h('td', null, icon(e.dir ? 'folder' : /\.sql$/i.test(e.name) ? 'sqlFile' : 'file'), ' ', e.name),
        h('td', null, fmtDate(e.modified)), h('td', { class: 'fd-size' }, e.dir ? '' : fmtSizeKb(e.size)));
      if (selectName && e.name === selectName) { tr.classList.add('sel'); st.sel = e; setTimeout(() => tr.scrollIntoView({ block: 'nearest' }), 0); }
      tbody.append(tr);
    }
    status.textContent = `${list.filter((e) => e.dir).length} pasta(s), ${list.filter((e) => !e.dir).length} arquivo(s)`;
  }

  async function accept() {
    let name = nameInput.value.trim();
    if (mode === 'folder') {
      if (!name) return st.path;
      return isAbs(name) ? name : joinPath(st.path, name, st.sep);
    }
    if (!name) { dlg.setStatus(mode === 'save' ? 'Informe o nome do arquivo.' : 'Selecione um arquivo.', 'error'); return false; }
    if (mode === 'save') name = ensureExt(name, extsOf());
    const full = isAbs(name) ? name : joinPath(st.path, name, st.sep);
    const dir = await listDir(full);
    if (!dir.error && dir.entries) { await go(full); nameInput.value = ''; return false; } // digitou uma pasta
    const base = basename(full).toLowerCase();
    const exists = st.entries.some((e) => !e.dir && e.name.toLowerCase() === base && dirname(full).toLowerCase() === st.path.replace(/[\\/]+$/, '').toLowerCase());
    if (mode === 'save' && exists) {
      const r = await confirmBox(`${basename(full)} já existe.\nDeseja substituí-lo?`, 'Confirmar Salvar Como');
      if (r !== 'Sim') return false;
    }
    if (mode === 'open' && !exists && !isAbs(name)) { dlg.setStatus(`Arquivo não encontrado: ${name}`, 'error'); return false; }
    return full;
  }

  const recent = () => {
    const files = (studio.settings?.general?.recentFiles || []).slice(0, 15);
    const items = files.length ? files.map((p) => ({ text: p, icon: 'sqlFile', onClick: () => { go(dirname(p), basename(p)); nameInput.value = basename(p); } })) : [{ text: '(nenhum arquivo recente)', disabled: true }];
    return items;
  };

  const bar = h('div', { class: 'fd-bar' },
    h('span', { class: 'lbl' }, mode === 'folder' ? 'Pasta:' : 'Examinar em:'),
    pathInput,
    h('button', { class: 'btn fd-ico', title: 'Subir um nível', onclick: () => st.parent && go(st.parent) }, icon('up')),
    h('button', { class: 'btn fd-ico', title: 'Pasta pessoal', onclick: () => go('') }, icon('open')),
    h('button', { class: 'btn fd-ico', title: 'Atualizar', onclick: () => go(st.path) }, icon('refresh')),
    h('button', { class: 'btn fd-ico', title: 'Nova pasta', onclick: async () => {
      const n = await promptBox('Nome da nova pasta:', '', 'Nova Pasta');
      if (!n?.trim()) return;
      try { const r = await api.fsMkdir(joinPath(st.path, n.trim(), st.sep)); await go(r.path || st.path); } catch (e) { dlg.setStatus(errText(e), 'error'); }
    } }, icon('add')),
    h('button', { class: 'btn fd-ico', title: 'Arquivos recentes', onclick: (e) => contextMenu(e.currentTarget.getBoundingClientRect() && { x: e.clientX, y: e.clientY }, recent()) }, icon('file')));
  pathInput.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); e.stopPropagation(); go(pathInput.value.trim()); } });
  nameInput.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.stopPropagation(); e.preventDefault(); dlg.primaryButton.click(); } });

  const verb = mode === 'save' ? 'Salvar' : mode === 'folder' ? 'Selecionar Pasta' : 'Abrir';
  dlg = showDialog({
    title: title || (mode === 'save' ? 'Salvar Arquivo Como' : mode === 'folder' ? 'Selecionar Pasta' : 'Abrir Arquivo'),
    icon: mode === 'folder' ? 'folder' : 'open', width: 720, height: 460, class: 'fd',
    content: (body) => {
      body.classList.add('fd-body');
      body.append(bar, h('div', { class: 'fd-roots-row' }, rootSel, status), wrap,
        h('div', { class: 'fd-foot' },
          h('label', { class: 'lbl' }, mode === 'folder' ? 'Pasta:' : 'Nome do arquivo:'), nameInput,
          mode === 'folder' ? null : [h('label', { class: 'lbl' }, mode === 'save' ? 'Salvar como tipo:' : 'Arquivos do tipo:'), typeSel]));
    },
    buttons: [{ text: verb, primary: true, onClick: accept }, { text: 'Cancelar', cancel: true }],
  });
  (async () => {
    let start = startPath || localStorage.getItem(LAST_DIR) || '';
    let ok = start && await go(start);
    if (!ok && start) ok = await go(dirname(start));
    if (!ok) await go('');
  })();
  return dlg.result.then((r) => (typeof r === 'string' ? r : null));
}

export const fileApi = {
  async openFileDialog({ title = 'Abrir Arquivo', filters = [['Arquivos SQL', '.sql'], ['Todos os arquivos', '*']], startPath } = {}) {
    const path = await fileDialog({ mode: 'open', title, filters, startPath });
    if (!path) return null;
    const text = await studio.readFile(path);
    rememberFile(path);
    return { path, text };
  },
  saveFileDialog({ title = 'Salvar Arquivo Como', defaultName = '', filters = [['Arquivos SQL', '.sql'], ['Todos os arquivos', '*']], startPath } = {}) {
    return fileDialog({ mode: 'save', title, filters, startPath, defaultName });
  },
  pickFolderDialog({ title = 'Selecionar Pasta', startPath } = {}) {
    return fileDialog({ mode: 'folder', title, startPath });
  },
  pickFileDialog({ title = 'Selecionar Arquivo', filters = ALL, startPath, save = false, defaultName = '' } = {}) {
    return fileDialog({ mode: save ? 'save' : 'open', title, filters, startPath, defaultName });
  },
  async readFile(path) { return (await api.fsRead(path)).text; },
  async writeFile(path, text) { await api.fsWrite(path, text); },
};

/** Registra em Arquivos Recentes (e salva). */
export function rememberFile(path) {
  const g = studio.settings?.general;
  if (!g) return;
  g.recentFiles = recentAdd(g.recentFiles || [], path);
  studio.saveSettings?.().catch(() => toast('Não foi possível salvar as configurações.', 'warning'));
  studio.emit?.('recent-changed');
}
