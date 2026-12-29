// Relatórios Padrão de banco de dados. Dono: ADMIN-SRV. ctx.db = banco; ctx.q(sql, db?) executa no banco informado.
import { qn, qs } from '../sql.js';
import { C, note, empty, ok, n, tryQ, tableUsage, diskUsage, fmtKb, norm, NO_DATA, TXN_COLS } from './server-report-defs.js';

const PART_SQL = (db) => `SELECT s.name AS sch, o.name AS tbl, ps.index_id, ps.row_count, ps.reserved_page_count, ps.used_page_count, ps.in_row_data_page_count, ps.lob_used_page_count, ps.row_overflow_used_page_count
 FROM ${qn(db)}.sys.dm_db_partition_stats ps JOIN ${qn(db)}.sys.objects o ON o.object_id = ps.object_id JOIN ${qn(db)}.sys.schemas s ON s.schema_id = o.schema_id WHERE o.type = 'U'`;
const FILES_SQL = (db) => `SELECT name, type_desc, size, physical_name FROM sys.master_files WHERE database_id = DB_ID(${qs(db)}) ORDER BY file_id`;

async function usage(ctx) {
  const parts = await tryQ(ctx, PART_SQL(ctx.db)), files = await tryQ(ctx, FILES_SQL(ctx.db));
  const logs = await tryQ(ctx, 'DBCC SQLPERF(LOGSPACE) WITH NO_INFOMSGS');
  return { parts, files, logs, tables: ok(parts) ? tableUsage(parts) : [] };
}

async function diskUse(ctx) {
  const u = await usage(ctx);
  if (!ok(u.files)) return [empty('Uso do disco')];
  const log = ok(u.logs) ? u.logs.find((r) => String(r['Database Name']).toLowerCase() === ctx.db.toLowerCase()) : null;
  const d = diskUsage(u.files, u.tables, log);
  const out = [{ kind: 'kv', title: 'Resumo', items: [['Tamanho dos arquivos de dados', fmtKb(d.dataSize)], ['Tamanho dos arquivos de log', fmtKb(d.logSize)], ['Reservado por tabelas', fmtKb(d.reserved)],
    ['Dados', fmtKb(d.data)], ['Índices', fmtKb(d.index)], ['Reservado não usado', fmtKb(d.unused)]] },
  { kind: 'pie', title: 'Uso do disco - dados', items: d.dataPie },
  ...(d.logPie.length ? [{ kind: 'pie', title: 'Uso do disco - log de transações', items: d.logPie }] : [note('Uso do log indisponível (DBCC SQLPERF não retornou este banco).', 'warn')]),
  { kind: 'table', title: 'Arquivos do banco de dados', columns: [C('name', 'Nome lógico'), C('type_desc', 'Tipo'), C('sizeKb', 'Tamanho', 'kb'), C('physical_name', 'Caminho')], rows: u.files.map((f) => ({ ...f, sizeKb: n(f.size) * 8 })), empty: NO_DATA }];
  if (!u.tables.length) out.push(note('O casSQL ainda não alocou páginas para tabelas deste banco (ou o banco não tem tabelas).', 'info'));
  return out;
}

const TBL_COLS = [C('name', 'Tabela'), C('rows', '# Registros', 'int'), C('reservedKb', 'Reservado (KB)', 'kb'), C('dataKb', 'Dados (KB)', 'kb'), C('indexKb', 'Índices (KB)', 'kb'), C('unusedKb', 'Não usado (KB)', 'kb')];

async function topTables(ctx) {
  const u = await usage(ctx);
  if (!ok(u.parts)) return [empty('Uso do disco pelas principais tabelas')];
  const top = u.tables.slice(0, 10);
  return [{ kind: 'bars', title: 'Principais tabelas por espaço reservado', unit: 'kb', items: top.map((t) => ({ label: t.name, value: t.reservedKb })) },
    { kind: 'table', title: 'Uso do disco pelas principais tabelas', columns: TBL_COLS, rows: top, empty: 'Nenhuma tabela no banco.' }];
}

