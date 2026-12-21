// Restaurar Banco de Dados. Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { qs, qn } from '../sql.js';
import { h, clear, showDialog, alertBox, confirmBox, checkbox, radio, select, simpleTable, listBox } from '../ui.js';
import * as S from './db-sql.js';
import { server, serverDefaults, ensureLocalDir, emitDatabases, scriptOf, row as frow, section, note, pathField, textDialog, listDatabases, dirOf, baseOf, fmtDate, SYSTEM_DBS, uniqueLines } from './db-common.js';
import { pagedDialog, editGrid, progressBar, runLong } from './db-ui.js';
import { BACKUP_FILTERS, readHeader, showMediaContents } from './db-backup.js';

const { setFromHeader } = S;

const KIND = { D: 'Banco de Dados', I: 'Diferencial', L: 'Log de Transações', F: 'Arquivo', G: 'Diferencial de arquivo', P: 'Parcial', Q: 'Diferencial parcial' };
const COMPONENT = { D: 'Banco de dados', I: 'Banco de dados', L: '', F: 'Arquivo', G: 'Arquivo', P: 'Banco de dados', Q: 'Banco de dados' };

/** Histórico do msdb para um banco (mais novos primeiro), com o arquivo de cada conjunto. */
export async function historySets(s, db) {
  const rows = await studio.query(s, `SELECT b.backup_set_id, b.type, b.position, b.name, b.database_name, b.server_name, b.user_name, b.backup_size, b.is_copy_only,
      CAST(b.first_lsn AS NVARCHAR(40)) AS first_lsn, CAST(b.last_lsn AS NVARCHAR(40)) AS last_lsn, CAST(b.checkpoint_lsn AS NVARCHAR(40)) AS checkpoint_lsn,
      CAST(b.database_backup_lsn AS NVARCHAR(40)) AS database_backup_lsn, CAST(b.differential_base_lsn AS NVARCHAR(40)) AS differential_base_lsn,
      CONVERT(NVARCHAR(23), b.backup_start_date, 121) AS start_date, CONVERT(NVARCHAR(23), b.backup_finish_date, 121) AS finish_date, m.physical_device_name, m.device_type
    FROM msdb.dbo.backupset b JOIN msdb.dbo.backupmediafamily m ON m.media_set_id = b.media_set_id
    WHERE b.database_name = ${qs(db)} ORDER BY b.backup_start_date DESC, b.backup_set_id DESC`, { db: 'master' });
  const kind = { D: 'D', I: 'I', L: 'L', F: 'F', G: 'G', P: 'P', Q: 'Q' };
  return rows.map((r) => ({
    id: `m:${r.backup_set_id}`, source: [{ kind: 'disk', value: r.physical_device_name }], position: Number(r.position), type: kind[r.type] || 'D', name: r.name || '', dbName: r.database_name, server: r.server_name,
    start: r.start_date, finish: r.finish_date, size: Number(r.backup_size) || 0, user: r.user_name || '', firstLsn: r.first_lsn, lastLsn: r.last_lsn, checkpointLsn: r.checkpoint_lsn,
    dbBackupLsn: r.database_backup_lsn, diffBaseLsn: r.differential_base_lsn, copyOnly: Number(r.is_copy_only) === 1,
  }));
}

