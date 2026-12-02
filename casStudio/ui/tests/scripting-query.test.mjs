// Testes do modelo do Designer de Consultas (SQL ↔ modelo).
import assert from 'node:assert/strict';
import { parseQuery, buildSql, newQuery, newTable, newColumn, toggleOutput, addRelation, removeTable, qi } from '../js/designer-qmodel.js';

const ok = (sql) => { const r = parseQuery(sql); assert.ok(r.model, `esperava modelo para: ${sql} (${r.error})`); return r.model; };
const norm = (s) => s.replace(/\s+/g, ' ').trim();

export function selectSimples() {
  const m = ok('SELECT Id, Nome FROM dbo.Cliente');
  assert.equal(m.tables.length, 1);
  assert.deepEqual(m.columns.map((c) => c.name), ['Id', 'Nome']);
  assert.equal(norm(buildSql(m)), 'SELECT Id, Nome FROM dbo.Cliente');
}

export function topDistinctOrdemCerta() {
  const m = ok("SELECT DISTINCT TOP (5) c.Id AS Codigo, c.Nome FROM dbo.Cliente AS c WHERE c.Saldo > 10 AND c.Nome LIKE N'A%' ORDER BY c.Nome DESC");
  assert.equal(m.distinct, true); assert.equal(m.top, 5);
  assert.equal(m.tables[0].alias, 'c');
  assert.equal(m.columns[0].alias, 'Codigo');
  const saldo = m.columns.find((c) => c.name === 'Saldo');
  assert.equal(saldo.output, false); assert.equal(saldo.filter, '> 10');
  assert.equal(m.columns.find((c) => c.name === 'Nome' && c.output).filter, "LIKE N'A%'");
  assert.equal(m.columns.find((c) => c.name === 'Nome').sort, 'DESC');
  assert.equal(norm(buildSql(m)), "SELECT DISTINCT TOP (5) c.Id AS Codigo, c.Nome FROM dbo.Cliente AS c WHERE (c.Nome LIKE N'A%') AND (c.Saldo > 10) ORDER BY c.Nome DESC");
}

export function joinComTresTabelas() {
  const sql = 'SELECT c.Nome, p.Valor, i.Qtd FROM dbo.Cliente AS c INNER JOIN dbo.Pedido AS p ON c.Id = p.ClienteId LEFT OUTER JOIN dbo.Item AS i ON i.PedidoId = p.Id AND i.Ativo = 1';
  const r = parseQuery(sql);
  assert.match(r.error, /tabela\.coluna = tabela\.coluna/);
  const m = ok('SELECT c.Nome, p.Valor, i.Qtd FROM dbo.Cliente AS c INNER JOIN dbo.Pedido AS p ON c.Id = p.ClienteId LEFT OUTER JOIN dbo.Item AS i ON i.PedidoId = p.Id');
  assert.deepEqual(m.joins.map((j) => j.type), ['INNER', 'LEFT']);
  assert.equal(m.joins[0].conds[0].l.col, 'Id');
  const out = buildSql(m);
  assert.match(out, /FROM            dbo\.Cliente AS c INNER JOIN\n\s+dbo\.Pedido AS p ON c\.Id = p\.ClienteId LEFT OUTER JOIN\n\s+dbo\.Item AS i ON i\.PedidoId = p\.Id/);
  // ida e volta estável
  assert.equal(norm(buildSql(ok(out))), norm(out));
}

export function groupByComAgregados() {
  const m = ok('SELECT c.Nome, SUM(p.Valor) AS Total FROM dbo.Cliente AS c INNER JOIN dbo.Pedido AS p ON c.Id = p.ClienteId GROUP BY c.Nome HAVING SUM(p.Valor) > 100 ORDER BY SUM(p.Valor) DESC');
  assert.equal(m.columns[1].agg, 'SUM');
  assert.equal(m.columns[1].sort, 'DESC');
  assert.equal(m.having, 'SUM(p.Valor) > 100');
  const out = norm(buildSql(m));
  assert.match(out, /GROUP BY c\.Nome HAVING SUM\(p\.Valor\) > 100 ORDER BY SUM\(p\.Valor\) DESC$/);
}

