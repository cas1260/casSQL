// Testes das partes puras do agente PLAN: layout do plano, formatação do tooltip, parâmetros de modelo,
// soluções/projetos. Só importam toolslib.js e templatedata.js (sem DOM).
import assert from 'node:assert/strict';
import {
  fmtNum, fmtCost, fmtRows, fmtPct, fmtBytes, arrowWidth, shortObject, nodeTitle, layoutPlan, edgePath, opIconKey, opDescription,
  tooltipRows, nodeProperties, planCosts,
  matchParam, parseTemplateParams, uniqueTemplateParams, applyTemplateParams, filterTemplates, groupByCategory,
  sepOf, baseName, dirName, joinPath, relPath, absPath, safeFileName, uniqueName,
  parseSolution, parseProject, stringifySolution, stringifyProject, newSolution, newProject, sameConnection,
} from '../js/toolslib.js';
import { TEMPLATES, CATEGORIES } from '../js/templatedata.js';

// ---- formatação -------------------------------------------------------------------------------
export function formatacaoDeNumeros() {
  assert.equal(fmtNum(5), '5');
  assert.equal(fmtNum(0.0032831), '0.003283');
  assert.equal(fmtCost(0.0032831), '0.0032831');
  assert.equal(fmtCost(0.003125), '0.003125');
  assert.equal(fmtNum(1.5), '1.5');
  assert.equal(fmtNum(null), '');
  assert.equal(fmtRows(1), '1');
  assert.equal(fmtRows(3.5), '3.5');
  assert.equal(fmtRows(10000.4), '10000');
  assert.equal(fmtPct(37.4), '37 %');
  assert.equal(fmtPct(0), '0 %');
  assert.equal(fmtBytes(512), '512 B');
  assert.equal(fmtBytes(2048), '2.0 KB');
  assert.equal(fmtBytes(5 * 1048576), '5.0 MB');
}

export function larguraDaSeta() {
  assert.equal(arrowWidth(1), 1);
  assert.ok(arrowWidth(100) > arrowWidth(10));
  assert.ok(arrowWidth(1e12) <= 12);
  assert.equal(arrowWidth(0), 1);
  assert.equal(arrowWidth(undefined), 1);
}

export function nomesDeObjetoEOperador() {
  assert.equal(shortObject('[db].[dbo].[Clientes].[PK_C]'), '[Clientes].[PK_C]');
  assert.equal(shortObject('[db].[dbo].[Clientes]'), '[Clientes]');
  assert.equal(shortObject('fn_x'), 'fn_x');
  assert.deepEqual(nodeTitle({ op: 'Nested Loops', logical_op: 'Inner Join' }), ['Nested Loops', '(Inner Join)']);
  assert.deepEqual(nodeTitle({ op: 'Clustered Index Seek', logical_op: 'Clustered Index Seek' }), ['Clustered Index Seek']);
  assert.deepEqual(nodeTitle({ op: 'Compute Scalar', logical_op: 'Compute Scalar' }), ['Compute Scalar']);
}

export function iconesPorOperador() {
  assert.equal(opIconKey('Clustered Index Scan'), 'scan');
  assert.equal(opIconKey('Table Scan'), 'scan');
  assert.equal(opIconKey('Constant Scan'), 'constant');
  assert.equal(opIconKey('Index Seek'), 'seek');
  assert.equal(opIconKey('Key Lookup'), 'lookup');
  assert.equal(opIconKey('Nested Loops'), 'nl');
  assert.equal(opIconKey('Hash Match'), 'hash');
  assert.equal(opIconKey('Merge Join'), 'merge');
  assert.equal(opIconKey('Clustered Index Insert'), 'dml');
  assert.equal(opIconKey('SELECT'), 'select');
  assert.equal(opIconKey('CREATE TABLE'), 'stmt');
  assert.ok(opDescription('Sort').length > 5);
  assert.ok(opDescription('Clustered Index Update').includes('Atualiza'));
}

// ---- layout -----------------------------------------------------------------------------------
const no = (id, children = []) => ({ id, op: 'X' + id, children });

