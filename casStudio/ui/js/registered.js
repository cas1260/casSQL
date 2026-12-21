// Servidores Registrados (Ctrl+Alt+G). Dono: agente SHELL.
// Dados em studio.settings.general.registeredServers = {groups:[{id, name, parent}], servers:[{id, name, description, group,
// host, port, user, database, encrypt, trust_cert, remember}]} — a senha nunca vai para as configurações: com "Lembrar senha"
// ela fica no cofre (api.secretPut, mesma chave do diálogo de conexão).
import { studio } from './studio.js';
import { api } from './api.js';
import { h, icon, clear, showDialog, field, input, password, select, checkbox, tabStrip, toolbar, contextMenu, confirmBox, promptBox, toast, showError, errText, numberInput, groupBox } from './ui.js';
import { parseServerName, formatServerName, secretKey } from './shell/pure.js';
import { createEditor } from './editor.js';
import { DataGrid } from './grid.js';

const store = () => (studio.settings.general.registeredServers ||= { groups: [], servers: [] });
const uid = (p) => p + Date.now().toString(36) + Math.random().toString(36).slice(2, 6);
const save = () => studio.saveSettings().catch((e) => toast('Não foi possível salvar: ' + errText(e), 'error'));
const groupById = (id) => store().groups.find((g) => g.id === id);
const children = (gid) => ({ groups: store().groups.filter((g) => (g.parent || null) === (gid || null)), servers: store().servers.filter((s) => (s.group || null) === (gid || null)) });
const label = (s) => s.name || formatServerName(s.host, s.port);

/** Grupos descendentes (incluindo o próprio). */
export function groupTree(gid) {
  const out = [gid];
  for (const g of store().groups.filter((x) => x.parent === gid)) out.push(...groupTree(g.id));
  return out;
}
/** Servidores de um grupo e subgrupos (gid null = todos). */
export function serversIn(gid) {
  if (gid == null) return [...store().servers];
  const ids = new Set(groupTree(gid));
  return store().servers.filter((s) => ids.has(s.group));
}

const status = new Map();   // id → 'ok' | 'fail' | 'busy' | undefined

async function probe(s) {
  status.set(s.id, 'busy');
  try {
    let pwd = (await api.secretGet(secretKey(s.host, s.port, s.user))).value;
    if (pwd == null) { status.set(s.id, 'nopwd'); return; }
    const r = await api.connect({ host: s.host, port: s.port, user: s.user, password: pwd, database: 'master', encrypt: s.encrypt || 'off', trust_cert: !!s.trust_cert, timeout_s: 4, app_name: 'cas Management Studio - Status' });
    api.disconnect(r.conn).catch(() => {});
    status.set(s.id, 'ok');
  } catch { status.set(s.id, 'fail'); }
}

