// Testes do diff do Designer de Tabela (puro).
import assert from 'node:assert/strict';
import { modelFromMeta, newModel, blankColumn, diffTable, validateModel, setPrimaryKey, renameColumnRefs, dropColumnRefs, changeScript, executableBatch, clone, normExpr } from '../js/designer-diff.js';

const meta = () => ({
  schema: 'dbo', name: 'Cli', dbCollation: 'SQL_Latin1_General_CP1_CI_AS',
  columns: [
    { name: 'Id', type: 'int', nullable: false, identity: { seed: 1, inc: 1 }, computed: null, collation: null, default: null },
    { name: 'Nome', type: 'nvarchar(100)', nullable: false, identity: null, computed: null, collation: 'SQL_Latin1_General_CP1_CI_AS', default: null },
    { name: 'Obs', type: 'nvarchar(50)', nullable: true, identity: null, computed: null, collation: null, default: { name: 'DF_Cli_Obs', definition: "(N'x')" } },
  ],
  indexes: [
    { name: 'PK_Cli', clustered: true, unique: true, isPk: true, isUq: false, disabled: false, filter: null, fillFactor: 0, keys: [{ name: 'Id', desc: false }], includes: [] },
    { name: 'IX_Cli_Nome', clustered: false, unique: false, isPk: false, isUq: false, disabled: false, filter: null, fillFactor: 0, keys: [{ name: 'Nome', desc: false }], includes: [] },
  ],
  foreignKeys: [], checks: [{ name: 'CK_Cli', definition: '([Id]>(0))', disabled: false, notTrusted: false }], triggers: [], stats: [],
  props: [{ column: null, name: 'MS_Description', value: 'Clientes' }], perms: [],
});
const load = () => modelFromMeta(meta());
const edit = (fn) => { const o = load(); const c = clone(o); fn(c); return diffTable(o, c); };

export function semMudancaNaoGeraNada() {
  const r = edit(() => {});
  assert.deepEqual(r.statements, []);
  assert.equal(r.rebuild, false);
  assert.match(changeScript([]), /Nenhuma alteração/);
}

export function adicionaColunaNoFim() {
  const r = edit((m) => m.columns.push(blankColumn({ name: 'Idade', type: 'int', nullable: true })));
  assert.deepEqual(r.statements, ['ALTER TABLE [dbo].[Cli] ADD [Idade] [int] NULL']);
}

export function adicionaColunaComDefault() {
  const r = edit((m) => m.columns.push(blankColumn({ name: 'Ativo', type: 'bit', nullable: false, default: { name: 'DF_Cli_Ativo', definition: '1' } })));
  assert.deepEqual(r.statements, ['ALTER TABLE [dbo].[Cli] ADD [Ativo] [bit] NOT NULL', 'ALTER TABLE [dbo].[Cli] ADD  CONSTRAINT [DF_Cli_Ativo]  DEFAULT (1) FOR [Ativo]']);
}

export function removeColuna() {
  const r = edit((m) => { const c = m.columns.find((x) => x.name === 'Obs'); m.columns = m.columns.filter((x) => x !== c); });
  assert.deepEqual(r.statements, ['ALTER TABLE [dbo].[Cli] DROP CONSTRAINT [DF_Cli_Obs]', 'ALTER TABLE [dbo].[Cli] DROP COLUMN [Obs]']);
}

export function removeColunaIndexadaRemoveOIndice() {
  const o = load(); const m = clone(o);
  m.columns = m.columns.filter((c) => c.name !== 'Nome');
  const notes = dropColumnRefs(m, 'Nome');
  assert.equal(notes.length, 1);
  const r = diffTable(o, m);
  assert.deepEqual(r.statements, ['DROP INDEX [IX_Cli_Nome] ON [dbo].[Cli]', 'ALTER TABLE [dbo].[Cli] DROP COLUMN [Nome]']);
}

export function renomeiaColuna() {
  const o = load(); const m = clone(o);
  m.columns[1].name = 'NomeCompleto';
  renameColumnRefs(m, 'Nome', 'NomeCompleto');
  const r = diffTable(o, m);
  assert.deepEqual(r.statements, ["EXECUTE sp_rename N'dbo.Cli.Nome', N'NomeCompleto', N'COLUMN'"]);
}

