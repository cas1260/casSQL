// Testes do ADMIN-DB: geração de T-SQL, CSV, inferência de tipos. Módulos puros (sem DOM).
import assert from 'node:assert/strict';
import * as S from '../js/admin/db-sql.js';
import * as I from '../js/admin/db-import.js';

const data = (o = {}) => ({ name: 'Vendas', type: 'ROWS', filegroup: 'PRIMARY', sizeMB: 8, growthMode: 'mb', growth: 64, maxMB: null, path: 'C:\\Dados', fileName: 'Vendas.mdf', ...o });
const log = (o = {}) => data({ name: 'Vendas_log', type: 'LOG', filegroup: null, fileName: 'Vendas_log.ldf', ...o });

export function createDatabaseBasico() {
  const sql = S.createDatabaseSql({ name: 'Vendas', collation: 'Latin1_General_CI_AS', files: [data(), log()] });
  assert.equal(sql, [
    'CREATE DATABASE [Vendas]', ' CONTAINMENT = NONE', ' ON  PRIMARY ',
    "( NAME = N'Vendas', FILENAME = N'C:\\Dados\\Vendas.mdf' , SIZE = 8192KB , MAXSIZE = UNLIMITED, FILEGROWTH = 65536KB )",
    ' LOG ON ', "( NAME = N'Vendas_log', FILENAME = N'C:\\Dados\\Vendas_log.ldf' , SIZE = 8192KB , MAXSIZE = UNLIMITED, FILEGROWTH = 65536KB )",
    ' COLLATE Latin1_General_CI_AS',
  ].join('\n'));
}
export function createDatabaseCrescimentoPercentualEMaximo() {
  const sql = S.createDatabaseSql({ name: 'X', files: [data({ growthMode: 'percent', growth: 10, maxMB: 100 }), log({ growthMode: 'none', maxMB: 2097152 })] });
  assert.match(sql, /MAXSIZE = 102400KB, FILEGROWTH = 10%/);
  assert.match(sql, /MAXSIZE = 2048GB, FILEGROWTH = 0 \)/);
}
export function createDatabaseGruposDeArquivos() {
  const sql = S.createDatabaseSql({ name: 'X', files: [data(), data({ name: 'B', filegroup: 'FG2', fileName: 'b.ndf' }), log()], filegroups: [{ name: 'FG2', default: true }] });
  assert.match(sql, /\),\n FILEGROUP \[FG2\] DEFAULT \n\( NAME = N'B', FILENAME = N'C:\\Dados\\b\.ndf'/);
  assert.ok(sql.indexOf('FILEGROUP') < sql.indexOf('LOG ON'));
}
export function createDatabaseCitaIdentificadores() {
  const sql = S.createDatabaseSql({ name: "a]b'c", files: [data({ name: "n'm", fileName: "x'y.mdf" })] });
  assert.match(sql, /CREATE DATABASE \[a\]\]b'c\]/);
  assert.match(sql, /NAME = N'n''m', FILENAME = N'C:\\Dados\\x''y\.mdf'/);
  assert.throws(() => S.createDatabaseSql({ name: 'x', collation: "a'; DROP", files: [data()] }), /inválido/);
  assert.throws(() => S.createDatabaseSql({ name: '', files: [data()] }), /nome/);
  assert.throws(() => S.createDatabaseSql({ name: 'x', files: [log()] }), /arquivo de dados/);
}
export function joinPathUnixEWindows() {
  assert.equal(S.joinPath('C:\\a\\', 'x.mdf'), 'C:\\a\\x.mdf');
  assert.equal(S.joinPath('C:\\a', 'x.mdf'), 'C:\\a\\x.mdf');
  assert.equal(S.joinPath('/var/data', 'x.mdf'), '/var/data/x.mdf');
  assert.equal(S.joinPath('/var/data/', 'x.mdf'), '/var/data/x.mdf');
}

