import assert from 'node:assert/strict';
import * as DM from '../js/details-meta.js';

export function dateAndSizeFormat() {
  assert.equal(DM.fmtDate('2026-12-01 18:21:41.123'), '01/12/2026 18:21:41');
  assert.equal(DM.fmtDate('2026-12-01'), '01/12/2026');
  assert.equal(DM.fmtDate(null), '');
  assert.equal(DM.fmtKb(512), '512 KB');
  assert.equal(DM.fmtKb(10240), '10,00 MB');
  assert.equal(DM.fmtKb(null), '');
}

export function searchPatterns() {
  assert.equal(DM.searchPattern('cli'), '%cli%');
  assert.equal(DM.searchPattern('cli%'), 'cli%');
  assert.equal(DM.searchPattern('%a_b%'), '%a\\_b%');
  assert.equal(DM.searchPattern('  '), null);
  assert.equal(DM.searchPattern("o'x"), "%o'x%");
  const sql = DM.searchObjectsSql("d]b'", '%x%', 50);
  assert.ok(sql.includes("[d]]b'].sys.objects"));
  assert.ok(sql.includes("N'd]b''' AS db"));
  assert.ok(sql.includes("o.name LIKE N'%x%' ESCAPE N'\\'"));
  assert.ok(sql.startsWith('SELECT TOP (50)'));
  assert.ok(DM.searchObjectsSql('d', 'x', 99999).includes('TOP (5000)'));
}

export function columnsPerFolder() {
  assert.deepEqual(DM.columnsFor('tables').map((c) => c.title), ['Nome', 'Esquema', 'Data de Criação', 'Policy Health State', 'Linhas', 'Espaço Usado']);
  assert.deepEqual(DM.columnsFor('databases').map((c) => c.title).slice(0, 5), ['Nome', 'Policy Health State', 'Modelo de Recuperação', 'Tamanho', 'Espaço Disponível']);
  assert.deepEqual(DM.columnsFor('views', 'view').map((c) => c.title), ['Nome', 'Esquema', 'Data de Criação', 'Policy Health State']);
  assert.deepEqual(DM.columnsFor('columns').map((c) => c.title), ['Nome']);
}

export function databaseListShowsFolderNamesAndPlainDbNames() {
  const c = DM.columnsFor('databases')[0];
  assert.equal(c.get({ kind: 'folder', label: 'Bancos de Dados do Sistema' }), 'Bancos de Dados do Sistema');
  assert.equal(c.get({ kind: 'database', name: 'Vendas', label: 'Vendas (Offline)' }), 'Vendas');
}

export function sortKeepsFoldersFirstAndSortsNumbers() {
  const mk = (kind, label, rows) => ({ d: { kind, label, rows }, sel: {} });
  const items = [mk('table', 'b', 10), mk('folder', 'Z pasta'), mk('table', 'a', 9), mk('table', 'c', 100)];
  const byName = DM.columnsFor('tables')[0];
  assert.deepEqual(DM.sortRows(items, byName, 1).map((x) => x.d.label), ['Z pasta', 'a', 'b', 'c']);
  assert.deepEqual(DM.sortRows(items, byName, -1).map((x) => x.d.label), ['Z pasta', 'c', 'b', 'a']);
  const byRows = DM.columnsFor('tables')[4];
  assert.deepEqual(DM.sortRows(items, byRows, 1).filter((x) => x.d.kind === 'table').map((x) => x.d.rows), [9, 10, 100]);
}

export function selectionFromDescKeepsParentContext() {
  const ctx = { server: { id: 1 }, db: 'D', kind: 'table', schema: 'dbo', name: 'T' };
  const s = DM.selectionFromDesc(ctx, { kind: 'folder', folder: 'columns', label: 'Colunas', expandable: true });
  assert.equal(s.schema, 'dbo');
  assert.equal(s.parentName, 'T');
  assert.equal(s.db, 'D');
  const db = DM.selectionFromDesc({ server: {}, db: null, kind: 'folder', folder: 'databases' }, { kind: 'database', db: 'X', name: 'X', label: 'X' });
  assert.equal(db.db, 'X');
  assert.equal(DM.ctxFromSelection({ server: {}, db: 'D', kind: 'databases', folder: null }).folder, 'databases');
}
