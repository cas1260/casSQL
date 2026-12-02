// Testes do modelo de diagramas (layout, geometria, serialização, SQL).
import assert from 'node:assert/strict';
import * as D from '../js/diagram-model.js';

export function layoutPorCamadasDeFk() {
  const keys = ['dbo.Item', 'dbo.Pedido', 'dbo.Cliente', 'dbo.Solta'];
  const edges = [{ from: 'dbo.Item', to: 'dbo.Pedido' }, { from: 'dbo.Pedido', to: 'dbo.Cliente' }];
  const pos = D.autoLayout(keys, edges, { 'dbo.Cliente': 100, 'dbo.Solta': 80 }, { width: 200, gapX: 100, gapY: 20, margin: 10 });
  assert.equal(pos.get('dbo.Cliente').x, 10);
  assert.equal(pos.get('dbo.Solta').x, 10);
  assert.equal(pos.get('dbo.Pedido').x, 310);
  assert.equal(pos.get('dbo.Item').x, 610);
  // mesma camada empilha sem sobrepor
  assert.equal(pos.get('dbo.Cliente').y, 10);
  assert.equal(pos.get('dbo.Solta').y, 10 + 100 + 20);
}

export function layoutToleraCiclos() {
  const pos = D.autoLayout(['a.A', 'a.B'], [{ from: 'a.A', to: 'a.B' }, { from: 'a.B', to: 'a.A' }]);
  assert.equal(pos.size, 2);
  assert.equal(D.autoLayout(['a.A'], [{ from: 'a.A', to: 'a.A' }]).get('a.A').x, 30);
}

export function serializacaoIdaEVolta() {
  const d = { version: 1, zoom: 0.75, view: 'keys', tables: [{ schema: 'dbo', name: 'Cli', x: 10.4, y: 20.6, view: null }, { schema: 'vendas', name: "O'Neil", x: 5, y: 6, view: 'name' }] };
  const back = D.deserialize(D.serialize(d));
  assert.equal(back.zoom, 0.75); assert.equal(back.view, 'keys');
  assert.deepEqual(back.tables.map((t) => [t.schema, t.name, t.x, t.y, t.view]), [['dbo', 'Cli', 10, 21, null], ['vendas', "O'Neil", 5, 6, 'name']]);
  assert.throws(() => D.deserialize('{'), /corrompido/);
  assert.throws(() => D.deserialize('{"a":1}'), /formato/);
  assert.equal(D.deserialize('{"tables":[{"name":"T"},{}],"view":"x","zoom":-1}').view, 'standard');
}

export function colunasVisiveisPorModo() {
  const cols = [{ name: 'Id', pk: true }, { name: 'Pai', fk: true }, { name: 'Nome' }];
  assert.deepEqual(D.visibleColumns(cols, 'standard').map((c) => c.name), ['Id', 'Pai', 'Nome']);
  assert.deepEqual(D.visibleColumns(cols, 'keys').map((c) => c.name), ['Id', 'Pai']);
  assert.deepEqual(D.visibleColumns(cols, 'name'), []);
  assert.equal(D.columnLabel({ name: 'Nome', type: 'nvarchar(50)', nullable: true }, 'standard'), 'Nome  nvarchar(50), nulo');
  assert.equal(D.columnLabel({ name: 'Nome', type: 'int' }, 'columns'), 'Nome');
  assert.equal(D.boxHeight(cols, 'name'), D.HEAD_H);
}

export function caminhoDeRelacao() {
  const child = { x: 0, y: 0 }, parent = { x: 400, y: 100 };
  const r = D.relationPath(child, parent, 40, 150);
  assert.equal(r.d, `M200,40 H300 V150 H400`);
  assert.deepEqual([r.a.dir, r.b.dir], [1, -1]);
  const r2 = D.relationPath({ x: 400, y: 0 }, { x: 0, y: 0 }, 10, 20);
  assert.deepEqual([r2.a.dir, r2.b.dir], [-1, 1]);
  assert.match(D.relationPath({ x: 0, y: 0 }, { x: 50, y: 0 }, 10, 20).d, /^M200,10 H278 V20 H250$/);
  assert.match(D.endMarks(r).fk, /^M200,40/);
}

export function sqlDoDiagrama() {
  assert.match(D.createSupportSql(), /CREATE TABLE \[dbo\]\.\[cas_diagrams\]\(\n\t\[name\] \[nvarchar\]\(128\) NOT NULL,/);
  assert.match(D.saveSql("D'1", '{"a":"b\'c"}'), /WHERE \[name\] = N'D''1'\)\n {2}UPDATE .* SET \[definition\] = N'\{"a":"b''c"\}'/);
  assert.equal(D.deleteSql("x'y"), "DELETE FROM [dbo].[cas_diagrams] WHERE [name] = N'x''y'");
  assert.equal(D.renameSql('a', 'b'), "UPDATE [dbo].[cas_diagrams] SET [name] = N'b', [modified] = SYSDATETIME() WHERE [name] = N'a'");
}

export function sqlDeFk() {
  const sql = D.addForeignKeySql({ name: 'FK_P_C', child: { schema: 'dbo', name: 'Pedido' }, parent: { schema: 'dbo', name: 'Cliente' }, columns: [{ child: 'ClienteId', parent: 'Id' }], onDelete: 1, onUpdate: 0 });
  assert.equal(sql, 'ALTER TABLE [dbo].[Pedido] WITH CHECK ADD CONSTRAINT [FK_P_C] FOREIGN KEY ([ClienteId]) REFERENCES [dbo].[Cliente] ([Id]) ON DELETE CASCADE');
  assert.equal(D.defaultFkName('Pedido', 'Cliente', ['FK_Pedido_Cliente']), 'FK_Pedido_Cliente_2');
}

export function passosDeZoom() {
  assert.equal(D.nextZoom(1, 1), 1.25);
  assert.equal(D.nextZoom(1, -1), 0.85);
  assert.equal(D.nextZoom(0.25, -1), 0.25);
  assert.equal(D.nextZoom(2, 1), 2);
}
