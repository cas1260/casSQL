// Teste ponta a ponta contra um casSQL real através do backend casstudio (NÃO roda no run.mjs: não termina em .test.mjs).
// Uso: node casStudio/ui/tests/admin-db.e2e.mjs <url-do-casstudio-com-?t=token> [senha-sa] [pasta-de-trabalho]
// Exige: casSQL em 127.0.0.1:14348 (sa) e `casstudio --no-window -S 127.0.0.1,14348 -U sa --port N` rodando na mesma máquina.
import assert from 'node:assert/strict';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import * as S from '../js/admin/db-sql.js';
import * as I from '../js/admin/db-import.js';

const url = new URL(process.argv[2] || '');
const token = url.searchParams.get('t');
const base = url.origin;
const password = process.argv[3] || 'Studio#Teste2026';
const work = process.argv[4] || join(tmpdir(), 'cs_admin-db_e2e');
const post = async (path, body) => {
  const r = await fetch(base + path, { method: 'POST', headers: { 'Content-Type': 'application/json', 'X-Studio-Token': token }, body: JSON.stringify(body) });
  const j = await r.json();
  if (!j.ok) throw new Error(j.error);
  return j;
};
const { conn } = await post('/api/connect', { host: '127.0.0.1', port: 14348, user: 'sa', password, database: 'master' });
const exec = async (sql, db) => {
  const r = await post('/api/exec', { conn, sql, ...(db ? { db } : {}) });
  const err = r.messages.find((m) => m.kind === 'error');
  if (err) throw new Error(`${err.text}\n--- ${sql}`);
  return r;
};
const rows = async (sql, db) => {
  const r = await exec(sql, db);
  const res = r.results[0];
  return res ? res.rows.map((row) => Object.fromEntries(res.columns.map((c, i) => [c.name, row[i]]))) : [];
};
const log = (m) => console.log('  ok -', m);
// Nomes únicos por execução, para uma execução abortada não atrapalhar a seguinte. (Numa execução abortada, um RESTORE com o nome
// de um banco já apagado falhou com o erro 3101; a causa no servidor não foi apurada, e a repetição manual do cenário funcionou.)
const run = Date.now().toString(36);
const T = { db: `e2e_adb_${run}`, copy: `e2e_adb_copy_${run}`, dev: `e2e_adb_dev_${run}` };
// sempre em master: a conexão fica no último banco usado (que pode estar offline)
const dbState = async (n) => (await rows(`SELECT state_desc FROM sys.databases WHERE name = N'${n}'`, 'master'))[0]?.state_desc;

let c2 = null;
async function cleanup() {
  if (c2) { await post('/api/disconnect', { conn: c2 }).catch(() => {}); c2 = null; }
  const tryq = async (sql, db) => { try { await exec(sql, db); } catch { /* já não existe */ } };
  await tryq(`EXEC master.dbo.sp_dropdevice @logicalname = N'${T.dev}'`);
  for (const d of [T.db, T.copy]) {
    await tryq(`ALTER DATABASE [${d}] SET ONLINE`);
    await tryq(`DROP DATABASE [${d}]`);
    await tryq(`EXEC msdb.dbo.sp_delete_database_backuphistory @database_name = N'${d}'`);
  }
}
await cleanup();