// ---------------------------------------------------------------------------------------------
// Diálogo de registro
// ---------------------------------------------------------------------------------------------
/** reg = servidor existente (edição) ou prefill {host, port, user, ...}; group = grupo inicial. → Promise<servidor|null> */
export async function registerServer(reg = null, group = null) {
  const editing = reg && reg.id ? reg : null;
  const r = reg || {};
  const serverIn = input(r.host ? formatServerName(r.host, r.port) : '', { spellcheck: false });
  const userIn = input(r.user || 'sa', { spellcheck: false });
  const pwdIn = password('');
  const remember = checkbox('Lembrar senha', !!r.remember);
  const nameIn = input(r.name || '', { spellcheck: false, placeholder: '(igual ao nome do servidor)' });
  const descIn = h('textarea', { class: 'inp', rows: 3, value: r.description || '' });
  const groups = store().groups;
  const groupSel = select([['', 'Grupos de Servidores Locais'], ...groups.map((g) => [g.id, pathOf(g)])], editing ? editing.group || '' : group || '');
  const dbIn = input(r.database || '', { placeholder: '<padrão>', spellcheck: false });
  const enc = select([['off', 'Opcional'], ['strict', 'Strict (TDS 8.0)']], r.encrypt || 'off');
  const trust = checkbox('Confiar no certificado do servidor', !!r.trust_cert);
  const timeout = numberInput(15, { min: 1, max: 600 });
  if (editing?.remember) api.secretGet(secretKey(r.host, r.port, r.user)).then((x) => { if (x.value != null) pwdIn.value = x.value; }).catch(() => {});

  const parse = () => {
    const { host, port } = parseServerName(serverIn.value);
    const user = userIn.value.trim();
    if (!user) throw new Error('Informe o logon.');
    return { host, port, user };
  };
  const dialog = showDialog({
    title: editing ? 'Editar Propriedades do Servidor Registrado' : 'Novo Registro de Servidor', icon: 'registered', width: 520, height: 470,
    content: (body) => {
      const tabs = tabStrip([
        { title: 'Geral', render: (p) => p.append(
          field('Tipo de servidor:', select([['db', 'Mecanismo de Banco de Dados']], 'db', { disabled: true })),
          field('Nome do servidor:', serverIn), field('Autenticação:', select([['sql', 'Autenticação do SQL Server']], 'sql', { disabled: true })),
          field('Logon:', userIn), field('Senha:', pwdIn), h('div', { class: 'conn-remember' }, remember),
          groupBox('Servidor registrado', field('Nome registrado:', nameIn), field('Grupo:', groupSel), field('Descrição:', descIn))) },
        { title: 'Propriedades da Conexão', render: (p) => p.append(field('Conectar ao banco de dados:', dbIn), field('Criptografar conexão:', enc), trust, field('Tempo limite de conexão (s):', timeout)) },
      ]);
      body.append(tabs);
    },
    buttons: [
      { text: 'Testar', onClick: async (d) => {
        const { host, port, user } = parse();
        d.setBusy(true); d.setStatus('Testando a conexão...', 'busy');
        try {
          const res = await api.connect({ host, port, user, password: pwdIn.value, database: dbIn.value.trim() || 'master', encrypt: enc.value, trust_cert: trust.checked, timeout_s: Number(timeout.value) || 15, app_name: 'cas Management Studio - Teste' });
          api.disconnect(res.conn).catch(() => {});
          d.setStatus(`Conexão bem-sucedida: ${res.version || 'casSQL'}.`, 'ok');
        } finally { d.setBusy(false); }
        return false;
      } },
      { text: 'Salvar', primary: true, onClick: async () => {
        const { host, port, user } = parse();
        const entry = { id: editing?.id || uid('s'), name: nameIn.value.trim(), description: descIn.value.trim(), group: groupSel.value || null, host, port, user,
          database: dbIn.value.trim(), encrypt: enc.value, trust_cert: trust.checked, remember: remember.checked };
        const dup = store().servers.find((s) => s.id !== entry.id && s.host.toLowerCase() === host.toLowerCase() && s.port === port && s.user.toLowerCase() === user.toLowerCase() && (s.group || null) === entry.group);
        if (dup) throw new Error(`Já existe um registro para ${user}@${formatServerName(host, port)} neste grupo.`);
        if (entry.name && store().servers.some((s) => s.id !== entry.id && (s.group || null) === entry.group && s.name === entry.name)) throw new Error('Já existe um servidor registrado com esse nome neste grupo.');
        if (editing && (editing.host !== host || editing.port !== port || editing.user !== user)) await api.secretPut(secretKey(editing.host, editing.port, editing.user), null).catch(() => {});
        await api.secretPut(secretKey(host, port, user), entry.remember ? pwdIn.value : null);
        if (editing) Object.assign(editing, entry); else store().servers.push(entry);
        await studio.saveSettings();
        return entry;
      } },
      { text: 'Cancelar', cancel: true },
    ],
  });
  const res = await dialog.result;
  const entry = res && typeof res === 'object' ? (editing || res) : null;
  if (entry) { status.delete(entry.id); studio.emit('registered-changed'); }
  return entry;
}

const pathOf = (g) => (g.parent && groupById(g.parent) ? pathOf(groupById(g.parent)) + ' / ' : '') + g.name;
export const newRegistration = (prefill) => registerServer(prefill || null);

