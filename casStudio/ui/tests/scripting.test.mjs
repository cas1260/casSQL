// Testes do agente SCRIPTING: geradores puros (sem DOM, sem servidor).
import assert from 'node:assert/strict';
import { withDefaults, joinBatches, normKind, orderByDependency } from '../js/scripting-gen.js';
import * as TB from '../js/scripting-table.js';
import * as OB from '../js/scripting-obj.js';
import { replaceLeadingCreate, parseTypeSpec, normalizeTypeSpec, bracketType, wrapParens, splitQualified, typeFamily, isLobType } from '../js/sql.js';

const NOW = new Date(2026, 11, 1, 18, 21, 41);
const opts = (x = {}) => withDefaults({ now: NOW, ...x });

const cliente = () => ({
  schema: 'dbo', name: 'Cliente', dbCollation: 'SQL_Latin1_General_CP1_CI_AS',
  columns: [
    { name: 'Id', type: 'int', nullable: false, identity: { seed: 1, inc: 1 }, computed: null, collation: null, default: null },
    { name: 'Nome', type: 'nvarchar(100)', nullable: false, identity: null, computed: null, collation: 'Latin1_General_CI_AS', default: null },
    { name: 'Criado', type: 'datetime2(3)', nullable: false, identity: null, computed: null, collation: null, default: { name: 'DF_Cliente_Criado', definition: 'sysdatetime()' } },
    { name: 'Saldo', type: 'decimal(18,2)', nullable: true, identity: null, computed: null, collation: null, default: null },
    { name: 'Total', type: 'decimal(18,2)', nullable: true, identity: null, computed: { definition: '[Saldo]*(2)', persisted: true }, collation: null, default: null },
    { name: 'Obs', type: 'nvarchar(max)', nullable: true, identity: null, computed: null, collation: null, default: null },
  ],
  indexes: [
    { name: 'PK_Cliente', clustered: true, unique: true, isPk: true, isUq: false, disabled: false, filter: null, fillFactor: 0, keys: [{ name: 'Id', desc: false }], includes: [] },
    { name: 'UQ_Cliente_Nome', clustered: false, unique: true, isPk: false, isUq: true, disabled: false, filter: null, fillFactor: 0, keys: [{ name: 'Nome', desc: false }], includes: [] },
    { name: 'IX_Cliente_Saldo', clustered: false, unique: false, isPk: false, isUq: false, disabled: false, filter: '([Saldo]>(0))', fillFactor: 90, keys: [{ name: 'Saldo', desc: true }], includes: ['Nome'] },
  ],
  foreignKeys: [{ name: 'FK_Cliente_Pai', refSchema: 'dbo', refTable: 'Pai', onDelete: 1, onUpdate: 0, disabled: false, notTrusted: false, columns: [{ name: 'Id', refName: 'Id' }] }],
  checks: [{ name: 'CK_Cliente_Saldo', definition: '([Saldo]>=(0))', disabled: false, notTrusted: false }],
  triggers: [{ name: 'trCli', definition: 'CREATE TRIGGER dbo.trCli ON dbo.Cliente AFTER INSERT AS BEGIN SET NOCOUNT ON; END', disabled: true }],
  stats: [], props: [{ column: null, name: 'MS_Description', value: "Cadastro d'clientes" }, { column: 'Nome', name: 'MS_Description', value: 'Nome' }],
  perms: [{ grantee: 'usr1', permission: 'SELECT', state: 'GRANT_WITH_GRANT_OPTION', column: null }],
});