async function byTable(ctx) {
  const u = await usage(ctx);
  if (!ok(u.parts)) return [empty('Uso do disco por tabela')];
  const idx = await tryQ(ctx, `SELECT s.name AS sch, o.name AS tbl, i.name AS idx, i.type_desc FROM ${qn(ctx.db)}.sys.indexes i JOIN ${qn(ctx.db)}.sys.objects o ON o.object_id = i.object_id JOIN ${qn(ctx.db)}.sys.schemas s ON s.schema_id = o.schema_id WHERE o.type = 'U' AND i.index_id > 0`);
  const byT = new Map();
  if (ok(idx)) for (const r of idx) { const k = `${r.sch}.${r.tbl}`; (byT.get(k) || byT.set(k, []).get(k)).push(r); }
  return [{ kind: 'table', title: 'Uso do disco por tabela', columns: TBL_COLS, rows: u.tables, empty: 'Nenhuma tabela no banco.',
    expand: (r) => ({ columns: [C('idx', 'Índice'), C('type_desc', 'Tipo')], rows: (byT.get(r.name) || []).map((x) => ({ idx: x.idx ?? '(heap)', type_desc: x.type_desc })), empty: 'Sem índices.' }) }];
}

async function byPartition(ctx) {
  const r = await tryQ(ctx, `SELECT s.name AS sch, o.name AS tbl, ps.index_id, i.name AS idx, ps.partition_number AS part, ps.row_count, ps.reserved_page_count, ps.used_page_count
    FROM ${qn(ctx.db)}.sys.dm_db_partition_stats ps JOIN ${qn(ctx.db)}.sys.objects o ON o.object_id = ps.object_id JOIN ${qn(ctx.db)}.sys.schemas s ON s.schema_id = o.schema_id
    LEFT JOIN ${qn(ctx.db)}.sys.indexes i ON i.object_id = ps.object_id AND i.index_id = ps.index_id WHERE o.type = 'U' ORDER BY s.name, o.name, ps.index_id, ps.partition_number`);
  return [ok(r) ? { kind: 'table', title: 'Uso do disco por partição', columns: [C('name', 'Tabela'), C('idxn', 'Índice'), C('part', 'Partição', 'int'), C('row_count', '# Registros', 'int'), C('reservedKb', 'Reservado (KB)', 'kb'), C('usedKb', 'Usado (KB)', 'kb')],
    rows: r.map((x) => ({ ...x, name: `${x.sch}.${x.tbl}`, idxn: x.idx ?? '(heap)', reservedKb: n(x.reserved_page_count) * 8, usedKb: n(x.used_page_count) * 8 })), empty: 'Nenhuma partição de tabela.' } : empty('Uso do disco por partição')];
}

async function backupEvents(ctx) {
  const b = await tryQ(ctx, `SELECT TOP 200 bs.backup_start_date AS start_date, bs.backup_finish_date AS finish_date, bs.type, bs.backup_size, bs.user_name, bs.name, bmf.physical_device_name
    FROM msdb.dbo.backupset bs LEFT JOIN msdb.dbo.backupmediafamily bmf ON bmf.media_set_id = bs.media_set_id WHERE bs.database_name = ${qs(ctx.db)} ORDER BY bs.backup_start_date DESC`);
  const r = await tryQ(ctx, `SELECT TOP 200 rh.restore_date, rh.user_name, rh.restore_type, rh.replace FROM msdb.dbo.restorehistory rh WHERE rh.destination_database_name = ${qs(ctx.db)} ORDER BY rh.restore_date DESC`);
  const T = { D: 'Banco de dados', I: 'Diferencial', L: 'Log de transações', F: 'Arquivo ou grupo de arquivos' };
  return [ok(b) ? { kind: 'table', title: 'Eventos de backup', columns: [C('start_date', 'Início', 'date'), C('finish_date', 'Término', 'date'), C('tipo', 'Tipo'), C('size', 'Tamanho', 'kb'), C('user_name', 'Usuário'), C('physical_device_name', 'Dispositivo')],
    rows: b.map((x) => ({ ...x, tipo: T[x.type] || x.type, size: n(x.backup_size) / 1024 })), empty: 'Nenhum backup registrado em msdb para este banco.' } : empty('Eventos de backup'),
  ok(r) ? { kind: 'table', title: 'Eventos de restauração', columns: [C('restore_date', 'Data', 'date'), C('user_name', 'Usuário'), C('restore_type', 'Tipo'), C('rep', 'Substituir')], rows: r.map((x) => ({ ...x, rep: n(x.replace) ? 'Sim' : 'Não' })), empty: 'Nenhuma restauração registrada em msdb para este banco.' } : empty('Eventos de restauração')];
}