try {
  await post('/api/fs/mkdir', { path: join(work, 'bk') });
  const bk = (n) => join(work, 'bk', n);

  // ------------------------------------------------------------------ Novo banco
  const files = [
    { name: T.db, type: 'ROWS', filegroup: 'PRIMARY', sizeMB: 8, growthMode: 'mb', growth: 64, maxMB: null, path: work, fileName: `${T.db}.mdf` },
    { name: `${T.db}_log`, type: 'LOG', filegroup: null, sizeMB: 8, growthMode: 'percent', growth: 10, maxMB: 2097152, path: work, fileName: `${T.db}_log.ldf` },
  ];
  await exec(S.createDatabaseSql({ name: T.db, containment: 'NONE', collation: 'Latin1_General_CI_AS', files }));
  assert.equal(await dbState(T.db), 'ONLINE');
  const cur = (await rows(`SELECT * FROM sys.databases WHERE name = N'${T.db}'`))[0];
  const have = { recovery: cur.recovery_model_desc, compat: Number(cur.compatibility_level), ...S.optionsFromRow(cur) };
  for (const q of S.alterOptionsSql(T.db, have, { ...have, recovery: 'FULL', compat: 150, readOnly: false })) await exec(q);
  const after = (await rows(`SELECT recovery_model_desc, compatibility_level, collation_name FROM sys.databases WHERE name = N'${T.db}'`))[0];
  assert.equal(after.recovery_model_desc, 'FULL'); assert.equal(after.compatibility_level, '150');
  log('CREATE DATABASE (arquivos, crescimento %/MB, ilimitado) + ALTER só do que mudou');

  // ------------------------------------------------------------------ dados + backup completo, diferencial e log
  await exec('CREATE TABLE dbo.t (id int IDENTITY PRIMARY KEY, n nvarchar(40) NOT NULL)', T.db);
  await exec("INSERT dbo.t (n) VALUES (N'um'), (N'dois')", T.db);
  const dsk = (v) => ({ kind: 'disk', value: v });
  const full = S.backupSql({ db: T.db, type: 'full', destinations: [dsk(bk('full.bak'))], init: true, name: 'full', compression: 'on', checksum: true, stats: 10 });
  await exec(full);
  await exec("INSERT dbo.t (n) VALUES (N'tres')", T.db);
  await exec(S.backupSql({ db: T.db, type: 'diff', destinations: [dsk(bk('diff.bak'))], init: true, name: 'diff' }));
  await exec("INSERT dbo.t (n) VALUES (N'quatro')", T.db);
  await exec(S.backupSql({ db: T.db, type: 'log', destinations: [dsk(bk('log.trn'))], init: true, name: 'log' }));
  await exec(S.verifyScript(T.db, [dsk(bk('full.bak'))]));
  const hist = await rows(`SELECT type, position FROM msdb.dbo.backupset WHERE database_name = N'${T.db}' ORDER BY backup_set_id`);
  assert.deepEqual(hist.map((h) => h.type), ['D', 'I', 'L']);
  log('BACKUP completo (COMPRESSION, CHECKSUM), diferencial, log, VERIFYONLY e histórico no msdb');

  // ------------------------------------------------------------------ conteúdo da mídia e cadeia de restauração
  const header = await rows(S.headerOnlySql([dsk(bk('full.bak'))]));
  assert.equal(header[0].DatabaseName, T.db);
  const sets = [];
  for (const [f, prefix] of [['full.bak', 'a'], ['diff.bak', 'b'], ['log.trn', 'c']]) {
    for (const r of await rows(S.headerOnlySql([dsk(bk(f))]))) {
      sets.push({ id: `${prefix}${r.Position}`, source: [dsk(bk(f))], position: Number(r.Position), type: S.HEADER_TYPE[Number(r.BackupType)], start: r.BackupStartDate, checkpointLsn: r.CheckpointLSN,
        dbBackupLsn: r.DatabaseBackupLSN, diffBaseLsn: r.DifferentialBaseLSN, firstLsn: r.FirstLSN, copyOnly: Number(r.IsCopyOnly) === 1 });
    }
  }
  const chain = S.pickRestoreChain(sets);
  assert.equal(chain.length, 3);
  const fl = await rows(S.fileListOnlySql([dsk(bk('full.bak'))], 1));
  const moves = fl.map((f) => ({ logical: f.LogicalName, physical: join(work, `${T.copy}${f.Type === 'L' ? '_log.ldf' : '.mdf'}`) }));
  const plan = S.restoreChain(sets.filter((s) => chain.includes(s.id)), { db: T.copy, moves, replace: false, recovery: 'RECOVERY' });
  assert.match(plan[0].sql, /NORECOVERY/); assert.match(plan[2].sql, /^RESTORE LOG/); assert.match(plan[2].sql, /RECOVERY/);
  for (const p of plan) await exec(p.sql);
  assert.equal(await dbState(T.copy), 'ONLINE');
  const copyRows = await rows('SELECT id, n FROM dbo.t ORDER BY id', T.copy);
  assert.deepEqual(copyRows.map((r) => r.n), ['um', 'dois', 'tres', 'quatro']);
  log('RESTORE completo+diferencial+log como outro nome (MOVE, NORECOVERY na cadeia) com os 4 registros');

  // ------------------------------------------------------------------ offline / online / shrink / checkdb
  await exec(S.shrinkDatabaseSql(T.copy, { freePct: 10 }));
  await exec(S.shrinkFileSql(T.copy, { targetMB: 1 }), T.copy);
  const chk = await exec(S.checkDbSql(T.copy));
  assert.ok(chk.results.length, 'DBCC CHECKDB devolve resultado');
  await exec(S.offlineSql(T.copy, true));
  assert.equal(await dbState(T.copy), 'OFFLINE');
  await exec(S.onlineSql(T.copy));
  assert.equal(await dbState(T.copy), 'ONLINE');
  log('OFFLINE/ONLINE, DBCC SHRINKDATABASE/SHRINKFILE e CHECKDB');

  // ------------------------------------------------------------------ dispositivo de backup
  await exec(S.addDeviceSql(T.dev, bk('dev.bak')));
  assert.equal((await rows(`SELECT physical_name FROM sys.backup_devices WHERE name = N'${T.dev}'`)).length, 1);
  await exec(S.backupSql({ db: T.db, type: 'full', destinations: [{ kind: 'device', value: T.dev }], init: true, name: 'em dispositivo' }));
  assert.equal((await rows(S.headerOnlySql([{ kind: 'device', value: T.dev }])))[0].BackupName, 'em dispositivo');
  await exec(S.dropDeviceSql(T.dev));
  assert.equal((await rows(`SELECT 1 AS x FROM sys.backup_devices WHERE name = N'${T.dev}'`)).length, 0);
  log('sp_addumpdevice, BACKUP em dispositivo, RESTORE HEADERONLY do dispositivo, sp_dropdevice');

  // ------------------------------------------------------------------ permissões e propriedades estendidas
  await exec('CREATE USER e2e_u WITHOUT LOGIN', T.db);
  for (const q of S.permissionStatements('e2e_u', {}, { SELECT: 'WITH_GRANT', INSERT: 'GRANT', DELETE: 'DENY' })) await exec(q, T.db);
  const pm = await rows("SELECT permission_name, state_desc FROM sys.database_permissions p JOIN sys.database_principals u ON u.principal_id = p.grantee_principal_id WHERE u.name = N'e2e_u' AND permission_name <> 'CONNECT' ORDER BY 1", T.db);
  assert.deepEqual(pm.map((r) => [r.permission_name, S.permState(r.state_desc)]), [['DELETE', 'DENY'], ['INSERT', 'GRANT'], ['SELECT', 'WITH_GRANT']]);
  for (const q of S.permissionStatements('e2e_u', { SELECT: 'WITH_GRANT', INSERT: 'GRANT', DELETE: 'DENY' }, { SELECT: 'GRANT' })) await exec(q, T.db);
  assert.deepEqual((await rows("SELECT permission_name, state_desc FROM sys.database_permissions p JOIN sys.database_principals u ON u.principal_id = p.grantee_principal_id WHERE u.name = N'e2e_u' AND permission_name <> 'CONNECT'", T.db)).map((r) => [r.permission_name, r.state_desc]), [['SELECT', 'GRANT']]);
  for (const q of S.extPropStatements([], [{ name: 'e2e', value: "valor 'um'" }])) await exec(q, T.db);
  for (const q of S.extPropStatements([{ name: 'e2e', value: "valor 'um'" }], [{ name: 'e2e', value: 'dois' }])) await exec(q, T.db);
  assert.equal((await rows("SELECT CAST(value AS NVARCHAR(50)) AS v FROM sys.extended_properties WHERE class = 0 AND name = N'e2e'", T.db))[0].v, 'dois');
  for (const q of S.extPropStatements([{ name: 'e2e', value: 'dois' }], [])) await exec(q, T.db);
  assert.equal((await rows("SELECT 1 AS x FROM sys.extended_properties WHERE class = 0 AND name = N'e2e'", T.db)).length, 0);
  log('GRANT/WITH GRANT/DENY/REVOKE por diff e propriedades estendidas (add/update/drop)');

  // ------------------------------------------------------------------ importar arquivo simples: 2 mil linhas, aspas, ; e quebra de linha
  const lines = ['id;nome;valor;ativo;criado;obs'];
  for (let i = 1; i <= 2000; i++) {
    const obs = ['"linha1\r\nlinha2"', '"com ; ponto e vírgula"', '"aspas ""duplas"""', '', `simples ${i}`][i % 5];
    lines.push(`${i};Pessoa ${i};${(i * 1.25).toFixed(2).replace('.', ',')};${i % 2};2026-01-${String((i % 28) + 1).padStart(2, '0')} 10:30:00;${obs}`);
  }
  const text = '\uFEFF' + lines.join('\r\n') + '\r\n';
  const delim = I.detectDelimiter(text);
  assert.equal(delim, ';');
  const parsed = I.parseCsv(text, { delimiter: delim });
  assert.equal(parsed.ragged, 0);
  const hdr = I.detectHeader(parsed.rows.slice(0, 60));
  assert.ok(hdr);
  const data = parsed.rows.slice(1);
  assert.equal(data.length, 2000);
  const types = I.inferTypes(data, 6, { delimiter: delim });
  const cols = I.columnNames(parsed.rows, true, 6).map((name, i) => ({ name, type: types[i].type, nullable: types[i].nullable, decimalComma: types[i].decimalComma, pk: i === 0 }));
  cols[0].nullable = false;
  assert.deepEqual(cols.map((c) => c.type), ['int', 'nvarchar(11)', 'decimal(6,2)', 'bit', 'datetime2(0)', 'nvarchar(21)']);
  assert.deepEqual(I.validateColumns(cols), []);
  const conv = I.convertRows(data, cols);
  assert.deepEqual(conv.errors, []);
  c2 = (await post('/api/connect', { like: conn, database: T.db })).conn;
  const run2 = async (sql) => { const r = await post('/api/exec', { conn: c2, sql, db: T.db }); const e = r.messages.find((m) => m.kind === 'error'); if (e) throw new Error(`${e.text}\n--- ${sql.slice(0, 200)}`); return r; };
  await run2('SET XACT_ABORT ON; BEGIN TRANSACTION');
  await run2(I.createTableSql('dbo', 'pessoas', cols));
  for (const st of I.insertStatements('dbo', 'pessoas', cols.map((c) => c.name), conv.values, 500)) await run2(st);
  await run2('COMMIT TRANSACTION');
  const agg = (await rows('SELECT COUNT(*) AS n, MIN(id) AS mi, MAX(id) AS ma, SUM(CAST(ativo AS int)) AS at, SUM(valor) AS sv, COUNT(obs) AS co FROM dbo.pessoas', T.db))[0];
  assert.deepEqual([agg.n, agg.mi, agg.ma, agg.at, agg.co], ['2000', '1', '2000', '1000', '1600']);
  assert.equal(Number(agg.sv), 2501250);
  const odd = (await rows("SELECT REPLACE(REPLACE(obs, CHAR(13), '<CR>'), CHAR(10), '<LF>') AS o FROM dbo.pessoas WHERE id IN (5, 2)", T.db)).map((r) => r.o);
  assert.deepEqual(odd, ['aspas "duplas"', 'linha1<CR><LF>linha2']);
  assert.equal((await rows("SELECT is_primary_key FROM sys.indexes WHERE object_id = OBJECT_ID(N'dbo.pessoas') AND is_primary_key = 1", T.db)).length, 1);
  log('Importar Arquivo Simples: 2000 linhas (delimitador ;, vírgula decimal, aspas, quebra de linha), PK e tipos inferidos');

  await post('/api/disconnect', { conn: c2 }); c2 = null; // a conexão de importação não pode segurar o banco\n\n  // ------------------------------------------------------------------ exportação: CSV de volta tem as mesmas linhas
  const back = I.parseCsv(I.csvText(cols, data.map((r) => r), { delimiter: ';' }), { delimiter: ';' });
  assert.equal(back.rows.length, 2001);
  assert.deepEqual(back.rows[5], parsed.rows[5]);
  log('Exportar CSV: ida e volta idêntica');

  // ------------------------------------------------------------------ excluir
  for (const q of S.deleteDatabaseStatements(T.copy, { history: true, closeConnections: true })) await exec(q);
  assert.equal(await dbState(T.copy), undefined);
  log('Excluir banco (histórico + SINGLE_USER + DROP)');
  console.log('admin-db e2e: tudo ok');
} finally {
  await cleanup();
  await post('/api/disconnect', { conn }).catch(() => {});
}
