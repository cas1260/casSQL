// Gerenciador de Soluções (Solution Explorer). Dono: agente PLAN. Contrato: README (`mountSolutionExplorer`).
// Solução = arquivo .cassln JSON {name, projects:[{name, path}]}; projeto = pasta com .casproj JSON
// {name, connections:[{name, host, port, user, database}], queries:[relpath], misc:[relpath]}. Senhas nunca são gravadas.
// A lógica pura (JSON, caminhos relativos, nomes) fica em toolslib.js. Toda alteração é gravada no disco na hora.
import { h, icon, clear, contextMenu, showDialog, confirmBox, promptBox, showError, toast, errText, input, checkbox, field, toolbar, copyText } from './ui.js';
import { studio } from './studio.js';
import { api } from './api.js';
import {
  parseSolution, parseProject, stringifySolution, stringifyProject, newSolution, newProject, relPath, absPath, dirName, baseName,
  joinPath, safeFileName, uniqueName, sameConnection,
} from './toolslib.js';

const tools = () => (studio.settings.tools ||= {});
const persistSettings = () => studio.saveSettings?.().catch(() => {});
const sol = { cur: null };   // {path, dir, data, projects:[Project]}
// Project = {ref, dir, file, data, error, missing:Set<rel>}

// ---------------------------------------------------------------------------------------------
// Disco
// ---------------------------------------------------------------------------------------------
async function loadProject(ref, solDir) {
  const p = { ref, dir: absPath(solDir, ref.path), file: null, data: null, error: null, missing: new Set() };
  try {
    const list = await api.fsList(p.dir);
    const files = list.entries.filter((e) => !e.dir && /\.casproj$/i.test(e.name));
    const f = files.find((e) => e.name.toLowerCase() === `${ref.name}.casproj`.toLowerCase()) || files[0];
    if (!f) throw new Error(`Nenhum arquivo .casproj em ${p.dir}`);
    p.file = f.path;
    p.data = parseProject(await studio.readFile(f.path));
    await markMissing(p);
  } catch (e) {
    p.error = errText(e);
  }
  return p;
}

/** Marca os itens cujo arquivo não existe mais (uma listagem por pasta). */
async function markMissing(p) {
  p.missing = new Set();
  const byDir = new Map();
  for (const rel of [...p.data.queries, ...p.data.misc]) {
    const abs = absPath(p.dir, rel);
    const d = dirName(abs);
    if (!byDir.has(d)) byDir.set(d, []);
    byDir.get(d).push({ rel, name: baseName(abs).toLowerCase() });
  }
  for (const [d, items] of byDir) {
    let have = null;
    try { have = new Set((await api.fsList(d)).entries.filter((e) => !e.dir).map((e) => e.name.toLowerCase())); } catch { /* pasta ausente: tudo faltando */ }
    for (const it of items) if (!have || !have.has(it.name)) p.missing.add(it.rel);
  }
}

async function loadSolution(path) {
  const data = parseSolution(await studio.readFile(path));
  const dir = dirName(path);
  const projects = [];
  for (const ref of data.projects) projects.push(await loadProject(ref, dir));
  return { path, dir, data, projects };
}

async function saveProject(p) {
  if (p.data && p.file) await studio.writeFile(p.file, stringifyProject(p.data));
}
async function saveSolution() {
  const s = sol.cur;
  if (!s) return;
  await studio.writeFile(s.path, stringifySolution(s.data));
  for (const p of s.projects) await saveProject(p);
}

const exists = async (path) => {
  try { return !!(await api.fsList(dirName(path))).entries.some((e) => e.name.toLowerCase() === baseName(path).toLowerCase()); } catch { return false; }
};

