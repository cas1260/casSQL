// Propriedades do Servidor (SSMS: Propriedades do Servidor - <nome>). Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, clear, showDialog, field, groupBox, numberInput, input, checkbox, radio, propertyGrid, simpleTable, confirmBox, toast } from '../ui.js';
import { fmtNum } from './server-pure.js';
import { configMap, diffConfig, buildConfigSql, splitGo, userOptionsSet, userOptionsValue, USER_OPTION_BITS, pendingRestart, AUDIT_LEVELS } from './server-config.js';
import { loadPermissions, permissionsPage } from './server-perms.js';

const note = (text, kind = 'info') => h('div', { class: 'adm-note ' + kind }, icon(kind === 'warn' ? 'warning' : 'info'), h('span', null, text));
const PAGE_KEYS = ['general', 'memory', 'processors', 'security', 'connections', 'database', 'advanced', 'permissions'];

/** 'memory' | 'Memória' | 3 → índice da página (0 se desconhecida). */
export function pageIndex(page) {
  if (typeof page === 'number') return Math.max(0, Math.min(PAGE_KEYS.length - 1, page));
  const i = PAGE_KEYS.indexOf(String(page ?? '').toLowerCase());
  return i < 0 ? 0 : i;
}

async function loadGeneral(s) {
  const sp = (await studio.query(s, `SELECT
    CAST(SERVERPROPERTY('ServerName') AS NVARCHAR(256)) AS server_name, CAST(SERVERPROPERTY('Edition') AS NVARCHAR(128)) AS edition,
    CAST(SERVERPROPERTY('ProductVersion') AS NVARCHAR(64)) AS version, CAST(SERVERPROPERTY('ProductLevel') AS NVARCHAR(64)) AS level,
    CAST(SERVERPROPERTY('Collation') AS NVARCHAR(128)) AS collation, CAST(SERVERPROPERTY('IsClustered') AS INT) AS clustered,
    CAST(SERVERPROPERTY('IsHadrEnabled') AS INT) AS hadr, CAST(SERVERPROPERTY('IsXTPSupported') AS INT) AS xtp,
    CAST(SERVERPROPERTY('IsIntegratedSecurityOnly') AS INT) AS integrated_only,
    CAST(SERVERPROPERTY('InstanceDefaultDataPath') AS NVARCHAR(512)) AS data_path, CAST(SERVERPROPERTY('InstanceDefaultLogPath') AS NVARCHAR(512)) AS log_path,
    CAST(SERVERPROPERTY('InstanceDefaultBackupPath') AS NVARCHAR(512)) AS backup_path, @@LANGUAGE AS lang, CAST(@@VERSION AS NVARCHAR(512)) AS full_version`))[0] || {};
  const q = async (sql) => { try { return await studio.query(s, sql); } catch { return []; } };
  const [info] = await q('SELECT cpu_count, physical_memory_kb, max_workers_count, affinity_type_desc, scheduler_count FROM sys.dm_os_sys_info');
  const [host] = await q('SELECT host_platform FROM sys.dm_os_host_info');
  const msver = await q('EXEC xp_msver');
  const ver = (n) => msver.find((r) => r.Name === n)?.Character_Value ?? null;
  const reg = async (key, name) => (await q(`EXEC master.dbo.xp_instance_regread N'HKEY_LOCAL_MACHINE', N'${key}', N'${name}'`))[0]?.Data ?? null;
  return {
    sp, info: info || {}, host: host?.host_platform ?? null, platform: ver('Platform'), winver: ver('WindowsVersion'),
    root: await reg('Software\\Microsoft\\MSSQLServer\\Setup', 'SQLDataRoot'), audit: await reg('Software\\Microsoft\\MSSQLServer\\MSSQLServer', 'AuditLevel'),
  };
}

const osName = (g) => {
  const p = { windows: 'Windows', linux: 'Linux', macos: 'macOS', darwin: 'macOS' }[String(g.host || '').toLowerCase()] || g.host || '';
  return [p, g.winver].filter(Boolean).join(' ');
};