export async function restoreDatabase(s, db) {
  s = server(s);
  const dbs = await listDatabases(s);
  const [defaults] = await Promise.all([serverDefaults(s)]);
  const st = {
    origin: db ? 'database' : 'device', srcDb: db || '', dest: db || '', device: [], sets: [], checked: new Set(), files: [], relocate: false, relocateData: defaults.dataPath, relocateLog: defaults.logPath,
    replace: false, keepReplication: false, restricted: false, recovery: 'RECOVERY', standbyFile: '', tail: false, closeConn: false, stopAt: '', verifyFirst: false, destTouched: false,
  };
  let refreshGeneral = () => {}, refreshFiles = () => {}, setsGrid;

  const targetDb = () => (st.dest || '').trim();
  const loadSets = async () => {
    st.sets = []; st.checked = new Set();
    if (st.origin === 'database') {
      if (!st.srcDb) return;
      st.sets = await historySets(s, st.srcDb);
      st.chain = S.pickRestoreChain(st.sets);
      st.checked = new Set(st.chain);
    } else {
      if (!st.device.length) return;
      const rows = await readHeader(s, st.device);
      st.sets = rows.map((r) => setFromHeader(r, st.device));
      if (st.sets.length) { st.srcDb = st.sets[0].dbName; if (!st.destTouched) st.dest = st.srcDb; }
      // um arquivo pode conter vários conjuntos: o padrão é restaurar o último completo e o que dele depende
      st.checked = new Set(S.pickRestoreChain(st.sets));
      if (!st.checked.size && st.sets.length) st.checked = new Set([st.sets.at(-1).id]);
    }
    st.files = [];
    if (st.checked.size) await loadFiles();
  };
  const firstChecked = () => st.sets.filter((x) => st.checked.has(x.id)).sort((a, b) => ({ D: 0, F: 0, P: 0, I: 1, G: 1, Q: 1, L: 2 }[a.type] - { D: 0, F: 0, P: 0, I: 1, G: 1, Q: 1, L: 2 }[b.type]))[0];
  async function loadFiles() {
    const f = firstChecked();
    if (!f) { st.files = []; return; }
    const rows = await studio.query(s, S.fileListOnlySql(f.source, f.position), { db: 'master' });
    st.files = rows.map((r) => ({ logical: r.LogicalName, type: r.Type, original: r.PhysicalName, size: Number(r.Size) || 0, restoreAs: '' }));
    applyRelocate();
  }
  function applyRelocate() {
    const t = targetDb();
    for (const f of st.files) {
      const isLog = f.type === 'L';
      const dir = st.relocate ? (isLog ? st.relocateLog : st.relocateData) : (isLog ? defaults.logPath : defaults.dataPath);
      const ext = (/\.[^.\\/]+$/.exec(baseOf(f.original)) || [isLog ? '.ldf' : '.mdf'])[0];
      const base = t && t !== st.srcDb ? baseOf(f.original).replace(/\.[^.]+$/, '').replace(new RegExp('^' + st.srcDb.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')), t) : baseOf(f.original).replace(/\.[^.]+$/, '');
      f.restoreAs = f._manual ? f.restoreAs : S.joinPath(dir, base + ext);
    }
  }

  const chosen = () => st.sets.filter((x) => st.checked.has(x.id));
  const needMoves = () => st.files.length > 0 && (st.relocate || (targetDb() !== '' && targetDb().toLowerCase() !== (st.srcDb || '').toLowerCase()) || st.files.some((f) => f._manual));
  const build = () => {
    const t = targetDb();
    if (!t) throw new Error('Informe o banco de dados de destino.');
    const list = chosen();
    if (!list.length) throw new Error('Selecione ao menos um conjunto de backup a restaurar.');
    if (!list.some((x) => ['D', 'F', 'P'].includes(x.type))) throw new Error('A restauração precisa de um backup completo (Banco de Dados) como base.');
    const exists = dbs.some((d) => d.name.toLowerCase() === t.toLowerCase());
    if (exists && !st.replace && !st.tail) { /* o servidor decide; REPLACE é opcional */ }
    const moves = needMoves() ? st.files.map((f) => ({ logical: f.logical, physical: f.restoreAs || f.original })) : [];
    const steps = [];
    if (st.tail && exists) {
      const p = S.joinPath(defaults.backupPath, `${t}_LogBackup_${S.stamp()}.bak`);
      steps.push({ sql: S.backupSql({ db: t, type: 'log', destinations: [{ kind: 'disk', value: p }], init: false, name: `${t}-Transaction Log Backup`, logAction: 'norecovery', stats: 10 }), tail: p });
    }
    if (st.closeConn && exists) steps.push({ sql: `ALTER DATABASE ${qn(t)} SET SINGLE_USER WITH ROLLBACK IMMEDIATE`, closeConn: true });
    const chain = S.restoreChain(list, { db: t, moves, replace: st.replace, keepReplication: st.keepReplication, restricted: st.restricted, recovery: st.recovery, standbyFile: st.standbyFile, stopAt: st.stopAt || null, checksum: false });
    for (const c of chain) steps.push({ sql: c.sql, set: c.set });
    if (st.closeConn && exists && st.recovery === 'RECOVERY') steps.push({ sql: `ALTER DATABASE ${qn(t)} SET MULTI_USER`, closeConn: true });
    return { t, steps, exists };
  };

  const pages = [
    { title: 'Geral', icon: 'properties', render: (c) => {
      const rOrigDb = radio('orig', 'Banco de dados:', st.origin === 'database'), rOrigDev = radio('orig', 'Dispositivo:', st.origin === 'device');
      const srcSel = h('select', { class: 'inp' });
      const fillSrc = async () => {
        const names = (await studio.query(s, "SELECT DISTINCT database_name AS n FROM msdb.dbo.backupset ORDER BY 1", { db: 'master' }).catch(() => [])).map((r) => r.n);
        if (st.srcDb && !names.includes(st.srcDb)) names.unshift(st.srcDb);
        clear(srcSel);
        for (const n of names) srcSel.append(h('option', { value: n, selected: n === st.srcDb }, n));
        if (!names.length) srcSel.append(h('option', { value: '' }, '(nenhum backup no histórico)'));
        if (!st.srcDb && names.length) st.srcDb = names[0];
      };
      srcSel.addEventListener('change', async () => { st.srcDb = srcSel.value; if (!st.destTouched) st.dest = st.srcDb; await reload(); });
      const devList = listBox([], { height: 60 });
      const drawDev = () => devList.render(st.device.map((d) => ({ text: d.value, icon: 'file' })));
      const addDev = h('button', { class: 'btn', onclick: async () => {
        const p = await studio.pickFileDialog({ title: 'Selecionar Arquivo de Backup', filters: BACKUP_FILTERS, startPath: st.device.at(-1)?.value || defaults.backupPath });
        if (!p) return;
        st.device.push({ kind: 'disk', value: p }); drawDev();
        await reload();
      } }, 'Adicionar...');
      const rmDev = h('button', { class: 'btn', onclick: async () => { const i = devList.selectedIndex; if (i < 0) return; st.device.splice(i, 1); drawDev(); await reload(); } }, 'Remover');
      const contentBtn = h('button', { class: 'btn', onclick: async () => { try { await showMediaContents(s, st.device); } catch (e) { dlgRef.setStatus(e.message, 'error'); } } }, 'Conteúdo');
      const verifyBtn = h('button', { class: 'btn', title: 'RESTORE VERIFYONLY nos conjuntos marcados', onclick: async () => {
        const list = chosen();
        if (!list.length) return dlgRef.setStatus('Marque os conjuntos de backup a verificar.', 'error');
        try { dlgRef.setBusy(true); const out = []; for (const x of list) { dlgRef.setStatus('Verificando a mídia de backup (posição ' + x.position + ')...', 'busy'); out.push(await verifyBackupFile(s, x.source, x.position)); } dlgRef.setStatus(''); await alertBox(uniqueLines(out), 'Verificar Mídia de Backup', 'info'); }
        catch (e) { dlgRef.setStatus(e.message, 'error'); } finally { dlgRef.setBusy(false); }
      } }, 'Verificar Mídia de Backup');
      const destEl = h('input', { class: 'inp', value: st.dest, list: 'adb-dest-list', oninput: (e) => { st.dest = e.target.value; st.destTouched = true; applyRelocate(); refreshFiles(); } });
      const dl = h('datalist', { id: 'adb-dest-list' }, dbs.filter((d) => !SYSTEM_DBS.includes(d.name)).map((d) => h('option', { value: d.name })));
      const last = h('input', { class: 'inp', readOnly: true });
      const timeline = h('input', { class: 'inp', placeholder: 'Último backup feito (ou AAAA-MM-DDThh:mm:ss)', title: 'Restaurar somente até este instante (STOPAT, aplica-se ao último log)', oninput: (e) => { st.stopAt = e.target.value.trim(); } });
      const tl = note('Restaurar até um ponto no tempo exige backups de log de transações na cadeia. O casSQL valida o instante informado (erro 4338 se for anterior ao backup).', 'info');
      const msg = h('div', { class: 'adb-msg' });
      const grid = editGrid([
        { title: 'Restaurar', width: 60, kind: 'node', render: (r) => h('input', { type: 'checkbox', checked: st.checked.has(r.id), onchange: async (e) => { if (e.target.checked) st.checked.add(r.id); else st.checked.delete(r.id); await loadFiles(); refreshFiles(); } }) },
        { title: 'Nome', width: 170, kind: 'ro', render: (r) => r.name },
        { title: 'Componente', width: 90, kind: 'ro', render: (r) => COMPONENT[r.type] },
        { title: 'Tipo', width: 120, kind: 'ro', render: (r) => KIND[r.type] },
        { title: 'Servidor', width: 80, kind: 'ro', render: (r) => r.server },
        { title: 'Banco de Dados', width: 100, kind: 'ro', render: (r) => r.dbName },
        { title: 'Posição', width: 60, kind: 'ro', render: (r) => r.position },
        { title: 'Primeiro LSN', width: 130, kind: 'ro', render: (r) => r.firstLsn },
        { title: 'Último LSN', width: 130, kind: 'ro', render: (r) => r.lastLsn },
        { title: 'LSN do Ponto de Verificação', width: 130, kind: 'ro', render: (r) => r.checkpointLsn },
        { title: 'Data de Início', width: 130, kind: 'ro', render: (r) => fmtDate(r.start) },
        { title: 'Data de Término', width: 130, kind: 'ro', render: (r) => fmtDate(r.finish) },
        { title: 'Tamanho (bytes)', width: 90, kind: 'ro', render: (r) => r.size },
        { title: 'Usuário', width: 70, kind: 'ro', render: (r) => r.user },
        { title: 'Arquivo', width: 260, kind: 'ro', render: (r) => r.source.map((d) => d.value).join(', ') },
      ], st.sets, { height: 200, empty: 'Nenhum conjunto de backup. Escolha um banco de dados com histórico ou um arquivo de backup.' });
      setsGrid = grid;
      async function reload() {
        try { dlgRef.setBusy(true); dlgRef.setStatus('Lendo os conjuntos de backup...', 'busy'); await loadSets(); dlgRef.setStatus(''); }
        catch (e) { st.sets = []; st.checked = new Set(); st.files = []; dlgRef.setStatus(e.message, 'error'); }
        finally { dlgRef.setBusy(false); }
        refreshGeneral(); refreshFiles();
      }
      refreshGeneral = () => {
        rOrigDb.input.checked = st.origin === 'database'; rOrigDev.input.checked = st.origin === 'device';
        srcSel.disabled = st.origin !== 'database'; addDev.disabled = rmDev.disabled = contentBtn.disabled = st.origin !== 'device'; verifyBtn.disabled = !st.sets.length;
        destEl.value = st.dest; grid.rows = st.sets; grid.draw();
        const lastBk = st.sets.filter((x) => st.checked.has(x.id)).sort((a, b) => String(b.finish).localeCompare(String(a.finish)))[0];
        last.value = lastBk ? `${fmtDate(lastBk.finish)} (${KIND[lastBk.type]})` : '';
        msg.textContent = st.sets.length && !st.sets.some((x) => ['D', 'F', 'P'].includes(x.type)) ? 'Atenção: não há backup completo entre os conjuntos listados.' : '';
        for (const el of [timeline]) el.disabled = !chosen().some((x) => x.type === 'L');
      };
      const setOrigin = async (o) => { st.origin = o; await reload(); };
      rOrigDb.input.addEventListener('change', () => setOrigin('database')); rOrigDev.input.addEventListener('change', () => setOrigin('device'));
      c.append(
        section('Origem', h('div', { class: 'adb-inline' }, rOrigDb, srcSel), h('div', { class: 'adb-inline adb-top' }, rOrigDev, h('div', { class: 'adb-grow1' }, devList), h('div', { class: 'adb-col' }, addDev, rmDev, contentBtn))),
        section('Destino', frow('Banco de dados:', h('div', null, destEl, dl)), frow('Restaurar para:', h('div', null, last, h('div', { class: 'adb-gap' }), timeline, tl))),
        h('div', { class: 'adb-label' }, 'Conjuntos de backup a serem restaurados:'), grid, h('div', { class: 'adb-buttons' }, verifyBtn), msg);
      drawDev();
      fillSrc().then(() => reload());
    }, onShow: () => refreshGeneral() },
    { title: 'Arquivos', icon: 'file', render: (c) => {
      const reloc = checkbox('Realocar todos os arquivos para a pasta', st.relocate, { onchange: (e) => { st.relocate = e.target.checked; for (const f of st.files) f._manual = false; applyRelocate(); refreshFiles(); } });
      const dataF = pathField(st.relocateData, { folder: true, title: 'Pasta dos arquivos de dados', onChange: (v) => { st.relocateData = v; applyRelocate(); refreshFiles(); } });
      const logF = pathField(st.relocateLog, { folder: true, title: 'Pasta dos arquivos de log', onChange: (v) => { st.relocateLog = v; applyRelocate(); refreshFiles(); } });
      const grid = editGrid([
        { title: 'Nome Lógico', width: 150, kind: 'ro', render: (f) => f.logical },
        { title: 'Tipo de Arquivo', width: 100, kind: 'ro', render: (f) => (f.type === 'L' ? 'Log' : 'Dados de Linhas') },
        { title: 'Nome Original do Arquivo', width: 260, kind: 'ro', render: (f) => f.original },
        { title: 'Restaurar Como', width: 320, key: 'restoreAs', kind: 'text' },
      ], st.files, { height: 220, empty: 'Escolha o conjunto de backup na página Geral.', onChange: (f, col) => { if (col.key === 'restoreAs') f._manual = true; } });
      refreshFiles = () => { dataF.input.disabled = logF.input.disabled = !st.relocate; dataF.querySelector('button').disabled = logF.querySelector('button').disabled = !st.relocate; grid.rows = st.files; grid.draw(); };
      c.append(section('Realocar', reloc, frow('Pasta dos arquivos de dados:', dataF), frow('Pasta dos arquivos de log:', logF)), h('div', { class: 'adb-label' }, 'Restaurar os arquivos do banco de dados como:'), grid);
      refreshFiles();
    }, onShow: () => refreshFiles() },
    { title: 'Opções', icon: 'tools', render: (c) => {
      const rep = checkbox('Substituir o banco de dados existente (WITH REPLACE)', st.replace, { onchange: (e) => { st.replace = e.target.checked; } });
      const keep = checkbox('Preservar as configurações de replicação (WITH KEEP_REPLICATION)', st.keepReplication, { onchange: (e) => { st.keepReplication = e.target.checked; } });
      const restr = checkbox('Restringir o acesso ao banco de dados restaurado (WITH RESTRICTED_USER)', st.restricted, { onchange: (e) => { st.restricted = e.target.checked; } });
      const sync = () => { standby.disabled = st.recovery !== 'STANDBY'; };
      const r1 = radio('rec', 'Deixar o banco de dados pronto para uso (RESTORE WITH RECOVERY)', st.recovery === 'RECOVERY', { onchange: () => { st.recovery = 'RECOVERY'; sync(); } });
      const r2 = radio('rec', 'Deixar o banco de dados sem operação, sem reverter transações não confirmadas (RESTORE WITH NORECOVERY)', st.recovery === 'NORECOVERY', { onchange: () => { st.recovery = 'NORECOVERY'; sync(); } });
      const r3 = radio('rec', 'Deixar o banco de dados em modo somente leitura (RESTORE WITH STANDBY)', st.recovery === 'STANDBY', { onchange: () => { st.recovery = 'STANDBY'; sync(); } });
      const standby = h('input', { class: 'inp', placeholder: 'Arquivo de desfazer (.tuf)', value: st.standbyFile, oninput: (e) => { st.standbyFile = e.target.value; } });
      const tail = checkbox('Fazer backup do final do log antes da restauração', st.tail, { onchange: (e) => { st.tail = e.target.checked; } });
      const close = checkbox('Fechar conexões existentes com o banco de dados de destino', st.closeConn, { onchange: (e) => { st.closeConn = e.target.checked; } });
      const verify = checkbox('Verificar a mídia de backup antes de restaurar', st.verifyFirst, { onchange: (e) => { st.verifyFirst = e.target.checked; } });
      const prompt = checkbox('Solicitar antes de restaurar cada backup', false, { disabled: true, title: 'Não aplicável: os backups são restaurados em sequência no servidor.' });
      sync();
      c.append(section('Opções de restauração', rep, keep, restr, prompt), section('Estado de recuperação', r1, r2, r3, standby),
        section('Backup do final do log', tail), section('Conexões do servidor', close), section('Verificação', verify));
    } },
  ];
  let dlgRef;
  const dlg = pagedDialog({
    title: 'Restaurar Banco de Dados', icon: 'restore', width: 960, height: 660, server: s, db: 'master', pages,
    script: () => scriptOf(build().steps),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        const { t, steps, exists } = build();
        if (exists && !st.replace && !st.tail) {
          const ok = await confirmBox(`O banco de dados '${t}' já existe. Se ele estiver online, o servidor recusará a restauração sem WITH REPLACE.\n\nDeseja continuar assim mesmo?`, 'Restaurar Banco de Dados', ['Continuar', 'Cancelar']);
          if (ok !== 'Continuar') return false;
        }
        d.setBusy(true);
        const bar = progressBar();
        d.el.querySelector('.dlg-footer').prepend(bar);
        const total = steps.length + (st.verifyFirst ? 1 : 0);
        let i = 0;
        let failed = null;
        try {
          if (st.verifyFirst) {
            for (const x of chosen()) {
              d.setStatus('Verificando a mídia de backup...', 'busy');
              await runLong(s, S.verifyOnlySql(x.source, x.position, false), 'master');
            }
            i++;
          }
          for (const stp of steps) {
            const label = stp.tail ? 'Fazendo backup do final do log...' : stp.closeConn ? 'Ajustando o acesso ao banco de dados...' : `Restaurando ${stp.set ? KIND[stp.set.type].toLowerCase() : ''} ${stp.set ? `(posição ${stp.set.position})` : ''}...`;
            d.setStatus(`${label} (${i + 1} de ${total})`, 'busy');
            if (stp.set?.type === 'D') for (const f of st.files) if (needMoves()) await ensureLocalDir(s, f.restoreAs || f.original);
            await runLong(s, stp.sql, 'master', { onPercent: (p) => bar.set((i * 100 + p) / total) });
            i++; bar.set((i * 100) / total);
          }
        } catch (e) { failed = e; }
        bar.remove(); d.setBusy(false);
        emitDatabases(s);
        if (failed) {
          if (st.closeConn && exists) { try { await studio.exec(s, `ALTER DATABASE ${qn(t)} SET MULTI_USER`, { db: 'master' }); } catch { /* o banco pode estar em RESTORING */ } }
          throw new Error(`${failed.message}\n\nA restauração foi interrompida na etapa ${i + 1} de ${total}.`);
        }
        await alertBox(`A restauração do banco de dados '${t}' foi concluída com êxito.${st.recovery !== 'RECOVERY' ? '\nO banco de dados ficou ' + (st.recovery === 'NORECOVERY' ? 'em estado de restauração (RESTORING).' : 'em modo STANDBY.') : ''}`, 'cas Management Studio', 'info');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  dlgRef = dlg;
  return dlg.result;
}

/** Verificar Mídia de Backup (RESTORE VERIFYONLY) nos conjuntos marcados. */
export async function verifyBackupFile(s, src, position) {
  const msgs = await runLong(s, S.verifyOnlySql(src, position, false), 'master');
  return msgs.join('\n') || 'O conjunto de backup é válido.';
}
