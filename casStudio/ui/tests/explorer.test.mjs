import assert from 'node:assert/strict';
import * as M from '../js/explorer-meta.js';
import * as S from '../js/explorer-sql.js';

export function columnLabels() {
  assert.equal(M.columnLabel({ name: 'Id', type_name: 'int', is_pk: 1, is_nullable: 0 }), 'Id (PK, int, não nulo)');
  assert.equal(M.columnLabel({ name: 'Total', type_name: 'decimal', precision: 10, scale: 2, is_nullable: 1 }), 'Total (decimal(10,2), nulo)');
  assert.equal(M.columnLabel({ name: 'Calc', type_name: 'int', is_computed: 1, is_nullable: 1 }), 'Calc (Computado, int, nulo)');
  assert.equal(M.columnLabel({ name: 'ClienteId', type_name: 'int', is_fk: 1, is_nullable: 0 }), 'ClienteId (FK, int, não nulo)');
  assert.equal(M.columnLabel({ name: 'Nome', type_name: 'nvarchar', max_length: 200, is_nullable: 1 }), 'Nome (nvarchar(100), nulo)');
  assert.equal(M.columnLabel({ name: 'T', type_name: 'varchar', max_length: -1, is_nullable: 1 }), 'T (varchar(max), nulo)');
  assert.equal(M.columnLabel({ name: 'N', type_name: 'TipoNome', is_user_defined: 1, is_nullable: 0 }), 'N (TipoNome, não nulo)');
  assert.equal(M.columnIcon({ is_pk: 1 }), 'key');
  assert.equal(M.columnIcon({ is_fk: 1 }), 'fkey');
  assert.equal(M.columnIcon({}), 'column');
}

export function indexLabels() {
  assert.equal(M.indexLabel({ name: 'PK_C', type_desc: 'CLUSTERED', is_primary_key: 1, is_unique: 1 }), 'PK_C (Clusterizado)');
  assert.equal(M.indexLabel({ name: 'IX_C', type_desc: 'NONCLUSTERED', is_unique: 0 }), 'IX_C (Não Exclusivo, Não Clusterizado)');
  assert.equal(M.indexLabel({ name: 'UQ', type_desc: 'NONCLUSTERED', is_unique: 1, is_unique_constraint: 1 }), 'UQ (Exclusivo, Não Clusterizado)');
  assert.equal(M.indexLabel({ name: 'X', type_desc: 'NONCLUSTERED', is_disabled: 1 }), 'X (Não Exclusivo, Não Clusterizado) (desabilitado)');
}

export function paramAndDatabaseLabels() {
  assert.equal(M.paramLabel({ name: '@id', type_name: 'int', is_output: 0, has_default_value: 0 }), '@id (int, Entrada, Sem padrão)');
  assert.equal(M.paramLabel({ name: '@o', type_name: 'int', is_output: 1, has_default_value: 0 }), '@o (int, Entrada/Saída, Sem padrão)');
  assert.equal(M.databaseLabel({ name: 'A', state_desc: 'ONLINE', is_read_only: 0, user_access_desc: 'MULTI_USER' }), 'A');
  assert.equal(M.databaseLabel({ name: 'A', state_desc: 'OFFLINE' }), 'A (Offline)');
  assert.equal(M.databaseLabel({ name: 'A', state_desc: 'ONLINE', is_read_only: 1, user_access_desc: 'SINGLE_USER' }), 'A (Somente Leitura, Usuário Único)');
  assert.equal(M.databaseLabel({ name: 'A', state_desc: 'RESTORING' }), 'A (Restaurando)');
}