function generalItems(s, g) {
  const sp = g.sp, flag = (v) => (v == null ? '' : Number(v) ? 'True' : 'False');
  return [
    { name: 'Nome', value: sp.server_name }, { name: 'Produto', value: sp.edition ? `Microsoft SQL Server ${sp.edition}` : '' },
    { name: 'Sistema operacional', value: osName(g) }, { name: 'Plataforma', value: g.platform || '' },
    { name: 'Versão', value: [sp.version, sp.level && `(${sp.level})`].filter(Boolean).join(' ') },
    { name: 'Versão completa', value: sp.full_version?.replace(/\s+/g, ' ') },
    { name: 'Idioma', value: sp.lang }, { name: 'Memória', value: g.info.physical_memory_kb ? `${fmtNum(Number(g.info.physical_memory_kb) / 1024)} MB` : '' },
    { name: 'Processadores', value: g.info.cpu_count ?? '' }, { name: 'Diretório raiz', value: g.root },
    { name: 'Agrupamento do servidor', value: sp.collation }, { name: 'Está em cluster', value: flag(sp.clustered) },
    { name: 'Always On habilitado (HADR)', value: flag(sp.hadr) }, { name: 'XTP (In-Memory OLTP) com suporte', value: flag(sp.xtp) },
    { name: 'Servidor conectado como', value: s.login || s.user || '' },
  ].map((i) => ({ category: 'Geral', ...i }));
}

/** Estado compartilhado entre as páginas: valores editados + controles sincronizados (Avançado ↔ páginas específicas). */
function makeState(rows) {
  const cfg = configMap(rows);
  const edited = new Map(), binders = new Map();
  const key = (n) => n.toLowerCase();
  const st = {
    cfg, edited,
    get: (n) => (edited.has(key(n)) ? edited.get(key(n)) : cfg.get(key(n))?.value),
    has: (n) => cfg.has(key(n)),
    set(n, v, except) {
      const c = cfg.get(key(n));
      if (!c) return;
      if (Number.isNaN(v) || v === c.value) edited.delete(key(n)); else edited.set(key(n), v);
      if (Number.isNaN(v)) edited.set(key(n), NaN);
      for (const fn of binders.get(key(n)) || []) if (fn !== except) fn(Number.isNaN(v) ? c.value : v);
    },
    bind(n, fn) { if (!binders.has(key(n))) binders.set(key(n), new Set()); binders.get(key(n)).add(fn); },
    changed: (n) => edited.has(key(n)),
  };
  return st;
}

function numField(st, name, label, { suffix = '' } = {}) {
  const c = st.cfg.get(name.toLowerCase());
  if (!c) return null;
  const inp = numberInput(st.get(name), { min: c.min, max: c.max, step: 1, title: `${c.description} (${fmtNum(c.min)} a ${fmtNum(c.max)})` });
  const mark = () => inp.classList.toggle('adm-changed', st.changed(name));
  const fn = (v) => { inp.value = String(v); mark(); };
  st.bind(name, fn);
  inp.addEventListener('input', () => { st.set(name, inp.value === '' ? NaN : Number(inp.value), fn); mark(); });
  const run = h('span', { class: 'adm-dim' }, `Em execução: ${fmtNum(c.inUse)}${suffix ? ' ' + suffix : ''}`);
  return field(label, h('div', { class: 'adm-inline' }, inp, suffix ? h('span', null, suffix) : null, run));
}

function boolField(st, name, label) {
  const c = st.cfg.get(name.toLowerCase());
  if (!c) return null;
  const cb = checkbox(label, st.get(name) === 1);
  const fn = (v) => { cb.checked = v === 1; };
  st.bind(name, fn);
  cb.input.addEventListener('change', () => st.set(name, cb.checked ? 1 : 0, fn));
  return cb;
}

function clrGroup(st) {
  const enabled = boolField(st, 'clr enabled', 'Habilitar Integração CLR');
  if (!enabled) return null;
  const strict = st.cfg.get('clr strict security');
  return groupBox('Integração CLR', enabled,
    strict ? checkbox('Segurança estrita do CLR (clr strict security, fixa)', strict.value === 1, { disabled: true }) : null);
}

