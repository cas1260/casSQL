// Anexar, Desanexar, Reduzir, Offline/Online, Verificar Integridade e Dispositivos de Backup. Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { api } from '../api.js';
import { qs, qn } from '../sql.js';
import { h, clear, showDialog, alertBox, confirmBox, checkbox, radio, select, simpleTable, numberInput, icon } from '../ui.js';
import * as S from './db-sql.js';
import { server, emitDatabases, scriptOf, runSteps, row as frow, section, note, pathField, textDialog, headerTable, listDatabases, dirOf, baseOf, SYSTEM_DBS, loginPicker, serverDefaults, ensureLocalDir, fmtMB, num, isLocal } from './db-common.js';
import { pagedDialog, editGrid, progressBar, runLong } from './db-ui.js';
import { readFiles, countUsers } from './db-state.js';

const BAK_FILTERS = [['Arquivos de backup', '.bak', '.trn'], ['Todos os arquivos', '*']];

// ---------------------------------------------------------------------------------------------
// Anexar Bancos de Dados
// ---------------------------------------------------------------------------------------------
export async function attachDatabase(s) {
  s = server(s);
  const dbs = await listDatabases(s);
  const rows = [];
  let detail;
  const grid = editGrid([
    { title: 'Local do Arquivo MDF', width: 290, kind: 'ro', render: (r) => r.mdf },
    { title: 'Nome do Banco de Dados', width: 130, kind: 'ro', render: (r) => r.orig },
    { title: 'Anexar Como', width: 130, key: 'name', kind: 'text' },
    { title: 'Proprietário', width: 100, key: 'owner', kind: 'text', attrs: { placeholder: '<padrão>' } },
    { title: 'Status', width: 70, kind: 'ro', render: (r) => r.status || '' },
    { title: 'Mensagem', kind: 'ro', render: (r) => r.message || '' },
  ], rows, { height: 150, empty: 'Clique em Adicionar para escolher um arquivo .mdf.', onSelect: () => drawDetail() });
  const files = (r) => [r.mdf, ...(r.extra || [])];
  // arquivos da mesma pasta com o mesmo nome base (.ndf/.ldf); só funciona quando o servidor está nesta máquina
  const siblings = async (mdf) => {
    if (!isLocal(s)) return [];
    try {
      const base = baseOf(mdf).replace(/\.[^.]+$/, '').toLowerCase();
      const list = await api.fsList(dirOf(mdf));
      return list.entries.filter((e) => !e.dir && e.path !== mdf && /\.(ndf|ldf)$/i.test(e.name) && e.name.toLowerCase().startsWith(base)).map((e) => e.path);
    } catch { return []; }
  };
  function drawDetail() {
    const r = grid.selectedRow();
    clear(detail);
    if (!r) return detail.append(h('div', { class: 'adb-empty' }, 'Selecione um banco de dados acima.'));
    detail.append(simpleTable([{ title: 'Nome do Arquivo Original', render: (f) => baseOf(f) }, { title: 'Tipo de Arquivo', render: (f) => (/\.ldf$/i.test(f) ? 'Log' : 'Dados') }, { title: 'Caminho Atual do Arquivo', render: (f) => f }], files(r), { height: 110 }));
  }
  const add = h('button', { class: 'btn', onclick: async () => {
    const p = await studio.pickFileDialog({ title: 'Localizar Arquivos de Banco de Dados', filters: [['Arquivos de dados', '.mdf', '.ndf'], ['Todos os arquivos', '*']] });
    if (!p) return;
    if (rows.some((r) => r.mdf === p)) return;
    const base = baseOf(p).replace(/\.[^.]+$/, '');
    rows.push({ mdf: p, orig: base, name: base, owner: '', extra: await siblings(p), status: '', message: '' });
    grid.draw(); grid.selectedIndex = rows.length - 1; grid.draw(); drawDetail();
  } }, 'Adicionar...');
  const rm = h('button', { class: 'btn', onclick: () => { const i = grid.selectedIndex; if (i < 0) return; rows.splice(i, 1); grid.selectedIndex = -1; grid.draw(); drawDetail(); } }, 'Remover');
  detail = h('div', { class: 'adb-detail' });
  const build = () => {
    if (!rows.length) throw new Error('Adicione ao menos um banco de dados a anexar.');
    return rows.flatMap((r) => {
      if (!r.name.trim()) throw new Error(`Informe o nome do banco de dados para ${r.mdf}.`);
      return S.attachSql({ name: r.name.trim(), files: [r.mdf, ...(r.extra || []).filter((x) => /\.ndf$/i.test(x))], owner: r.owner || '' }).map((sql) => ({ sql, row: r }));
    });
  };
  const dlg = pagedDialog({
    title: 'Anexar Bancos de Dados', icon: 'database', width: 860, height: 520, server: s, db: 'master',
    content: h('div', { class: 'adb-pad adb-fill' },
      note('O casSQL importa o arquivo .mdf (tabelas e linhas) para um banco de dados novo: o arquivo de log não é lido e é recriado. Índices, views, procedimentos e constraints do arquivo original não são importados.', 'warn'),
      h('div', { class: 'adb-label' }, 'Bancos de dados a serem anexados:'), grid, h('div', { class: 'adb-buttons' }, add, rm),
      h('div', { class: 'adb-label' }, 'Detalhes do banco de dados selecionado:'), detail),
    script: () => scriptOf(build()),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        const steps = build();
        d.setBusy(true);
        let ok = 0, bad = 0;
        for (const r of rows) {
          const name = r.name.trim();
          r.status = ''; r.message = '';
          if (dbs.some((x) => x.name.toLowerCase() === name.toLowerCase())) { r.status = 'Erro'; r.message = `O banco de dados '${name}' já existe.`; bad++; continue; }
          d.setStatus(`Anexando '${name}'...`, 'busy');
          try {
            const out = await runSteps(s, steps.filter((x) => x.row === r));
            r.status = 'Êxito'; r.message = out.at(-1) || ''; ok++;
          } catch (e) { r.status = 'Erro'; r.message = e.message; bad++; }
          grid.draw();
        }
        d.setBusy(false);
        emitDatabases(s);
        if (bad) { d.setStatus(`${ok} anexado(s), ${bad} com erro. Veja a coluna Mensagem.`, 'error'); return false; }
        d.setStatus(`${ok} banco(s) de dados anexado(s) com êxito.`, 'ok');
        await alertBox(`${ok} banco(s) de dados anexado(s) com êxito.\n${rows.map((r) => r.message).filter(Boolean).join('\n')}`, 'Anexar Bancos de Dados', 'info');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  drawDetail();
  return dlg.result;
}

// ---------------------------------------------------------------------------------------------
// Desanexar Banco de Dados (o casSQL não tem sp_detach_db)
// ---------------------------------------------------------------------------------------------
export async function detachDatabase(s, db) {
  s = server(s);
  if (SYSTEM_DBS.includes(db)) return alertBox(`O banco de dados do sistema '${db}' não pode ser desanexado.`, 'Desanexar Banco de Dados', 'warning');
  const nConn = await countUsers(s, db).catch(() => 0);
  const drop = checkbox('Remover Conexões', false);
  const upd = checkbox('Atualizar Estatísticas', false);
  const ft = checkbox('Manter Catálogos de Texto Completo', true);
  const row = { n: db, c: nConn, s: nConn ? `${nConn} Conexões Ativas` : 'Pronto', m: '' };
  const tbl = simpleTable([{ title: 'Nome do Banco de Dados', key: 'n' }, { title: 'Conexões Ativas', key: 'c' }, { title: 'Status', key: 's' }, { title: 'Mensagem', key: 'm' }], [row], { height: 80 });
  const steps = () => [
    ...(upd.checked ? [{ sql: 'EXEC sp_updatestats', db }] : []),
    ...(drop.checked ? [{ sql: `ALTER DATABASE ${qn(db)} SET SINGLE_USER WITH ROLLBACK IMMEDIATE` }] : []),
    { sql: S.detachSql(db, { skipChecks: !upd.checked, keepFullText: ft.checked }) },
  ];
  const dlg = pagedDialog({
    title: 'Desanexar Banco de Dados', icon: 'database', width: 680, height: 380, server: s, db: 'master',
    content: h('div', { class: 'adb-pad' }, h('div', { class: 'adb-label' }, 'Bancos de dados a serem desanexados:'), tbl, h('div', { class: 'adb-gap' }), drop, upd, ft,
      note('O casSQL não implementa sp_detach_db. Ao confirmar, o casStudio tenta o comando; se o servidor não o reconhecer, você poderá colocar o banco de dados Offline (ALTER DATABASE ... SET OFFLINE).', 'warn')),
    script: () => scriptOf(steps()),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        d.setBusy(true); d.setStatus(`Desanexando '${db}'...`, 'busy');
        const list = steps();
        try {
          await runSteps(s, list);
        } catch (e) {
          d.setBusy(false);
          if (drop.checked) { try { await studio.exec(s, `ALTER DATABASE ${qn(db)} SET MULTI_USER`, { db: 'master' }); } catch { /* ignora */ } }
          if (/could not find stored procedure|2812/i.test(e.message)) {
            row.s = 'Não suportado'; row.m = e.message;
            const r = await confirmBox(`O casSQL não suporta desanexar banco de dados (${e.message}).\n\nDeseja colocar '${db}' Offline? O banco de dados fica indisponível, mas os dados continuam no servidor.`, 'Desanexar Banco de Dados', ['Colocar Offline', 'Cancelar']);
            if (r === 'Colocar Offline') { await takeOffline(s, db, { skipConfirm: true }); return true; }
            return false;
          }
          throw e;
        }
        d.setBusy(false);
        emitDatabases(s);
        studio.status(`Banco de dados '${db}' desanexado.`, 'ok');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  return dlg.result;
}

// ---------------------------------------------------------------------------------------------
// Colocar Offline / Online
// ---------------------------------------------------------------------------------------------
async function stateDialog(s, db, { action, title, steps, doneText, dropConn }) {
  const nConn = await countUsers(s, db).catch(() => 0);
  const rows = [{ a: action, s: 'Pronto', m: nConn && dropConn ? `${nConn} conexão(ões) ativa(s)` : '' }];
  const tbl = simpleTable([{ title: 'Ação', key: 'a' }, { title: 'Status', key: 's' }, { title: 'Mensagem', key: 'm' }], rows, { height: 70 });
  const progress = h('div', { class: 'adb-label' }, `Banco de dados: ${db}`);
  const drop = dropConn ? checkbox('Remover todas as conexões ativas', true) : null;
  const dlg = pagedDialog({
    title, icon: 'database', width: 600, height: 300, server: s, db: 'master',
    content: h('div', { class: 'adb-pad' }, progress, tbl, h('div', { class: 'adb-gap' }), drop),
    script: () => scriptOf(steps(drop?.checked ?? true)),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        d.setBusy(true); d.setStatus(`${action}...`, 'busy');
        try { await runSteps(s, steps(drop?.checked ?? true)); } catch (e) { rows[0].s = 'Erro'; rows[0].m = e.message; d.setBusy(false); throw e; }
        d.setBusy(false);
        emitDatabases(s);
        studio.status(doneText, 'ok');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  return dlg.result;
}

export async function takeOffline(s, db, { skipConfirm = false } = {}) {
  s = server(s);
  if (SYSTEM_DBS.includes(db) && db !== 'tempdb') return alertBox(`O banco de dados do sistema '${db}' não pode ficar offline.`, 'Colocar Banco de Dados Offline', 'warning');
  if (skipConfirm) {
    await runSteps(s, [S.offlineSql(db, true)]);
    emitDatabases(s);
    studio.status(`Banco de dados '${db}' offline.`, 'ok');
    return true;
  }
  return stateDialog(s, db, { action: 'Colocar offline', title: 'Colocar Banco de Dados Offline', dropConn: true, steps: (drop) => [S.offlineSql(db, drop)], doneText: `Banco de dados '${db}' offline.` });
}

export async function bringOnline(s, db) {
  s = server(s);
  return stateDialog(s, db, { action: 'Colocar online', title: 'Colocar Banco de Dados Online', dropConn: false, steps: () => [S.onlineSql(db)], doneText: `Banco de dados '${db}' online.` });
}

// ---------------------------------------------------------------------------------------------
// Verificar Integridade (DBCC CHECKDB em nova consulta, executada)
// ---------------------------------------------------------------------------------------------
export async function checkDatabase(s, db) {
  s = server(s);
  await studio.openQuery({ server: s, db: 'master', text: S.checkDbSql(db), title: `DBCC CHECKDB - ${db}`, execute: true });
}

// ---------------------------------------------------------------------------------------------
// Reduzir Banco de Dados / Arquivo
// ---------------------------------------------------------------------------------------------
async function spaceInfo(s, db) {
  const files = await readFiles(s, db);
  const used = {};
  try {
    const r = await studio.query(s, `SELECT name, CAST(FILEPROPERTY(name, 'SpaceUsed') AS INT) AS used FROM sys.database_files`, { db });
    for (const x of r) used[x.name] = Number(x.used) || 0;
  } catch { /* sem FILEPROPERTY */ }
  return files.map((f) => ({ ...f, usedMB: f.id != null && used[f.name] != null ? Math.round(used[f.name] * 8 / 1024 * 100) / 100 : null }));
}
const afterShrink = async (s, db, before) => {
  const after = await spaceInfo(s, db);
  const sum = (l) => l.reduce((a, f) => a + f.sizeMB, 0);
  const [a, b] = [sum(before), sum(after)];
  return `Tamanho antes: ${fmtMB(a)}\nTamanho depois: ${fmtMB(b)}` + (a === b ? '\n\nO casSQL aceitou o comando, mas o tamanho dos arquivos não mudou.' : '');
};

export async function shrinkDatabase(s, db) {
  s = server(s);
  const files = await spaceInfo(s, db);
  const size = files.reduce((a, f) => a + f.sizeMB, 0);
  const used = files.every((f) => f.usedMB != null) ? files.reduce((a, f) => a + f.usedMB, 0) : null;
  const re = checkbox('Reorganizar arquivos antes de liberar espaço não utilizado', true);
  const pct = numberInput(0, { min: 0, max: 99, disabled: false });
  const lbl = h('span', null, 'Máximo de espaço livre nos arquivos após o encolhimento (%): ');
  re.input.addEventListener('change', () => { pct.disabled = !re.checked; });
  const o = () => ({ mode: re.checked ? 'reorganize' : 'truncate', freePct: pct.value });
  const dlg = pagedDialog({
    title: `Reduzir Banco de Dados - ${db}`, icon: 'database', width: 580, height: 400, server: s, db: 'master',
    content: h('div', { class: 'adb-pad' },
      section('Banco de dados', frow('Banco de dados:', h('span', { class: 'adb-ro' }, db)), frow('Espaço alocado atualmente:', h('span', { class: 'adb-ro' }, fmtMB(size))),
        frow('Espaço livre disponível:', h('span', { class: 'adb-ro' }, used != null ? `${fmtMB(size - used)} (${size ? Math.round(((size - used) / size) * 100) : 0}%)` : 'indisponível'))),
      section('Opções de redução', re, h('div', { class: 'adb-inline' }, lbl, pct))),
    script: () => scriptOf([{ sql: S.shrinkDatabaseSql(db, o()), db: 'master' }]),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        d.setBusy(true); d.setStatus(`Reduzindo '${db}'...`, 'busy');
        try { await runSteps(s, [{ sql: S.shrinkDatabaseSql(db, o()), db: 'master' }]); } catch (e) { d.setBusy(false); throw e; }
        const txt = await afterShrink(s, db, files);
        d.setBusy(false);
        emitDatabases(s);
        await alertBox(`A redução do banco de dados '${db}' foi concluída.\n${txt}`, 'Reduzir Banco de Dados', 'info');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  return dlg.result;
}

export async function shrinkFiles(s, db, fileName) {
  s = server(s);
  const files = await spaceInfo(s, db);
  if (!files.length) throw new Error('O banco de dados não tem arquivos.');
  const cur = (name) => files.find((f) => f.name === name) || files[0];
  const type = select([['ROWS', 'Dados'], ['LOG', 'Log']], (fileName ? cur(fileName).type : 'ROWS'));
  const fsel = h('select', { class: 'inp' });
  const info = h('div', { class: 'adb-kvbox' });
  const act = [['reorganize', 'Reorganizar páginas antes de liberar espaço não utilizado (especifique o tamanho do arquivo)'], ['truncate', 'Liberar espaço não utilizado (TRUNCATEONLY)'], ['empty', 'Esvaziar o arquivo migrando os dados para outros arquivos do mesmo grupo (EMPTYFILE)']];
  const radios = act.map(([k, t], i) => radio('sf', t, i === 0, { onchange: () => { mode = k; target.disabled = k !== 'reorganize'; } }));
  let mode = 'reorganize';
  const target = numberInput(0, { min: 0 });
  const fill = () => {
    const sel = fsel.value;
    clear(fsel);
    for (const f of files.filter((x) => x.type === type.value)) fsel.append(h('option', { value: f.name, selected: f.name === (sel || fileName) }, f.name));
    show();
  };
  const show = () => {
    const f = cur(fsel.value);
    if (!fsel.value) return;
    clear(info);
    info.append(frow('Grupo de arquivos:', h('span', { class: 'adb-ro' }, f.filegroup || '')), frow('Local:', h('span', { class: 'adb-ro' }, f.physical || '')),
      frow('Espaço alocado atualmente:', h('span', { class: 'adb-ro' }, fmtMB(f.sizeMB))),
      frow('Espaço livre disponível:', h('span', { class: 'adb-ro' }, f.usedMB != null ? `${fmtMB(f.sizeMB - f.usedMB)} (${f.sizeMB ? Math.round(((f.sizeMB - f.usedMB) / f.sizeMB) * 100) : 0}%)` : 'indisponível')));
    if (target.dataset.touched !== '1') target.value = Math.ceil(f.usedMB ?? 0);
  };
  target.addEventListener('input', () => { target.dataset.touched = '1'; });
  type.addEventListener('change', () => { fill(); });
  fsel.addEventListener('change', () => { target.dataset.touched = ''; show(); });
  fill();
  const o = () => ({ mode, targetMB: target.value });
  const sql = () => S.shrinkFileSql(fsel.value, o());
  const dlg = pagedDialog({
    title: `Reduzir Arquivo - ${db}`, icon: 'database', width: 640, height: 560, server: s, db,
    content: h('div', { class: 'adb-pad' }, section('Banco de dados', frow('Banco de dados:', h('span', { class: 'adb-ro' }, db))),
      section('Arquivo', frow('Tipo de arquivo:', type), frow('Nome do arquivo:', fsel), info),
      section('Ação de redução', ...radios, h('div', { class: 'adb-inline' }, h('span', null, 'Reduzir o arquivo para (MB):'), target))),
    script: () => scriptOf([{ sql: sql(), db }]),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        if (!fsel.value) throw new Error('Selecione o arquivo.');
        d.setBusy(true); d.setStatus(`Reduzindo '${fsel.value}'...`, 'busy');
        try { await runSteps(s, [{ sql: sql(), db }]); } catch (e) { d.setBusy(false); throw e; }
        const txt = await afterShrink(s, db, files);
        d.setBusy(false);
        emitDatabases(s);
        await alertBox(`A redução do arquivo '${fsel.value}' foi concluída.\n${txt}`, 'Reduzir Arquivo', 'info');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  return dlg.result;
}

// ---------------------------------------------------------------------------------------------
// Dispositivo de Backup
// ---------------------------------------------------------------------------------------------
export async function backupDeviceProperties(s, name) {
  s = server(s);
  const isNew = !name;
  const defaults = await serverDefaults(s);
  let dev = null;
  if (!isNew) {
    dev = (await studio.query(s, `SELECT name, physical_name FROM sys.backup_devices WHERE name = ${qs(name)}`, { db: 'master' }))[0];
    if (!dev) throw new Error(`O dispositivo de backup '${name}' não existe.`);
  }
  const st = { name: dev?.name || '', file: dev?.physical_name || '' };
  const media = h('div', { class: 'adb-fill' });
  const pages = [
    { title: 'Geral', icon: 'properties', render: (c) => {
      const nm = h('input', { class: 'inp', value: st.name, readOnly: !isNew, oninput: (e) => { st.name = e.target.value; } });
      const dest = h('div', { class: 'adb-inline' }, radio('dt', 'Arquivo:', true, { disabled: true }), pathField(st.file, { save: true, title: 'Localizar Arquivo de Backup', filters: BAK_FILTERS, disabled: !isNew, onChange: (v) => { st.file = v; }, start: () => defaults.backupPath }));
      c.append(frow('Nome do dispositivo:', nm), section('Destino', dest, !isNew ? note('Um dispositivo de backup existente não pode ser alterado: exclua-o e crie outro.', 'info') : null));
      if (isNew && !st.file) { st.file = S.joinPath(defaults.backupPath, 'dispositivo.bak'); dest.querySelector('input.inp').value = st.file; }
    } },
  ];
  if (!isNew) pages.push({ title: 'Conteúdo da Mídia', icon: 'backup', render: async (c) => {
    c.append(h('div', { class: 'adb-label' }, `Conteúdo de ${dev.name}:`), media);
    try { media.append(headerTable(await studio.query(s, S.headerOnlySql([{ kind: 'device', value: dev.name }]), { db: 'master' }))); } catch (e) { media.append(note(e.message, 'warn')); }
  } });
  const dlg = pagedDialog({
    title: isNew ? 'Dispositivo de Backup' : `Dispositivo de Backup - ${dev.name}`, icon: 'device', width: 760, height: 460, server: s, db: 'master', pages,
    script: isNew ? () => { if (!st.name.trim() || !st.file.trim()) throw new Error('Informe o nome e o arquivo do dispositivo.'); return scriptOf([S.addDeviceSql(st.name.trim(), st.file.trim())]); } : () => scriptOf([S.dropDeviceSql(dev.name)]),
    buttons: isNew ? [{
      text: 'OK', primary: true, onClick: async (d) => {
        if (!st.name.trim()) throw new Error('Informe o nome do dispositivo.');
        if (!st.file.trim()) throw new Error('Informe o arquivo do dispositivo.');
        d.setBusy(true);
        try { await ensureLocalDir(s, st.file.trim()); await runSteps(s, [S.addDeviceSql(st.name.trim(), st.file.trim())]); } catch (e) { d.setBusy(false); throw e; }
        d.setBusy(false);
        studio.emit('objects-changed', { server: s, folder: 'backup-devices' });
        studio.status(`Dispositivo de backup '${st.name.trim()}' criado.`, 'ok');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }] : [
      { text: 'Excluir', onClick: async (d) => {
        const r = await confirmBox(`Excluir o dispositivo de backup '${dev.name}'? O arquivo ${dev.physical_name} não é apagado.`, 'Excluir Dispositivo de Backup', ['Excluir', 'Cancelar']);
        if (r !== 'Excluir') return false;
        await runSteps(s, [S.dropDeviceSql(dev.name)]);
        studio.emit('objects-changed', { server: s, folder: 'backup-devices' });
        studio.status(`Dispositivo de backup '${dev.name}' excluído.`, 'ok');
        return true;
      } }, { text: 'Fechar', primary: true },
    ],
  });
  return dlg.result;
}