export function filtroEmAgregadoVaiParaHaving() {
  const m = newQuery();
  const t = newTable('dbo', 'Pedido', { alias: null }); m.tables.push(t);
  m.columns.push(newColumn(t.id, 'Valor', { agg: 'SUM', filter: '> 5' }), newColumn(t.id, 'ClienteId'));
  const s = norm(buildSql(m));
  assert.equal(s, 'SELECT SUM(Valor), ClienteId FROM dbo.Pedido GROUP BY ClienteId HAVING (SUM(Valor) > 5)');
}

export function textoQueNaoCabeNoModelo() {
  assert.match(parseQuery('SELECT 1 UNION SELECT 2').error, /UNION/);
  assert.match(parseQuery('SELECT a FROM (SELECT 1 AS a) x').error, /Subconsultas/);
  assert.match(parseQuery('WITH x AS (SELECT 1) SELECT * FROM x').error, /WITH/);
  assert.match(parseQuery('UPDATE t SET a = 1').error, /SELECT/);
  assert.match(parseQuery('SELECT a INTO #t FROM t').error, /INTO/);
  assert.match(parseQuery('SELECT 1; SELECT 2').error, /apenas uma/);
  assert.match(parseQuery('SELECT (a').error, /balanceados/);
}

export function expressoesECondicoesLivres() {
  const m = ok("SELECT Id, UPPER(Nome) AS N, CASE WHEN Id > 1 THEN 1 ELSE 0 END AS F FROM dbo.Cliente WHERE Id > 1 OR Nome = N'x' ORDER BY Id");
  assert.equal(m.columns[1].expr, 'UPPER(Nome)'); assert.equal(m.columns[1].alias, 'N');
  assert.match(m.columns[2].expr, /^CASE WHEN/);
  assert.equal(m.rawWhere.length, 1);
  assert.match(norm(buildSql(m)), /WHERE Id > 1 OR Nome = N'x' ORDER BY Id$/);
}

export function estrelaECountEstrela() {
  const m = ok('SELECT * FROM dbo.Cliente');
  assert.equal(m.columns[0].name, '*');
  assert.equal(norm(buildSql(m)), 'SELECT dbo.Cliente.* FROM dbo.Cliente'.replace('dbo.Cliente.*', '*'));
  const m2 = ok('SELECT COUNT(*) AS N FROM dbo.Cliente');
  assert.equal(m2.columns[0].agg, 'COUNT');
  assert.equal(norm(buildSql(m2)), 'SELECT COUNT(*) AS N FROM dbo.Cliente');
}

export function operacoesDoModelo() {
  const m = newQuery();
  const a = newTable('dbo', 'Cliente', { alias: 'c' }), b = newTable('dbo', 'Pedido', { alias: 'p' });
  m.tables.push(a, b);
  toggleOutput(m, a.id, 'Nome', true); toggleOutput(m, b.id, 'Valor', true);
  addRelation(m, { t: b.id, col: 'ClienteId' }, { t: a.id, col: 'Id' });
  assert.equal(norm(buildSql(m)), 'SELECT c.Nome, p.Valor FROM dbo.Cliente AS c INNER JOIN dbo.Pedido AS p ON c.Id = p.ClienteId');
  m.joins[0].type = 'LEFT';
  assert.match(buildSql(m), /LEFT OUTER JOIN/);
  toggleOutput(m, a.id, 'Nome', false);
  assert.equal(m.columns.length, 1);
  removeTable(m, b.id);
  assert.equal(m.joins.length, 0); assert.equal(m.columns.length, 0);
  assert.equal(norm(buildSql(m)), 'SELECT * FROM dbo.Cliente AS c');
}

export function identificadoresSeguros() {
  assert.equal(qi('Nome'), 'Nome');
  assert.equal(qi('Meu Campo'), '[Meu Campo]');
  assert.equal(qi('Order'), '[Order]');
  assert.equal(qi('a]b'), '[a]]b]');
}