// ---------------------------------------------------------------------------------------------
// Consulta em vários servidores
// ---------------------------------------------------------------------------------------------
export function multiServerQuery(servers, title = 'Consulta Multisservidor') {
  if (!servers.length) { toast('O grupo não tem servidores registrados.', 'warning'); return null; }
  return studio.openDocument({
    id: uid('multi'), title: `${title}.sql`, icon: 'sqlFile',
    render: (container, doc) => {
      let editor, grid, running = false;
      const msgs = h('div', { class: 'ms-msgs' });
      const gridHost = h('div', { class: 'ms-grid' });
      const run = h('button', { class: 'btn primary', onclick: execute }, icon('execute'), ' Executar');
      const bar = h('div', { class: 'toolbar' }, run, h('span', { class: 'hint', style: 'margin-left:8px' }, `${servers.length} servidor(es): ${servers.map(label).join(', ')}`));
      const edHost = h('div', { class: 'ms-editor' });
      const root = h('div', { class: 'ms-root' }, bar, edHost, gridHost, msgs);
      container.append(root);
      editor = createEditor(edHost, { value: '', onChange: () => doc.setDirty(true), onExecute: execute, settings: studio.settings.editor });
      editor.applySettings?.(studio.settings.editor);
      async function execute() {
        if (running) return;
        const sql = editor.getSelectionText() || editor.getValue();
        if (!sql.trim()) return;
        running = true; run.disabled = true; clear(msgs); grid?.destroy(); clear(gridHost);
        const cols = []; const rows = [];
        const say = (t, err) => msgs.append(h('div', { class: err ? 'err-text' : '' }, t));
        for (const s of servers) {
          let conn;
          try {
            let pwd = (await api.secretGet(secretKey(s.host, s.port, s.user))).value;
            if (pwd == null) { say(`${label(s)}: senha não lembrada — edite o registro e marque "Lembrar senha".`, true); continue; }
            const c = await api.connect({ host: s.host, port: s.port, user: s.user, password: pwd, database: s.database || 'master', encrypt: s.encrypt || 'off', trust_cert: !!s.trust_cert, timeout_s: 10 });
            conn = c.conn;
            const res = await api.exec(conn, sql, { max_rows: 100000 });
            const err = (res.messages || []).find((m) => m.kind === 'error');
            if (err) { say(`${label(s)}: ${err.text}`, true); continue; }
            const rs = res.results[0];
            if (!rs) { say(`${label(s)}: comando concluído (sem resultados).`); continue; }
            if (!cols.length) cols.push(...rs.columns.map((x) => ({ name: x.name, type: x.type })));
            else if (rs.columns.length !== cols.length) { say(`${label(s)}: o número de colunas (${rs.columns.length}) difere do primeiro servidor (${cols.length}); resultado ignorado.`, true); continue; }
            for (const row of rs.rows) rows.push([label(s), ...row]);
            say(`${label(s)}: ${rs.rows.length} linha(s).`);
          } catch (e) { say(`${label(s)}: ${errText(e)}`, true); }
          finally { if (conn) api.disconnect(conn).catch(() => {}); }
        }
        if (cols.length) { grid = new DataGrid(gridHost, { fontSize: Number(studio.settings.query?.gridFontSize) || 12 }); grid.setData([{ name: 'Nome do Servidor', type: 'nvarchar' }, ...cols], rows); }
        running = false; run.disabled = false;
      }
      doc.onClose = () => { grid?.destroy(); editor.destroy?.(); };
    },
  });
}