export function createTableCompleto() {
  const o = opts({ collation: true, permissions: true });
  const sql = joinBatches(TB.scriptTableCreate(cliente(), 'scr1', o));
  assert.ok(sql.startsWith('USE [scr1]\nGO\n/****** Object:  Table [dbo].[Cliente]    Script Date: 01/12/2026 18:21:41 ******/\nSET ANSI_NULLS ON\nGO\nSET QUOTED_IDENTIFIER ON\nGO\nCREATE TABLE [dbo].[Cliente](\n'), sql.slice(0, 300));
  assert.match(sql, /\t\[Id\] \[int\] IDENTITY\(1,1\) NOT NULL,/);
  assert.match(sql, /\t\[Nome\] \[nvarchar\]\(100\) COLLATE Latin1_General_CI_AS NOT NULL,/);
  assert.match(sql, /\t\[Saldo\] \[decimal\]\(18, 2\) NULL,/);
  assert.match(sql, /\t\[Total\]  AS \(\[Saldo\]\*\(2\)\) PERSISTED,/);
  assert.match(sql, / CONSTRAINT \[PK_Cliente\] PRIMARY KEY CLUSTERED \n\(\n\t\[Id\] ASC\n\)WITH \(PAD_INDEX = OFF/);
  assert.match(sql, / CONSTRAINT \[UQ_Cliente_Nome\] UNIQUE NONCLUSTERED /);
  assert.match(sql, /\) ON \[PRIMARY\] TEXTIMAGE_ON \[PRIMARY\]\nGO/);
  assert.match(sql, /ALTER TABLE \[dbo\]\.\[Cliente\] ADD  CONSTRAINT \[DF_Cliente_Criado\]  DEFAULT \(sysdatetime\(\)\) FOR \[Criado\]\nGO/);
  assert.match(sql, /ALTER TABLE \[dbo\]\.\[Cliente\]  WITH CHECK ADD  CONSTRAINT \[FK_Cliente_Pai\] FOREIGN KEY\(\[Id\]\)\nREFERENCES \[dbo\]\.\[Pai\] \(\[Id\]\)\nON DELETE CASCADE\nGO\nALTER TABLE \[dbo\]\.\[Cliente\] CHECK CONSTRAINT \[FK_Cliente_Pai\]\nGO/);
  assert.match(sql, /CONSTRAINT \[CK_Cliente_Saldo\] CHECK  \(\[Saldo\]>=\(0\)\)|CONSTRAINT \[CK_Cliente_Saldo\] CHECK  \(\(\[Saldo\]>=\(0\)\)\)/);
  assert.match(sql, /CREATE NONCLUSTERED INDEX \[IX_Cliente_Saldo\] ON \[dbo\]\.\[Cliente\]\n\(\n\t\[Saldo\] DESC\n\)\nINCLUDE\(\[Nome\]\)\nWHERE \(\[Saldo\]>\(0\)\)\nWITH \(.*FILLFACTOR = 90/);
  assert.match(sql, /DISABLE TRIGGER \[trCli\]/);
  assert.match(sql, /EXEC sys\.sp_addextendedproperty @name=N'MS_Description', @value=N'Cadastro d''clientes' , @level0type=N'SCHEMA',@level0name=N'dbo', @level1type=N'TABLE',@level1name=N'Cliente'\nGO/);
  assert.match(sql, /@level2type=N'COLUMN',@level2name=N'Nome'/);
  assert.match(sql, /GRANT SELECT ON \[dbo\]\.\[Cliente\] TO \[usr1\] WITH GRANT OPTION/);
}

export function createTableOpcoesDesligadas() {
  const o = opts({ includeUse: false, headers: false, foreignKeys: false, checkConstraints: false, indexes: false, triggers: false, extendedProps: false, defaults: false });
  const sql = joinBatches(TB.scriptTableCreate(cliente(), 'scr1', o));
  assert.ok(sql.startsWith('SET ANSI_NULLS ON\nGO\nSET QUOTED_IDENTIFIER ON\nGO\nCREATE TABLE'));
  assert.doesNotMatch(sql, /USE \[|Object:|FOREIGN KEY|CHECK |CREATE .*INDEX|TRIGGER|sp_addextendedproperty|DEFAULT /);
  assert.doesNotMatch(sql, /COLLATE|GRANT/);
}

export function createTableCheckExists() {
  const sql = joinBatches(TB.scriptTableCreate(cliente(), 'scr1', opts({ checkExists: true })));
  assert.match(sql, /IF NOT EXISTS \(SELECT \* FROM sys\.objects WHERE object_id = OBJECT_ID\(N'\[dbo\]\.\[Cliente\]'\) AND type in \(N'U'\)\)\nBEGIN\nCREATE TABLE/);
}

export function computadaSemFormulaViraAviso() {
  const t = cliente();
  t.columns[4].computed.definition = null;
  const sql = joinBatches(TB.scriptTableCreate(t, 'scr1', opts()));
  assert.match(sql, /Aviso: o casSQL não expõe a fórmula das colunas computadas \(\[Total\]\)/);
  assert.doesNotMatch(sql, /\[Total\]  AS/);
}

export function dropEDropIfExists() {
  assert.equal(joinBatches(TB.scriptDrop('TABLE', 'dbo', 'Cliente', 'scr1', opts({ headers: false }))), 'USE [scr1]\nGO\nDROP TABLE [dbo].[Cliente]\nGO\n');
  assert.match(joinBatches(TB.scriptDrop('TABLE', 'dbo', 'Cli]ente', 'scr1', opts({ checkExists: true }))), /DROP TABLE IF EXISTS \[dbo\]\.\[Cli\]\]ente\]\nGO/);
}