export function filtersBuildWhereWithQuoting() {
  const f = { name: { op: 'contains', value: "o'brien" }, schema: { op: 'equals', value: 'vendas' } };
  const w = M.filterWhere(f, { name: 'o.name', schema: 's.name' });
  assert.equal(w, " AND (o.name LIKE N'%o''brien%' ESCAPE N'\\') AND (s.name = N'vendas')");
  assert.equal(M.filterWhere({ name: { op: 'contains', value: '50%_[x]' } }, { name: 'o.name' }),
    " AND (o.name LIKE N'%50\\%\\_\\[x]%' ESCAPE N'\\')");
  assert.equal(M.filterWhere({ name: { op: 'startswith', value: 'a' } }, { name: 'n' }), " AND (n LIKE N'a%' ESCAPE N'\\')");
  assert.equal(M.filterWhere({ name: { op: 'endswith', value: 'a' } }, { name: 'n' }), " AND (n LIKE N'%a' ESCAPE N'\\')");
  assert.equal(M.filterWhere({ name: { op: 'notcontains', value: 'a' } }, { name: 'n' }), " AND (n NOT LIKE N'%a%' ESCAPE N'\\')");
  assert.equal(M.filterWhere({ name: { op: 'contains', value: '  ' } }, { name: 'n' }), '');
  assert.equal(M.filterWhere(null, { name: 'n' }), '');
  assert.match(M.filterWhere({ created: { op: 'between', value: '2026-01-01', value2: '2026-02-01' } }, { created: 'o.create_date' }),
    /o\.create_date >= CAST\(N'2026-01-01' AS datetime2\) AND o\.create_date < DATEADD\(day, 1, CAST\(N'2026-02-01' AS datetime2\)\)/);
  // data inválida nunca vira SQL
  assert.equal(M.filterWhere({ created: { op: 'eq', value: "x'; DROP" } }, { created: 'c' }), '');
  assert.equal(M.filterActive({ name: { op: 'contains', value: '' } }), false);
  assert.equal(M.filterActive({ name: { op: 'contains', value: 'a' } }), true);
  assert.match(M.filterSummary({ name: { op: 'contains', value: 'abc' } }), /Nome contém "abc"/);
}

export function objectsSql() {
  const s = M.objectsSql('tables', { name: { op: 'contains', value: 'cli' } });
  assert.match(s, /o\.type IN \(N'U'\) AND o\.is_ms_shipped = 0/);
  assert.match(s, /LIKE N'%cli%'/);
  assert.match(s, /ORDER BY s\.name, o\.name$/);
  assert.match(M.objectsSql('procedures-system'), /sys\.all_objects.*is_ms_shipped = 1/s);
  assert.match(M.objectsSql('views-system'), /FROM sys\.system_views/);
  assert.match(M.objectsSql('functions-scalar'), /IN \(N'FN', N'FS'\)/);
  assert.throws(() => M.objectsSql('nada'));
}

export function metadataSqlEscapesNames() {
  const sql = M.sqlColumns('d]bo', "Cli'ente");
  assert.ok(sql.includes(`OBJECT_ID(N'[d]]bo].[Cli''ente]')`), sql);
  assert.ok(M.sqlIndexColumns('dbo', 'T', "I'x").includes("i.name = N'I''x'"));
  assert.ok(M.sqlParams('dbo', 'p').includes("OBJECT_ID(N'[dbo].[p]')"));
  assert.ok(M.sqlTableTriggers('dbo', 'T').includes('t.parent_class = 1'));
}

export function nodeTree() {
  assert.deepEqual(M.serverChildren().map((n) => n.label), ['Bancos de Dados', 'Segurança', 'Objetos de Servidor', 'Replicação', 'Always On Alta Disponibilidade',
    'Gerenciamento', 'Integration Services Catalogs', 'SQL Server Agent']);
  assert.deepEqual(M.databaseChildren().map((n) => n.label).slice(0, 4), ['Diagramas de Banco de Dados', 'Tabelas', 'Exibições', 'Recursos Externos']);
  assert.deepEqual(M.tableChildren().map((n) => n.label), ['Colunas', 'Chaves', 'Restrições', 'Gatilhos', 'Índices', 'Estatísticas']);
  assert.equal(M.functionsChildren().length, 4);
  assert.equal(M.dbSecurityChildren()[0].label, 'Usuários');
}

export function alwaysOnNoPesquisador() {
  const ha = M.serverChildren().find((n) => n.label === 'Always On Alta Disponibilidade');
  assert.equal(ha.folder, 'availability');
  const outside = M.availabilityChildren([], { enabled: 0, allowed: 0 });
  assert.deepEqual(outside.map((n) => n.kind), ['ha-dashboard', 'info']);
  assert.match(outside[1].label, /cluster\.mode/);
  assert.match(M.availabilityChildren([], { enabled: '1', allowed: 0 })[1].label, /VIEW SERVER STATE/);
  assert.deepEqual(M.availabilityChildren([{ name: '10.0.0.1:1433', role_desc: 'PRIMARY', connected_state_desc: 'CONNECTED', is_local: 1 },
    { name: '10.0.0.2:1433', role_desc: 'SECONDARY', connected_state_desc: 'DISCONNECTED', is_local: 0 }], { enabled: '1', allowed: true }).slice(1).map((n) => n.label),
  ['10.0.0.1:1433 (Primária, Nó local)', '10.0.0.2:1433 (Secundária, Desconectada)']);
}