export function alterSoDoQueMudou() {
  const cur = { recovery: 'FULL', compat: 160, autoShrink: 'OFF', readOnly: false, userAccess: 'MULTI_USER', pageVerify: 'CHECKSUM' };
  assert.deepEqual(S.alterOptionsSql('db', cur, { ...cur }), []);
  assert.deepEqual(S.alterOptionsSql('db', cur, { ...cur, recovery: 'SIMPLE', compat: 150, autoShrink: 'ON' }), [
    'ALTER DATABASE [db] SET RECOVERY SIMPLE',
    'ALTER DATABASE [db] SET COMPATIBILITY_LEVEL = 150',
    'ALTER DATABASE [db] SET AUTO_SHRINK ON WITH NO_WAIT',
  ]);
  assert.deepEqual(S.alterOptionsSql('db', cur, { ...cur, readOnly: true, userAccess: 'RESTRICTED_USER', pageVerify: 'NONE' }), [
    'ALTER DATABASE [db] SET PAGE_VERIFY NONE WITH NO_WAIT',
    'ALTER DATABASE [db] SET READ_ONLY WITH ROLLBACK IMMEDIATE',
    'ALTER DATABASE [db] SET RESTRICTED_USER WITH ROLLBACK IMMEDIATE',
  ]);
  assert.throws(() => S.alterOptionsSql('db', cur, { ...cur, pageVerify: 'X; DROP' }), /inválido/);
}
export function alterCompat170() {
  const cur = { recovery: 'FULL', compat: 160, autoShrink: 'OFF', readOnly: false, userAccess: 'MULTI_USER', pageVerify: 'CHECKSUM' };
  assert.deepEqual(S.alterOptionsSql('db', cur, { ...cur, compat: 170 }), ['ALTER DATABASE [db] SET COMPATIBILITY_LEVEL = 170']);
}
export function optionsFromRowNormaliza() {
  const o = S.optionsFromRow({ is_auto_shrink_on: '1', is_auto_close_on: '0', page_verify_option_desc: 'CHECKSUM', is_read_only: '0', user_access_desc: 'MULTI_USER',
    snapshot_isolation_state_desc: 'ON', is_parameterization_forced: '0', is_local_cursor_default: '1', target_recovery_time_in_seconds: '60' });
  assert.equal(o.autoShrink, 'ON'); assert.equal(o.autoClose, 'OFF'); assert.equal(o.readOnly, false); assert.equal(o.snapshotIso, 'ON');
  assert.equal(o.parameterization, 'SIMPLE'); assert.equal(o.cursorDefault, 'LOCAL'); assert.equal(o.targetRecovery, 60);
}
export function arquivosAlteracoes() {
  assert.deepEqual(S.modifyFileSql('db', 'f', { sizeMB: 20 }), ["ALTER DATABASE [db] MODIFY FILE ( NAME = N'f', SIZE = 20480KB )"]);
  assert.deepEqual(S.modifyFileSql('db', 'f', { growthMode: 'percent', growth: 5, maxMB: 500 }), [
    "ALTER DATABASE [db] MODIFY FILE ( NAME = N'f', MAXSIZE = 512000KB )", "ALTER DATABASE [db] MODIFY FILE ( NAME = N'f', FILEGROWTH = 5% )"]);
  assert.equal(S.addFileSql('db', data({ name: 'n', filegroup: 'FG2', fileName: 'n.ndf' })),
    "ALTER DATABASE [db] ADD FILE ( NAME = N'n', FILENAME = N'C:\\Dados\\n.ndf' , SIZE = 8192KB , MAXSIZE = UNLIMITED, FILEGROWTH = 65536KB ) TO FILEGROUP [FG2]");
  assert.match(S.addFileSql('db', log()), /^ALTER DATABASE \[db\] ADD LOG FILE \(/);
  assert.equal(S.removeFileSql('db', 'x]'), 'ALTER DATABASE [db] REMOVE FILE [x]]]');
}

const dsk = (v) => ({ kind: 'disk', value: v });
const base = { db: 'Vendas', type: 'full', destinations: [dsk('C:\\b\\v.bak')], init: true, name: 'Vendas-Full', stats: 10 };
export function backupCompleto() {
  assert.equal(S.backupSql({ ...base, compression: 'on', checksum: true }),
    "BACKUP DATABASE [Vendas]\nTO  DISK = N'C:\\b\\v.bak'\nWITH NOFORMAT, INIT, NAME = N'Vendas-Full', SKIP, NOREWIND, NOUNLOAD, COMPRESSION, CHECKSUM, STOP_ON_ERROR, STATS = 10");
}
export function backupDiferencialLogCopyOnly() {
  assert.match(S.backupSql({ ...base, type: 'diff' }), /^BACKUP DATABASE \[Vendas\]\nTO  DISK = N'C:\\b\\v\.bak'\nWITH DIFFERENTIAL, NOFORMAT/);
  const lg = S.backupSql({ ...base, type: 'log', logAction: 'tail', init: false });
  assert.match(lg, /^BACKUP LOG \[Vendas\]/); assert.match(lg, /NOINIT/); assert.match(lg, /NO_TRUNCATE/);
  assert.match(S.backupSql({ ...base, type: 'log', logAction: 'norecovery' }), /NORECOVERY, STATS/);
  assert.match(S.backupSql({ ...base, copyOnly: true }), /WITH COPY_ONLY, NOFORMAT/);
  assert.doesNotMatch(S.backupSql({ ...base, compression: 'default' }), /COMPRESSION/);
  assert.match(S.backupSql({ ...base, compression: 'off' }), /NO_COMPRESSION/);
}
export function backupVariosArquivosEDispositivo() {
  const sql = S.backupSql({ ...base, destinations: [dsk('C:\\a.bak'), { kind: 'device', value: 'meu dev' }, dsk("C:\\o'k.bak")] });
  assert.match(sql, /TO  DISK = N'C:\\a\.bak',\n {2}\[meu dev\],\n {2}DISK = N'C:\\o''k\.bak'\nWITH/);
  assert.throws(() => S.backupSql({ ...base, destinations: [] }), /destino/);
}
export function backupOpcoesDeMidiaEExpiracao() {
  const sql = S.backupSql({ ...base, format: true, mediaName: 'm1', mediaDescription: 'desc', description: 'd', expireDays: 7, checkExpiry: true, continueOnError: true,
    encryption: { algorithm: 'AES_256', cert: 'c1' } });
  assert.match(sql, /WITH FORMAT, INIT, MEDIANAME = N'm1', MEDIADESCRIPTION = N'desc', NAME = N'Vendas-Full', DESCRIPTION = N'd', RETAINDAYS = 7, NOSKIP, NOREWIND, NOUNLOAD, CONTINUE_AFTER_ERROR, ENCRYPTION \(ALGORITHM = AES_256, SERVER CERTIFICATE = \[c1\]\), STATS = 10$/);
  assert.match(S.backupSql({ ...base, expireDate: '2030-01-01' }), /EXPIREDATE = N'2030-01-01'/);
  assert.match(S.backupSql({ ...base, component: 'files', files: ['v', "a'b"] }), /^BACKUP DATABASE \[Vendas\] FILE = N'v', FILE = N'a''b'\n/);
}
export function verificacaoDoBackup() {
  assert.equal(S.verifyOnlySql([dsk('C:\\a.bak')], 2, true), "RESTORE VERIFYONLY FROM DISK = N'C:\\a.bak' WITH FILE = 2, CHECKSUM, NOUNLOAD, NOREWIND");
  assert.match(S.verifyScript('d', [dsk("C:\\a'.bak")]), /FROM DISK = N''C:\\a''''\.bak''/);
  assert.equal(S.headerOnlySql([dsk('x')]), "RESTORE HEADERONLY FROM DISK = N'x'");
  assert.equal(S.fileListOnlySql([{ kind: 'device', value: 'd' }], 3), 'RESTORE FILELISTONLY FROM [d] WITH FILE = 3');
}
export function nomeEArquivoPadraoDeBackup() {
  const d = new Date(2026, 11, 1, 18, 5, 9);
  assert.equal(S.stamp(d), '20261201_180509');
  assert.equal(S.defaultBackupFile('C:\\bk\\', 'Vendas', 'full', d), 'C:\\bk\\Vendas_20261201_180509.bak');
  assert.equal(S.defaultBackupFile('/bk', 'V', 'log', d), '/bk/V_20261201_180509.trn');
  assert.equal(S.defaultBackupName('V', 'diff'), 'V-Differential Database Backup');
}

export function restoreComMoveReplaceNorecovery() {
  const sql = S.restoreSql({ db: 'Novo', source: [dsk('C:\\a.bak')], file: 1, moves: [{ logical: 'Vendas', physical: 'C:\\n.mdf' }, { logical: 'Vendas_log', physical: 'C:\\n.ldf' }], replace: true, recovery: 'NORECOVERY' });
  assert.equal(sql, "RESTORE DATABASE [Novo] FROM DISK = N'C:\\a.bak'\nWITH FILE = 1, MOVE N'Vendas' TO N'C:\\n.mdf', MOVE N'Vendas_log' TO N'C:\\n.ldf', NORECOVERY, REPLACE, NOUNLOAD, STATS = 5");
  assert.match(S.restoreSql({ db: 'N', source: [dsk('a')], recovery: 'STANDBY', standbyFile: 'C:\\s.tuf', restricted: true }), /STANDBY = N'C:\\s\.tuf', RESTRICTED_USER/);
  assert.match(S.restoreSql({ db: 'N', source: [dsk('a')], isLog: true, stopAt: '2026-01-01T10:00:00' }), /^RESTORE LOG \[N\][^]*STOPAT = N'2026-01-01T10:00:00'/);
}
export function cadeiaDeRestauracao() {
  const sets = [
    { id: 1, type: 'D', start: '2026-01-01 01:00', checkpointLsn: '100', position: 1, source: [dsk('f.bak')] },
    { id: 2, type: 'D', start: '2026-01-02 01:00', checkpointLsn: '200', position: 2, source: [dsk('f.bak')] },
    { id: 3, type: 'I', start: '2026-01-02 12:00', dbBackupLsn: '200', position: 1, source: [dsk('d.bak')] },
    { id: 4, type: 'I', start: '2026-01-01 12:00', dbBackupLsn: '100', position: 2, source: [dsk('d.bak')] },
    { id: 5, type: 'L', start: '2026-01-02 13:00', firstLsn: '300', position: 1, source: [dsk('l.trn')] },
    { id: 6, type: 'L', start: '2026-01-02 14:00', firstLsn: '400', position: 2, source: [dsk('l.trn')] },
    { id: 7, type: 'L', start: '2026-01-01 14:00', firstLsn: '150', position: 3, source: [dsk('l.trn')] },
  ];
  assert.deepEqual(S.pickRestoreChain(sets), [2, 3, 5, 6]);
  assert.deepEqual(S.pickRestoreChain([]), []);
  const ch = S.restoreChain(sets.filter((s) => [2, 3, 5].includes(s.id)), { db: 'N', moves: [{ logical: 'a', physical: 'b' }], replace: true, recovery: 'RECOVERY', stopAt: '2026-01-02T13:00:00' });
  assert.equal(ch.length, 3);
  assert.match(ch[0].sql, /^RESTORE DATABASE \[N\] FROM DISK = N'f\.bak'\nWITH FILE = 2, MOVE N'a' TO N'b', NORECOVERY, REPLACE,/);
  assert.match(ch[1].sql, /WITH FILE = 1, NORECOVERY, NOUNLOAD/);
  assert.doesNotMatch(ch[1].sql, /MOVE|REPLACE/);
  assert.match(ch[2].sql, /^RESTORE LOG \[N\] FROM DISK = N'l\.trn'\nWITH FILE = 1, RECOVERY, STOPAT = N'2026-01-02T13:00:00', NOUNLOAD, STATS = 5$/);
  assert.doesNotMatch(ch[0].sql, /STOPAT/);
}

export function conjuntoDeBackupAPartirDoHeaderOnly() {
  const r = { Position: '2', BackupType: '5', BackupName: 'dif', DatabaseName: 'V', ServerName: 'S', BackupStartDate: '2026-12-01 10:00:00', BackupFinishDate: '2026-12-01 10:00:05', BackupSize: '228',
    UserName: 'sa', FirstLSN: '10', LastLSN: '20', CheckpointLSN: '15', DatabaseBackupLSN: '5', DifferentialBaseLSN: '5', IsCopyOnly: '0' };
  const s = S.setFromHeader(r, [dsk('a.bak')]);
  assert.equal(s.type, 'I'); assert.equal(s.position, 2); assert.equal(s.dbName, 'V'); assert.equal(s.size, 228); assert.equal(s.copyOnly, false);
  assert.equal(S.setFromHeader({ ...r, BackupType: '1' }, [dsk('a.bak')]).type, 'D');
  assert.equal(S.setFromHeader({ ...r, BackupType: '2', IsCopyOnly: '1' }, [dsk('a.bak')]).type, 'L');
  assert.equal(S.setFromHeader({ ...r, BackupType: '99' }, [dsk('a.bak')]).type, 'D');
  assert.notEqual(S.setFromHeader(r, [dsk('a.bak')]).id, S.setFromHeader({ ...r, Position: '3' }, [dsk('a.bak')]).id);
}
export function anexarExcluirOfflineDispositivo() {
  assert.deepEqual(S.attachSql({ name: 'A', files: ['C:\\a.mdf', 'C:\\b.ndf'], owner: 'sa' }), [
    "CREATE DATABASE [A] ON (FILENAME = N'C:\\a.mdf'), (FILENAME = N'C:\\b.ndf') FOR ATTACH", 'ALTER AUTHORIZATION ON DATABASE::[A] TO [sa]']);
  assert.throws(() => S.attachSql({ name: 'A', files: [] }), /mdf/);
  assert.deepEqual(S.deleteDatabaseStatements('d', { history: true, closeConnections: true }), [
    "EXEC msdb.dbo.sp_delete_database_backuphistory @database_name = N'd'", 'ALTER DATABASE [d] SET SINGLE_USER WITH ROLLBACK IMMEDIATE', 'DROP DATABASE [d]']);
  assert.deepEqual(S.deleteDatabaseStatements('d', { history: false, closeConnections: false }), ['DROP DATABASE [d]']);
  assert.equal(S.offlineSql('d'), 'ALTER DATABASE [d] SET OFFLINE WITH ROLLBACK IMMEDIATE');
  assert.equal(S.offlineSql('d', false), 'ALTER DATABASE [d] SET OFFLINE');
  assert.equal(S.shrinkDatabaseSql("a'b", { freePct: 10 }), "DBCC SHRINKDATABASE(N'a''b', 10)");
  assert.equal(S.shrinkDatabaseSql('d', { mode: 'truncate' }), "DBCC SHRINKDATABASE(N'd', TRUNCATEONLY)");
  assert.equal(S.shrinkFileSql('f', { targetMB: 5 }), "DBCC SHRINKFILE (N'f', 5)");
  assert.equal(S.shrinkFileSql('f', { mode: 'truncate' }), "DBCC SHRINKFILE (N'f', 0, TRUNCATEONLY)");
  assert.equal(S.shrinkFileSql('f', { mode: 'empty' }), "DBCC SHRINKFILE (N'f', EMPTYFILE)");
  assert.equal(S.addDeviceSql('d', 'C:\\d.bak'), "EXEC master.dbo.sp_addumpdevice @devtype = N'disk', @logicalname = N'd', @physicalname = N'C:\\d.bak'");
  assert.equal(S.dropDeviceSql("o'k"), "EXEC master.dbo.sp_dropdevice @logicalname = N'o''k'");
}
export function permissoesEPropriedadesEstendidas() {
  assert.deepEqual(S.permissionStatements('u', { SELECT: 'GRANT' }, { SELECT: 'WITH_GRANT', INSERT: 'GRANT', DELETE: 'DENY' }),
    ['DENY DELETE TO [u]', 'GRANT INSERT TO [u]', 'GRANT SELECT TO [u] WITH GRANT OPTION']);
  assert.deepEqual(S.permissionStatements('u', { SELECT: 'WITH_GRANT' }, { SELECT: 'GRANT' }), ['REVOKE GRANT OPTION FOR SELECT FROM [u] CASCADE', 'GRANT SELECT TO [u]']);
  assert.deepEqual(S.permissionStatements('u', { SELECT: 'DENY', UPDATE: 'GRANT' }, {}), ['REVOKE SELECT FROM [u]', 'REVOKE UPDATE FROM [u]']);
  assert.equal(S.permState('GRANT_WITH_GRANT_OPTION'), 'WITH_GRANT');
  assert.deepEqual(S.extPropStatements([{ name: 'a', value: '1' }, { name: 'b', value: '2' }], [{ name: 'a', value: '9' }, { name: 'c', value: "x'y" }]), [
    "EXEC sys.sp_updateextendedproperty @name = N'a', @value = N'9'", "EXEC sys.sp_addextendedproperty @name = N'c', @value = N'x''y'", "EXEC sys.sp_dropextendedproperty @name = N'b'"]);
}

// ---- CSV ----
export function csvAspasEDelimitadorDentroDeAspas() {
  const { rows } = I.parseCsv('a,b,c\n1,"x,y",3\n"q""r",2,"l1\nl2"\n');
  assert.deepEqual(rows, [['a', 'b', 'c'], ['1', 'x,y', '3'], ['q"r', '2', 'l1\nl2']]);
}
export function csvQuebraCRLFBomELinhasVazias() {
  const { rows } = I.parseCsv('\uFEFFa;b\r\n1;2\r\n\r\n3;\r\n', { delimiter: ';' });
  assert.deepEqual(rows, [['a', 'b'], ['1', '2'], ['3', '']]);
  assert.deepEqual(I.parseCsv('a,b\n1,2').rows, [['a', 'b'], ['1', '2']]);
  assert.deepEqual(I.parseCsv('x,"",z\n').rows, [['x', '', 'z']]);
  assert.deepEqual(I.parseCsv('').rows, []);
  assert.deepEqual(I.parseCsv('"solo"').rows, [['solo']]);
}
export function csvMaxRowsEIrregulares() {
  assert.equal(I.parseCsv('a\nb\nc\nd', { maxRows: 2 }).rows.length, 2);
  assert.equal(I.parseCsv('a,b\n1\n1,2,3').ragged, 2);
}
export function detectaDelimitadorECabecalho() {
  assert.equal(I.detectDelimiter('a;b;c\n1;2;3\n4;5;6'), ';');
  assert.equal(I.detectDelimiter('a\tb\n1\t2\n3\t4'), '\t');
  assert.equal(I.detectDelimiter('a|b|c\n1|2|3'), '|');
  assert.equal(I.detectDelimiter('nome,valor\n"a,b",1\n"c,d",2'), ',');
  assert.equal(I.detectHeader([['id', 'nome'], ['1', 'a']]), true);
  assert.equal(I.detectHeader([['1', 'a'], ['2', 'b']]), false);
  assert.equal(I.detectHeader([['a', 'a'], ['1', '2']]), false);
  assert.deepEqual(I.columnNames([['id', 'id', ''], ['1', '2', '3']], true), ['id', 'id_2', 'Coluna3']);
  assert.deepEqual(I.columnNames([['1', '2']], false), ['Coluna1', 'Coluna2']);
}
export function inferenciaDeTipos() {
  const t = (vals, o) => I.inferColumn(vals, o).type;
  assert.equal(t(['1', '2', '-3']), 'int');
  assert.equal(t(['1', '3000000000']), 'bigint');
  assert.equal(t(['99999999999999999999']), 'decimal(20,0)');
  assert.equal(t(['1.5', '10.25', '-3']), 'decimal(4,2)');
  assert.equal(t(['0', '1', 'true']), 'bit');
  assert.equal(t(['0', '1', '2']), 'int');
  assert.equal(t(['1e3', '2.5']), 'float');
  assert.equal(t(['2026-01-31', '2026-02-01']), 'date');
  assert.equal(t(['2026-02-30']), 'nvarchar(10)');
  assert.equal(t(['2026-01-31 10:00:00', '2026-01-31']), 'datetime2(0)');
  assert.equal(t(['2026-01-31T10:00:00.1234']), 'datetime2(4)');
  assert.equal(t(['10:30', '23:59:59.5']), 'time(1)');
  assert.equal(t(['09C5B650-06CE-0C47-B752-97D426537F3F']), 'uniqueidentifier');
  assert.equal(t(['abc', 'abcdefg']), 'nvarchar(7)');
  assert.equal(t(['x'.repeat(5000)]), 'nvarchar(max)');
  assert.equal(t(['', '']), 'nvarchar(50)');
  assert.equal(I.inferColumn(['1', ''], {}).nullable, true);
  assert.equal(I.inferColumn(['1', '2'], {}).nullable, false);
  const c = I.inferColumn(['1,5', '2,25'], { delimiter: ';' });
  assert.equal(c.type, 'decimal(3,2)'); assert.equal(c.decimalComma, true);
}
export function zerosAEsquerdaViramTexto() {
  assert.equal(I.inferColumn(['007', '8']).type, 'nvarchar(3)');
  assert.equal(I.inferColumn(['0', '10']).type, 'int');
}
export function tiposEValidacao() {
  assert.equal(I.normalizeType('NVARCHAR( 50 )'), 'nvarchar(50)');
  assert.equal(I.normalizeType('Decimal(18, 2)'), 'decimal(18,2)');
  assert.equal(I.normalizeType('varchar(MAX)'), 'varchar(max)');
  assert.throws(() => I.normalizeType('int; DROP TABLE x'), /inválido/);
  assert.throws(() => I.normalizeType('foo'), /inválido/);
  assert.deepEqual(I.validateColumns([{ name: 'a', type: 'int' }, { name: 'A', type: 'int' }, { name: '', type: 'int' }, { name: 'p', type: 'int', pk: true, nullable: true }]).length, 3);
  assert.deepEqual(I.validateColumns([{ name: 'a', type: 'int', nullable: false, pk: true }]), []);
}
export function criaTabelaEInsert() {
  const cols = [{ name: 'id', type: 'int', nullable: false, pk: true }, { name: 'nome', type: 'nvarchar(20)', nullable: true }, { name: 'v', type: 'decimal(10,2)', nullable: true }];
  assert.equal(I.createTableSql('dbo', 'T', cols), 'CREATE TABLE [dbo].[T](\n\t[id] [int] NOT NULL,\n\t[nome] [nvarchar](20) NULL,\n\t[v] [decimal](10, 2) NULL,\n CONSTRAINT [PK_T] PRIMARY KEY CLUSTERED ([id])\n)');
  const { values, errors } = I.convertRows([['1', "O'Brien", '1.50'], ['2', '', '']], cols);
  assert.deepEqual(errors, []);
  assert.deepEqual(I.insertStatements('dbo', 'T', ['id', 'nome', 'v'], values), ["INSERT INTO [dbo].[T] ([id], [nome], [v]) VALUES\n(1, N'O''Brien', 1.50),\n(2, NULL, NULL)"]);
}
export function insertEmLotes() {
  const lit = Array.from({ length: 1201 }, (_, i) => [String(i)]);
  const st = I.insertStatements('dbo', 'T', ['a'], lit, 500);
  assert.equal(st.length, 3);
  assert.equal(st[2].split('\n').length, 1 + 201);
}
export function conversaoDeValoresEErros() {
  const c = (type, nullable = true, extra = {}) => ({ name: 'x', type, nullable, ...extra });
  assert.deepEqual(I.convertValue('abc', c('nvarchar(5)')), { ok: true, literal: "N'abc'" });
  assert.equal(I.convertValue('abcdef', c('nvarchar(5)')).ok, false);
  assert.equal(I.convertValue('', c('int')).literal, 'NULL');
  assert.equal(I.convertValue('', c('int', false)).ok, false);
  assert.equal(I.convertValue('', c('nvarchar(5)', false)).literal, "N''");
  assert.equal(I.convertValue('300', c('tinyint')).ok, false);
  assert.equal(I.convertValue('255', c('tinyint')).literal, '255');
  assert.equal(I.convertValue('12345.678', c('decimal(6,2)')).ok, false);
  assert.equal(I.convertValue('1234.56', c('decimal(6,2)')).literal, '1234.56');
  assert.equal(I.convertValue('1,5', c('decimal(3,1)', true, { decimalComma: true })).literal, '1.5');
  assert.equal(I.convertValue('TRUE', c('bit')).literal, '1');
  assert.equal(I.convertValue('2', c('bit')).ok, false);
  assert.equal(I.convertValue('2026-02-30', c('date')).ok, false);
  assert.equal(I.convertValue('2026-12-01', c('date')).literal, "N'2026-12-01'");
  assert.equal(I.convertValue('1e400', c('float')).ok, false);
  assert.equal(I.convertValue('0xAB', c('varbinary(10)')).literal, '0xAB');
  const r = I.convertRows([['1'], ['x'], ['y']], [c('int')], { maxErrors: 1 });
  assert.equal(r.errors.length, 1); assert.deepEqual(r.errors[0], { row: 2, col: 'x', message: '"x" não é um inteiro' });
}

// ---- exportação ----
export function csvDeSaida() {
  const cols = [{ name: 'a', type: 'int' }, { name: 'b,c', type: 'nvarchar(10)' }];
  assert.equal(I.csvText(cols, [['1', 'x"y'], ['2', null], ['3', 'l1\nl2'], ['4', '']], { eol: '\n' }), 'a,"b,c"\n1,"x""y"\n2,\n3,"l1\nl2"\n4,\n');
  assert.equal(I.csvText(cols, [['1', 'a;b']], { delimiter: ';', header: false, bom: true, eol: '\n' }), '\uFEFF1;"a;b"\n');
  assert.equal(I.csvField('a b'), 'a b'); assert.equal(I.csvField(' a'), '" a"');
  const back = I.parseCsv(I.csvText(cols, [['1', 'x"y,z'], ['2', 'l1\nl2']])).rows;
  assert.deepEqual(back, [['a', 'b,c'], ['1', 'x"y,z'], ['2', 'l1\nl2']]);
}
export function jsonDeSaida() {
  const cols = [{ name: 'id', type: 'int' }, { name: 'ok', type: 'bit' }, { name: 's', type: 'nvarchar(5)' }, { name: 'd', type: 'decimal(5,2)' }];
  assert.equal(I.jsonRow(cols, ['1', '1', 'a"b', '1.50']), '{"id":1,"ok":true,"s":"a\\"b","d":1.50}');
  assert.equal(I.jsonRow(cols, [null, '0', null, null]), '{"id":null,"ok":false,"s":null,"d":null}');
  assert.deepEqual(JSON.parse(I.jsonText(cols, [['1', '1', 'x', '2.5'], ['2', '0', 'y', '3']])), [{ id: 1, ok: true, s: 'x', d: 2.5 }, { id: 2, ok: false, s: 'y', d: 3 }]);
  assert.equal(I.jsonText(cols, []), '[]\n');
  assert.equal(I.exportFileName('dbo', 'a/b', 'csv'), 'dbo.a_b.csv');
}