// ---------------------------------------------------------------------------------------------
// Ações
// ---------------------------------------------------------------------------------------------
async function newSolutionDialog() {
  const name = input('Solução1', { autofocus: true, spellcheck: false });
  const project = input('Projeto1', { spellcheck: false, placeholder: '(sem projeto)' });
  const where = input(tools().lastSolutionFolder || '', { spellcheck: false, placeholder: 'Pasta onde a solução será criada' });
  const sub = checkbox('Criar pasta para a solução', true);
  const dlg = showDialog({
    title: 'Nova Solução', icon: 'folder', width: 560,
    content: h('div', { class: 'form sln-form' },
      field('Nome da solução:', name),
      field('Nome do projeto:', project),
      field('Local:', h('div', { class: 'sln-pick' }, where, h('button', { class: 'btn', onclick: async () => { const p = await studio.pickFolderDialog({ title: 'Local da Solução', startPath: where.value || undefined }); if (p) where.value = p; } }, 'Procurar...'))),
      sub),
    buttons: [
      {
        text: 'OK', primary: true,
        onClick: () => {
          const n = safeFileName(name.value);
          if (!n) throw new Error('Informe o nome da solução.');
          if (!where.value.trim()) throw new Error('Informe o local da solução.');
          return { n, pn: safeFileName(project.value), where: where.value.trim(), sub: sub.checked };
        },
      },
      { text: 'Cancelar', cancel: true },
    ],
  });
  const r = await dlg.result;
  if (!r) return;
  const dir = r.sub ? joinPath(r.where, r.n) : r.where;
  const file = joinPath(dir, r.n + '.cassln');
  if (await exists(file)) throw new Error(`Já existe ${file}.`);
  await api.fsMkdir(dir);
  const data = newSolution(r.n);
  const projects = [];
  if (r.pn) {
    const pdir = joinPath(dir, r.pn);
    await api.fsMkdir(pdir);
    const pd = newProject(r.pn);
    const pfile = joinPath(pdir, r.pn + '.casproj');
    await studio.writeFile(pfile, stringifyProject(pd));
    data.projects.push({ name: r.pn, path: relPath(dir, pdir) });
    projects.push({ ref: data.projects[0], dir: pdir, file: pfile, data: pd, error: null, missing: new Set() });
  }
  await studio.writeFile(file, stringifySolution(data));
  sol.cur = { path: file, dir, data, projects };
  tools().lastSolution = file;
  tools().lastSolutionFolder = r.where;
  await persistSettings();
  toast(`Solução criada em ${file}`, 'ok');
}

async function openSolution(path, silent = false) {
  if (!path) {
    path = await studio.pickFileDialog({ title: 'Abrir Solução', filters: [['Soluções do cas Management Studio', '.cassln']], startPath: tools().lastSolution ? dirName(tools().lastSolution) : undefined });
    if (!path) return false;
  }
  try {
    sol.cur = await loadSolution(path);
  } catch (e) {
    if (!silent) throw e;
    delete tools().lastSolution;
    await persistSettings();
    return false;
  }
  tools().lastSolution = path;
  await persistSettings();
  return true;
}

async function reloadSolution() {
  if (sol.cur) sol.cur = await loadSolution(sol.cur.path);
}

async function closeSolution() {
  sol.cur = null;
  delete tools().lastSolution;
  await persistSettings();
}

async function addNewProject() {
  const s = sol.cur;
  const n = await promptBox('Nome do projeto:', uniqueName(s.data.projects.map((p) => p.name), 'Projeto', ''), 'Novo Projeto');
  const name = safeFileName(n || '');
  if (!name) return;
  if (s.data.projects.some((p) => p.name.toLowerCase() === name.toLowerCase())) throw new Error('Já existe um projeto com esse nome na solução.');
  const pdir = joinPath(s.dir, name);
  const pfile = joinPath(pdir, name + '.casproj');
  if (await exists(pfile)) throw new Error(`Já existe ${pfile}.`);
  await api.fsMkdir(pdir);
  const pd = newProject(name);
  await studio.writeFile(pfile, stringifyProject(pd));
  const ref = { name, path: relPath(s.dir, pdir) };
  s.data.projects.push(ref);
  s.projects.push({ ref, dir: pdir, file: pfile, data: pd, error: null, missing: new Set() });
  await saveSolution();
}

async function addExistingProject() {
  const s = sol.cur;
  const f = await studio.pickFileDialog({ title: 'Adicionar Projeto Existente', filters: [['Projetos do cas Management Studio', '.casproj']], startPath: s.dir });
  if (!f) return;
  const pdir = dirName(f);
  if (s.data.projects.some((p) => absPath(s.dir, p.path).toLowerCase() === pdir.toLowerCase())) throw new Error('Esse projeto já está na solução.');
  const pd = parseProject(await studio.readFile(f));
  const ref = { name: pd.name, path: relPath(s.dir, pdir) };
  s.data.projects.push(ref);
  const p = { ref, dir: pdir, file: f, data: pd, error: null, missing: new Set() };
  await markMissing(p);
  s.projects.push(p);
  await saveSolution();
}