const missing = (...names) => note(`Opções não disponíveis neste servidor: ${names.join(', ')}.`, 'warn');
const hideNull = (arr) => arr.filter(Boolean);

function pageMemory(st, g) {
  return (c) => {
    c.append(
      groupBox('Memória do servidor', ...hideNull([
        numField(st, 'min server memory (MB)', 'Memória mínima do servidor (em MB):'), numField(st, 'max server memory (MB)', 'Memória máxima do servidor (em MB):'),
      ])),
      groupBox('Outras opções de memória', ...hideNull([
        numField(st, 'index create memory (KB)', 'Memória para criação de índice (em KB, 0 = dinâmica):'), numField(st, 'min memory per query (KB)', 'Memória mínima por consulta (em KB):'),
      ])),
      note(g.info.physical_memory_kb ? `Memória física do servidor: ${fmtNum(Number(g.info.physical_memory_kb) / 1024)} MB. A memória máxima padrão (2147483647 MB) significa "sem limite".` : 'Memória física do servidor indisponível.'),
      note('Valores configurados e em execução diferem quando a opção exige reinicialização.'));
  };
}

function pageProcessors(st, g) {
  return (c) => {
    c.append(
      groupBox('Processadores', field('Processadores lógicos:', h('span', null, g.info.cpu_count ?? '—')),
        field('Agendadores:', h('span', null, g.info.scheduler_count ?? '—')), field('Afinidade:', h('span', null, g.info.affinity_type_desc ?? '—'))),
      groupBox('Threads', ...hideNull([numField(st, 'max worker threads', 'Máximo de threads de trabalho (0 = automático):')]),
        g.info.max_workers_count ? h('div', { class: 'adm-dim' }, `Limite automático atual: ${fmtNum(g.info.max_workers_count)} threads.`) : null),
      groupBox('Opções de desempenho', ...hideNull([boolField(st, 'priority boost', 'Aumentar a prioridade do SQL Server (priority boost)'),
        boolField(st, 'lightweight pooling', 'Usar fibras do Windows (lightweight pooling)')])),
      note('A máscara de afinidade de CPU é somente leitura aqui: edite affinity mask / affinity64 mask na página Avançado.'));
  };
}

function pageSecurity(st, g) {
  return (c) => {
    const win = g.sp.integrated_only === 1 || g.sp.integrated_only === '1';
    const lvl = g.audit == null ? null : Number(g.audit);
    c.append(
      groupBox('Autenticação do servidor', radio('adm-auth', 'Modo de autenticação do Windows', win, { disabled: true }),
        radio('adm-auth', 'Modo de autenticação do SQL Server e do Windows', !win, { disabled: true }),
        note('A propriedade informa o modo de autenticação do servidor. O casSQL em Windows também aceita logons Windows cadastrados por SID quando há TLS.')),
      groupBox('Auditoria de logon', ...AUDIT_LEVELS.map(([v, t]) => radio('adm-audit', t, lvl === v, { disabled: true })),
        note(lvl == null ? 'O casSQL não informa o nível de auditoria de logon.' : 'O casSQL não grava auditoria de logon (somente leitura): a alteração exigiria o registro do Windows.', 'warn')),
      groupBox('Conformidade de servidor opcional', ...hideNull([boolField(st, 'c2 audit mode', 'Habilitar auditoria C2'),
        boolField(st, 'common criteria compliance enabled', 'Habilitar conformidade com os Critérios Comuns')]),
        note('Aviso: o casSQL apenas guarda estes valores; os recursos de auditoria C2 e Critérios Comuns não são implementados. Exigem reinicialização.', 'warn')),
      ...hideNull([boolField(st, 'cross db ownership chaining', 'Habilitar encadeamento de propriedade entre bancos de dados'),
        clrGroup(st)]));
  };
}

