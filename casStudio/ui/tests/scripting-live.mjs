// Teste ao vivo (não roda em run.mjs): gera scripts de um casSQL real e executa o resultado num banco novo.
// Uso: node casStudio/ui/tests/scripting-live.mjs <url-do-casstudio-com-?t=token> [banco-origem]
import { studio } from '../js/studio.js';
import { splitBatches } from '../js/editor.js';
import { getScript } from '../js/scripting-core.js';
import * as M from '../js/scripting-meta.js';
import { generateAll, combine } from '../js/scripting-batch.js';
import * as D from '../js/designer-diff.js';

const url = new URL(process.argv[2]);
const TOKEN = url.searchParams.get('t');
const base = url.origin;
const post = async (path, body) => {
  const r = await fetch(base + path, { method: 'POST', headers: { 'Content-Type': 'application/json', 'X-Studio-Token': TOKEN }, body: JSON.stringify(body) });
  const d = await r.json();
  if (!d.ok) throw new Error(d.error);
  return d;
};
const conn = (await post('/api/connect', { host: '127.0.0.1', port: 14347, user: 'sa', password: 'Studio#Teste2026', database: 'master' })).conn;
const server = { conn };
const exec = async (sql, db) => {
  const r = await post('/api/exec', { conn, sql, db });
  const err = r.messages.find((m) => m.kind === 'error');
  if (err) throw new Error(`${err.text} (Msg ${err.number}, linha ${err.line})`);
  return r;
};
const toObjs = (res) => res.rows.map((r) => Object.fromEntries(res.columns.map((c, i) => [c.name, r[i]])));
studio.query = async (s, sql, o) => { const r = await exec(sql, o?.db); return r.results[0] ? toObjs(r.results[0]) : []; };
studio.queryAll = async (s, sql, o) => { const r = await exec(sql, o?.db); return r.results.map(toObjs); };
studio.exec = async (s, sql, o) => post('/api/exec', { conn, sql, db: o?.db, max_rows: o?.maxRows });
studio.settings = { scripting: {} };

const src = process.argv[3] || 'scr1';
const dst = 'scr_live_' + Date.now().toString(36);
let fails = 0;
const ok = (c, m) => { if (!c) { fails++; console.error('FALHOU:', m); } else console.log('ok:', m); };

// executa um script gerado em lotes (como o editor faz), num banco
const runScript = async (text, db) => {
  for (const b of splitBatches(text)) { if (b.text.trim()) await exec(b.text, db); }
};

