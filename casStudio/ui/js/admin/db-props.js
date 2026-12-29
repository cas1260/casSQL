// Novo Banco de Dados, Propriedades do Banco de Dados e Excluir. Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { qs, qn } from '../sql.js';
import { h, clear, icon, alertBox, confirmBox, checkbox, simpleTable, formatBytes } from '../ui.js';
import * as S from './db-sql.js';
import { server, serverDefaults, ensureLocalDir, emitDatabases, runSteps, scriptOf, loginPicker, row as frow, kv, section, note, unsupportedPage, fmtDate, fmtMB, listDatabases, SYSTEM_DBS, stepError } from './db-common.js';
import { pagedDialog, editGrid } from './db-ui.js';
import { filesPage, filegroupsPage, optionsPage, newFile } from './db-files.js';
import * as ST from './db-state.js';
import * as QS from './query-store.js';

const collations = async (s) => (await studio.query(s, 'SELECT name FROM sys.fn_helpcollations() ORDER BY name', { db: 'master' })).map((r) => r.name);

// ---------------------------------------------------------------------------------------------
// Novo Banco de Dados
// ---------------------------------------------------------------------------------------------
export async function newDatabase(s) {
  s = server(s);
  const [defaults, colls, [model]] = await Promise.all([serverDefaults(s), collations(s), studio.query(s, 'SELECT * FROM sys.databases WHERE name = N\'model\'', { db: 'master' })]);
  const base = ST.stateFromRow(model || {});
  const st = {
    name: '', owner: '', defaults, containment: 'NONE', collation: '', recovery: base.recovery, compat: base.compat, options: base.options,
    files: [], filegroups: [{ name: 'PRIMARY', default: true, readOnly: false }], removedFiles: [], removedFilegroups: [],
  };
  st.files.push(newFile(st, 'ROWS'), newFile(st, 'LOG'));
  const sync = () => {
    for (const f of st.files) if (f._auto) {
      f.name = f.type === 'LOG' ? `${st.name}_log` : st.files.indexOf(f) === 0 ? st.name : f.name;
      if (f.type === 'LOG' || st.files.indexOf(f) === 0) f.fileName = f.name + (f.type === 'LOG' ? '.ldf' : '.mdf');
    }
    st.refreshFiles?.();
  };
  const build = () => {
    const name = st.name.trim();
    if (!name) throw new Error('Informe o nome do banco de dados.');
    if (name.length > 128) throw new Error('O nome do banco de dados não pode ter mais de 128 caracteres.');
    const steps = [{ sql: S.createDatabaseSql({ name, containment: st.containment, collation: st.collation, files: st.files, filegroups: st.filegroups }) }];
    const want = { recovery: st.recovery, compat: st.compat };
    const cur = { recovery: base.recovery, compat: base.compat, options: base.options };
    const opts = {};
    for (const o of S.DB_OPTIONS) if (st.options[o.key] !== undefined && o.key !== 'userAccess' && o.key !== 'readOnly') opts[o.key] = st.options[o.key];
    for (const q of S.alterOptionsSql(name, { ...cur, ...base.options }, { ...want, ...opts })) steps.push({ sql: q });
    if (st.owner) steps.push({ sql: S.changeOwnerSql(name, st.owner) });
    return { name, steps };
  };

  const dlg = pagedDialog({
    title: 'Novo Banco de Dados', icon: 'database', width: 900, height: 600, server: s, db: 'master',
    pages: [
      { title: 'Geral', icon: 'properties', render: (c) => {
        const nm = h('input', { class: 'inp', autofocus: true, oninput: (e) => { st.name = e.target.value; sync(); } });
        const own = h('input', { class: 'inp', placeholder: '<padrão>', value: st.owner, oninput: (e) => { st.owner = e.target.value; } });
        const pick = h('button', { class: 'btn adb-dots', title: 'Procurar logons', onclick: async () => { const n = await loginPicker(s); if (n) { own.value = n; st.owner = n; } } }, '...');
        c.append(frow('Nome do banco de dados:', nm), frow('Proprietário:', h('div', { class: 'adb-path' }, own, pick)));
        filesPage(c, st, 'new');
      } },
      { title: 'Opções', icon: 'tools', render: (c) => optionsPage(c, st, 'new', { collations: colls, defaultCollation: defaults.collation }) },
      { title: 'Grupos de Arquivos', icon: 'folder', render: (c) => filegroupsPage(c, st, 'new'), onShow: () => st.refreshFilegroups?.() },
    ],
    script: () => scriptOf(build().steps),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        const { name, steps } = build();
        const exists = (await listDatabases(s)).some((r) => r.name.toLowerCase() === name.toLowerCase());
        if (exists) throw new Error(`O banco de dados '${name}' já existe.`);
        d.setBusy(true); d.setStatus(`Criando o banco de dados '${name}'...`, 'busy');
        for (const f of st.files) await ensureLocalDir(s, S.fileFullName(f));
        await runSteps(s, steps);
        const row = await ST.readDatabaseRow(s, name);
        if (!row) throw new Error(`O servidor não criou o banco de dados '${name}'.`);
        const got = ST.stateFromRow(row);
        got.containment = row.containment_desc;
        const gotFiles = await ST.readFiles(s, name), gotGroups = await ST.readFilegroups(s, name);
        const diffs = ST.diffState({ recovery: st.recovery, compat: st.compat, collation: st.collation || defaults.collation, options: st.options, containment: st.containment }, got,
          { files: st.files, gotFiles, filegroups: st.filegroups, gotFilegroups: gotGroups });
        emitDatabases(s);
        d.setBusy(false);
        if (diffs.length) await alertBox(`O banco de dados '${name}' foi criado, mas o casSQL não aplicou tudo o que foi pedido:\n\n• ${diffs.join('\n• ')}`, 'Novo Banco de Dados', 'warning');
        else studio.status(`Banco de dados '${name}' criado.`, 'ok');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  return dlg.result;
}

// ---------------------------------------------------------------------------------------------
// Propriedades do Banco de Dados
// ---------------------------------------------------------------------------------------------
async function readPermissions(s, db) {
  const users = await studio.query(s, `SELECT principal_id, name, type_desc FROM ${qn(db)}.sys.database_principals WHERE type IN ('S','U','G','R','E','X') AND principal_id <> 0 AND name NOT IN ('sys','INFORMATION_SCHEMA') AND is_fixed_role = 0 ORDER BY name`, { db: 'master' });
  const perms = await studio.query(s, `SELECT grantee_principal_id AS id, permission_name, state_desc FROM ${qn(db)}.sys.database_permissions WHERE class = 0`, { db: 'master' });
  return { users, perms };
}

export async function databaseProperties(s, db, page = 0) {
  s = server(s);
  const row = await ST.readDatabaseRow(s, db);
  if (!row) throw new Error(`O banco de dados '${db}' não existe.`);
  const [defaults, colls, dates, size, nUsers, files, groups, owners] = await Promise.all([
    serverDefaults(s), collations(s), ST.readBackupDates(s, db).catch(() => ({})), ST.readSize(s, db), ST.countUsers(s, db).catch(() => 0),
    ST.readFiles(s, db), ST.readFilegroups(s, db), studio.query(s, "SELECT name FROM sys.server_principals WHERE type IN ('S','U','G') ORDER BY name", { db: 'master' }),
  ]);
  const cur = ST.stateFromRow(row);
  const online = cur.state === 'ONLINE';
  const st = {
    name: db, defaults, collation: cur.collation, recovery: cur.recovery, compat: cur.compat, options: { ...cur.options }, containmentText: row.containment_desc === 'NONE' ? 'Nenhum' : row.containment_desc,
    files, filegroups: groups, removedFiles: [], removedFilegroups: [], stateText: cur.state === 'ONLINE' ? 'Normal' : cur.state, owner: row.owner_name || '',
  };
  const ownerOrig = st.owner;
  const sys = SYSTEM_DBS.includes(db);
  const perm = { users: [], before: new Map(), after: new Map(), selected: null, loaded: false };
  const ext = { before: [], after: [], loaded: false };
  const store = { before: null, after: null };

  const build = async () => {
    const steps = [];
    const use = (sql, d = 'master') => steps.push({ sql, db: d });
    // proprietário
    if (st.owner && st.owner !== ownerOrig) use(S.changeOwnerSql(db, st.owner));
    // arquivos
    const dbn = db;
    for (const f of st.removedFiles) use(S.removeFileSql(dbn, f.name));
    for (const f of st.files) {
      if (f._new) use(S.addFileSql(dbn, f));
      else if (f._orig) {
        const p = {};
        if (Number(f.sizeMB) !== f._orig.sizeMB) p.sizeMB = Number(f.sizeMB);
        if (f.maxMB !== f._orig.maxMB) p.maxMB = f.maxMB;
        if (f.growthMode !== f._orig.growthMode || Number(f.growth) !== f._orig.growth) { p.growthMode = f.growthMode; p.growth = f.growth; }
        if (f.name !== f._orig.name) { for (const q of S.modifyFileSql(dbn, f._orig.name, { newName: f.name })) use(q); }
        for (const q of S.modifyFileSql(dbn, f.name !== f._orig.name ? f.name : f._orig.name, p)) use(q);
      }
    }
    // grupos de arquivos
    for (const g of st.removedFilegroups) use(S.removeFilegroupSql(dbn, g.name));
    for (const g of st.filegroups) {
      if (g._new) use(S.addFilegroupSql(dbn, g.name));
      const o = g._orig || { readOnly: false, default: false };
      for (const q of S.modifyFilegroupSql(dbn, g.name, { readOnly: g._new ? (g.readOnly ? true : undefined) : g.readOnly !== o.readOnly ? g.readOnly : undefined, isDefault: g.default && !o.default })) use(q);
    }
    // opções
    for (const q of S.alterOptionsSql(db, { recovery: cur.recovery, compat: cur.compat, collation: cur.collation, ...cur.options }, { recovery: st.recovery, compat: st.compat, collation: st.collation, ...st.options })) use(q);
    // permissões
    if (perm.loaded) for (const u of perm.users) for (const q of S.permissionStatements(u.name, Object.fromEntries(perm.before.get(u.principal_id) || []), Object.fromEntries(perm.after.get(u.principal_id) || []))) use(q, db);
    // propriedades estendidas
    if (ext.loaded) for (const q of S.extPropStatements(ext.before, ext.after)) use(q, db);
    // repositório de consultas
    if (store.before) for (const q of QS.alterStatements(db, store.before, store.after)) use(q);
    return steps;
  };

  const dlg = pagedDialog({
    title: `Propriedades do Banco de Dados - ${db}`, icon: 'database', width: 900, height: 620, server: s, db: 'master',
    pages: [
      { title: 'Geral', icon: 'properties', render: (c) => {
        c.append(
          section('Backup', kv([['Último backup do banco de dados', dates.full ? fmtDate(dates.full) : 'Nunca'], ['Último backup do log de transações', dates.log ? fmtDate(dates.log) : 'Nunca']])),
          section('Banco de Dados', kv([['Nome', db], ['Status', cur.state === 'ONLINE' ? 'Normal' : cur.state], ['Proprietário', row.owner_name], ['Data de criação', fmtDate(row.create_date)],
            ['Tamanho', size.size != null ? fmtMB(size.size) : ''], ['Espaço disponível', size.free != null ? fmtMB(size.free) : ''], ['Número de usuários', nUsers]])),
          section('Manutenção', kv([['Ordenação', cur.collation]])));
      } },
      { title: 'Arquivos', icon: 'file', render: (c) => {
        const own = h('select', { class: 'inp', onchange: (e) => { st.owner = e.target.value; } }, owners.map((o) => h('option', { value: o.name, selected: o.name === st.owner }, o.name)));
        if (!owners.some((o) => o.name === st.owner)) own.prepend(h('option', { value: st.owner, selected: true }, st.owner));
        c.append(frow('Nome do banco de dados:', h('input', { class: 'inp', value: db, readOnly: true })), frow('Proprietário:', own),
          h('div', { class: 'adb-pad0' }, checkbox('Usar indexação de texto completo', false, { disabled: true })));
        filesPage(c, st, 'props');
      } },
      { title: 'Grupos de Arquivos', icon: 'folder', render: (c) => filegroupsPage(c, st, 'props'), onShow: () => st.refreshFilegroups?.() },
      { title: 'Opções', icon: 'tools', render: (c) => optionsPage(c, st, 'props', { collations: colls, defaultCollation: defaults.collation }) },
      { title: 'Alterar Acompanhamento', icon: 'activity', render: async (c) => {
        let tracked = null;
        try { tracked = (await studio.query(s, `SELECT * FROM sys.change_tracking_databases WHERE database_id = DB_ID(${qs(db)})`, { db: 'master' }))[0]; } catch { /* sem a view */ }
        c.append(kv([['Acompanhamento de alterações', tracked ? 'Habilitado' : 'Desabilitado']]),
          note('O casSQL não implementa o Acompanhamento de Alterações (CHANGE_TRACKING): o comando é aceito mas não tem efeito, então esta página só mostra o estado.', 'warn'));
      } },
      { title: 'Permissões', icon: 'security', render: async (c) => {
        if (!online) return unsupportedPage(c, 'Banco de dados indisponível', `O banco de dados está ${cur.state}; as permissões não podem ser lidas.`);
        const { users, perms } = await readPermissions(s, db);
        perm.users = users;
        for (const u of users) { u.principal_id = Number(u.principal_id); perm.before.set(u.principal_id, new Map()); perm.after.set(u.principal_id, new Map()); }
        for (const p of perms) { const stt = S.permState(p.state_desc), m = perm.before.get(Number(p.id)); if (stt && m) { m.set(p.permission_name, stt); perm.after.get(Number(p.id)).set(p.permission_name, stt); } }
        perm.loaded = true;
        const permsOf = () => perm.after.get(perm.selected?.principal_id);
        const ugrid = editGrid([{ title: 'Usuários ou funções', key: 'name', kind: 'ro' }, { title: 'Tipo', key: 'type_desc', kind: 'ro' }], users, { height: 150, empty: 'Nenhum usuário.', onSelect: (u) => { perm.selected = u; pgrid.rows = S.DB_PERMISSIONS.map((n) => ({ n })); pgrid.draw(); } });
        const pgrid = editGrid([
          { title: 'Permissão', width: 220, kind: 'ro', render: (r) => r.n },
          { title: 'Conceder', width: 80, kind: 'node', render: (r) => { const m = permsOf(); return h('input', { type: 'checkbox', disabled: !m, checked: m?.get(r.n) === 'GRANT' || m?.get(r.n) === 'WITH_GRANT', onchange: (e) => { if (e.target.checked) m.set(r.n, 'GRANT'); else m.delete(r.n); pgrid.draw(); } }); } },
          { title: 'Com Concessão', width: 100, kind: 'node', render: (r) => { const m = permsOf(); return h('input', { type: 'checkbox', disabled: !m, checked: m?.get(r.n) === 'WITH_GRANT', onchange: (e) => { if (e.target.checked) m.set(r.n, 'WITH_GRANT'); else m.set(r.n, 'GRANT'); pgrid.draw(); } }); } },
          { title: 'Negar', width: 70, kind: 'node', render: (r) => { const m = permsOf(); return h('input', { type: 'checkbox', disabled: !m, checked: m?.get(r.n) === 'DENY', onchange: (e) => { if (e.target.checked) m.set(r.n, 'DENY'); else m.delete(r.n); pgrid.draw(); } }); } },
        ], [], { height: 240, empty: 'Selecione um usuário.' });
        c.append(h('div', { class: 'adb-label' }, 'Usuários ou funções:'), ugrid, h('div', { class: 'adb-label' }, 'Permissões:'), pgrid);
      } },
      { title: 'Propriedades Estendidas', icon: 'info', render: async (c) => {
        if (!online) return unsupportedPage(c, 'Banco de dados indisponível', `O banco de dados está ${cur.state}.`);
        const r = await studio.query(s, `SELECT name, CAST(value AS NVARCHAR(MAX)) AS value FROM ${qn(db)}.sys.extended_properties WHERE class = 0 ORDER BY name`, { db: 'master' });
        ext.before = r.map((x) => ({ name: x.name, value: x.value ?? '' }));
        ext.after = r.map((x) => ({ name: x.name, value: x.value ?? '' }));
        ext.loaded = true;
        const grid = editGrid([{ title: 'Nome', width: 220, key: 'name', kind: 'text' }, { title: 'Valor', key: 'value', kind: 'text' }], ext.after, { height: 260, empty: 'Nenhuma propriedade estendida.' });
        const add = h('button', { class: 'btn', onclick: () => { ext.after.push({ name: '', value: '' }); grid.draw(); } }, 'Adicionar');
        const rm = h('button', { class: 'btn', onclick: () => { const i = grid.selectedIndex; if (i >= 0) { ext.after.splice(i, 1); grid.selectedIndex = -1; grid.draw(); } } }, 'Remover');
        c.append(h('div', { class: 'adb-label' }, 'Propriedades:'), grid, h('div', { class: 'adb-buttons' }, add, rm));
      } },
      { title: 'Espelhamento', icon: 'linked', render: (c) => unsupportedPage(c, 'Espelhamento do Banco de Dados', 'O casSQL não suporta espelhamento de banco de dados.') },
      { title: 'Envio de Logs de Transações', icon: 'log', render: (c) => unsupportedPage(c, 'Envio de Logs de Transações', 'O casSQL não suporta envio de logs de transações (log shipping).') },
      { title: 'Repositório de Consultas', icon: 'query', render: (c, d) => QS.queryStorePage(c, { s, db, online, model: store, dlg: d }) },
    ],
    script: async () => { const steps = await build(); if (!steps.length) throw new Error('Nenhuma alteração para gerar o script.'); return scriptOf(steps); },
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        if (sys && (st.owner !== ownerOrig || st.removedFiles.length)) throw new Error('Não é permitido alterar o proprietário ou remover arquivos de um banco de dados do sistema.');
        const steps = await build();
        if (!steps.length) return true;
        d.setBusy(true);
        let done = 0;
        try {
          await runSteps(s, steps, { onStep: (i, n, step) => d.setStatus(`Aplicando alteração ${i + 1} de ${n}...`, 'busy') });
        } catch (e) { d.setBusy(false); throw new Error(`${stepError(e)}\n\nComando: ${e.step?.sql ?? ''}`); }
        const nrow = await ST.readDatabaseRow(s, db);
        const got = ST.stateFromRow(nrow);
        const gotFiles = await ST.readFiles(s, db);
        const diffs = ST.diffState({ recovery: st.recovery, compat: st.compat, collation: st.collation, options: st.options }, got,
          { files: st.files, gotFiles });
        emitDatabases(s);
        d.setBusy(false);
        if (diffs.length) await alertBox(`As alterações foram enviadas, mas o casSQL não aplicou tudo:\n\n• ${diffs.join('\n• ')}`, 'Propriedades do Banco de Dados', 'warning');
        else studio.status(`Banco de dados '${db}' atualizado.`, 'ok');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  if (page) dlg.showPage(typeof page === 'number' ? page : ['geral', 'arquivos', 'grupos', 'opcoes', 'alterar', 'permissoes', 'propriedades', 'espelhamento', 'envio', 'repositorio'].indexOf(String(page).toLowerCase()));
  return dlg.result;
}

// ---------------------------------------------------------------------------------------------
// Excluir
// ---------------------------------------------------------------------------------------------
export async function deleteDatabase(s, db) {
  s = server(s);
  if (SYSTEM_DBS.includes(db)) return alertBox(`O banco de dados do sistema '${db}' não pode ser excluído.`, 'Excluir Objeto', 'warning');
  const hist = checkbox('Excluir informações de histórico de backup e restauração para bancos de dados', true);
  const close = checkbox('Fechar conexões existentes', true);
  const list = simpleTable([{ title: 'Nome do Objeto', key: 'n' }, { title: 'Tipo de Objeto', key: 't' }, { title: 'Proprietário', key: 'o' }, { title: 'Mensagem', key: 'm' }], [{ n: db, t: 'Banco de Dados', o: '', m: '' }], { height: 90 });
  const state = { steps: () => S.deleteDatabaseStatements(db, { history: hist.checked, closeConnections: close.checked }) };
  const dlg = pagedDialog({
    title: 'Excluir Objeto', icon: 'delete', width: 640, height: 360, server: s, db: 'master',
    content: h('div', { class: 'adb-pad' }, h('div', { class: 'adb-label' }, 'Objeto a ser excluído:'), list, h('div', { class: 'adb-gap' }), hist, close,
      note('Esta ação não pode ser desfeita.', 'warn')),
    script: () => scriptOf(state.steps()),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        d.setBusy(true); d.setStatus(`Excluindo '${db}'...`, 'busy');
        try { await runSteps(s, state.steps()); } catch (e) { d.setBusy(false); throw e; }
        emitDatabases(s);
        studio.status(`Banco de dados '${db}' excluído.`, 'ok');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  return dlg.result;
}