export function layoutDeArvoreSimples() {
  const root = no(0, [no(1, [no(2), no(3)]), no(4)]);
  const l = layoutPlan(root);
  const by = Object.fromEntries(l.nodes.map((e) => [e.node.id, e]));
  assert.equal(l.nodes.length, 5);
  assert.equal(by[0].depth, 0);
  assert.equal(by[1].depth, 1);
  assert.equal(by[2].depth, 2);
  // folhas em linhas distintas, em ordem
  assert.deepEqual([by[2].row, by[3].row, by[4].row], [0, 1, 2]);
  // o pai fica na linha do primeiro filho
  assert.equal(by[1].row, by[2].row);
  assert.equal(by[0].row, by[1].row);
  // raiz à esquerda, filhos mais à direita
  assert.ok(by[0].x < by[1].x && by[1].x < by[2].x);
  assert.equal(by[2].x, by[3].x);
  assert.ok(by[3].y > by[2].y);
  // arestas ligam pai → filho
  assert.equal(l.edges.length, 4);
  assert.ok(l.edges.every((e) => e.from.depth + 1 === e.to.depth));
  // dimensões contêm todos os nós
  for (const e of l.nodes) { assert.ok(e.x + e.w <= l.width); assert.ok(e.y + e.h <= l.height); }
}

export function layoutDeNoUnicoENosSemSobreposicao() {
  const one = layoutPlan(no(0));
  assert.equal(one.nodes.length, 1);
  assert.equal(one.edges.length, 0);
  assert.ok(one.width > 0 && one.height > 0);
  const wide = no(0, [no(1), no(2), no(3), no(4)]);
  const l = layoutPlan(wide);
  const rects = l.nodes;
  for (let i = 0; i < rects.length; i++) {
    for (let j = i + 1; j < rects.length; j++) {
      const a = rects[i], b = rects[j];
      const overlap = a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
      assert.ok(!overlap, `nós ${a.node.id} e ${b.node.id} sobrepostos`);
    }
  }
}

export function layoutComOpcoes() {
  const l = layoutPlan(no(0, [no(1)]), { nodeW: 100, nodeH: 50, gapX: 20, gapY: 10, pad: 5 });
  assert.equal(l.nodes[1].x, 5 + 120);
  assert.equal(l.width, 5 * 2 + 2 * 100 + 20);
  assert.equal(l.height, 5 * 2 + 50);
}

export function caminhoDaSeta() {
  const l = layoutPlan(no(0, [no(1)]));
  const p = edgePath(l.edges[0]);
  assert.match(p.d, /^M[\d.]+ [\d.]+ H[\d.]+ V[\d.]+ H[\d.]+$/);
  assert.equal(p.x2, l.nodes[0].x + l.nodes[0].w);
}

// ---- tooltip / propriedades ------------------------------------------------------------------
const seek = {
  id: 2, op: 'Clustered Index Seek', logical_op: 'Clustered Index Seek', object: '[db].[dbo].[T].[PK_T]', est_rows: 1, est_cost: 0.0032831,
  est_io: 0.003125, est_cpu: 0.0001581, cost_pct: 100, subtree_cost: 0.0032831, executions: 1, avg_row_size: 25, ordered: true,
  scan_direction: 'FORWARD', seek_predicate: '[db].[dbo].[T].[id]=(5)', output: ['[db].[dbo].[T].[nome]'], warnings: [], children: [],
};

export function linhasDoTooltip() {
  const rows = new Map(tooltipRows(seek));
  assert.equal(rows.get('Operação Física'), 'Clustered Index Seek');
  assert.equal(rows.get('Número estimado de linhas'), '1');
  assert.equal(rows.get('Custo estimado de E/S'), '0.003125');
  assert.equal(rows.get('Custo estimado de CPU'), '0.0001581');
  assert.equal(rows.get('Custo estimado do operador'), '0.0032831 (100 %)');
  assert.equal(rows.get('Tamanho estimado da linha'), '25 B');
  assert.equal(rows.get('Predicado de busca'), '[db].[dbo].[T].[id]=(5)');
  assert.equal(rows.get('Objeto'), '[db].[dbo].[T].[PK_T]');
  assert.ok(!rows.has('Número real de linhas'));
  const act = new Map(tooltipRows({ ...seek, actual_rows: 7 }));
  assert.equal(act.get('Número real de linhas'), '7');
  // operador sem custo (DDL): só operação e id
  const ddl = new Map(tooltipRows({ id: 0, op: 'CREATE TABLE', logical_op: 'create table', est_rows: 0, est_cost: 0, est_io: 0, est_cpu: 0, cost_pct: 0 }));
  assert.ok(!ddl.has('Custo estimado de E/S'));
}