const dbTxn = (extra) => `SELECT t.transaction_id, t.name, t.transaction_begin_time AS begin_time, DATEDIFF(SECOND, t.transaction_begin_time, SYSDATETIME()) AS age_s, st.session_id, s.login_name
  FROM sys.dm_tran_active_transactions t LEFT JOIN sys.dm_tran_session_transactions st ON st.transaction_id = t.transaction_id LEFT JOIN sys.dm_exec_sessions s ON s.session_id = st.session_id
  WHERE (s.database_id IS NULL OR s.database_id = DB_ID(@DB@)) ${extra}`;
const txnSql = (ctx, extra, order) => `${dbTxn(extra).replace('@DB@', qs(ctx.db))} ${order}`;
async function allTxns(ctx) {
  const r = await tryQ(ctx, txnSql(ctx, '', 'ORDER BY t.transaction_begin_time'));
  return [ok(r) ? { kind: 'table', title: 'Todas as transações', columns: TXN_COLS, rows: r, empty: 'Nenhuma transação ativa neste banco.' } : empty('Todas as transações')];
}
async function blockingTxns(ctx) {
  const lk = await tryQ(ctx, `SELECT l.request_session_id AS session_id, l.resource_type, l.resource_description, l.request_mode, l.request_status FROM sys.dm_tran_locks l WHERE l.resource_database_id = DB_ID(${qs(ctx.db)}) AND l.request_status = N'WAIT'`);
  const bl = await tryQ(ctx, `SELECT r.session_id, r.blocking_session_id, r.wait_type, r.wait_time FROM sys.dm_exec_requests r WHERE r.blocking_session_id > 0 AND r.database_id = DB_ID(${qs(ctx.db)})`);
  return [ok(bl) ? { kind: 'table', title: 'Sessões bloqueadas', columns: [C('session_id', 'Sessão', 'int'), C('blocking_session_id', 'Bloqueada por', 'int'), C('wait_type', 'Tipo de espera'), C('wait_time', 'Espera (ms)', 'int')], rows: bl, empty: 'Nenhuma transação bloqueada neste banco.' } : empty('Sessões bloqueadas'),
    ok(lk) ? { kind: 'table', title: 'Bloqueios em espera', columns: [C('session_id', 'Sessão', 'int'), C('resource_type', 'Recurso'), C('resource_description', 'Descrição'), C('request_mode', 'Modo'), C('request_status', 'Status')], rows: lk, empty: 'Nenhum bloqueio em espera.' } : empty('Bloqueios em espera')];
}
async function oldestTxns(ctx) {
  const r = await tryQ(ctx, txnSql(ctx, '', 'ORDER BY t.transaction_begin_time'));
  return [ok(r) ? { kind: 'table', title: 'Principais transações por idade', columns: TXN_COLS, rows: r.slice(0, 25), empty: 'Nenhuma transação ativa neste banco.' } : empty('Principais transações por idade')];
}