function pageConnections(st) {
  return (c) => {
    const bits = userOptionsSet(st.get('user options') ?? 0);
    const boxes = new Map();
    const sync = () => st.set('user options', userOptionsValue(bits), fnBits);
    const fnBits = (v) => { const set = userOptionsSet(v); bits.clear(); set.forEach((x) => bits.add(x)); for (const [n, cb] of boxes) cb.checked = bits.has(n); };
    st.bind('user options', fnBits);
    const grid = h('div', { class: 'adm-bits' }, USER_OPTION_BITS.map(([, name]) => {
      const cb = checkbox(name, bits.has(name));
      cb.input.addEventListener('change', () => { if (cb.checked) bits.add(name); else bits.delete(name); sync(); });
      boxes.set(name, cb);
      return cb;
    }));
    c.append(
      groupBox('Conexões', ...hideNull([numField(st, 'user connections', 'Máximo de conexões simultâneas (0 = ilimitado):')])),
      groupBox('Opções de conexão padrão', grid),
      groupBox('Conexões remotas com o servidor', ...hideNull([boolField(st, 'remote access', 'Permitir conexões remotas com este servidor'),
        numField(st, 'remote query timeout (s)', 'Tempo limite da consulta remota (segundos, 0 = sem limite):'),
        boolField(st, 'remote admin connections', 'Permitir conexões remotas de administrador dedicadas'),
        boolField(st, 'remote proc trans', 'Exigir transações distribuídas para comunicação servidor a servidor')]))); 
  };
}

function pageDatabase(st, g) {
  return (c) => {
    const ro = (label, v) => field(label, input(v ?? '', { readOnly: true, title: v ?? '' }));
    c.append(
      groupBox('Configurações padrão de índice e recuperação', ...hideNull([numField(st, 'fill factor (%)', 'Fator de preenchimento de índice padrão (%):'),
        numField(st, 'recovery interval (min)', 'Intervalo de recuperação (minutos, 0 = automático):')])),
      groupBox('Backup', ...hideNull([boolField(st, 'backup compression default', 'Compactar backup'), boolField(st, 'backup checksum default', 'Soma de verificação de backup')])),
      groupBox('Locais padrão do banco de dados', ro('Dados:', g.sp.data_path), ro('Log:', g.sp.log_path), ro('Backup:', g.sp.backup_path),
        note('Somente leitura: o casSQL não permite alterar os locais padrão em tempo de execução (use --data-dir ao iniciar o servidor).')));
  };
}

function pageAdvanced(st) {
  return (c) => {
    const search = input('', { placeholder: 'Filtrar opções...', style: 'width:240px' });
    const onlyChanged = checkbox('Somente alteradas', false);
    const rows = [...st.cfg.values()].sort((a, b) => a.name.localeCompare(b.name, 'en', { sensitivity: 'base' }));
    const cell = (r) => {
      const inp = numberInput(st.get(r.name), { min: r.min, max: r.max, step: 1, style: 'width:100%' });
      const mark = () => inp.classList.toggle('adm-changed', st.changed(r.name));
      const fn = (v) => { inp.value = String(v); mark(); };
      st.bind(r.name, fn);
      inp.addEventListener('input', () => { st.set(r.name, inp.value === '' ? NaN : Number(inp.value), fn); mark(); });
      mark();
      return inp;
    };
    const table = simpleTable([
      { title: 'Nome', width: 230, render: (r) => r.name }, { title: 'Valor', width: 130, render: cell },
      { title: 'Em uso', width: 90, class: 'r', render: (r) => r.inUse }, { title: 'Mín.', width: 90, class: 'r', render: (r) => r.min },
      { title: 'Máx.', width: 100, class: 'r', render: (r) => r.max }, { title: 'Dinâmica', width: 70, render: (r) => (r.dynamic ? 'Sim' : 'Não') },
      { title: 'Avançada', width: 70, render: (r) => (r.advanced ? 'Sim' : 'Não') }, { title: 'Descrição', render: (r) => r.description },
    ], rows, { class: 'adm-cfg-table' });
    const apply = () => {
      const q = search.value.trim().toLowerCase();
      table.setRows(rows.filter((r) => (!q || r.name.toLowerCase().includes(q) || r.description.toLowerCase().includes(q)) && (!onlyChanged.checked || st.changed(r.name))));
    };
    search.addEventListener('input', apply);
    onlyChanged.input.addEventListener('change', apply);
    c.append(h('div', { class: 'adm-row' }, search, onlyChanged), table, note('Opções não dinâmicas só entram em vigor depois de reiniciar o serviço do casSQL. Opções avançadas exigem "show advanced options" (ligado e desligado automaticamente).'));
    c.style.minHeight = '0';
    table.classList.add('adm-grow');
  };
}