export function propriedadesDoNo() {
  const props = nodeProperties({ ...seek, warnings: ['aviso 1', 'aviso 2'] });
  const m = new Map(props.map((p) => [p.name, p.value]));
  assert.equal(m.get('Operação Física'), 'Clustered Index Seek');
  assert.equal(m.get('Ordenado'), 'True');
  assert.equal(m.get('Avisos'), 'aviso 1 | aviso 2');
  assert.ok(props.every((p) => p.category && 'value' in p));
}

export function custosPorLote() {
  const plans = [
    { batch: 1, cost: 0.03, root: {} },
    { batch: 1, cost: 0.01, root: {} },
    { batch: 2, cost: 0.5, root: {} },
    { batch: 3, root: { subtree_cost: 0 } },
  ];
  const c = planCosts(plans);
  assert.ok(Math.abs(c[0] - 75) < 1e-9);
  assert.ok(Math.abs(c[1] - 25) < 1e-9);
  assert.equal(c[2], 100);
  assert.equal(c[3], 0);
  assert.deepEqual(planCosts([{ batch: 1, cost_pct_batch: 42, root: {} }]), [42]);
}

// ---- parâmetros de modelo --------------------------------------------------------------------
export function parametroSimples() {
  const m = matchParam('<Table_Name, sysname, Table_Name>', 0);
  assert.deepEqual([m.name, m.type, m.value, m.start, m.end], ['Table_Name', 'sysname', 'Table_Name', 0, 33]);
  assert.equal(matchParam('texto', 0), null);
  assert.equal(matchParam('<a, b>', 0), null);
  assert.equal(matchParam('<a, b, c', 0), null);
}

export function parametroComVirgulasNoValor() {
  const p = parseTemplateParams('INSERT (<Cols, , a, b, c>) VALUES (1)');
  assert.equal(p.length, 1);
  assert.deepEqual([p[0].name, p[0].type, p[0].value], ['Cols', '', 'a, b, c']);
}

export function parametroComSinaisMenorEMaior() {
  const sql = 'WHERE x <Condition, , <= 5 AND y <> 3> AND z < 2';
  const p = parseTemplateParams(sql);
  assert.equal(p.length, 1);
  assert.equal(p[0].value, '<= 5 AND y <> 3');
  // `<` aninhado equilibrado dentro do valor
  const n = parseTemplateParams('<Expr, , <inner, int, 1> + 2>');
  assert.equal(n.length, 1);
  assert.equal(n[0].value, '<inner, int, 1> + 2');
  // comparações comuns do T-SQL não são parâmetros
  assert.deepEqual(parseTemplateParams('IF @a < 1 AND @b > 2 OR c <> d'), []);
  assert.deepEqual(parseTemplateParams('SELECT * FROM t WHERE a<b, c>d'), []);
}

export function parametrosEmVariasLinhas() {
  const sql = 'A <p1, int, 1>\nB <p2, text, x\ny>\nC <p3, , 3>';
  const p = parseTemplateParams(sql);
  // <p2, text, x\ny> não fecha na mesma linha: ignorado
  assert.deepEqual(p.map((x) => x.name), ['p1', 'p3']);
}

export function parametrosUnicos() {
  const u = uniqueTemplateParams('<A, int, 1> <a, int, 9> <B, , x> <A, int, 1>');
  assert.equal(u.length, 2);
  assert.deepEqual([u[0].name, u[0].value, u[0].count], ['A', '1', 3]);
  assert.equal(u[1].name, 'B');
}

export function substituicaoDeParametros() {
  const sql = 'SELECT <Col, sysname, id> FROM <Tab, sysname, T> WHERE <Col, sysname, id> = <Val, int, 5>';
  assert.equal(applyTemplateParams(sql, { Col: 'nome', Val: '7' }), 'SELECT nome FROM T WHERE nome = 7');
  assert.equal(applyTemplateParams(sql, {}), 'SELECT id FROM T WHERE id = 5');
  assert.equal(applyTemplateParams(sql, { tab: 'dbo.X' }), 'SELECT id FROM dbo.X WHERE id = 5');
  assert.equal(applyTemplateParams('sem parâmetros', { a: 1 }), 'sem parâmetros');
  // valor vazio é um valor válido
  assert.equal(applyTemplateParams('a<X, , d>b', { X: '' }), 'ab');
  // o `$&` do valor não é interpretado
  assert.equal(applyTemplateParams('<X, , d>', { X: '$&$1' }), '$&$1');
}