async function indexUsage(ctx) {
  const r = await tryQ(ctx, `SELECT s.name AS sch, o.name AS tbl, i.name AS idx, i.type_desc, ISNULL(u.user_seeks, 0) AS seeks, ISNULL(u.user_scans, 0) AS scans, ISNULL(u.user_lookups, 0) AS lookups, ISNULL(u.user_updates, 0) AS updates, u.last_user_seek
    FROM ${qn(ctx.db)}.sys.indexes i JOIN ${qn(ctx.db)}.sys.objects o ON o.object_id = i.object_id AND o.type IN ('U','V') JOIN ${qn(ctx.db)}.sys.schemas s ON s.schema_id = o.schema_id
    LEFT JOIN sys.dm_db_index_usage_stats u ON u.database_id = DB_ID(${qs(ctx.db)}) AND u.object_id = i.object_id AND u.index_id = i.index_id WHERE i.index_id > 0 AND o.is_ms_shipped = 0 ORDER BY s.name, o.name, i.name`);
  return [ok(r) ? { kind: 'table', title: 'Estatísticas de uso de índice', columns: [C('name', 'Tabela'), C('idx', 'Índice'), C('type_desc', 'Tipo'), C('seeks', 'Buscas', 'int'), C('scans', 'Verificações', 'int'), C('lookups', 'Pesquisas', 'int'), C('updates', 'Atualizações', 'int'), C('last_user_seek', 'Última busca', 'date')],
    rows: r.map((x) => ({ ...x, name: `${x.sch}.${x.tbl}` })), empty: 'Nenhum índice de usuário.' } : empty('Uso de índice')];
}
async function indexPhysical(ctx) {
  const r = await tryQ(ctx, `SELECT s.name AS sch, o.name AS tbl, i.name AS idx, ps.index_type_desc, ps.avg_fragmentation_in_percent AS frag, ps.page_count FROM sys.dm_db_index_physical_stats(DB_ID(${qs(ctx.db)}), NULL, NULL, NULL, N'LIMITED') ps
    JOIN ${qn(ctx.db)}.sys.objects o ON o.object_id = ps.object_id JOIN ${qn(ctx.db)}.sys.schemas s ON s.schema_id = o.schema_id LEFT JOIN ${qn(ctx.db)}.sys.indexes i ON i.object_id = ps.object_id AND i.index_id = ps.index_id`);
  return [note('sys.dm_db_index_physical_stats do casSQL não retorna linhas: a fragmentação física não é medida pelo servidor.', 'warn'),
    ok(r) ? { kind: 'table', title: 'Estatísticas físicas do índice', columns: [C('name', 'Tabela'), C('idx', 'Índice'), C('index_type_desc', 'Tipo'), C('frag', 'Fragmentação (%)', 'num'), C('page_count', 'Páginas', 'int')], rows: r.map((x) => ({ ...x, name: `${x.sch}.${x.tbl}` })), empty: 'Sem dados de fragmentação.' } : empty('Estatísticas físicas do índice')];
}
async function objectExec(ctx) {
  return [note('O casSQL não tem sys.dm_exec_procedure_stats. Veja os relatórios de servidor "Consultas Principais" para os lotes EXEC executados.', 'warn'), empty('Execução de objetos')];
}
async function usersRoles(ctx) {
  const u = await tryQ(ctx, `SELECT name, type_desc, create_date FROM ${qn(ctx.db)}.sys.database_principals WHERE type <> 'R' ORDER BY name`);
  const m = await tryQ(ctx, `SELECT r.name AS role_name, m.name AS member_name FROM ${qn(ctx.db)}.sys.database_role_members rm JOIN ${qn(ctx.db)}.sys.database_principals r ON r.principal_id = rm.role_principal_id JOIN ${qn(ctx.db)}.sys.database_principals m ON m.principal_id = rm.member_principal_id ORDER BY r.name, m.name`);
  const sc = await tryQ(ctx, `SELECT s.name AS schema_name, p.name AS owner FROM ${qn(ctx.db)}.sys.schemas s JOIN ${qn(ctx.db)}.sys.database_principals p ON p.principal_id = s.principal_id ORDER BY s.name`);
  return [ok(u) ? { kind: 'table', title: 'Usuários', columns: [C('name', 'Nome'), C('type_desc', 'Tipo'), C('create_date', 'Criado em', 'date')], rows: u, empty: 'Sem usuários.' } : empty('Usuários'),
    ok(m) ? { kind: 'table', title: 'Associações de funções e usuários', columns: [C('role_name', 'Fun\u00e7\u00e3o'), C('member_name', 'Membro')], rows: m, empty: 'Nenhuma associação.' } : empty('Associações'),
    ok(sc) ? { kind: 'table', title: 'Esquemas', columns: [C('schema_name', 'Esquema'), C('owner', 'Proprietário')], rows: sc, empty: 'Sem esquemas.' } : empty('Esquemas')];
}
async function schemaChanges(ctx) {
  const r = await tryQ(ctx, `SELECT TOP 200 s.name AS sch, o.name, o.type_desc, o.create_date, o.modify_date FROM ${qn(ctx.db)}.sys.objects o JOIN ${qn(ctx.db)}.sys.schemas s ON s.schema_id = o.schema_id WHERE o.is_ms_shipped = 0 ORDER BY o.modify_date DESC`);
  return [note('O casSQL não mantém o rastreamento padrão: a lista abaixo usa sys.objects (data de criação e de modificação), não um histórico de DDL.', 'info'),
    ok(r) ? { kind: 'table', title: 'Alterações de esquema', columns: [C('obj', 'Objeto'), C('type_desc', 'Tipo'), C('create_date', 'Criado em', 'date'), C('modify_date', 'Modificado em', 'date')], rows: r.map((x) => ({ ...x, obj: `${x.sch}.${x.name}` })), empty: 'Nenhum objeto de usuário.' } : empty('Alterações de esquema')];
}