export function moduloAlterSubstituiSoOCreateReal() {
  const def = '/* CREATE VIEW antigo */\n-- CREATE\r\nCREATE   VIEW [dbo].[v] AS SELECT \'CREATE\' AS x';
  const sql = joinBatches(OB.scriptModule({ schema: 'dbo', name: 'v', kind: 'view', definition: def, ansiNulls: true, quotedId: true }, 'scr1', 'ALTER', opts({ headers: false })));
  assert.match(sql, /\/\* CREATE VIEW antigo \*\/\n-- CREATE\nALTER   VIEW \[dbo\]\.\[v\] AS SELECT 'CREATE' AS x\nGO/);
  assert.match(sql, /^USE \[scr1\]\nGO\nSET ANSI_NULLS ON\nGO\nSET QUOTED_IDENTIFIER ON\nGO\n/);
  const oa = joinBatches(OB.scriptModule({ schema: 'dbo', name: 'p', kind: 'procedure', definition: 'create proc dbo.p as select 1', ansiNulls: true, quotedId: false }, 'x', 'CREATE', opts({ createOrAlter: true, includeUse: false, headers: false })));
  assert.match(oa, /SET QUOTED_IDENTIFIER OFF\nGO\nCREATE OR ALTER proc dbo\.p as select 1\nGO/);
}

export function replaceLeadingCreateCasos() {
  assert.equal(replaceLeadingCreate('CREATE OR ALTER VIEW v AS SELECT 1', 'ALTER').sql, 'ALTER VIEW v AS SELECT 1');
  assert.equal(replaceLeadingCreate('  -- c\n create view v as select 1', 'CREATE OR ALTER').sql, '  -- c\n CREATE OR ALTER view v as select 1');
  assert.equal(replaceLeadingCreate('ALTER VIEW v AS SELECT 1').replaced, false);
}

export function moduloSemTextoAvisa() {
  const sql = joinBatches(OB.scriptModule({ schema: 'dbo', name: 'p', kind: 'procedure', definition: null }, 'x', 'CREATE', opts()));
  assert.match(sql, /não está disponível/);
}

export function dml() {
  const cols = [
    { name: 'Id', type: 'int', identity: true, computed: false },
    { name: 'Nome', type: 'nvarchar(100)', identity: false, computed: false },
    { name: 'Total', type: 'int', identity: false, computed: true },
    { name: 'v', type: 'timestamp', identity: false, computed: false },
    { name: 'Saldo', type: 'decimal(18,2)', identity: false, computed: false },
  ];
  assert.equal(OB.selectSql('scr1', 'dbo', 'T', cols), 'SELECT [Id]\n      ,[Nome]\n      ,[Total]\n      ,[v]\n      ,[Saldo]\n  FROM [scr1].[dbo].[T]');
  assert.equal(OB.selectTopSql('scr1', 'dbo', 'T', cols.slice(0, 2), 1000), '/****** Script do comando SelectTopNRows do SSMS  ******/\nSELECT TOP (1000) [Id]\n      ,[Nome]\n  FROM [scr1].[dbo].[T]');
  assert.equal(OB.insertSql('scr1', 'dbo', 'T', cols), 'INSERT INTO [scr1].[dbo].[T]\n           ([Nome]\n           ,[Saldo])\n     VALUES\n           (<Nome, nvarchar(100),>\n           ,<Saldo, decimal(18,2),>)');
  assert.equal(OB.updateSql('scr1', 'dbo', 'T', cols), 'UPDATE [scr1].[dbo].[T]\n   SET [Nome] = <Nome, nvarchar(100),>\n      ,[Saldo] = <Saldo, decimal(18,2),>\n WHERE <Condições de Pesquisa,,>');
  assert.equal(OB.deleteSql('scr1', 'dbo', 'T'), 'DELETE FROM [scr1].[dbo].[T]\n      WHERE <Condições de Pesquisa,,>');
}