export function dragTexts() {
  assert.equal(M.dragText({ kind: 'table', schema: 'dbo', name: 'T]x' }), '[dbo].[T]]x]');
  assert.equal(M.dragText({ kind: 'column', name: 'Id' }), '[Id]');
  assert.equal(M.dragText({ kind: 'folder' }), null);
  assert.equal(M.columnsDragText(['Id', 'Nome']), '[Id], [Nome]');
}

export function dropSql() {
  assert.equal(S.dropSql({ kind: 'table', schema: 'dbo', name: 'Cli' }), 'DROP TABLE [dbo].[Cli]');
  assert.equal(S.dropSql({ kind: 'procedure', schema: 'dbo', name: 'p' }), 'DROP PROCEDURE [dbo].[p]');
  assert.equal(S.dropSql({ kind: 'column', schema: 'dbo', parentName: 'T', name: 'C' }), 'ALTER TABLE [dbo].[T] DROP COLUMN [C]');
  assert.equal(S.dropSql({ kind: 'index', schema: 'dbo', parentName: 'T', name: 'IX' }), 'DROP INDEX [IX] ON [dbo].[T]');
  assert.equal(S.dropSql({ kind: 'key', schema: 'dbo', parentName: 'T', name: 'PK' }), 'ALTER TABLE [dbo].[T] DROP CONSTRAINT [PK]');
  assert.equal(S.dropSql({ kind: 'trigger', schema: 'dbo', parentName: 'T', name: 'tg' }), 'DROP TRIGGER [dbo].[tg]');
  assert.equal(S.dropSql({ kind: 'trigger', name: 'tg' }), 'DROP TRIGGER [tg] ON DATABASE');
  assert.equal(S.dropSql({ kind: 'job', name: "j'1" }), "EXEC msdb.dbo.sp_delete_job @job_name = N'j''1'");
  assert.equal(S.dropSql({ kind: 'database', name: 'a]b' }), 'DROP DATABASE [a]]b]');
  assert.equal(S.dropSql({ kind: 'folder' }), null);
}

export function renameSql() {
  assert.equal(S.renameSql({ kind: 'table', schema: 'dbo', name: 'A' }, 'B'), "EXEC sp_rename N'[dbo].[A]', N'B'");
  assert.equal(S.renameSql({ kind: 'column', schema: 'dbo', parentName: 'T', name: 'A' }, "B'"), "EXEC sp_rename N'[dbo].[T].[A]', N'B''', N'COLUMN'");
  assert.equal(S.renameSql({ kind: 'index', schema: 'dbo', parentName: 'T', name: 'I' }, 'J'), "EXEC sp_rename N'[dbo].[T].[I]', N'J', N'INDEX'");
  assert.equal(S.renameSql({ kind: 'database', name: 'D' }, 'E'), 'ALTER DATABASE [D] MODIFY NAME = [E]');
  assert.equal(S.renameSql({ kind: 'user', name: 'u' }, 'v'), 'ALTER USER [u] WITH NAME = [v]');
  assert.throws(() => S.renameSql({ kind: 'table', schema: 'dbo', name: 'A' }, '  '), /vazio/);
  assert.throws(() => S.renameSql({ kind: 'folder' }, 'x'), /não pode/);
  assert.equal(S.canRename('sequence'), false);
  assert.equal(S.canRename('synonym'), false);
  assert.equal(S.canRename('type'), false);
  assert.equal(S.canRename('index'), true);
  assert.equal(S.renamedLabel({ kind: 'table', schema: 'dbo' }, 'B'), 'dbo.B');
  assert.equal(S.renamedLabel({ kind: 'column' }, 'B'), 'B');
}