export const DB_REPORTS = [
  { id: 'disk', title: 'Uso do Disco', description: 'Arquivos, dados, índices e log do banco de dados.', load: diskUse },
  { id: 'disk-top', title: 'Uso do Disco pelas Principais Tabelas', description: 'As 10 maiores tabelas.', load: topTables },
  { id: 'disk-table', title: 'Uso do Disco por Tabela', description: 'Espaço por tabela, com expansão de índices.', load: byTable },
  { id: 'disk-partition', title: 'Uso do Disco por Partição', description: 'Espaço por partição.', load: byPartition },
  { id: 'backup', title: 'Eventos de Backup e Restauração', description: 'Histórico em msdb.', load: backupEvents },
  { id: 'txn-all', title: 'Todas as Transações', description: 'Transações ativas neste banco.', load: allTxns },
  { id: 'txn-blocking', title: 'Todas as Transações de Bloqueio', description: 'Bloqueios e sessões bloqueadas.', load: blockingTxns },
  { id: 'txn-oldest', title: 'Principais Transações por Idade', description: 'As transações mais antigas.', load: oldestTxns },
  { id: 'idx-usage', title: 'Estatísticas de Uso de Índice', description: 'Buscas, verificações e atualizações por índice.', load: indexUsage },
  { id: 'idx-physical', title: 'Estatísticas Físicas do Índice', description: 'Fragmentação de índices.', load: indexPhysical },
  { id: 'obj-exec', title: 'Estatísticas de Execução de Objetos', description: 'Execuções por objeto.', load: objectExec },
  { id: 'users-roles', title: 'Usuários, Funções e Esquemas', description: 'Associações de função e usuário.', load: usersRoles },
  { id: 'schema-changes', title: 'Alterações de Esquema', description: 'Objetos criados e modificados.', load: schemaChanges },
];

export const DB_ALIASES = { 'uso do disco por tabela': 'disk-table', 'uso do disco pela tabela': 'disk-table', 'uso do disco': 'disk', 'uso do disco por particao': 'disk-partition', 'uso do disco pelas principais tabelas': 'disk-top' };
export { norm };