export function todosOsModelosTemParametrosValidos() {
  const ids = new Set();
  for (const t of TEMPLATES) {
    assert.ok(t.id && t.name && t.text.trim(), `modelo incompleto: ${t.id}`);
    assert.ok(!ids.has(t.id), `id repetido: ${t.id}`);
    ids.add(t.id);
    assert.ok(CATEGORIES.includes(t.category), `categoria desconhecida: ${t.category}`);
    // cada `<` seguido de identificador e vírgula deve formar um parâmetro completo
    const stray = t.text.match(/<[A-Za-z_@][\w@ ]*,[^>\n]*$/gm);
    assert.equal(stray, null, `parâmetro não fechado em ${t.id}: ${stray}`);
    for (const p of parseTemplateParams(t.text)) assert.ok(p.name, `parâmetro sem nome em ${t.id}`);
    // a substituição pelos padrões não deixa nenhum `<nome, tipo, valor>` para trás
    const out = applyTemplateParams(t.text, {});
    assert.equal(parseTemplateParams(out).length, 0, `sobrou parâmetro em ${t.id}`);
  }
  assert.ok(TEMPLATES.length >= 150, `poucos modelos: ${TEMPLATES.length}`);
  for (const id of ['procedure', 'function-scalar', 'function-inline', 'function-table', 'trigger-dml', 'trigger-ddl', 'view', 'table', 'index', 'statistics',
    'synonym', 'sequence', 'type', 'table-type', 'schema', 'login', 'user', 'role', 'database', 'credential', 'linked-server']) {
    assert.ok(ids.has(id), `falta o modelo ${id}`);
  }
}

export function modelosPrincipaisSaemComoNoSSMS() {
  const by = Object.fromEntries(TEMPLATES.map((t) => [t.id, t]));
  assert.ok(by.procedure.name.startsWith('Create Stored Procedure'));
  assert.match(by.procedure.text, /CREATE PROCEDURE <Schema_Name, sysname, dbo>\.<Procedure_Name, sysname, Procedure_Name>/);
  assert.match(by.table.text, /CREATE TABLE/);
  assert.match(by['backup-database'].text, /BACKUP DATABASE/);
  assert.match(by['restore-database'].text, /RESTORE DATABASE/);
  const names = new Set(TEMPLATES.map((t) => t.name));
  for (const n of ['Create Table', 'Add Column', 'Drop Column', 'Create Index Basic', 'Backup Database', 'Restore Database']) assert.ok(names.has(n), n);
}

export function pesquisaEAgrupamento() {
  const f = filterTemplates(TEMPLATES, 'backup database');
  assert.ok(f.length >= 3 && f.every((t) => /backup/i.test(t.category + t.name)));
  assert.equal(filterTemplates(TEMPLATES, '').length, TEMPLATES.length);
  assert.equal(filterTemplates(TEMPLATES, 'zzzzinexistente').length, 0);
  assert.ok(filterTemplates(TEMPLATES, 'INDEX').length >= 5);
  const g = groupByCategory(TEMPLATES, CATEGORIES);
  assert.deepEqual(g.map((x) => x[0]), CATEGORIES.filter((c) => TEMPLATES.some((t) => t.category === c)));
  assert.ok(g.every(([, items]) => items.every((t, i, a) => i === 0 || a[i - 1].name.localeCompare(t.name, 'pt-BR') <= 0)));
}

// ---- caminhos --------------------------------------------------------------------------------
export function caminhos() {
  assert.equal(sepOf('C:\\a\\b'), '\\');
  assert.equal(sepOf('/home/a'), '/');
  assert.equal(sepOf('semsep'), '/');
  assert.equal(baseName('C:\\a\\b.sql'), 'b.sql');
  assert.equal(baseName('/a/b/'), 'b');
  assert.equal(dirName('C:\\a\\b.sql'), 'C:\\a');
  assert.equal(dirName('C:\\b.sql'), 'C:\\');
  assert.equal(dirName('/a/b.sql'), '/a');
  assert.equal(dirName('/b.sql'), '/');
  assert.equal(joinPath('C:\\a', 'b', 'c.sql'), 'C:\\a\\b\\c.sql');
  assert.equal(joinPath('/a/', '/b/'), '/a/b');
  assert.equal(joinPath('C:\\a', 'x/y'), 'C:\\a\\x\\y');
}