export function executeProc() {
  const sql = OB.executeSql('scr1', 'dbo', 'pGet', [{ name: '@Id', type: 'int', output: false }, { name: '@Out', type: 'int', output: true }]);
  assert.equal(sql, "DECLARE\t@return_value int\n\nEXEC\t@return_value = [dbo].[pGet]\n\t\t@Id = <@Id, int,>,\n\t\t@Out = <@Out, int,> OUTPUT\n\nSELECT\t'Return Value' = @return_value\n");
  assert.equal(OB.executeSql('scr1', 'dbo', 'f', [{ name: '@a', type: 'int' }], true), 'SELECT [dbo].[f](<@a, int,>)');
}

export function sequenciaSinonimoTipo() {
  const o = opts({ headers: false, includeUse: false });
  assert.equal(joinBatches(OB.scriptSequence({ schema: 'dbo', name: 'sq', type: 'int', start: '5', increment: '2', min: '-2147483648', max: '2147483647', cycle: false, cached: false }, 'x', o)),
    'CREATE SEQUENCE [dbo].[sq] \n AS [int]\n START WITH 5\n INCREMENT BY 2\n MINVALUE -2147483648\n MAXVALUE 2147483647\n NO CYCLE\n NO CACHE\nGO\n');
  assert.equal(joinBatches(OB.scriptSynonym({ schema: 'dbo', name: 's', base: 'dbo.Cliente' }, 'x', o)), 'CREATE SYNONYM [dbo].[s] FOR [dbo].[Cliente]\nGO\n');
  assert.equal(joinBatches(OB.scriptType({ schema: 'dbo', name: 'tp', baseSql: '[nvarchar](60)', nullable: false }, 'x', o)), 'CREATE TYPE [dbo].[tp] FROM [nvarchar](60) NOT NULL\nGO\n');
  assert.match(joinBatches(OB.scriptType({ schema: 'dbo', name: 'tt', tableType: true, columns: [{ name: 'a', typeSql: '[int]', nullable: false }] }, 'x', o)), /CREATE TYPE \[dbo\]\.\[tt\] AS TABLE\(\n\t\[a\] \[int\] NOT NULL\n\)/);
}

export function segurancaNuncaExportaSenha() {
  const sql = joinBatches(OB.scriptLogin({ name: 'lg', disabled: true, defaultDb: 'master', defaultLanguage: 'us_english', checkPolicy: false, checkExpiration: false, roles: ['dbcreator'] }, 'x', opts({ headers: false })));
  assert.match(sql, /\/\* Por segurança, a senha foi substituída \*\/\nCREATE LOGIN \[lg\] WITH PASSWORD=<senha, nvarchar,>/);
  assert.match(sql, /ALTER LOGIN \[lg\] DISABLE/);
  assert.match(sql, /ALTER SERVER ROLE \[dbcreator\] ADD MEMBER \[lg\]/);
  assert.doesNotMatch(sql, /^USE /m);
  assert.match(joinBatches(OB.scriptUser({ name: 'u', login: 'lg', defaultSchema: 'dbo', roles: ['db_owner'] }, 'd', opts({ headers: false }))), /CREATE USER \[u\] FOR LOGIN \[lg\] WITH DEFAULT_SCHEMA=\[dbo\]\nGO\nALTER ROLE \[db_owner\] ADD MEMBER \[u\]/);
  assert.match(joinBatches(OB.scriptUser({ name: 'u2', login: null, defaultSchema: null }, 'd', opts({ headers: false }))), /CREATE USER \[u2\] WITHOUT LOGIN/);
}

export function versaoDestino2025() {
  assert.equal(withDefaults().targetVersion, 'SQL Server 2025');
  const sql = joinBatches(OB.scriptDatabase({ name: 'db2', collation: null, compat: 170, recovery: 'FULL', readOnly: false, userAccess: 'MULTI_USER', files: [] }, 'master', opts({ headers: false })));
  assert.match(sql, /ALTER DATABASE \[db2\] SET COMPATIBILITY_LEVEL = 170\nGO/);
}