function pagePermissions(s, perms) {
  return async (c) => {
    c.append(h('div', { class: 'adm-dim' }, icon('refresh', 'spin'), ' Carregando permissões...'));
    const data = await loadPermissions(s);
    clear(c);
    perms.page = permissionsPage(c, data);
  };
}

/** Propriedades do Servidor. page: índice ou 'general'|'memory'|'processors'|'security'|'connections'|'database'|'advanced'|'permissions'. */
export async function serverProperties(s, page) {
  const [rows, g] = await Promise.all([studio.query(s, 'SELECT name, value, minimum, maximum, value_in_use, description, is_dynamic, is_advanced FROM sys.configurations ORDER BY name'), loadGeneral(s)]);
  const st = makeState(rows);
  const perms = { page: null };
  const plan = () => ({ changes: diffConfig(st.cfg, st.edited), perms: perms.page?.sql() ?? [] });
  const sqlText = () => {
    const { changes, perms: ps } = plan();
    const parts = [buildConfigSql(changes, st.get('show advanced options') ?? 0), ...ps];
    return parts.filter(Boolean).join('\n');
  };
  const pages = [
    { title: 'Geral', icon: 'server', render: (c) => c.append(propertyGrid(generalItems(s, g))) },
    { title: 'Memória', icon: 'properties', render: pageMemory(st, g) },
    { title: 'Processadores', icon: 'properties', render: pageProcessors(st, g) },
    { title: 'Segurança', icon: 'security', render: pageSecurity(st, g) },
    { title: 'Conexões', icon: 'connect', render: pageConnections(st) },
    { title: 'Configurações de Banco de Dados', icon: 'database', render: pageDatabase(st, g) },
    { title: 'Avançado', icon: 'wrench', render: pageAdvanced(st) },
    { title: 'Permissões', icon: 'key', render: pagePermissions(s, perms) },
  ];
  const dlg = showDialog({
    title: `Propriedades do Servidor - ${s.name || s.host}`, icon: 'server', width: 860, height: 580, server: s, class: 'adm-dlg', pages,
    script: async () => {
      const t = sqlText();
      if (!t) throw new Error('Nenhuma alteração para gerar o script.');
      return t;
    },
    buttons: [{
      text: 'OK', primary: true,
      onClick: async (d) => {
        const { changes, perms: ps } = plan();
        if (!changes.length && !ps.length) return true;
        if (changes.some((c) => c.name.toLowerCase() === 'clr enabled' && c.to === 1)) {
          const answer = await confirmBox('Código em C# de assemblies confiáveis passará a rodar no servidor, num processo isolado. Ligue somente se for usar.\n\nHabilitar a Integração CLR?', 'Integração CLR');
          if (answer !== 'Sim') return false;
        }
        d.setBusy(true);
        d.setStatus('Aplicando alterações...', 'busy');
        for (const b of splitGo(buildConfigSql(changes, st.get('show advanced options') ?? 0))) await studio.exec(s, b);
        for (const q of ps) await studio.exec(s, q);
        let waiting = [];
        if (changes.length) {
          const after = configMap(await studio.query(s, 'SELECT name, value, minimum, maximum, value_in_use, description, is_dynamic, is_advanced FROM sys.configurations'));
          waiting = pendingRestart(after, changes.map((c) => c.name));
        }
        d.setBusy(false);
        if (waiting.length) await confirmBox(`As alterações abaixo só entram em vigor depois de reiniciar o serviço do casSQL:\n\n${waiting.join('\n')}`, 'Propriedades do Servidor', ['OK'], 'info');
        else toast('Propriedades do servidor atualizadas.', 'ok');
        studio.emit('objects-changed', { server: s });
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  dlg.showPage(pageIndex(page));
  return dlg.result;
}