export function alteraTipoENulidade() {
  const r = edit((m) => { m.columns[2].type = 'nvarchar(200)'; m.columns[2].nullable = false; });
  assert.deepEqual(r.statements, [
    'ALTER TABLE [dbo].[Cli] DROP CONSTRAINT [DF_Cli_Obs]',
    'ALTER TABLE [dbo].[Cli] ALTER COLUMN [Obs] [nvarchar](200) NOT NULL',
    'ALTER TABLE [dbo].[Cli] ADD  CONSTRAINT [DF_Cli_Obs]  DEFAULT (N\'x\') FOR [Obs]',
  ]);
}

export function alteraDefaultECheck() {
  const r = edit((m) => { m.columns[2].default.definition = "(N'y')"; m.checks[0].definition = '([Id]>(1))'; });
  assert.ok(r.statements[0].includes('DROP CONSTRAINT [CK_Cli]'));
  assert.ok(r.statements.some((s) => s.includes("DEFAULT (N'y') FOR [Obs]")));
  assert.ok(r.statements.some((s) => s.includes('CHECK  ([Id]>(1))')));
}

export function recriaIndiceDaColunaAlterada() {
  const r = edit((m) => { m.columns[1].type = 'nvarchar(50)'; });
  assert.equal(r.statements.length, 3);
  assert.match(r.statements[0], /^DROP INDEX \[IX_Cli_Nome\]/);
  assert.match(r.statements[1], /ALTER COLUMN \[Nome\]/);
  assert.match(r.statements[2], /INDEX \[IX_Cli_Nome\]/);
}

export function indiceDesabilitadoRecriadoContinuaDesabilitado() {
  const o = modelFromMeta(meta());
  o.indexes.find((i) => i.name === 'IX_Cli_Nome').disabled = true;
  const c = structuredClone(o);
  c.columns[1].type = 'nvarchar(50)';
  assert.match(diffTable(o, c).statements.at(-1), /^ALTER INDEX \[IX_Cli_Nome\] ON .* DISABLE$/);
}

export function mudaChavePrimaria() {
  const o = load(); const m = clone(o);
  setPrimaryKey(m, ['Id', 'Nome']);
  const r = diffTable(o, m);
  assert.equal(r.statements[0], 'ALTER TABLE [dbo].[Cli] DROP CONSTRAINT [PK_Cli]');
  assert.match(r.statements[1], /ADD  CONSTRAINT \[PK_Cli\] PRIMARY KEY CLUSTERED[\s\S]*\[Id\] ASC,\n\t\[Nome\] ASC/);
}

export function descricoes() {
  const r = edit((m) => { m.description = 'Novo'; m.columns[1].description = 'Nome do cliente'; });
  assert.equal(r.statements.length, 2);
  assert.match(r.statements[0], /sp_updateextendedproperty @name=N'MS_Description', @value=N'Novo'.*@level1name=N'Cli'$/);
  assert.match(r.statements[1], /sp_addextendedproperty .*@value=N'Nome do cliente'.*@level2type=N'COLUMN',@level2name=N'Nome'/);
  const r2 = edit((m) => { m.description = ''; });
  assert.match(r2.statements[0], /sp_dropextendedproperty @name=N'MS_Description', @level0type/);
}

export function renomeiaTabela() {
  const r = edit((m) => { m.name = 'Cliente'; });
  assert.deepEqual(r.statements, ["EXECUTE sp_rename N'dbo.Cli', N'Cliente', N'OBJECT'"]);
}