// ---------------------------------------------------------------------------------------------
// Árvore
// ---------------------------------------------------------------------------------------------
export function mountRegisteredServers(container) {
  const expanded = new Set(['root', 'local']);
  const tree = h('div', { class: 'rs-tree', tabIndex: 0, role: 'tree' });
  let selected = { kind: 'root' };

  const bar = toolbar([
    { icon: 'add', title: 'Novo Registro de Servidor', onClick: () => registerServer(null, selected.kind === 'group' ? selected.id : selected.kind === 'server' ? selected.item.group : null) },
    { icon: 'folder', title: 'Novo Grupo de Servidores', onClick: () => newGroup(selected.kind === 'group' ? selected.id : null) },
    '-',
    { icon: 'refresh', title: 'Atualizar', onClick: () => refresh(true) },
  ]);
  container.append(bar, tree);

  function connectTo(s, forceDialog = false) {
    const prefill = { host: s.host, port: s.port, user: s.user, database: s.database || '', encrypt: s.encrypt, trust_cert: s.trust_cert, title: 'Conectar ao Servidor Registrado', attach: true };
    api.secretGet(secretKey(s.host, s.port, s.user)).then(async ({ value }) => {
      if (value == null || forceDialog) { await studio.connectDialog(prefill); return; }
      const node = await studio.connectServer({ host: s.host, port: s.port, user: s.user, password: value, database: s.database || 'master', encrypt: s.encrypt, trust_cert: s.trust_cert });
      studio.showPanel?.('explorer');
      status.set(s.id, 'ok');
      refresh();
      return node;
    }).catch((e) => { status.set(s.id, 'fail'); refresh(); showError(e, 'Não foi possível conectar'); });
  }

  async function newGroup(parent) {
    const name = await promptBox('Nome do grupo de servidores:', '', 'Novo Grupo de Servidores');
    if (!name?.trim()) return;
    if (children(parent).groups.some((g) => g.name.toLowerCase() === name.trim().toLowerCase())) return showError('Já existe um grupo com esse nome.');
    store().groups.push({ id: uid('g'), name: name.trim(), parent: parent || null });
    expanded.add('local'); if (parent) expanded.add(parent);
    await save(); refresh();
  }

  async function renameGroup(g) {
    const name = await promptBox('Novo nome do grupo:', g.name, 'Renomear Grupo');
    if (!name?.trim() || name.trim() === g.name) return;
    g.name = name.trim(); await save(); refresh();
  }

  async function removeGroup(g) {
    const ids = groupTree(g.id);
    const n = store().servers.filter((s) => ids.includes(s.group)).length;
    const r = await confirmBox(`Excluir o grupo "${g.name}"${n ? ` e ${n} servidor(es) registrado(s) nele` : ''}?`, 'Excluir Grupo', ['Sim', 'Não']);
    if (r !== 'Sim') return;
    store().servers = store().servers.filter((s) => !ids.includes(s.group));
    store().groups = store().groups.filter((x) => !ids.includes(x.id));
    await save(); refresh();
  }

  async function removeServer(s) {
    const r = await confirmBox(`Excluir o registro "${label(s)}"?`, 'Excluir Servidor Registrado', ['Sim', 'Não']);
    if (r !== 'Sim') return;
    store().servers = store().servers.filter((x) => x.id !== s.id);
    if (s.remember) await api.secretPut(secretKey(s.host, s.port, s.user), null).catch(() => {});
    await save(); refresh();
  }

  function moveTo(item, kind) {
    const opts = [{ text: 'Grupos de Servidores Locais', onClick: () => doMove(item, kind, null) },
      ...store().groups.filter((g) => kind !== 'group' || !groupTree(item.id).includes(g.id)).map((g) => ({ text: pathOf(g), icon: 'folder', onClick: () => doMove(item, kind, g.id) }))];
    return opts;
  }
  async function doMove(item, kind, gid) {
    if (kind === 'group') item.parent = gid; else item.group = gid;
    if (gid) expanded.add(gid);
    await save(); refresh();
  }

  async function exportAll() {
    const path = await studio.saveFileDialog({ title: 'Exportar Servidores Registrados', defaultName: 'servidores.regsrvr', filters: [['Servidores registrados', '.regsrvr'], ['Todos os arquivos', '*']] });
    if (!path) return;
    const data = { format: 'casstudio-registered-servers', version: 1, groups: store().groups, servers: store().servers.map(({ id, ...x }) => ({ id, ...x })) };
    try { await studio.writeFile(path, JSON.stringify(data, null, 2)); toast('Servidores registrados exportados (sem senhas).', 'ok'); } catch (e) { showError(e); }
  }

  async function importFile() {
    const r = await studio.openFileDialog({ title: 'Importar Servidores Registrados', filters: [['Servidores registrados', '.regsrvr', '.json'], ['Todos os arquivos', '*']] });
    if (!r) return;
    try {
      const d = JSON.parse(r.text);
      if (d.format !== 'casstudio-registered-servers' || !Array.isArray(d.servers)) throw new Error('Arquivo inválido: não é uma exportação de servidores registrados do casStudio.');
      const gmap = new Map();
      for (const g of d.groups || []) { if (!g?.id || !g?.name) continue; const nid = uid('g'); gmap.set(g.id, nid); }
      for (const g of d.groups || []) if (gmap.has(g.id)) store().groups.push({ id: gmap.get(g.id), name: String(g.name), parent: g.parent && gmap.has(g.parent) ? gmap.get(g.parent) : null });
      let n = 0;
      for (const s of d.servers) {
        if (!s?.host || !s?.user) continue;
        store().servers.push({ id: uid('s'), name: String(s.name || ''), description: String(s.description || ''), group: s.group && gmap.has(s.group) ? gmap.get(s.group) : null, host: String(s.host), port: Number(s.port) || 1433,
          user: String(s.user), database: String(s.database || ''), encrypt: s.encrypt === 'strict' ? 'strict' : 'off', trust_cert: !!s.trust_cert, remember: false });
        n++;
      }
      await save(); refresh();
      toast(`${n} servidor(es) importado(s). As senhas não são exportadas: informe-as ao conectar.`, 'ok', 6000);
    } catch (e) { showError(e, 'Não foi possível importar'); }
  }

  function menuFor(sel, e) {
    const items = [];
    const connected = (s) => studio.servers.some((x) => x.host.toLowerCase() === s.host.toLowerCase() && x.port === s.port && x.user === s.user);
    if (sel.kind === 'server') {
      const s = sel.item;
      items.push({ text: 'Conectar no Pesquisador de Objetos', icon: 'connect', onClick: () => connectTo(s) },
        { text: 'Conectar com outra senha...', onClick: () => connectTo(s, true) },
        { text: 'Nova Consulta', icon: 'newQuery', onClick: async () => { const node = studio.servers.find((x) => x.host.toLowerCase() === s.host.toLowerCase() && x.port === s.port && x.user === s.user) || null;
          if (node) return studio.openQuery({ server: node, db: s.database || undefined });
          const pwd = (await api.secretGet(secretKey(s.host, s.port, s.user))).value;
          if (pwd == null) { const n = await studio.connectDialog({ host: s.host, port: s.port, user: s.user, database: s.database, encrypt: s.encrypt, trust_cert: s.trust_cert, attach: false }); if (n) await studio.openQuery({ server: n }); return; }
          const n = await studio.connectServer({ host: s.host, port: s.port, user: s.user, password: pwd, database: s.database || 'master', encrypt: s.encrypt, trust_cert: s.trust_cert, detached: true });
          (studio._detached ||= new Set()).add(n);
          await studio.openQuery({ server: n, db: s.database || undefined }); } },
        '-',
        { text: 'Editar Propriedades...', icon: 'edit', onClick: () => registerServer(s) },
        { text: 'Mover Para', submenu: () => moveTo(s, 'server') },
        { text: 'Excluir', icon: 'delete', shortcut: 'Del', onClick: () => removeServer(s) },
        '-', { text: connected(s) ? 'Conectado no Pesquisador' : 'Verificar Status', disabled: connected(s), onClick: async () => { await probe(s); refresh(); } });
    } else if (sel.kind === 'group' || sel.kind === 'local') {
      const gid = sel.kind === 'group' ? sel.id : null;
      items.push({ text: 'Novo Registro de Servidor...', icon: 'add', onClick: () => registerServer(null, gid) },
        { text: 'Novo Grupo de Servidores...', icon: 'folder', onClick: () => newGroup(gid) });
      if (gid || serversIn(null).length) items.push('-', { text: 'Nova Consulta (multisservidor)', icon: 'newQuery', onClick: () => multiServerQuery(serversIn(gid), gid ? groupById(gid).name : 'Todos os Servidores') });
      if (sel.kind === 'group') items.push('-', { text: 'Renomear', onClick: () => renameGroup(sel.item) }, { text: 'Mover Para', submenu: () => moveTo(sel.item, 'group') }, { text: 'Excluir', icon: 'delete', shortcut: 'Del', onClick: () => removeGroup(sel.item) });
      items.push('-', { text: 'Importar...', onClick: importFile }, { text: 'Exportar...', onClick: exportAll });
    } else {
      items.push({ text: 'Novo Registro de Servidor...', icon: 'add', onClick: () => registerServer() }, { text: 'Importar...', onClick: importFile });
    }
    items.push('-', { text: 'Atualizar', icon: 'refresh', onClick: () => refresh(true) });
    contextMenu(e, items);
  }

  function row(depth, ic, text, sel, opts = {}) {
    const tw = h('span', { class: 'tw' }, opts.expandable ? (expanded.has(opts.key) ? '▾' : '▸') : '');
    const r = h('div', { class: 'rs-row' + (selected.kind === sel.kind && selected.id === sel.id ? ' sel' : ''), style: `padding-left:${4 + depth * 16}px`, role: 'treeitem', title: opts.title || '',
      onclick: (e) => { selected = sel; if (opts.expandable && (e.target.closest('.tw') || e.detail === 1 && sel.kind !== 'server')) { /* alterna só pelo ícone/seta */ } draw(); },
      ondblclick: () => { if (sel.kind === 'server') connectTo(sel.item); else if (opts.expandable) toggle(opts.key); },
      oncontextmenu: (e) => { selected = sel; draw(); menuFor(sel, e); } },
    tw, ic, h('span', { class: 'rs-text' }, text), opts.extra || null);
    tw.addEventListener('click', (e) => { e.stopPropagation(); if (opts.expandable) toggle(opts.key); });
    return r;
  }
  function toggle(key) { if (expanded.has(key)) expanded.delete(key); else expanded.add(key); draw(); }

  function statusIcon(s) {
    const st = status.get(s.id);
    const base = icon(st === 'fail' ? 'serverOff' : 'server');
    const mark = st === 'ok' ? h('span', { class: 'rs-dot ok', title: 'Servidor respondeu' }) : st === 'fail' ? h('span', { class: 'rs-dot fail', title: 'Servidor indisponível ou credenciais inválidas' }) : st === 'busy' ? icon('refresh', 'spin') : null;
    return [base, mark];
  }

  function draw() {
    clear(tree);
    tree.append(row(0, icon('database'), 'Mecanismo de Banco de Dados', { kind: 'root' }, { expandable: true, key: 'root' }));
    if (!expanded.has('root')) return;
    tree.append(row(1, icon('folder'), 'Grupos de Servidores Locais', { kind: 'local' }, { expandable: true, key: 'local' }));
    if (!expanded.has('local')) return;
    const walk = (gid, depth) => {
      const { groups, servers } = children(gid);
      for (const g of groups.sort((a, b) => a.name.localeCompare(b.name, 'pt-BR'))) {
        tree.append(row(depth, icon('folder'), g.name, { kind: 'group', id: g.id, item: g }, { expandable: true, key: g.id }));
        if (expanded.has(g.id)) walk(g.id, depth + 1);
      }
      for (const s of servers.sort((a, b) => label(a).localeCompare(label(b), 'pt-BR'))) {
        const [ic, mark] = statusIcon(s);
        tree.append(row(depth, ic, label(s), { kind: 'server', id: s.id, item: s }, { title: `${s.user}@${formatServerName(s.host, s.port)}${s.description ? '\n' + s.description : ''}`, extra: mark }));
      }
    };
    walk(null, 2);
    if (!store().groups.length && !store().servers.length) tree.append(h('div', { class: 'rs-empty' }, 'Nenhum servidor registrado. Clique com o botão direito em "Grupos de Servidores Locais" ou use o botão + para registrar.'));
  }

  function refresh(check = false) {
    draw();
    if (!check) return;
    const list = store().servers;
    let i = 0;
    const worker = async () => { while (i < list.length) { const s = list[i++]; await probe(s); draw(); } };
    Promise.all([worker(), worker(), worker()]).catch(() => {});
    draw();
  }

  tree.addEventListener('keydown', (e) => {
    if (e.key === 'Delete') { if (selected.kind === 'server') removeServer(selected.item); else if (selected.kind === 'group') removeGroup(selected.item); }
    else if (e.key === 'Enter' && selected.kind === 'server') connectTo(selected.item);
    else if (e.key === 'F5') refresh(true);
    else if (e.key === 'F2' && selected.kind === 'group') renameGroup(selected.item);
  });
  studio.on('registered-changed', () => { draw(); for (const s of store().servers) if (!status.has(s.id)) probe(s).then(draw); });
  studio.on('server-connected', () => draw());
  draw();
  refresh(true);
}