export function bancoEJob() {
  const sql = joinBatches(OB.scriptDatabase({ name: 'db1', collation: 'SQL_Latin1_General_CP1_CI_AS', compat: 160, recovery: 'FULL', readOnly: false, userAccess: 'MULTI_USER', files: [
    { name: 'db1', physical: "C:\\d'x\\db1.mdf", type: 'ROWS', sizeKb: 1024, maxKb: null, growthKb: 1024, percent: false },
    { name: 'db1_log', physical: 'C:\\d\\db1.ldf', type: 'LOG', sizeKb: 256, maxKb: null, growthKb: 10, growth: 10, percent: true }] }, 'master', opts({ headers: false })));
  assert.match(sql, /CREATE DATABASE \[db1\]\n ON PRIMARY \n\( NAME = N'db1', FILENAME = N'C:\\d''x\\db1\.mdf' , SIZE = 8192KB , MAXSIZE = UNLIMITED, FILEGROWTH = 1024KB \)\n LOG ON \n\( NAME = N'db1_log', FILENAME = N'C:\\d\\db1\.ldf' , SIZE = 8192KB , MAXSIZE = UNLIMITED, FILEGROWTH = 10% \)\n COLLATE SQL_Latin1_General_CP1_CI_AS\nGO/);
  assert.match(sql, /ALTER DATABASE \[db1\] SET COMPATIBILITY_LEVEL = 160\nGO\nALTER DATABASE \[db1\] SET RECOVERY FULL\nGO/);
  const job = joinBatches(OB.scriptJob({ name: "j'1", enabled: 1, description: null, category: '[Uncategorized (Local)]', startStep: 1,
    steps: [{ id: 1, name: 'p', subsystem: 'TSQL', command: 'SELECT 1', database: 'master', onSuccess: 1, onFail: 2, retries: 0, retryInterval: 0 }],
    schedules: [{ name: 'diario', enabled: 1, freqType: 4, freqInterval: 1, subdayType: 1, subdayInterval: 0, startDate: 20261201, endDate: 99991231, startTime: 10000, endTime: 235959 }] }, opts({ headers: false })));
  assert.match(job, /^USE \[msdb\]\nGO\nDECLARE @jobId BINARY\(16\)\nEXEC msdb\.dbo\.sp_add_job @job_name=N'j''1'/);
  assert.match(job, /sp_add_jobstep @job_id=@jobId, @step_name=N'p', @step_id=1, @subsystem=N'TSQL', @command=N'SELECT 1'/);
  assert.match(job, /sp_attach_schedule @job_id=@jobId, @schedule_name=N'diario'/);
  assert.match(job, /sp_add_jobserver @job_id = @jobId, @server_name = N'\(local\)'/);
}

export function ordemPorDependenciaDeFk() {
  const keys = ['dbo.Item', 'dbo.Pedido', 'dbo.Cliente', 'dbo.Solta'];
  const edges = [{ from: 'dbo.Item', to: 'dbo.Pedido' }, { from: 'dbo.Pedido', to: 'dbo.Cliente' }, { from: 'dbo.Cliente', to: 'dbo.Cliente' }];
  assert.deepEqual(orderByDependency(keys, edges), ['dbo.Cliente', 'dbo.Pedido', 'dbo.Item', 'dbo.Solta']);
  // ciclo não trava
  assert.equal(orderByDependency(['a.A', 'a.B'], [{ from: 'a.A', to: 'a.B' }, { from: 'a.B', to: 'a.A' }]).length, 2);
}

export function tiposUtilitarios() {
  assert.equal(bracketType('nvarchar(max)'), '[nvarchar](max)');
  assert.equal(bracketType('decimal(18,2)'), '[decimal](18, 2)');
  assert.equal(bracketType('dbo.tpNome'), '[dbo].[tpNome]');
  assert.equal(normalizeTypeSpec('NVARCHAR(MAX)'), 'nvarchar(max)');
  assert.equal(normalizeTypeSpec('Decimal( 18 , 2 )'), 'decimal(18, 2)');
  assert.deepEqual(parseTypeSpec('varchar(50)'), { name: 'varchar', schema: null, args: ['50'], udt: false });
  assert.equal(parseTypeSpec('tpNome').udt, true);
  assert.equal(typeFamily('bigint'), 'int');
  assert.equal(typeFamily('money'), 'decimal');
  assert.equal(isLobType('varchar(max)'), true);
  assert.equal(isLobType('varchar(10)'), false);
  assert.equal(wrapParens('x > 0'), '(x > 0)');
  assert.equal(wrapParens('(x > 0)'), '(x > 0)');
  assert.equal(wrapParens('(a)+(b)'), '((a)+(b))');
  assert.deepEqual(splitQualified('[dbo].[T x]'), { schema: 'dbo', name: 'T x', db: null });
  assert.deepEqual(splitQualified('bd.dbo.T'), { schema: 'dbo', name: 'T', db: 'bd' });
}