export function indexSql() {
  const sql = S.createIndexSql({ schema: 'dbo', table: 'Cli', name: 'IX_N', clustered: false, unique: true,
    keys: [{ name: 'Nome', desc: true }, { name: 'Email' }], included: ['Total'], filter: 'Total > 0', fillfactor: '80' });
  assert.equal(sql, 'CREATE UNIQUE NONCLUSTERED INDEX [IX_N]\n    ON [dbo].[Cli] ([Nome] DESC, [Email] ASC)\n    INCLUDE ([Total])\n    WHERE Total > 0\n    WITH (FILLFACTOR = 80)');
  assert.equal(S.createIndexSql({ schema: 'dbo', table: 'T', name: 'I', clustered: true, keys: [{ name: 'a' }] }), 'CREATE CLUSTERED INDEX [I]\n    ON [dbo].[T] ([a] ASC)');
  assert.throws(() => S.createIndexSql({ schema: 'dbo', table: 'T', name: '', keys: [{ name: 'a' }] }), /nome/);
  assert.throws(() => S.createIndexSql({ schema: 'dbo', table: 'T', name: 'I', keys: [] }), /coluna/);
  assert.throws(() => S.createIndexSql({ schema: 'dbo', table: 'T', name: 'I', keys: [{ name: 'a' }], fillfactor: '0' }), /preenchimento/);
  assert.equal(S.alterIndexSql('dbo', 'T', 'IX', 'rebuild'), 'ALTER INDEX [IX] ON [dbo].[T] REBUILD');
  assert.equal(S.alterIndexSql('dbo', 'T', null, 'rebuild'), 'ALTER INDEX ALL ON [dbo].[T] REBUILD');
  assert.equal(S.alterIndexSql('dbo', 'T', 'IX', 'disable'), 'ALTER INDEX [IX] ON [dbo].[T] DISABLE');
  assert.equal(S.updateStatsSql('dbo', 'T'), 'UPDATE STATISTICS [dbo].[T]');
  assert.equal(S.updateStatsSql('dbo', 'T', 'PK'), 'UPDATE STATISTICS [dbo].[T] [PK]');
  assert.equal(S.triggerStateSql({ schema: 'dbo', parentName: 'T', name: 'tg' }, false), 'DISABLE TRIGGER [dbo].[tg] ON [dbo].[T]');
  assert.equal(S.triggerStateSql({ name: 'tg' }, true), 'ENABLE TRIGGER [tg] ON DATABASE');
}

export function execProcedure() {
  const sql = S.execProcSql('Db', 'dbo', 'usp', [
    { name: '@id', type: 'int', value: '5' },
    { name: '@nome', type: 'nvarchar(50)', value: "O'Brien" },
    { name: '@opc', type: 'int', hasDefault: true, value: '' },
    { name: '@nulo', type: 'int', isNull: true },
    { name: '@out', type: 'int', isOutput: true, value: '' },
  ]);
  assert.equal(sql, [
    'USE [Db]', 'GO', '', 'DECLARE\t@return_value int,', '\t\t@out int', '',
    'EXEC\t@return_value = [dbo].[usp]', "\t\t@id = 5,", "\t\t@nome = N'O''Brien',", '\t\t@nulo = NULL,', '\t\t@out = @out OUTPUT', '',
    "SELECT\t@out as N'@out'", "SELECT\t'Return Value' = @return_value", '', 'GO'].join('\n'));
  const noParams = S.execProcSql(null, 'dbo', 'p', []);
  assert.ok(noParams.includes('EXEC\t@return_value = [dbo].[p]\n'));
  assert.ok(!noParams.includes('USE'));
}

export function sequenceSql() {
  assert.equal(S.alterSequenceSql('dbo', 'S', { increment: '2', min: '1', max: '', cycle: true, cache: '10' }),
    'ALTER SEQUENCE [dbo].[S]\n    INCREMENT BY 2\n    MINVALUE 1\n    NO MAXVALUE\n    CYCLE\n    CACHE 10');
  assert.match(S.alterSequenceSql('dbo', 'S', { restart: true, start: '5', increment: '1', min: '', max: '99', cycle: false, cache: '' }), /RESTART WITH 5[\s\S]*NO MINVALUE[\s\S]*MAXVALUE 99[\s\S]*NO CYCLE[\s\S]*NO CACHE/);
  assert.throws(() => S.alterSequenceSql('dbo', 'S', { increment: '1; DROP', min: '', max: '', cycle: false, cache: '' }), /inteiro/);
}

