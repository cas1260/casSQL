// Fazer Backup, Verificar Mídia e Conteúdo do backup. Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { qs } from '../sql.js';
import { h, clear, showDialog, alertBox, confirmBox, checkbox, radio, select, simpleTable, listBox } from '../ui.js';
import * as S from './db-sql.js';
import { server, serverDefaults, ensureLocalDir, emitDatabases, scriptOf, row as frow, section, note, pathField, textDialog, headerTable, listDatabases, RECOVERY, baseOf, num } from './db-common.js';
import { pagedDialog, runLong, progressBar, editGrid } from './db-ui.js';

const FILTERS = [['Arquivos de backup', '.bak', '.trn'], ['Todos os arquivos', '*']];
export const BACKUP_FILTERS = FILTERS;

/** RESTORE HEADERONLY numa lista de origens → linhas como objetos. */
export const readHeader = (s, src) => studio.query(s, S.headerOnlySql(src), { db: 'master' });

export async function showMediaContents(s, dests) {
  if (!dests.length) return alertBox('Adicione um destino de backup.', 'Conteúdo da Mídia', 'warning');
  const rows = await readHeader(s, dests);
  await showDialog({ title: 'Conteúdo da Mídia de Backup', icon: 'backup', width: 860, height: 420,
    content: h('div', { class: 'adb-pad adb-fill' }, h('div', { class: 'adb-label' }, `Conjuntos de backup em ${dests.map((d) => d.value).join(', ')}:`), headerTable(rows)),
    buttons: [{ text: 'Fechar', primary: true }] }).result;
}