export function normKindAceitaTiposDoSsmsEDoCatalogo() {
  assert.equal(normKind({ type: 'TABLE' }), 'table');
  assert.equal(normKind({ type: 'U' }), 'table');
  assert.equal(normKind({ kind: 'procedure' }), 'procedure');
  assert.equal(normKind({ type: 'FN' }), 'function');
  assert.equal(normKind({ type: 'StoredProcedure' }), 'procedure');
  assert.equal(normKind({ type: 'X', objectType: 'TT' }), 'type');
}

import { dataBatches } from '../js/scripting-data.js';
import { orderObjects, fileNameOf } from '../js/scripting-batch.js';

export function dadosGeramInsertsEmLotes() {
  const cols = [{ name: 'Id', type: 'int', identity: true }, { name: 'Nome', type: 'nvarchar(10)' }, { name: 'Tot', type: 'int', computed: true }, { name: 'B', type: 'bit' }, { name: 'D', type: 'varchar(5)' }];
  const rows = [['1', "O'Neil", '9', '1', 'a'], ['2', null, '9', '0', "b'"], ['3', 'x', '9', '1', null]];
  const b = dataBatches('dbo', 'T', cols, rows, 2);
  assert.deepEqual(b, [
    'SET IDENTITY_INSERT [dbo].[T] ON',
    "INSERT [dbo].[T] ([Id], [Nome], [B], [D]) VALUES (1, N'O''Neil', 1, 'a'),\n(2, NULL, 0, 'b''')",
    "INSERT [dbo].[T] ([Id], [Nome], [B], [D]) VALUES (3, N'x', 1, NULL)",
    'SET IDENTITY_INSERT [dbo].[T] OFF',
  ]);
  assert.deepEqual(dataBatches('dbo', 'T', cols, [], 2), []);
}

export function ordemDoAssistente() {
  const objs = [
    { schema: 'dbo', name: 'v', kind: 'view' }, { schema: 'dbo', name: 'Item', kind: 'table' }, { schema: 'dbo', name: 'Cli', kind: 'table' },
    { schema: null, name: 's1', kind: 'schema' }, { schema: 'dbo', name: 'p', kind: 'procedure' }, { schema: 'dbo', name: 'tp', kind: 'type' },
  ];
  const o = orderObjects(objs, [{ from: 'dbo.Cli', to: 'dbo.Item' }]).map((x) => x.name);
  assert.deepEqual(o, ['s1', 'tp', 'Item', 'Cli', 'v', 'p']);
  assert.equal(fileNameOf({ label: 'Tabela dbo.Cli' }), 'Tabela_dbo.Cli.sql');
}

import * as ED from '../js/editdata-sql.js';
import { hasOriginalSource } from '../js/editdata.js';
import { sqlRoles, sqlAppRoles } from '../js/explorer-meta.js';

export function editdataExigeConsultaOriginalComResultadoUnico() {
  const sql = sqlRoles();
  assert.equal(hasOriginalSource(sql, sql, 1), true);
  assert.equal(hasOriginalSource(sqlAppRoles(), sql, 1), false);
  assert.equal(hasOriginalSource(sql, sql, 2), false);
}

const edCols = [
  { name: 'Id', type: 'int', identity: true }, { name: 'Nome', type: 'nvarchar(50)' }, { name: 'Ativo', type: 'bit' },
  { name: 'Saldo', type: 'decimal(18,2)' }, { name: 'Dt', type: 'datetime2(3)' }, { name: 'Bin', type: 'varbinary(max)' }, { name: 'Rv', type: 'timestamp' },
];

export function editdataWhereComESemPk() {
  const orig = ['7', "O'Neil", '1', null, '2026-12-01 10:00:00.000', '0x0A', '0x00'];
  assert.equal(ED.whereClause(edCols, ['Id'], orig), '[Id] = 7');
  assert.equal(ED.whereClause(edCols, [], orig), "[Id] = 7 AND [Nome] = N'O''Neil' AND [Ativo] = 1 AND [Saldo] IS NULL AND [Dt] = N'2026-12-01 10:00:00.000' AND [Rv] = 0x00");
}