export function extendedProperties() {
  assert.equal(S.extPropLevels({ kind: 'database' }), '');
  assert.equal(S.extPropLevels({ kind: 'table', schema: 'dbo', name: "T'" }), "@level0type = N'SCHEMA', @level0name = N'dbo', @level1type = N'TABLE', @level1name = N'T'''");
  assert.match(S.extPropLevels({ kind: 'column', schema: 'dbo', parentName: 'T', name: 'C' }), /@level2type = N'COLUMN', @level2name = N'C'$/);
  assert.equal(S.extPropLevels({ kind: 'login' }), null);
  const diff = S.extPropsDiff({ kind: 'table', schema: 'dbo', name: 'T' },
    [{ name: 'A', value: '1' }, { name: 'B', value: '2' }, { name: 'C', value: '3' }],
    [{ name: 'A', value: '1' }, { name: 'B', value: 'x' }, { name: 'D', value: "d'" }]);
  assert.equal(diff.length, 3);
  assert.match(diff[0], /^EXEC sp_updateextendedproperty @name = N'B'/);
  assert.match(diff[1], /^EXEC sp_addextendedproperty @name = N'D', @value = N'd''', @level0type/);
  assert.match(diff[2], /^EXEC sp_dropextendedproperty @name = N'C', @level0type/);
  assert.equal(S.extPropsDiff({ kind: 'database' }, [], [{ name: 'x', value: 'y' }])[0], "EXEC sp_addextendedproperty @name = N'x', @value = N'y'");
  assert.throws(() => S.extPropsDiff({ kind: 'database' }, [], [{ name: 'x' }, { name: 'x' }]), /duplicada/);
  assert.match(S.extPropsSql({ kind: 'column', schema: 'dbo', parentName: 'T', name: 'C' }), /p\.minor_id = \(SELECT column_id FROM sys\.columns/);
}

export function dependencies() {
  assert.ok(S.mentions('SELECT * FROM dbo.Cliente', 'dbo', 'Cliente'));
  assert.ok(S.mentions('SELECT * FROM [dbo].[Cliente] c', 'dbo', 'Cliente'));
  assert.ok(S.mentions('SELECT * FROM Cliente', 'dbo', 'Cliente'));
  assert.ok(!S.mentions('SELECT * FROM ClienteX', 'dbo', 'Cliente'));
  assert.ok(!S.mentions('SELECT * FROM x.Cliente', 'dbo', 'Cliente'));
  assert.ok(!S.mentions('-- dbo.Cliente\n/* Cliente */ SELECT 1', 'dbo', 'Cliente'));
  assert.ok(!S.mentions('SELECT * FROM Cliente', 'vendas', 'Cliente'));
  assert.ok(S.mentions('SELECT * FROM vendas.Pedido', 'vendas', 'Pedido'));
  const objects = [
    { schema: 'dbo', name: 'Cliente', type: 'U' },
    { schema: 'dbo', name: 'vw', type: 'V', definition: 'CREATE VIEW dbo.vw AS SELECT Id FROM dbo.Cliente' },
    { schema: 'dbo', name: 'usp', type: 'P', definition: 'CREATE PROC usp AS SELECT * FROM vw' },
  ];
  const fks = [{ fk: 'FK_P', parentSchema: 'vendas', parentName: 'Pedido', refSchema: 'dbo', refName: 'Cliente' }];
  const r = S.findDependencies({ schema: 'dbo', name: 'Cliente' }, objects, fks);
  assert.deepEqual(r.dependents.map((d) => d.name), ['vw', 'Pedido']);
  assert.deepEqual(r.dependsOn, []);
  const r2 = S.findDependencies({ schema: 'vendas', name: 'Pedido' }, objects, fks);
  assert.deepEqual(r2.dependsOn.map((d) => d.name), ['Cliente']);
  const r3 = S.findDependencies({ schema: 'dbo', name: 'vw' }, objects, fks);
  assert.deepEqual(r3.dependents.map((d) => d.name), ['usp']);
  assert.deepEqual(r3.dependsOn.map((d) => d.name), ['Cliente']);
}

export function scriptObjMapping() {
  assert.deepEqual(S.scriptObj({ kind: 'table', schema: 'dbo', name: 'T' }), { schema: 'dbo', name: 'T', type: 'TABLE', objectType: 'U', kind: 'table' });
  assert.equal(S.scriptObj({ kind: 'index', schema: 'dbo', name: 'I', parentName: 'T' }).parent.name, 'T');
}