async function removeProject(p) {
  const r = await confirmBox(`Remover o projeto "${p.ref.name}" da solução? Os arquivos não serão excluídos.`, 'Remover Projeto', ['Remover', 'Cancelar']);
  if (r !== 'Remover') return;
  const s = sol.cur;
  s.data.projects = s.data.projects.filter((x) => x !== p.ref);
  s.projects = s.projects.filter((x) => x !== p);
  await saveSolution();
}

async function renameProject(p) {
  const n = safeFileName((await promptBox('Novo nome do projeto:', p.ref.name, 'Renomear Projeto')) || '');
  if (!n || n === p.ref.name) return;
  p.ref.name = n;
  if (p.data) p.data.name = n;
  await saveSolution();
}

/** Nova consulta .sql dentro do projeto (arquivo criado e aberto). `conn`: conexão do projeto, opcional. */
async function newQuery(p, conn) {
  let have = [];
  try { have = (await api.fsList(p.dir)).entries.map((e) => e.name); } catch { /* sem listagem */ }
  const name = uniqueName([...have, ...p.data.queries.map(baseName)], 'SQLQuery', '.sql');
  const file = joinPath(p.dir, name);
  await studio.writeFile(file, '');
  p.data.queries.push(name);
  await saveProject(p);
  await openItem(p, name, conn);
}

async function addExistingItem(p, kind) {
  const r = await studio.pickFileDialog({ title: 'Adicionar Item Existente', filters: kind === 'queries' ? [['Arquivos SQL', '.sql']] : [['Todos os arquivos', '*']], startPath: p.dir });
  if (!r) return;
  const rel = relPath(p.dir, r);
  const all = [...p.data.queries, ...p.data.misc].map((x) => x.toLowerCase());
  if (all.includes(rel.toLowerCase())) throw new Error('O arquivo já faz parte do projeto.');
  p.data[kind].push(rel);
  p.missing.delete(rel);
  await saveProject(p);
}

async function addConnection(p) {
  const s = await studio.connectDialog({ attach: false, title: 'Adicionar Conexão ao Projeto' });
  if (!s) return;
  const c = { name: s.name || `${s.host}${s.port && Number(s.port) !== 1433 ? ',' + s.port : ''}`, host: s.host, port: Number(s.port) || 1433, user: s.user || s.login || '', database: s.database || 'master', auth_method: s.auth_method || 'sql', ca_cert: s.ca_cert || '' };
  if (p.data.connections.some((x) => sameConnection(x, c))) throw new Error('A conexão já existe no projeto.');
  p.data.connections.push(c);
  await saveProject(p);
  toast('Conexão adicionada ao projeto (a senha não é gravada).', 'ok');
}

async function removeConnection(p, c) {
  p.data.connections = p.data.connections.filter((x) => x !== c);
  await saveProject(p);
}

/** ServerNode já conectado que corresponde à conexão do projeto, ou diálogo de conexão preenchido (sem senha). */
async function serverFor(c) {
  const lc = (x) => String(x ?? '').toLowerCase();
  const found = studio.servers.find((s) => lc(s.host) === lc(c.host) && Number(s.port || 1433) === Number(c.port || 1433) && lc(s.user || s.login) === lc(c.user)
    && (s.auth_method || 'sql') === (c.auth_method || 'sql') && (s.ca_cert || '') === (c.ca_cert || ''));
  if (found) return found;
  return studio.connectDialog({ attach: false, host: c.host, port: c.port, user: c.user, database: c.database, auth_method: c.auth_method, ca_cert: c.ca_cert, name: c.name });
}

async function openItem(p, rel, conn) {
  const path = absPath(p.dir, rel);
  const text = await studio.readFile(path);
  const opts = { path, text };
  if (conn) {
    const server = await serverFor(conn);
    if (!server) return;
    opts.server = server;
    opts.db = conn.database;
  }
  await studio.openQuery(opts);
}