export function editdataUpdate() {
  const orig = ['7', 'a', '1', '10.50', null, null, '0x00'];
  const row = ['7', "b'c", '0', '10.50', null, null, '0x00'];
  assert.equal(ED.updateStatement('dbo', 'T', edCols, ['Id'], orig, row), "UPDATE [dbo].[T] SET [Nome] = N'b''c', [Ativo] = 0 WHERE [Id] = 7");
  assert.equal(ED.updateStatement('dbo', 'T', edCols, [], orig, row), "UPDATE TOP (1) [dbo].[T] SET [Nome] = N'b''c', [Ativo] = 0 WHERE [Id] = 7 AND [Nome] = N'a' AND [Ativo] = 1 AND [Saldo] = 10.50 AND [Dt] IS NULL AND [Rv] = 0x00");
  assert.equal(ED.updateStatement('dbo', 'T', edCols, ['Id'], orig, orig), null);
  // identidade e timestamp nunca entram no SET
  const r2 = ['8', 'a', '1', '10.50', null, null, '0x01'];
  assert.equal(ED.updateStatement('dbo', 'T', edCols, ['Id'], orig, r2), null);
}

export function editdataInsertEDelete() {
  const row = [null, 'Ana', null, '5', null, null, null];
  assert.equal(ED.insertStatement('dbo', 'T', edCols, row, new Set([1, 3])), "INSERT INTO [dbo].[T] ([Nome], [Saldo]) VALUES (N'Ana', 5)");
  assert.equal(ED.insertStatement('dbo', 'T', edCols, row, new Set()), 'INSERT INTO [dbo].[T] DEFAULT VALUES');
  assert.equal(ED.deleteStatement('dbo', 'T', edCols, ['Id'], ['7', 'a', '1', null, null, null, '0x00']), 'DELETE FROM [dbo].[T] WHERE [Id] = 7');
  assert.equal(ED.deleteStatement('dbo', 'T', edCols, [], ['7', 'a', '1', null, null, null, '0x00']).startsWith('DELETE TOP (1) FROM [dbo].[T] WHERE'), true);
  assert.equal(ED.rereadStatement('dbo', 'T', edCols, ['Id'], row), 'SELECT [Id], [Nome], [Ativo], [Saldo], [Dt], [Bin], [Rv] FROM [dbo].[T] WHERE [Id] = SCOPE_IDENTITY()');
  const noId = [{ name: 'a', type: 'int' }, { name: 'b', type: 'nvarchar(5)' }];
  assert.equal(ED.rereadStatement('dbo', 'T', noId, ['a'], ['1', 'x']), 'SELECT [a], [b] FROM [dbo].[T] WHERE [a] = 1');
  assert.equal(ED.rereadStatement('dbo', 'T', noId, [], ['1', 'x']), null);
}

export function editdataParseInput() {
  const c = (type) => ({ name: 'x', type });
  assert.deepEqual(ED.parseInput(' 42 ', c('int')), { value: '42' });
  assert.match(ED.parseInput('4x', c('int')).error, /não é um número inteiro/);
  assert.deepEqual(ED.parseInput('1.5e3', c('float')), { value: '1.5e3' });
  assert.deepEqual(ED.parseInput('TRUE', c('bit')), { value: '1' });
  assert.match(ED.parseInput('talvez', c('bit')).error, /bit/);
  assert.match(ED.parseInput('zz', c('uniqueidentifier')).error, /identificador exclusivo/);
  assert.deepEqual(ED.parseInput('abc', c('nvarchar(5)')), { value: 'abc' });
  assert.deepEqual(ED.parseInput('', c('nvarchar(5)')), { value: '' });
  assert.match(ED.parseInput('12', c('varbinary(5)')).error, /hexadecimal/);
}

export function editdataMensagensDeContagem() {
  assert.equal(ED.rowCountProblem(1, true), null);
  assert.match(ED.rowCountProblem(0, true), /Nenhuma linha foi atualizada/);
  assert.match(ED.rowCountProblem(3, false, 'excluir'), /afetaria 3 linhas/);
  assert.equal(ED.isReadOnlyCol({ type: 'int', identity: true }), true);
  assert.equal(ED.isBigCol({ type: 'nvarchar(max)' }), true);
  assert.equal(ED.isBigCol({ type: 'nvarchar(10)' }), false);
}