export async function backupDatabase(s, db) {
  s = server(s);
  const dbs = (await listDatabases(s)).filter((d) => d.name.toLowerCase() !== 'tempdb');
  if (!dbs.length) throw new Error('Nenhum banco de dados disponível para backup.');
  if (!db) db = dbs[0].name;
  const [defaults, devices, certs] = await Promise.all([
    serverDefaults(s),
    studio.query(s, 'SELECT name, physical_name FROM sys.backup_devices ORDER BY name', { db: 'master' }).catch(() => []),
    studio.query(s, 'SELECT name FROM sys.certificates ORDER BY name', { db: 'master' }).catch(() => []),
  ]);
  const st = {
    db, type: 'full', copyOnly: false, component: 'database', files: [], destinations: [], init: false, format: false, mediaName: '', mediaDescription: '', checkExpiry: false,
    verify: false, checksum: false, continueOnError: false, logAction: 'truncate', name: '', description: '', expireMode: 'none', expireDays: 14, expireDate: '', compression: 'default',
    encrypt: false, algorithm: 'AES_256', cert: certs[0]?.name || '', nameAuto: true,
  };
  let info = { recovery: 'FULL', files: [] };
  let refresh = () => {};
  let mediaSync = () => {};
  const loadDb = async () => {
    const [r] = await studio.query(s, `SELECT recovery_model_desc, state_desc FROM sys.databases WHERE name = ${qs(st.db)}`, { db: 'master' });
    info.recovery = r?.recovery_model_desc || 'FULL'; info.state = r?.state_desc || 'ONLINE';
    if (st.type === 'log' && info.recovery === 'SIMPLE') st.type = 'full';
    st.destinations = [{ kind: 'disk', value: S.defaultBackupFile(defaults.backupPath, st.db, st.type) }];
    if (st.nameAuto) st.name = S.defaultBackupName(st.db, st.type);
    const f = await studio.query(s, `SELECT name FROM sys.master_files WHERE database_id = DB_ID(${qs(st.db)}) AND type_desc = 'ROWS'`, { db: 'master' }).catch(() => []);
    info.files = f.map((x) => x.name);
  };
  await loadDb();

  const build = () => {
    const dests = st.destinations.filter((d) => d.value);
    if (!dests.length) throw new Error('Adicione ao menos um destino de backup.');
    if (st.component === 'files' && !st.files.length) throw new Error('Selecione os arquivos do banco de dados.');
    if (st.expireMode === 'date' && !/^\d{4}-\d{2}-\d{2}$/.test(st.expireDate)) throw new Error('Informe a data de expiração (AAAA-MM-DD).');
    if (st.encrypt && !st.cert) throw new Error('Selecione o certificado para a criptografia.');
    const steps = [];
    steps.push({ sql: S.backupSql({
      db: st.db, type: st.type, copyOnly: st.copyOnly, component: st.component, files: st.files, destinations: dests, init: st.init, format: st.format && st.init, mediaName: st.mediaName,
      mediaDescription: st.mediaDescription, checkExpiry: st.checkExpiry, checksum: st.checksum, continueOnError: st.continueOnError, logAction: st.type === 'log' ? st.logAction : '',
      name: st.name, description: st.description, expireDays: st.expireMode === 'days' ? st.expireDays : 0, expireDate: st.expireMode === 'date' ? st.expireDate : '',
      compression: st.compression, encryption: st.encrypt ? { algorithm: st.algorithm, cert: st.cert } : null, stats: 5,
    }) });
    if (st.verify) steps.push({ sql: S.verifyScript(st.db, dests) });
    return { dests, steps };
  };

  const pages = [
    { title: 'Geral', icon: 'properties', render: (c) => {
      const dbSel = select(dbs.map((d) => d.name), st.db, { onchange: async (e) => { st.db = e.target.value; await loadDb(); refresh(); } });
      const rec = h('span', { class: 'adb-ro' });
      const typeSel = h('select', { class: 'inp', onchange: (e) => { st.type = e.target.value; if (st.nameAuto) st.name = S.defaultBackupName(st.db, st.type); const d = st.destinations[0]; if (d && d.kind === 'disk' && /_\d{8}_\d{6}\.(bak|trn)$/.test(d.value)) d.value = d.value.replace(/\.(bak|trn)$/, st.type === 'log' ? '.trn' : '.bak'); refresh(); } });
      const copy = checkbox('Backup Somente Cópia', st.copyOnly, { onchange: (e) => { st.copyOnly = e.target.checked; } });
      const rd = radio('comp', 'Banco de dados', st.component === 'database'), rf = radio('comp', 'Arquivos e grupos de arquivos:', st.component === 'files');
      const fileBox = h('div', { class: 'adb-checks' });
      const comp = () => { st.component = rf.checked ? 'files' : 'database'; clear(fileBox); fileBox.hidden = !rf.checked;
        for (const f of info.files) fileBox.append(checkbox(f, st.files.includes(f), { onchange: (e) => { st.files = e.target.checked ? [...st.files, f] : st.files.filter((x) => x !== f); } })); };
      rd.input.addEventListener('change', comp); rf.input.addEventListener('change', comp);
      const nameEl = h('input', { class: 'inp', value: st.name, oninput: (e) => { st.name = e.target.value; st.nameAuto = false; } });
      const descEl = h('textarea', { class: 'inp', rows: 2, spellcheck: false, oninput: (e) => { st.description = e.target.value; } });
      const expRadios = [
        ['none', 'Depois: nunca expira'], ['days', 'Depois (dias):'], ['date', 'Em (AAAA-MM-DD):'],
      ];
      const expDays = h('input', { class: 'inp num', type: 'number', min: 0, max: 99999, value: st.expireDays, oninput: (e) => { st.expireDays = e.target.value; } });
      const expDate = h('input', { class: 'inp', placeholder: 'AAAA-MM-DD', value: st.expireDate, oninput: (e) => { st.expireDate = e.target.value; } });
      const expEls = expRadios.map(([k, t]) => radio('exp', t, st.expireMode === k, { onchange: () => { st.expireMode = k; expDays.disabled = k !== 'days'; expDate.disabled = k !== 'date'; } }));
      expDays.disabled = st.expireMode !== 'days'; expDate.disabled = st.expireMode !== 'date';
      const list = listBox([], { height: 110 });
      const drawDest = () => list.render(st.destinations.map((d) => ({ text: d.kind === 'device' ? `[dispositivo] ${d.value}` : d.value, icon: d.kind === 'device' ? 'device' : 'file' })));
      const add = h('button', { class: 'btn', onclick: async () => {
        const base = st.destinations.at(-1)?.value;
        const p = await studio.pickFileDialog({ title: 'Localizar Arquivo de Backup', filters: FILTERS, save: true, startPath: base || defaults.backupPath });
        if (p) { st.destinations.push({ kind: 'disk', value: p }); drawDest(); }
      } }, 'Adicionar...');
      const addDev = h('button', { class: 'btn', disabled: !devices.length, title: devices.length ? '' : 'Não há dispositivos de backup', onclick: async () => {
        const d = await pickDevice(devices);
        if (d) { st.destinations.push({ kind: 'device', value: d }); drawDest(); }
      } }, 'Dispositivo...');
      const rm = h('button', { class: 'btn', onclick: () => { const i = list.selectedIndex; if (i < 0) return; st.destinations.splice(i, 1); drawDest(); } }, 'Remover');
      const contents = h('button', { class: 'btn', onclick: async () => { try { await showMediaContents(s, st.destinations.filter((d) => d.value)); } catch (e) { dlgRef.setStatus(e.message, 'error'); } } }, 'Conteúdo');
      refresh = () => {
        dbSel.value = st.db; rec.textContent = RECOVERY.find((r) => r[0] === info.recovery)?.[1] || info.recovery;
        clear(typeSel);
        typeSel.append(h('option', { value: 'full', selected: st.type === 'full' }, 'Completo'), h('option', { value: 'diff', selected: st.type === 'diff' }, 'Diferencial'));
        typeSel.append(h('option', { value: 'log', selected: st.type === 'log', disabled: info.recovery === 'SIMPLE' }, info.recovery === 'SIMPLE' ? 'Log de Transações (indisponível no modelo Simples)' : 'Log de Transações'));
        if (st.type === 'diff') { st.copyOnly = false; copy.checked = false; } copy.input.disabled = st.type === 'diff'; nameEl.value = st.name; drawDest(); comp();
      };
      c.append(section('Origem', frow('Banco de dados:', dbSel), frow('Modelo de recuperação:', rec), frow('Tipo de backup:', typeSel), copy,
        h('div', { class: 'adb-label' }, 'Componente de backup:'), h('div', { class: 'adb-inline' }, rd, rf), fileBox),
      section('Conjunto de Backup', frow('Nome:', nameEl), frow('Descrição:', descEl),
        h('div', { class: 'adb-inline' }, h('span', null, 'Expira:'), ...expEls.flatMap((r, i) => [r, i === 1 ? expDays : i === 2 ? expDate : null]))),
      section('Destino', h('div', { class: 'adb-label' }, 'Fazer backup em: Disco'), list, h('div', { class: 'adb-buttons' }, add, addDev, rm, contents)));
      refresh();
    }, onShow: () => refresh() },
    { title: 'Opções de Mídia', icon: 'tools', render: (c) => {
      const append = radio('ov', 'Anexar ao conjunto de backup existente', !st.init, { onchange: () => sync() });
      const over = radio('ov', 'Substituir todos os conjuntos de backup existentes', st.init, { onchange: () => sync() });
      const chkExp = checkbox('Verificar data de expiração do conjunto de backup e da mídia', st.checkExpiry, { onchange: (e) => { st.checkExpiry = e.target.checked; } });
      const fmt = checkbox('Formatar a nova mídia (FORMAT)', st.format, { onchange: (e) => { st.format = e.target.checked; } });
      const mName = h('input', { class: 'inp', value: st.mediaName, oninput: (e) => { st.mediaName = e.target.value; } });
      const mDesc = h('input', { class: 'inp', value: st.mediaDescription, oninput: (e) => { st.mediaDescription = e.target.value; } });
      const verify = checkbox('Verificar backup ao concluir', st.verify, { onchange: (e) => { st.verify = e.target.checked; } });
      const sum = checkbox('Executar soma de verificação antes de gravar na mídia', st.checksum, { onchange: (e) => { st.checksum = e.target.checked; } });
      const cont = checkbox('Continuar em caso de erro de soma de verificação', st.continueOnError, { onchange: (e) => { st.continueOnError = e.target.checked; } });
      const tr = radio('lg', 'Truncar o log de transações', st.logAction === 'truncate', { onchange: () => { st.logAction = 'truncate'; } });
      const tail = radio('lg', 'Fazer backup da parte final do log e deixar o banco de dados em estado de restauração', st.logAction === 'norecovery', { onchange: () => { st.logAction = 'norecovery'; } });
      const tail2 = radio('lg', 'Fazer backup da parte final do log, sem truncar (NO_TRUNCATE)', st.logAction === 'tail', { onchange: () => { st.logAction = 'tail'; } });
      const logSec = section('Log de Transações', tr, tail2, tail);
      mediaSync = sync;
      function sync() { st.init = over.checked; fmt.input.disabled = !st.init; if (!st.init) { fmt.input.checked = false; st.format = false; } mName.disabled = mDesc.disabled = !st.init; logSec.hidden = st.type !== 'log'; }
      c.append(section('Substituir Mídia', append, over, chkExp, fmt, frow('Novo nome do conjunto de mídia:', mName), frow('Descrição do conjunto de mídia:', mDesc)),
        section('Confiabilidade', verify, sum, cont), logSec);
      sync();
    }, onShow: () => mediaSync() },
    { title: 'Opções de Backup', icon: 'backup', render: (c) => {
      const compSel = select([['default', 'Usar a configuração padrão do servidor'], ['on', 'Compactar backup'], ['off', 'Não compactar backup']], st.compression, { onchange: (e) => { st.compression = e.target.value; } });
      const enc = checkbox('Criptografar backup', st.encrypt, { onchange: (e) => { st.encrypt = e.target.checked; algo.disabled = cert.disabled = !st.encrypt; } });
      const algo = select(['AES_128', 'AES_192', 'AES_256', 'TRIPLE_DES_3KEY'], st.algorithm, { disabled: true, onchange: (e) => { st.algorithm = e.target.value; } });
      const cert = select(certs.map((x) => x.name), st.cert, { disabled: true, onchange: (e) => { st.cert = e.target.value; } });
      c.append(section('Compactação', compSel),
        section('Criptografia', enc, frow('Algoritmo:', algo), frow('Certificado:', cert), !certs.length ? note('Não há certificados no servidor (sys.certificates). Crie um certificado para poder criptografar o backup.', 'warn') : null));
    } },
  ];
  let dlgRef;
  const dlg = pagedDialog({
    title: `Fazer Backup do Banco de Dados - ${db}`, icon: 'backup', width: 820, height: 640, server: s, db: 'master', pages,
    script: () => scriptOf(build().steps),
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        const { dests, steps } = build();
        d.setBusy(true);
        const bar = progressBar();
        d.el.querySelector('.dlg-footer').prepend(bar);
        const total = steps.length;
        try {
          for (const dst of dests) if (dst.kind === 'disk') await ensureLocalDir(s, dst.value);
          for (let i = 0; i < total; i++) {
            const isVerify = i > 0;
            d.setStatus(isVerify ? 'Verificando o backup...' : `Fazendo backup do banco de dados '${st.db}'...`, 'busy');
            const msgs = await runLong(s, steps[i].sql, 'master', { onPercent: (p) => bar.set(p) });
            if (!isVerify) bar.set(100);
            if (isVerify && !msgs.length) msgs.push('O backup foi verificado.');
          }
        } catch (e) { bar.remove(); d.setBusy(false); throw e; }
        bar.remove();
        d.setBusy(false);
        emitDatabases(s);
        const tailNote = st.type === 'log' && st.logAction === 'norecovery' ? ` O banco de dados ficou em estado de restauração.` : '';
        await alertBox(`O backup do banco de dados '${st.db}' foi concluído com êxito.${st.verify ? ' O backup foi verificado.' : ''}${tailNote}`, 'cas Management Studio', 'info');
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  dlgRef = dlg;
  return dlg.result;
}

function pickDevice(devices) {
  let picked = null;
  const t = simpleTable([{ title: 'Nome', key: 'name' }, { title: 'Arquivo', key: 'physical_name' }], devices, { height: 220, onSelect: (r) => { picked = r.name; }, onDblClick: (r) => { picked = r.name; dlg.primaryButton.click(); } });
  const dlg = showDialog({ title: 'Selecionar Dispositivo de Backup', icon: 'device', width: 560, content: h('div', { class: 'adb-pad' }, t),
    buttons: [{ text: 'OK', primary: true, onClick: () => (picked ? picked : false) }, { text: 'Cancelar', cancel: true }] });
  return dlg.result;
}