await exec(`CREATE DATABASE ${'[' + dst + ']'}`);
try {
  const objs = await M.listObjects(server, src);
  console.log('objetos:', objs.tables.map((t) => t.name).join(','), '|', objs.views.map((t) => t.name).join(','));
  // 1) todas as tabelas e módulos do banco de origem: CREATE e executa no destino
  const order = ['Cliente', 'Pedido'];
  for (const o of objs.schemas) await runScript(await getScript(server, src, { name: o.name, kind: 'schema' }, 'CREATE', { includeUse: false }), dst);
  for (const t of objs.tables.sort((a, b) => order.indexOf(a.name) - order.indexOf(b.name))) {
    const text = await getScript(server, src, { schema: t.schema, name: t.name, type: 'TABLE' }, 'CREATE', { includeUse: false });
    try { await runScript(text, dst); ok(true, `CREATE TABLE ${t.schema}.${t.name} executou no destino`); }
    catch (e) { ok(false, `CREATE TABLE ${t.schema}.${t.name}: ${e.message}\n${text}`); }
  }
  for (const k of ['types', 'sequences', 'views', 'procedures', 'functions', 'synonyms']) {
    for (const o of objs[k]) {
      const text = await getScript(server, src, { schema: o.schema, name: o.name, kind: o.kind }, 'CREATE', { includeUse: false });
      try { await runScript(text, dst); ok(true, `CREATE ${o.kind} ${o.name}`); } catch (e) { ok(false, `CREATE ${o.kind} ${o.name}: ${e.message}\n${text}`); }
    }
  }
  // 2) DROP, DROP_CREATE, ALTER, DML
  const t0 = objs.tables[0];
  for (const a of ['DROP', 'SELECT', 'INSERT', 'UPDATE', 'DELETE']) {
    const text = await getScript(server, src, { schema: t0.schema, name: t0.name, type: 'TABLE' }, a);
    console.log(`--- ${a} ${t0.name}\n${text}`);
    ok(text.length > 10, `script ${a}`);
  }
  for (const v of objs.views.slice(0, 1)) {
    const text = await getScript(server, src, { schema: v.schema, name: v.name, type: 'VIEW' }, 'ALTER', { includeUse: false });
    ok(/ALTER\s+VIEW/i.test(text), 'ALTER VIEW gerado'); await runScript(text, dst); ok(true, 'ALTER VIEW executou');
  }
  const dc = await getScript(server, src, { schema: t0.schema, name: t0.name, type: 'TABLE' }, 'DROP_CREATE', { includeUse: false });
  ok(/DROP TABLE[\s\S]*CREATE TABLE/.test(dc), 'DROP_CREATE tem DROP e CREATE');
  // 4) assistente: esquema e dados de todo o banco, executado num segundo banco
  const dst2 = dst + '_w';
  await exec(`CREATE DATABASE [${dst2}]`);
  try {
    const all = [...objs.tables, ...objs.views, ...objs.procedures, ...objs.functions, ...objs.types, ...objs.sequences, ...objs.schemas, ...objs.synonyms];
    const entries = await generateAll(server, src, all, { scriptType: 'both', dataBatchSize: 2 });
    const bad = entries.filter((e) => e.error);
    ok(!bad.length, 'generateAll sem erros ' + bad.map((e) => e.label + ': ' + e.error).join('; '));
    const text = combine(entries, src, { includeUse: false });
    const pos = (s) => text.indexOf(s);
    ok(pos('CREATE TABLE [dbo].[Cliente]') < pos('CREATE TABLE [dbo].[Pedido]'), 'Cliente criada antes de Pedido (FK)');
    ok(pos('FOREIGN KEY') > pos('CREATE TABLE [dbo].[Pedido]'), 'FKs depois das tabelas');
    await runScript(text, dst2);
    ok(true, 'script completo (esquema + dados) executou no banco novo');
    const n = (await exec('SELECT COUNT(*) AS n FROM dbo.Cliente', dst2)).results[0].rows[0][0];
    const n0 = (await exec('SELECT COUNT(*) AS n FROM dbo.Cliente', src)).results[0].rows[0][0];
    ok(n === n0, `dados copiados: ${n} = ${n0} linhas em Cliente`);
  } finally { await exec(`DROP DATABASE [${dst2}]`).catch((e) => console.error('drop2:', e.message)); }
  // 5) designer: aplica diffs reais (ALTER in-place e recriação) e confere o resultado no catálogo
  const dd = dst + '_d';
  await exec(`CREATE DATABASE [${dd}]`);
  try {
    const apply = async (r, what) => { try { await exec(D.executableBatch(r.statements), dd); ok(true, `designer: ${what} aplicado (${r.rebuild ? 'recriação' : 'in-place'}, ${r.statements.length} instr.)`); } catch (e) { ok(false, `designer: ${what}: ${e.message}\n${r.statements.join('\n')}`); } };
    // tabela nova
    const nm = D.newModel('dbo', 'Pessoa', 'SQL_Latin1_General_CP1_CI_AS');
    nm.columns.push(D.blankColumn({ name: 'Id', type: 'int', nullable: false, identity: { seed: 1, inc: 1 } }), D.blankColumn({ name: 'Nome', type: 'nvarchar(100)', nullable: false }), D.blankColumn({ name: 'Obs', type: 'nvarchar(50)', nullable: true, default: { name: 'DF_Pessoa_Obs', definition: "(N'x')" }, description: 'observação' }), D.blankColumn({ name: 'Idade', type: 'int', nullable: true }));
    D.setPrimaryKey(nm, ['Id']); nm.description = 'Pessoas';
    nm.indexes.push({ name: 'IX_Pessoa_Nome', clustered: false, unique: false, isPk: false, isUq: false, disabled: false, filter: null, fillFactor: 0, keys: [{ name: 'Nome', desc: false }], includes: [] });
    nm.checks.push({ name: 'CK_Pessoa_Idade', definition: '([Idade]>=(0))', disabled: false, notTrusted: false });
    await apply(D.diffTable(null, nm), 'CREATE TABLE novo');
    await exec(`INSERT dbo.Pessoa(Nome, Idade) VALUES (N'Ana', 30), (N'Bia', 40)`, dd);
    let tn = 'Pessoa';
    const reload = async () => D.modelFromMeta(await M.loadTable(server, dd, 'dbo', tn), await D.loadReferencing(server, dd, 'dbo', tn));
    const change = async (what, fn, expectRebuild) => {
      const o = await reload(); const c = D.clone(o); fn(c);
      const errs = D.validateModel(c); ok(!errs.length, `designer: ${what}: modelo válido ${errs.join(';')}`);
      const r = D.diffTable(o, c); ok(r.rebuild === expectRebuild, `designer: ${what}: rebuild=${r.rebuild}`);
      await apply(r, what);
      return reload();
    };
    let m = await change('adicionar coluna', (c) => c.columns.push(D.blankColumn({ name: 'Email', type: 'varchar(200)', nullable: true })), false);
    ok(m.columns.some((c) => c.name === 'Email'), 'coluna Email existe');
    m = await change('renomear + alterar tipo', (c) => { const x = c.columns.find((y) => y.name === 'Nome'); x.name = 'NomeCompleto'; x.type = 'nvarchar(200)'; D.renameColumnRefs(c, 'Nome', 'NomeCompleto'); }, false);
    ok(m.columns.find((c) => c.name === 'NomeCompleto')?.type === 'nvarchar(200)', 'NomeCompleto nvarchar(200)');
    ok(m.indexes.some((i) => i.name === 'IX_Pessoa_Nome' && i.keys[0].name === 'NomeCompleto'), 'índice acompanhou o rename');
    m = await change('alterar default e check', (c) => { c.columns.find((y) => y.name === 'Obs').default.definition = "(N'novo')"; c.checks[0].definition = '([Idade]>=(1))'; }, false);
    ok(m.columns.find((c) => c.name === 'Obs').default.definition.includes('novo'), 'default alterado');
    m = await change('excluir coluna', (c) => { c.columns = c.columns.filter((y) => y.name !== 'Email'); }, false);
    ok(!m.columns.some((c) => c.name === 'Email'), 'Email removida');
    m = await change('PK composta', (c) => D.setPrimaryKey(c, ['Id', 'NomeCompleto']), false);
    ok(m.indexes.find((i) => i.isPk).keys.length === 2, 'PK com 2 colunas');
    m = await change('descrição da coluna', (c) => { c.columns.find((y) => y.name === 'Idade').description = 'anos'; c.description = ''; }, false);
    ok(m.columns.find((c) => c.name === 'Idade') && (await M.loadTable(server, dd, 'dbo', 'Pessoa')).props.some((p) => p.column === 'Idade' && p.value === 'anos'), 'descrição gravada');
    m = await change('reordenar colunas (recria)', (c) => { c.columns = [c.columns[1], c.columns[0], ...c.columns.slice(2)]; }, true);
    ok(m.columns[0].name === 'NomeCompleto' && m.columns[1].name === 'Id', 'ordem nova aplicada');
    const n = (await exec('SELECT COUNT(*) FROM dbo.Pessoa', dd)).results[0].rows[0][0];
    ok(n === '2', `dados preservados na recriação (${n} linhas)`);
    ok(m.columns.find((c) => c.name === 'Id').identity, 'identidade preservada');
    ok(m.indexes.some((i) => i.name === 'IX_Pessoa_Nome') && m.checks.length === 1, 'índice e check recriados');
    m = await change('remover identidade (recria)', (c) => { c.columns.find((y) => y.name === 'Id').identity = null; }, true);
    ok(!m.columns.find((c) => c.name === 'Id').identity, 'identidade removida');
    m = await change('renomear tabela', (c) => { c.name = 'Gente'; tn = 'Gente'; }, false);
    ok((await exec(`SELECT OBJECT_ID(N'dbo.Gente')`, dd)).results[0].rows[0][0] != null, 'tabela renomeada');
    // erro faz rollback
    const bad = D.executableBatch(['ALTER TABLE [dbo].[Gente] ADD [zz] [int] NULL', 'ALTER TABLE [dbo].[NaoExiste] ADD [q] [int] NULL']);
    let threw = false; try { await exec(bad, dd); } catch { threw = true; }
    const hasZz = (await exec(`SELECT COUNT(*) FROM sys.columns WHERE object_id=OBJECT_ID(N'dbo.Gente') AND name='zz'`, dd)).results[0].rows[0][0];
    ok(threw && hasZz === '0', 'erro no meio do lote desfaz a transação (zz não existe)');
  } finally { await exec(`DROP DATABASE [${dd}]`).catch((e) => console.error('dropd:', e.message)); }
  // 3) banco, login, usuário, job
  const dbs = await getScript(server, 'master', { name: src, type: 'DATABASE' }, 'CREATE');
  console.log('--- DATABASE\n' + dbs); ok(/CREATE DATABASE/.test(dbs), 'script do banco');
  const lg = await getScript(server, 'master', { name: 'sa', type: 'LOGIN' }, 'CREATE');
  ok(/senha foi substituída/.test(lg), 'login sem senha');
  const jb = await getScript(server, 'msdb', { name: 'jobx', type: 'JOB' }, 'CREATE').catch((e) => e.message);
  console.log('--- JOB\n' + jb);
} finally {
  await exec(`DROP DATABASE [${dst}]`).catch((e) => console.error('drop:', e.message));
}
console.log(fails ? `${fails} falha(s)` : 'tudo ok');
process.exit(fails ? 1 : 0);