async function renameItem(p, kind, rel) {
  const abs = absPath(p.dir, rel);
  const n = safeFileName((await promptBox('Novo nome do arquivo:', baseName(abs), 'Renomear')) || '');
  if (!n || n === baseName(abs)) return;
  const to = joinPath(dirName(abs), n);
  await api.fsRename(abs, to);
  const nrel = relPath(p.dir, to);
  const list = p.data[kind];
  list[list.indexOf(rel)] = nrel;
  await saveProject(p);
  await markMissing(p);
}

async function removeItem(p, kind, rel, del) {
  if (del) {
    const r = await confirmBox(`Excluir "${baseName(rel)}" do disco? Esta ação não pode ser desfeita.`, 'Excluir', ['Excluir', 'Cancelar']);
    if (r !== 'Excluir') return;
    if (!p.missing.has(rel)) await api.fsDelete(absPath(p.dir, rel));
  }
  p.data[kind] = p.data[kind].filter((x) => x !== rel);
  p.missing.delete(rel);
  await saveProject(p);
}

// ---------------------------------------------------------------------------------------------
// Árvore
// ---------------------------------------------------------------------------------------------
function buildTree() {
  const s = sol.cur;
  const root = { key: 'sol', kind: 'solution', label: `Solução '${s.data.name}' (${s.data.projects.length} projeto${s.data.projects.length === 1 ? '' : 's'})`, icon: 'folder', children: [] };
  for (const p of s.projects) {
    const pk = 'p:' + p.ref.path;
    const pn = { key: pk, kind: 'project', label: p.ref.name, icon: 'folder', p, children: [], title: p.dir };
    if (p.error) {
      pn.children.push({ key: pk + ':err', kind: 'error', label: p.error, icon: 'error', p });
    } else {
      pn.children.push({
        key: pk + ':c', kind: 'conns', label: 'Conexões', icon: 'connect', p,
        children: p.data.connections.map((c, i) => ({ key: `${pk}:c${i}`, kind: 'conn', label: c.name, icon: 'server', p, c, title: `${c.host},${c.port} — ${c.user || '(autenticação)'} — ${c.database}` })),
      });
      pn.children.push({
        key: pk + ':q', kind: 'queries', label: 'Consultas', icon: 'query', p,
        children: p.data.queries.map((rel) => ({ key: `${pk}:q:${rel}`, kind: 'query', label: baseName(rel), icon: 'sqlFile', p, rel, missing: p.missing.has(rel), title: absPath(p.dir, rel) })),
      });
      pn.children.push({
        key: pk + ':m', kind: 'misc', label: 'Diversos', icon: 'file', p,
        children: p.data.misc.map((rel) => ({ key: `${pk}:m:${rel}`, kind: 'file', label: baseName(rel), icon: 'file', p, rel, missing: p.missing.has(rel), title: absPath(p.dir, rel) })),
      });
    }
    root.children.push(pn);
  }
  return root;
}