export function caminhosRelativos() {
  assert.equal(relPath('/s/p', '/s/p/a.sql'), 'a.sql');
  assert.equal(relPath('/s/p', '/s/p/sub/a.sql'), 'sub/a.sql');
  assert.equal(relPath('/s/p', '/s/x/a.sql'), '../x/a.sql');
  assert.equal(relPath('C:\\s\\p', 'C:\\s\\p\\a.sql'), 'a.sql');
  assert.equal(relPath('C:\\s\\p', 'c:\\S\\x\\a.sql'), '../x/a.sql');
  assert.equal(relPath('C:\\s\\p', 'D:\\z\\a.sql'), 'D:\\z\\a.sql');
  assert.equal(absPath('/s/p', 'a.sql'), '/s/p/a.sql');
  assert.equal(absPath('/s/p', '../x/a.sql'), '/s/x/a.sql');
  assert.equal(absPath('/s/p', './sub/./a.sql'), '/s/p/sub/a.sql');
  assert.equal(absPath('C:\\s\\p', '../x/a.sql'), 'C:\\s\\x\\a.sql');
  assert.equal(absPath('C:\\s\\p', 'D:\\z\\a.sql'), 'D:\\z\\a.sql');
  assert.equal(absPath('/s/p', '/abs/a.sql'), '/abs/a.sql');
  // ida e volta
  for (const [d, f] of [['/s/p', '/s/q/r/a.sql'], ['C:\\s\\p', 'C:\\t\\a.sql']]) assert.equal(absPath(d, relPath(d, f)).toLowerCase(), f.toLowerCase());
}

export function nomesDeArquivo() {
  assert.equal(safeFileName('a<b>:c/d\\e|f?g*h'), 'a_b__c_d_e_f_g_h');
  assert.equal(safeFileName('  nome. '), 'nome');
  assert.equal(safeFileName(null), '');
  assert.equal(uniqueName([], 'SQLQuery', '.sql'), 'SQLQuery1.sql');
  assert.equal(uniqueName(['SQLQuery1.sql', 'sqlquery2.SQL'], 'SQLQuery', '.sql'), 'SQLQuery3.sql');
}

// ---- solução e projeto ------------------------------------------------------------------------
export function solucaoIdaEVolta() {
  const s = newSolution('Minha');
  s.projects.push({ name: 'P1', path: 'P1' }, { name: 'P2', path: '../outro/P2' });
  const t = stringifySolution(s);
  assert.ok(t.endsWith('\n'));
  assert.deepEqual(JSON.parse(t), { name: 'Minha', projects: [{ name: 'P1', path: 'P1' }, { name: 'P2', path: '../outro/P2' }] });
  assert.deepEqual(parseSolution(t), s);
  // tolera BOM e campos extras; descarta projetos sem caminho
  const p = parseSolution('\uFEFF{"name":"X","extra":1,"projects":[{"name":"a","path":"a"},{"name":"b"},null]}');
  assert.deepEqual(p, { name: 'X', projects: [{ name: 'a', path: 'a' }] });
  assert.deepEqual(parseSolution('{}'), { name: 'Solução', projects: [] });
}

export function projetoIdaEVolta() {
  const pr = newProject('P');
  pr.connections.push({ name: 'local', host: '127.0.0.1', port: 14342, user: 'sa', database: 'master' });
  pr.queries.push('a.sql', 'sub/b.sql');
  pr.misc.push('notas.txt');
  const t = stringifyProject(pr);
  assert.deepEqual(parseProject(t), pr);
  // senhas nunca são gravadas
  const leak = stringifyProject({ ...pr, connections: [{ ...pr.connections[0], password: 'segredo', pwd: 'segredo' }] });
  assert.ok(!/segredo|password|pwd/i.test(leak), leak);
  const d = parseProject('{"name":"Q","connections":[{"host":"h"},{"name":"sem host"}],"queries":["a.sql",3,""],"misc":null}');
  assert.deepEqual(d.connections, [{ name: 'h', host: 'h', port: 1433, user: '', database: 'master' }]);
  assert.deepEqual(d.queries, ['a.sql']);
  assert.deepEqual(d.misc, []);
}

export function arquivosInvalidosViramErro() {
  assert.throws(() => parseSolution('não é json'), /Arquivo de solução inválido/);
  assert.throws(() => parseSolution('[1,2]'), /esperado um objeto/);
  assert.throws(() => parseProject(''), /Arquivo de projeto inválido/);
  assert.throws(() => parseProject('null'), /esperado um objeto/);
}

export function mesmaConexao() {
  const a = { host: 'Localhost', port: 1433, user: 'SA', database: 'master' };
  assert.ok(sameConnection(a, { host: 'localhost', user: 'sa' }));
  assert.ok(!sameConnection(a, { host: 'localhost', port: 1434, user: 'sa' }));
  assert.ok(!sameConnection(a, { host: 'localhost', user: 'sa', database: 'outro' }));
}