export function reordenarExigeRecriar() {
  const o = load(); const m = clone(o);
  m.columns = [m.columns[1], m.columns[0], m.columns[2]];
  const r = diffTable(o, m);
  assert.equal(r.rebuild, true);
  assert.match(r.reasons.join(' '), /ordem das colunas/);
  const s = r.statements.join('\n');
  assert.match(s, /CREATE TABLE \[dbo\]\.\[Tmp_Cli\]\(\n\t\[Nome\] \[nvarchar\]\(100\) NOT NULL,\n\t\[Id\] \[int\] IDENTITY\(1,1\) NOT NULL,/);
  assert.match(s, /SET IDENTITY_INSERT \[dbo\]\.\[Tmp_Cli\] ON/);
  assert.match(s, /EXEC\('INSERT INTO \[dbo\]\.\[Tmp_Cli\] \(\[Nome\], \[Id\], \[Obs\]\)\n\t\tSELECT \[Nome\], \[Id\], \[Obs\] FROM \[dbo\]\.\[Cli\]'\)/);
  assert.match(s, /DROP TABLE \[dbo\]\.\[Cli\]\nEXECUTE sp_rename N'dbo\.Tmp_Cli', N'Cli', N'OBJECT'|DROP TABLE \[dbo\]\.\[Cli\][\s\S]*sp_rename N'dbo\.Tmp_Cli', N'Cli', N'OBJECT'/);
  assert.match(s, /PRIMARY KEY CLUSTERED/);
  assert.match(s, /CREATE NONCLUSTERED INDEX \[IX_Cli_Nome\]/);
  const script = changeScript(r.statements, r);
  assert.match(script, /^\/\* Para evitar possível perda de dados/);
}

export function mudarIdentidadeExigeRecriar() {
  const r = edit((m) => { m.columns[0].identity = null; });
  assert.equal(r.rebuild, true);
  assert.match(r.reasons.join(' '), /identidade/);
}

export function inserirNoMeioExigeRecriar() {
  const r = edit((m) => m.columns.splice(1, 0, blankColumn({ name: 'Meio', type: 'int' })));
  assert.equal(r.rebuild, true);
}

export function recriarRecriaFksDeOutrasTabelas() {
  const o = modelFromMeta(meta(), [{ name: 'FK_Ped_Cli', parentSchema: 'dbo', parentTable: 'Ped', onDelete: 1, onUpdate: 0, disabled: false, notTrusted: false, columns: [{ name: 'CliId', refName: 'Id' }] }]);
  const m = clone(o);
  m.columns[0].identity = null;
  const s = diffTable(o, m).statements.join('\n');
  assert.match(s, /ALTER TABLE \[dbo\]\.\[Ped\] DROP CONSTRAINT \[FK_Ped_Cli\][\s\S]*DROP TABLE \[dbo\]\.\[Cli\]/);
  assert.match(s, /ALTER TABLE \[dbo\]\.\[Ped\]  WITH CHECK ADD  CONSTRAINT \[FK_Ped_Cli\] FOREIGN KEY\(\[CliId\]\)\nREFERENCES \[dbo\]\.\[Cli\] \(\[Id\]\)\nON DELETE CASCADE/);
}

export function tabelaNovaGeraCreateTable() {
  const m = newModel('dbo', 'Nova', 'SQL_Latin1_General_CP1_CI_AS');
  m.columns.push(blankColumn({ name: 'Id', type: 'int', nullable: false, identity: { seed: 1, inc: 1 } }));
  m.columns.push(blankColumn({ name: 'Nome', type: 'nvarchar(50)', nullable: true, description: 'o nome' }));
  m.columns.push(blankColumn());
  setPrimaryKey(m, ['Id']);
  m.description = 'Tabela nova';
  const r = diffTable(null, m);
  assert.equal(r.isNew, true);
  const s = r.statements.join('\n');
  assert.match(s, /^CREATE TABLE \[dbo\]\.\[Nova\]\(\n\t\[Id\] \[int\] IDENTITY\(1,1\) NOT NULL,\n\t\[Nome\] \[nvarchar\]\(50\) NULL,\n CONSTRAINT \[PK_Nova\] PRIMARY KEY CLUSTERED/);
  assert.match(s, /sp_addextendedproperty @name=N'MS_Description', @value=N'Tabela nova'/);
  assert.match(s, /@level2name=N'Nome'/);
  assert.doesNotMatch(s, /SET ANSI_NULLS/);
}

export function validacao() {
  const m = newModel('dbo', 'T');
  assert.match(validateModel(m).join('|'), /ao menos uma coluna/);
  m.columns.push(blankColumn({ name: 'a', type: 'int' }), blankColumn({ name: 'A', type: 'int' }), blankColumn({ name: 'b', type: 'varchar' }), blankColumn({ name: 'c', type: 'varchar(10)', identity: { seed: 1, inc: 1 }, nullable: false }), blankColumn({ name: 'd', type: 'foo' }));
  const e = validateModel(m).join('|');
  assert.match(e, /duplicado: "A"/);
  assert.match(e, /informe o tamanho\/precisão do tipo varchar/);
  assert.match(e, /identidade só é permitida/);
  assert.match(e, /tipo de dados desconhecido "foo"/);
  assert.deepEqual(validateModel(load()), []);
}

export function normExprIgnoraParentesesECaixa() {
  assert.equal(normExpr("(N'X')"), normExpr("N'x'"));
  assert.equal(normExpr('((  [Id] >   (0) ))'), '[id] > (0)');
}

export function loteExecutavelTemTransacaoETryCatch() {
  const b = executableBatch(['ALTER TABLE [dbo].[T] ADD [x] [int] NULL', 'EXEC sp_x']);
  assert.match(b, /^SET XACT_ABORT ON;\nBEGIN TRY\nBEGIN TRANSACTION;\nALTER TABLE \[dbo\]\.\[T\] ADD \[x\] \[int\] NULL;\nEXEC sp_x;\nCOMMIT TRANSACTION;\nEND TRY\nBEGIN CATCH\nIF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;\nTHROW;\nEND CATCH$/);
}

import { typeParts, changeBaseType, buildType, canIdentity } from '../js/designer-diff.js';
export function partesDeTipo() {
  assert.deepEqual(typeParts('nvarchar(100)'), { base: 'nvarchar', length: '100', precision: null, scale: null });
  assert.deepEqual(typeParts('decimal(18,2)'), { base: 'decimal', length: null, precision: '18', scale: '2' });
  assert.deepEqual(typeParts('datetime2(3)'), { base: 'datetime2', length: null, precision: null, scale: '3' });
  assert.equal(typeParts('int').base, 'int');
  assert.equal(changeBaseType('int', 'varchar'), 'varchar(50)');
  assert.equal(changeBaseType('nvarchar(200)', 'varchar'), 'varchar(200)');
  assert.equal(changeBaseType('varchar(20)', 'int'), 'int');
  assert.equal(changeBaseType('decimal(10,3)', 'numeric'), 'numeric(10,3)');
  assert.equal(buildType({ base: 'nvarchar', length: 'max' }), 'nvarchar(max)');
  assert.equal(buildType({ base: 'decimal', precision: '12', scale: '4' }), 'decimal(12,4)');
  assert.equal(buildType({ base: 'dbo.tp' }), 'dbo.tp');
  assert.equal(canIdentity('bigint'), true);
  assert.equal(canIdentity('varchar(10)'), false);
}

// Ledger: nunca recriar como tabela comum
const ledgerModel = (type = 2) => {
  const x = meta();
  x.ledger = { type };
  x.columns.push({ name: 'ledger_start_transaction_id', type: 'bigint', nullable: false, identity: null, computed: null, collation: null, default: null, generated: 5, hidden: true });
  return modelFromMeta(x);
};
const ledgerEdit = (fn, type) => { const o = ledgerModel(type); const c = clone(o); fn(c); return diffTable(o, c); };
const addIdade = (m) => m.columns.push(blankColumn({ name: 'Idade', type: 'int', nullable: true }));

export function ledgerRecusaRecriacao() {
  assert.throws(() => ledgerEdit((m) => m.columns.reverse()), /Ledger.*ordem das colunas.*T-SQL/);
}

export function ledgerColunaAnulavelSoAlter() {
  assert.deepEqual(ledgerEdit(addIdade).statements, ['ALTER TABLE [dbo].[Cli] ADD [Idade] [int] NULL']);
}

export function ledgerSemMudancaNaoGeraNada() {
  assert.deepEqual(ledgerEdit(() => {}).statements, []);
  assert.deepEqual(ledgerEdit(() => {}, 1).statements, []);
}

export function ledgerHistoricoRecusaMudanca() {
  assert.throws(() => ledgerEdit(addIdade, 1), /Ledger.*histórico/);
}

export function tabelaComumAindaRecria() {
  assert.equal(edit((m) => m.columns.reverse()).rebuild, true);
}