export function mountSolutionExplorer(container) {
  clear(container);
  container.classList.add('sln-root');
  const open = new Set(['sol']);
  let selKey = null;
  let nodes = new Map();

  const run = (fn) => async (...a) => {
    try { await fn(...a); } catch (e) { await showError(e); }
    render();
  };

  const tb = toolbar([
    { icon: 'add', title: 'Nova Solução...', onClick: run(newSolutionDialog) },
    { icon: 'open', title: 'Abrir Solução...', onClick: run(() => openSolution()) },
    { icon: 'folder', title: 'Adicionar Projeto', id: 'addp', onClick: (e) => addProjectMenu(e) },
    '-',
    { icon: 'save', title: 'Salvar Tudo', id: 'save', onClick: run(async () => { await saveSolution(); toast('Solução salva.', 'ok'); }) },
    { icon: 'refresh', title: 'Atualizar', onClick: run(reloadSolution) },
  ], 'sln-bar');
  const tree = h('div', { class: 'sln-tree', tabIndex: 0, role: 'tree' });
  container.append(tb, tree);

  const addProjectMenu = (e) => {
    if (!sol.cur) { showError('Crie ou abra uma solução antes de adicionar um projeto.', 'Adicionar Projeto'); return; }
    const r = tb.buttons.addp.getBoundingClientRect();
    contextMenu({ x: r.left, y: r.bottom }, [
      { text: 'Novo Projeto...', icon: 'add', onClick: run(addNewProject) },
      { text: 'Projeto Existente...', icon: 'open', onClick: run(addExistingProject) },
    ]);
  };

  const menuFor = (n) => {
    const p = n.p;
    switch (n.kind) {
      case 'solution': return [
        { text: 'Adicionar Novo Projeto...', icon: 'add', onClick: run(addNewProject) },
        { text: 'Adicionar Projeto Existente...', icon: 'open', onClick: run(addExistingProject) },
        '-',
        { text: 'Salvar Tudo', icon: 'save', onClick: run(async () => { await saveSolution(); toast('Solução salva.', 'ok'); }) },
        { text: 'Atualizar', icon: 'refresh', onClick: run(reloadSolution) },
        { text: 'Copiar Caminho da Solução', icon: 'copy', onClick: () => copyText(sol.cur.path) },
        '-',
        { text: 'Fechar Solução', onClick: run(closeSolution) },
      ];
      case 'project': return [
        { text: 'Nova Consulta', icon: 'newQuery', disabled: !p.data, onClick: run(() => newQuery(p)) },
        { text: 'Adicionar Item Existente...', icon: 'open', disabled: !p.data, onClick: run(() => addExistingItem(p, 'queries')) },
        { text: 'Adicionar Conexão...', icon: 'connect', disabled: !p.data, onClick: run(() => addConnection(p)) },
        '-',
        { text: 'Renomear', icon: 'edit', onClick: run(() => renameProject(p)) },
        { text: 'Remover da Solução', icon: 'delete', onClick: run(() => removeProject(p)) },
        { text: 'Copiar Caminho da Pasta', icon: 'copy', onClick: () => copyText(p.dir) },
      ];
      case 'conns': return [{ text: 'Adicionar Conexão...', icon: 'connect', onClick: run(() => addConnection(p)) }];
      case 'conn': return [
        { text: 'Nova Consulta com esta Conexão', icon: 'newQuery', onClick: run(() => newQuery(p, n.c)) },
        { text: 'Remover', icon: 'delete', onClick: run(() => removeConnection(p, n.c)) },
      ];
      case 'queries': return [
        { text: 'Nova Consulta', icon: 'newQuery', onClick: run(() => newQuery(p)) },
        { text: 'Adicionar Item Existente...', icon: 'open', onClick: run(() => addExistingItem(p, 'queries')) },
      ];
      case 'misc': return [{ text: 'Adicionar Item Existente...', icon: 'open', onClick: run(() => addExistingItem(p, 'misc')) }];
      case 'query': case 'file': {
        const kind = n.kind === 'query' ? 'queries' : 'misc';
        const conns = p.data.connections;
        return [
          { text: 'Abrir', icon: 'open', disabled: n.missing, onClick: run(() => openItem(p, n.rel)) },
          n.kind === 'query' ? {
            text: 'Abrir com a Conexão do Projeto', icon: 'connect', disabled: n.missing || !conns.length,
            submenu: conns.map((c) => ({ text: c.name, icon: 'server', onClick: run(() => openItem(p, n.rel, c)) })),
          } : null,
          '-',
          { text: 'Renomear', icon: 'edit', disabled: n.missing, onClick: run(() => renameItem(p, kind, n.rel)) },
          { text: 'Remover do Projeto', onClick: run(() => removeItem(p, kind, n.rel, false)) },
          { text: 'Excluir', icon: 'delete', onClick: run(() => removeItem(p, kind, n.rel, true)) },
          '-',
          { text: 'Copiar Caminho', icon: 'copy', onClick: () => copyText(n.title) },
        ];
      }
      default: return [];
    }
  };

  function activate(n) {
    if (n.kind === 'query' || n.kind === 'file') {
      if (n.missing) { showError(`O arquivo não foi encontrado:\n${n.title}`, 'Abrir'); return; }
      run(() => openItem(n.p, n.rel))();
    } else if (n.kind === 'conn') {
      run(() => newQuery(n.p, n.c))();
    } else toggle(n);
  }
  function toggle(n) {
    if (!n.children?.length) return;
    if (open.has(n.key)) open.delete(n.key); else open.add(n.key);
    render();
  }

  function render() {
    clear(tree);
    nodes = new Map();
    tb.buttons.save.disabled = !sol.cur;
    if (!sol.cur) {
      tree.append(h('div', { class: 'sln-empty' },
        h('p', null, 'Nenhuma solução aberta.'),
        h('p', { class: 'sln-hint' }, 'Uma solução agrupa projetos; cada projeto guarda conexões, consultas e arquivos diversos.'),
        h('div', { class: 'sln-empty-btns' },
          h('button', { class: 'btn primary', onclick: run(newSolutionDialog) }, 'Nova Solução...'),
          h('button', { class: 'btn', onclick: run(() => openSolution()) }, 'Abrir Solução...'))));
      return;
    }
    const draw = (n, depth) => {
      nodes.set(n.key, n);
      const hasKids = !!n.children?.length;
      const isOpen = open.has(n.key);
      const row = h('div', {
        class: 'sln-row' + (selKey === n.key ? ' sel' : '') + (n.missing ? ' missing' : '') + (n.kind === 'error' ? ' err' : ''),
        role: 'treeitem', 'aria-level': depth + 1, 'aria-expanded': hasKids ? String(isOpen) : null, title: n.title || n.label,
        style: { paddingLeft: 4 + depth * 14 + 'px' }, dataset: { key: n.key },
        onclick: (e) => { selKey = n.key; select(); if (e.target.closest('.sln-tw')) toggle(n); },
        ondblclick: () => activate(n),
        oncontextmenu: (e) => { selKey = n.key; select(); const m = menuFor(n); if (m.length) contextMenu(e, m); else e.preventDefault(); },
      },
      h('span', { class: 'sln-tw' }, hasKids ? icon(isOpen ? 'chevronDown' : 'chevronRight') : null),
      icon(n.icon), h('span', { class: 'sln-label' }, n.label), n.missing ? h('span', { class: 'sln-miss' }, ' (não encontrado)') : null);
      tree.append(row);
      if (hasKids && isOpen) n.children.forEach((c) => draw(c, depth + 1));
    };
    const root = buildTree();
    draw(root, 0);
  }

  function select() {
    tree.querySelectorAll('.sln-row.sel').forEach((r) => r.classList.remove('sel'));
    [...tree.querySelectorAll('.sln-row')].find((r) => r.dataset.key === selKey)?.classList.add('sel');
  }

  tree.addEventListener('keydown', (e) => {
    const rows = [...tree.querySelectorAll('.sln-row')];
    const i = rows.findIndex((r) => r.dataset.key === selKey);
    const n = nodes.get(selKey);
    const go = (j) => { const r = rows[Math.max(0, Math.min(rows.length - 1, j))]; if (r) { selKey = r.dataset.key; select(); r.scrollIntoView({ block: 'nearest' }); } };
    if (e.key === 'ArrowDown') { e.preventDefault(); go(i + 1); }
    else if (e.key === 'ArrowUp') { e.preventDefault(); go(i - 1); }
    else if (e.key === 'ArrowRight' && n?.children?.length && !open.has(n.key)) { e.preventDefault(); toggle(n); }
    else if (e.key === 'ArrowLeft' && n && open.has(n.key)) { e.preventDefault(); toggle(n); }
    else if (e.key === 'Enter' && n) { e.preventDefault(); activate(n); }
    else if (e.key === 'F2' && n && (n.kind === 'query' || n.kind === 'file')) { e.preventDefault(); run(() => renameItem(n.p, n.kind === 'query' ? 'queries' : 'misc', n.rel))(); }
    else if (e.key === 'F2' && n?.kind === 'project') { e.preventDefault(); run(() => renameProject(n.p))(); }
    else if (e.key === 'Delete' && n && (n.kind === 'query' || n.kind === 'file')) { e.preventDefault(); run(() => removeItem(n.p, n.kind === 'query' ? 'queries' : 'misc', n.rel, true))(); }
    else if (e.key === 'F5') { e.preventDefault(); run(reloadSolution)(); }
  });

  render();
  const last = tools().lastSolution;
  if (last) openSolution(last, true).then((ok) => { if (ok) { open.add('sol'); render(); } }).catch(() => {});
  return { refresh: run(reloadSolution), destroy: () => clear(container) };
}
