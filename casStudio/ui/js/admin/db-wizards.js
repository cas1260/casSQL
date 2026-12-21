// Importar Arquivo Simples e Importação/Exportação de Dados. Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { api } from '../api.js';
import { qs, qn, q2 } from '../sql.js';
import { h, clear, checkbox, radio, select, simpleTable, confirmBox } from '../ui.js';
import * as I from './db-import.js';
import { server, row as frow, section, note, pathField, listDatabases, baseOf, withConn, SYSTEM_DBS } from './db-common.js';
import { editGrid, wizard, progressBar } from './db-ui.js';

const CSV_FILTERS = [['Arquivos de texto', '.csv', '.txt', '.tsv'], ['Todos os arquivos', '*']];
const BATCH = 500;
const MAX_EXPORT_ROWS = 1_000_000;
const pct = (a, b) => (b ? Math.round((a / b) * 100) : 0);

async function schemasOf(s, db) {
  try { return (await studio.query(s, 'SELECT name FROM sys.schemas WHERE name NOT IN (N\'sys\', N\'INFORMATION_SCHEMA\') ORDER BY name', { db })).map((r) => r.name); } catch { return ['dbo']; }
}
async function tablesOf(s, db) {
  const rows = await studio.query(s, `SELECT s.name AS sch, t.name AS tbl FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE t.is_ms_shipped = 0 ORDER BY s.name, t.name`, { db });
  return rows.map((r) => ({ schema: r.sch, name: r.tbl }));
}
const tableExists = async (s, db, schema, name) => (await studio.query(s, `SELECT 1 AS x FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE s.name = ${qs(schema)} AND t.name = ${qs(name)}`, { db })).length > 0;

// ---------------------------------------------------------------------------------------------
// Importar Arquivo Simples
// ---------------------------------------------------------------------------------------------
export async function importFlatFile(s, db) {
  s = server(s);
  const dbs = (await listDatabases(s)).filter((d) => d.state_desc === 'ONLINE');
  if (!dbs.length) throw new Error('Não há bancos de dados online para importar dados.');
  if (!db) db = dbs[0].name;
  const ctx = {
    db, schema: 'dbo', table: '', path: '', text: '', encodingNote: '', delimiter: ',', quote: '"', hasHeader: true, rows: [], width: 0, cols: [], ragged: 0, schemas: await schemasOf(s, db), loaded: false,
    result: null,
  };
  const dataRows = () => (ctx.hasHeader ? ctx.rows.slice(1) : ctx.rows);

  const parse = (full) => {
    const p = I.parseCsv(ctx.text, { delimiter: ctx.delimiter, quote: ctx.quote, maxRows: full ? Infinity : 51 });
    ctx.rows = p.rows; ctx.ragged = p.ragged;
    ctx.width = Math.max(0, ...p.rows.slice(0, 200).map((r) => r.length));
  };
  const infer = () => {
    parse(true);
    ctx.width = Math.max(0, ...ctx.rows.map((r) => r.length));
    const names = I.columnNames(ctx.rows, ctx.hasHeader, ctx.width);
    const types = I.inferTypes(dataRows(), ctx.width, { delimiter: ctx.delimiter });
    ctx.cols = names.map((n, i) => ({ name: n, type: types[i].type, pk: false, nullable: types[i].nullable, decimalComma: types[i].decimalComma, inferred: types[i].type }));
  };

  const steps = [
    { title: 'Introdução', hideBack: true, render: (p) => {
      p.append(h('h3', null, 'Bem-vindo ao assistente Importar Arquivo Simples'),
        h('p', null, 'Este assistente importa um arquivo de texto delimitado (.csv, .txt) para uma nova tabela de um banco de dados do servidor.'),
        h('p', null, 'Passos: especificar o arquivo de entrada, visualizar os dados, modificar as colunas e importar.'),
        note('A importação cria uma tabela nova e insere as linhas em lotes de ' + BATCH + ', numa transação: se uma linha falhar, nada é gravado.', 'info'));
    } },
    { title: 'Especificar Arquivo de Entrada', render: (p, c, w) => {
      const file = pathField(c.path, { title: 'Importar Arquivo Simples', filters: CSV_FILTERS, onChange: async (v) => { c.path = v; await load(); } });
      const dbSel = select(dbs.map((d) => d.name), c.db, { onchange: async (e) => { c.db = e.target.value; c.schemas = await schemasOf(s, c.db); fillSchemas(); } });
      const sch = h('select', { class: 'inp', onchange: (e) => { c.schema = e.target.value; } });
      const tbl = h('input', { class: 'inp', value: c.table, oninput: (e) => { c.table = e.target.value; } });
      const info = h('div', { class: 'adb-msg' });
      function fillSchemas() { clear(sch); for (const n of c.schemas) sch.append(h('option', { value: n, selected: n === c.schema }, n)); if (!c.schemas.includes(c.schema)) c.schema = c.schemas[0] || 'dbo'; sch.value = c.schema; }
      async function load() {
        if (!c.path) return;
        try {
          w.dlg.setBusy(true); w.dlg.setStatus('Lendo o arquivo...', 'busy');
          c.text = await studio.readFile(c.path);
          c.delimiter = I.detectDelimiter(c.text);
          const probe = I.parseCsv(c.text, { delimiter: c.delimiter, quote: c.quote, maxRows: 60 }).rows;
          c.hasHeader = I.detectHeader(probe);
          if (!c.table) { c.table = baseOf(c.path).replace(/\.[^.]+$/, '').replace(/[^\p{L}\p{N}_ ]/gu, '_'); tbl.value = c.table; }
          c.loaded = true; c.cols = [];
          const lines = c.text.split(/\r\n|\r|\n/).length;
          info.textContent = `Arquivo lido: ${c.text.length.toLocaleString('pt-BR')} caracteres, cerca de ${lines.toLocaleString('pt-BR')} linhas. Delimitador detectado: ${I.DELIMITERS.find((d) => d[0] === c.delimiter)?.[1] || c.delimiter}.`;
          w.dlg.setStatus('');
        } catch (e) { c.loaded = false; info.textContent = ''; w.dlg.setStatus(e.message, 'error'); }
        finally { w.dlg.setBusy(false); }
      }
      fillSchemas();
      p.append(section('Arquivo de entrada', frow('Arquivo de entrada:', file)),
        section('Nova tabela', frow('Banco de dados de destino:', dbSel), frow('Esquema:', sch), frow('Nome da nova tabela:', tbl)), info);
    }, onNext: async (c, w) => {
      if (!c.loaded) throw new Error('Escolha um arquivo de entrada válido.');
      if (!c.table.trim()) throw new Error('Informe o nome da nova tabela.');
      if (c.table.trim().length > 128) throw new Error('O nome da tabela não pode ter mais de 128 caracteres.');
      if (await tableExists(s, c.db, c.schema, c.table.trim())) throw new Error(`A tabela ${c.schema}.${c.table.trim()} já existe em ${c.db}. Escolha outro nome.`);
      parse(false);
      if (!c.rows.length) throw new Error('O arquivo está vazio.');
    } },
    { title: 'Visualizar Dados', render: (p, c, w) => {
      const delim = select(I.DELIMITERS, c.delimiter, { onchange: (e) => { c.delimiter = e.target.value; c.cols = []; draw(); } });
      const quote = select([['"', 'Aspas duplas ( " )'], ["'", "Aspas simples ( ' )"], ['', 'Nenhum']], c.quote, { onchange: (e) => { c.quote = e.target.value; c.cols = []; draw(); } });
      const head = checkbox('A primeira linha tem os nomes das colunas', c.hasHeader, { onchange: (e) => { c.hasHeader = e.target.checked; c.cols = []; draw(); } });
      const host = h('div', { class: 'adb-fill' });
      const msg = h('div', { class: 'adb-msg' });
      function draw() {
        parse(false);
        const names = I.columnNames(c.rows, c.hasHeader, c.width);
        const body = c.hasHeader ? c.rows.slice(1) : c.rows;
        clear(host);
        const t = h('table', { class: 'stable adb-table' }, h('thead', null, h('tr', null, names.map((n) => h('th', null, n)))),
          h('tbody', null, body.slice(0, 50).map((r) => h('tr', null, names.map((_, j) => h('td', null, r[j] ?? ''))))));
        host.append(h('div', { class: 'adb-grid adb-tall' }, t));
        msg.textContent = `Primeiras ${Math.min(50, body.length)} linhas.` + (c.ragged ? ` ${c.ragged} linha(s) têm número de colunas diferente da primeira linha.` : '') + (c.width < 2 ? ' Só uma coluna foi encontrada: confira o delimitador.' : '');
      }
      p.append(h('div', { class: 'adb-inline' }, h('span', null, 'Delimitador de colunas:'), delim, h('span', null, 'Qualificador de texto:'), quote), head, host, msg);
      draw();
    }, onNext: (c) => { if (!c.width) throw new Error('Nenhuma coluna encontrada no arquivo.'); infer(); } },
    { title: 'Modificar Colunas', render: (p, c, w) => {
      const grid = editGrid([
        { title: 'Nome da Coluna', width: 190, key: 'name', kind: 'text' },
        { title: 'Tipo de Dados', width: 150, key: 'type', kind: 'text', attrs: { list: 'adb-types' } },
        { title: 'Chave Primária', width: 90, key: 'pk', kind: 'check' },
        { title: 'Permitir Nulos', width: 90, key: 'nullable', kind: 'check' },
        { title: 'Exemplo', kind: 'ro', render: (r) => { const j = c.cols.indexOf(r); return String(dataRows().find((x) => (x[j] ?? '') !== '')?.[j] ?? '').slice(0, 40); } },
      ], c.cols, { height: 330, onChange: (r, col) => { if (col.key === 'pk' && r.pk) r.nullable = false, grid.draw(); } });
      const dl = h('datalist', { id: 'adb-types' }, ['bigint', 'int', 'smallint', 'tinyint', 'bit', 'decimal(18,2)', 'float', 'real', 'money', 'date', 'datetime2(7)', 'datetime', 'time(7)', 'uniqueidentifier', 'char(10)', 'varchar(100)', 'varchar(max)', 'nchar(10)', 'nvarchar(100)', 'nvarchar(max)', 'varbinary(max)'].map((t) => h('option', { value: t })));
      const err = h('div', { class: 'adb-msg error' });
      p.append(h('div', { class: 'adb-label' }, `Tabela ${ctx.schema}.${ctx.table.trim()} em ${ctx.db}: tipos inferidos de todas as linhas do arquivo.`), grid, dl, err,
        h('div', { class: 'adb-buttons' }, h('button', { class: 'btn', onclick: () => { for (const col of c.cols) col.type = 'nvarchar(max)'; grid.draw(); } }, 'Tudo como texto (nvarchar(max))'),
          h('button', { class: 'btn', onclick: () => { for (const col of c.cols) col.type = col.inferred; grid.draw(); } }, 'Restaurar tipos inferidos')));
      w.err = err;
    }, onNext: (c) => {
      const errs = I.validateColumns(c.cols);
      if (errs.length) throw new Error(errs.slice(0, 4).join('\n'));
      const conv = I.convertRows(dataRows(), c.cols, { maxErrors: 8 });
      if (conv.errors.length) throw new Error('Alguns valores não cabem nos tipos escolhidos:\n' + conv.errors.map((e) => `linha ${e.row + (c.hasHeader ? 1 : 0)}, coluna ${e.col}: ${e.message}`).join('\n') + '\nAjuste os tipos (por exemplo para nvarchar) e tente de novo.');
      c.convert = null;
    } },
    { title: 'Resumo', render: (p, c) => {
      p.append(h('p', null, 'Revise as informações antes de importar.'),
        simpleTable([{ title: 'Item', key: 'k' }, { title: 'Valor', key: 'v' }], [
          { k: 'Arquivo de origem', v: c.path }, { k: 'Delimitador', v: I.DELIMITERS.find((d) => d[0] === c.delimiter)?.[1] || c.delimiter }, { k: 'Servidor', v: s.name }, { k: 'Banco de dados', v: c.db },
          { k: 'Tabela de destino', v: `${c.schema}.${c.table.trim()}` }, { k: 'Colunas', v: c.cols.map((x) => x.name).join(', ') }, { k: 'Linhas a importar', v: dataRows().length.toLocaleString('pt-BR') },
        ], { height: 240 }),
        note('Ao clicar em Concluir a tabela é criada e os dados são gravados.', 'info'));
    }, nextText: 'Concluir', onNext: async (c, w) => {
      w.go(5); // etapa "Resultado": o trabalho roda lá
      return false;
    } },
    { title: 'Resultado', hideBack: true, render: (p, c, w) => {
      const bar = progressBar(); const log = h('div', { class: 'adb-log' }); const sum = h('div', { class: 'adb-msg' });
      p.append(h('div', { class: 'adb-label' }, `Importando para ${c.schema}.${c.table.trim()}...`), bar, log, sum);
      w.setNext({ disabled: true }); w.setCancel({ hidden: true });
      const add = (text, kind) => log.append(h('div', { class: 'adb-log-row ' + (kind || '') }, text));
      (async () => {
        const rowsIn = dataRows();
        const names = c.cols.map((x) => x.name.trim());
        const t0 = Date.now();
        try {
          add('Convertendo os dados...');
          const conv = I.convertRows(rowsIn, c.cols, { maxErrors: 1 });
          if (conv.errors.length) throw new Error(`linha ${conv.errors[0].row}: ${conv.errors[0].message}`);
          const stmts = I.insertStatements(c.schema, c.table.trim(), names, conv.values, BATCH);
          add(`Criando a tabela ${c.schema}.${c.table.trim()}`);
          await withConn(s, c.db, async (conn) => {
            const run = async (sql) => {
              const r = await studio.exec(s, sql, { conn, db: c.db });
              return r;
            };
            await run('SET XACT_ABORT ON; BEGIN TRANSACTION');
            try {
              await run(I.createTableSql(c.schema, c.table.trim(), c.cols));
              let done = 0;
              for (let i = 0; i < stmts.length; i++) {
                await run(stmts[i]);
                done = Math.min(rowsIn.length, (i + 1) * BATCH);
                bar.set(pct(done, rowsIn.length), `${done.toLocaleString('pt-BR')} de ${rowsIn.length.toLocaleString('pt-BR')} linhas`);
              }
              await run('COMMIT TRANSACTION');
            } catch (e) {
              try { await studio.exec(s, 'IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION', { conn, db: c.db, noThrow: true }); } catch { /* conexão já desfez */ }
              throw e;
            }
          });
          bar.set(100, 'Concluído');
          const [n] = await studio.query(s, `SELECT COUNT(*) AS n FROM ${q2(c.schema, c.table.trim())}`, { db: c.db });
          add(`${Number(n.n).toLocaleString('pt-BR')} linha(s) inseridas em ${((Date.now() - t0) / 1000).toFixed(1)} s.`, 'ok');
          sum.textContent = `A tabela ${c.schema}.${c.table.trim()} foi criada em ${c.db} com ${Number(n.n).toLocaleString('pt-BR')} linha(s).`;
          studio.emit('objects-changed', { server: s, db: c.db, folder: 'tables' });
          c.result = { ok: true, rows: Number(n.n) };
        } catch (e) {
          add(`Erro: ${e.message}`, 'err');
          sum.textContent = 'A importação falhou e nada foi gravado (a transação foi desfeita).';
          sum.classList.add('error');
          c.result = { ok: false, error: e.message };
        }
        w.setNext({ disabled: false, text: 'Fechar' }); w.setCancel({ hidden: true });
        w.last = true;
      })();
    }, nextText: 'Fechar' },
  ];
  const w = wizard({ title: 'Importar Arquivo Simples', icon: 'restore', width: 900, height: 620, steps, ctx, server: s, db });
  return w.dlg.result;
}

// ---------------------------------------------------------------------------------------------
// Exportar / Importar Dados
// ---------------------------------------------------------------------------------------------
export async function exportData(s, db) {
  s = server(s);
  const dbs = (await listDatabases(s)).filter((d) => d.state_desc === 'ONLINE');
  if (!dbs.length) throw new Error('Não há bancos de dados online.');
  if (!db) db = dbs[0].name;
  const ctx = {
    db, destKind: 'csv', destServer: s, destDb: '', folder: '', format: 'csv', delimiter: ',', header: true, bom: false, mode: 'tables', query: '', queryName: 'Consulta', tables: [], destSchemas: [], created: false, report: [],
    createMissing: true, truncateFirst: false,
  };
  let all = [];
  const steps = [
    { title: 'Introdução', hideBack: true, render: (p) => {
      p.append(h('h3', null, 'Bem-vindo ao assistente Importação e Exportação de Dados'),
        h('p', null, 'Copia dados de tabelas ou de uma consulta do banco de dados de origem para arquivos (CSV/JSON) ou para outro banco de dados, no mesmo servidor ou em outro servidor conectado.'),
        note('Cada tabela é lida com um SELECT e gravada no destino em lotes de ' + BATCH + ' linhas. O relatório final mostra as linhas copiadas ou o erro de cada tabela.', 'info'));
    } },
    { title: 'Escolher uma Fonte de Dados', render: (p, c) => {
      const sv = h('div', { class: 'adb-inline' }, h('span', null, 'Servidor:'), h('span', { class: 'adb-ro' }, s.name || s.host));
      const dbSel = select(dbs.map((d) => d.name), c.db, { onchange: (e) => { c.db = e.target.value; } });
      p.append(section('Fonte de dados', frow('Fonte de dados:', h('span', { class: 'adb-ro' }, 'Mecanismo de Banco de Dados casSQL (cliente nativo)')), sv, frow('Banco de dados:', dbSel)));
    } },
    { title: 'Escolher um Destino', render: (p, c) => {
      const kind = select([['csv', 'Arquivo simples (CSV)'], ['json', 'Arquivo JSON'], ['db', 'Banco de dados casSQL']], c.destKind, { onchange: (e) => { c.destKind = e.target.value; sync(); } });
      const folder = pathField(c.folder, { folder: true, title: 'Pasta de destino', onChange: (v) => { c.folder = v; } });
      const delim = select(I.DELIMITERS, c.delimiter, { onchange: (e) => { c.delimiter = e.target.value; } });
      const head = checkbox('Nomes das colunas na primeira linha', c.header, { onchange: (e) => { c.header = e.target.checked; } });
      const bom = checkbox('Gravar com BOM UTF-8 (para o Excel)', c.bom, { onchange: (e) => { c.bom = e.target.checked; } });
      const fileBox = h('div', null, frow('Pasta de destino:', folder), frow('Delimitador de colunas:', delim), head, bom);
      const srv = select(studio.servers.map((x, i) => [String(i), `${x.name || x.host}${x === s ? ' (mesmo servidor)' : ''}`]), String(Math.max(0, studio.servers.indexOf(c.destServer))), { onchange: async (e) => { c.destServer = studio.servers[Number(e.target.value)]; await fillDb(); } });
      const dd = h('select', { class: 'inp', onchange: (e) => { c.destDb = e.target.value; } });
      const create = checkbox('Criar a tabela de destino quando não existir', c.createMissing, { onchange: (e) => { c.createMissing = e.target.checked; } });
      const trunc = checkbox('Excluir as linhas da tabela de destino antes de copiar', c.truncateFirst, { onchange: (e) => { c.truncateFirst = e.target.checked; } });
      const dbBox = h('div', null, frow('Servidor de destino:', srv), frow('Banco de dados de destino:', dd), create, trunc);
      async function fillDb() {
        try {
          const l = (await listDatabases(c.destServer)).filter((d) => d.state_desc === 'ONLINE' && d.name !== 'tempdb');
          clear(dd);
          for (const d of l) dd.append(h('option', { value: d.name, selected: d.name === c.destDb }, d.name));
          // sem padrão: gravar dados num banco que o usuário não escolheu seria grave
          if (!l.some((d) => d.name === c.destDb)) c.destDb = '';
          dd.prepend(h('option', { value: '' }, '(escolha o banco de dados de destino)'));
          dd.value = c.destDb;
        } catch (e) { clear(dd); }
      }
      function sync() { fileBox.hidden = c.destKind === 'db'; dbBox.hidden = c.destKind !== 'db'; delim.parentElement.hidden = head.hidden = bom.hidden = c.destKind !== 'csv'; }
      p.append(section('Destino', frow('Destino:', kind), fileBox, dbBox));
      fillDb(); sync();
    }, onNext: async (c) => {
      if (c.destKind !== 'db') {
        if (!c.folder.trim()) throw new Error('Escolha a pasta de destino dos arquivos.');
      } else {
        if (!c.destDb) throw new Error('Escolha o banco de dados de destino.');
        if (c.destServer === s && c.destDb === c.db) throw new Error('A origem e o destino são o mesmo banco de dados. Escolha outro destino.');
        if (SYSTEM_DBS.includes(c.destDb) && !c.sysOk && (await confirmBox('O destino ' + c.destDb + ' é um banco de dados do sistema. Gravar tabelas nele não é recomendado.\n\nContinuar assim mesmo?', 'Escolher um Destino', ['Cancelar', 'Continuar'])) !== 'Continuar') throw new Error('Escolha um banco de dados de usuário como destino.');
        c.sysOk = SYSTEM_DBS.includes(c.destDb);
      }
    } },
    { title: 'Especificar Cópia de Tabela ou Consulta', render: (p, c) => {
      const r1 = radio('cm', 'Copiar dados de uma ou mais tabelas ou exibições', c.mode === 'tables', { onchange: () => { c.mode = 'tables'; q.disabled = true; qn_.disabled = true; } });
      const r2 = radio('cm', 'Gravar uma consulta para especificar os dados a serem transferidos', c.mode === 'query', { onchange: () => { c.mode = 'query'; q.disabled = false; qn_.disabled = false; } });
      const q = h('textarea', { class: 'inp adb-query', rows: 7, spellcheck: false, placeholder: 'SELECT ...', disabled: c.mode !== 'query', oninput: (e) => { c.query = e.target.value; } }, c.query);
      const qn_ = h('input', { class: 'inp', value: c.queryName, disabled: c.mode !== 'query', oninput: (e) => { c.queryName = e.target.value; } });
      p.append(section('Especificar cópia', r1, r2), frow('Nome do resultado:', qn_), q);
    }, onNext: (c) => {
      if (c.mode === 'query' && !c.query.trim()) throw new Error('Digite a consulta.');
      if (c.mode === 'query' && !c.queryName.trim()) throw new Error('Informe o nome do resultado (tabela ou arquivo).');
    } },
    { title: 'Selecionar Tabelas', render: async (p, c, w) => {
      if (c.mode === 'query') {
        const dest = h('input', { class: 'inp', value: c.queryName, oninput: (e) => { c.queryName = e.target.value; } });
        p.append(h('div', { class: 'adb-label' }, 'A consulta será executada em ' + c.db + ' e o resultado gravado no destino.'), frow(c.destKind === 'db' ? 'Tabela de destino:' : 'Nome do arquivo:', dest), h('pre', { class: 'adb-pre' }, c.query));
        return;
      }
      p.append(h('div', { class: 'adb-label' }, 'Carregando...'));
      try {
        const [tabs, views] = await Promise.all([tablesOf(s, c.db), studio.query(s, 'SELECT s.name AS sch, v.name AS tbl FROM sys.views v JOIN sys.schemas s ON s.schema_id = v.schema_id WHERE v.is_ms_shipped = 0 ORDER BY 1,2', { db: c.db }).catch(() => [])]);
        all = [...tabs.map((t) => ({ ...t, kind: 'Tabela' })), ...views.map((v) => ({ schema: v.sch, name: v.tbl, kind: 'Exibição' }))];
      } catch (e) { clear(p); p.append(note(e.message, 'warn')); return; }
      if (!c.tables.length || c._tablesDb !== c.db) c.tables = all.map((t) => ({ ...t, on: false, dest: t.name })); c._tablesDb = c.db;
      clear(p);
      const grid = editGrid([
        { title: 'Origem', width: 60, kind: 'node', render: (r) => h('input', { type: 'checkbox', checked: r.on, onchange: (e) => { r.on = e.target.checked; } }) },
        { title: 'Tabela / Exibição de origem', width: 260, kind: 'ro', render: (r) => `[${r.schema}].[${r.name}]` },
        { title: 'Tipo', width: 80, kind: 'ro', render: (r) => r.kind },
        { title: c.destKind === 'db' ? 'Tabela de destino' : 'Arquivo de destino', key: 'dest', kind: 'text' },
      ], c.tables, { height: 320, empty: 'O banco de dados não tem tabelas nem exibições.' });
      const allBtn = h('button', { class: 'btn', onclick: () => { c.tables.forEach((t) => (t.on = true)); grid.draw(); } }, 'Marcar tudo');
      const noneBtn = h('button', { class: 'btn', onclick: () => { c.tables.forEach((t) => (t.on = false)); grid.draw(); } }, 'Desmarcar tudo');
      p.append(h('div', { class: 'adb-label' }, `Tabelas e exibições de ${c.db}:`), grid, h('div', { class: 'adb-buttons' }, allBtn, noneBtn));
    }, onNext: (c) => {
      if (c.mode === 'tables' && !c.tables.some((t) => t.on)) throw new Error('Marque ao menos uma tabela ou exibição.');
      const sel = c.mode === 'tables' ? c.tables.filter((t) => t.on) : [{ dest: c.queryName }];
      for (const t of sel) if (!String(t.dest || '').trim()) throw new Error('Informe o nome de destino de cada item marcado.');
      const names = sel.map((t) => String(t.dest).trim().toLowerCase());
      if (new Set(names).size !== names.length) throw new Error('Há destinos repetidos.');
    } },
    { title: 'Resumo', render: (p, c) => {
      const sel = c.mode === 'tables' ? c.tables.filter((t) => t.on) : [{ schema: '', name: c.queryName, dest: c.queryName }];
      p.append(simpleTable([{ title: 'Item', key: 'k' }, { title: 'Valor', key: 'v' }], [
        { k: 'Origem', v: `${s.name || s.host} / ${c.db}` },
        { k: 'Destino', v: c.destKind === 'db' ? `${c.destServer.name || c.destServer.host} / ${c.destDb}` : `${c.destKind.toUpperCase()}: ${c.folder}` },
        { k: c.mode === 'query' ? 'Consulta' : 'Tabelas', v: c.mode === 'query' ? c.query.replace(/\s+/g, ' ').slice(0, 120) : sel.map((t) => `${t.schema}.${t.name}`).join(', ') },
      ], { height: 150 }), note('Ao clicar em Concluir os dados são copiados.', 'info'));
    }, nextText: 'Concluir', onNext: (c, w) => { w.go(6); return false; } },
    { title: 'Executar', hideBack: true, render: (p, c, w) => {
      const bar = progressBar();
      const rep = editGrid([{ title: 'Item', width: 260, kind: 'ro', render: (r) => r.item }, { title: 'Status', width: 80, kind: 'ro', render: (r) => r.status }, { title: 'Linhas', width: 80, kind: 'ro', render: (r) => r.rows ?? '' }, { title: 'Mensagem', kind: 'ro', render: (r) => r.message || '' }],
        c.report, { height: 300 });
      const sum = h('div', { class: 'adb-msg' });
      p.append(bar, rep, sum);
      w.setNext({ disabled: true }); w.setCancel({ hidden: true });
      (async () => {
        const sel = c.mode === 'tables' ? c.tables.filter((t) => t.on) : [{ query: true, schema: '', name: c.queryName, dest: c.queryName }];
        let ok = 0, bad = 0, total = 0;
        for (let i = 0; i < sel.length; i++) {
          const t = sel[i];
          const line = { item: c.mode === 'query' ? c.queryName : `[${t.schema}].[${t.name}]`, status: 'Executando', rows: '', message: '' };
          c.report.push(line); rep.draw();
          try {
            const n = await copyOne(s, c, t, (done) => { line.rows = done.toLocaleString('pt-BR'); rep.draw(); });
            line.status = 'Êxito'; line.rows = n.toLocaleString('pt-BR'); total += n; ok++;
          } catch (e) { line.status = 'Erro'; line.message = e.message; bad++; }
          bar.set(pct(i + 1, sel.length), `${i + 1} de ${sel.length}`);
          rep.draw();
        }
        sum.textContent = `${ok} item(ns) copiado(s) com êxito, ${bad} com erro. ${total.toLocaleString('pt-BR')} linha(s) no total.`;
        sum.classList.toggle('error', bad > 0);
        if (c.destKind === 'db') studio.emit('objects-changed', { server: c.destServer, db: c.destDb, folder: 'tables' });
        w.setNext({ disabled: false, text: 'Fechar' });
      })();
    } },
  ];
  const w = wizard({ title: 'Assistente de Importação e Exportação do SQL Server', icon: 'backup', width: 900, height: 620, steps, ctx, server: s, db });
  return w.dlg.result;
}

/** Copia uma tabela/consulta para o destino. onProgress(linhasAteAgora). → total de linhas. */
async function copyOne(s, c, t, onProgress) {
  const sql = t.query ? c.query.trim().replace(/;+\s*$/, '') : `SELECT * FROM ${q2(t.schema, t.name)}`;
  const res = await studio.exec(s, sql, { db: c.db, maxRows: MAX_EXPORT_ROWS });
  const r = res.results?.[0];
  if (!r?.columns?.length) throw new Error('A consulta não devolveu um conjunto de resultados.');
  const { columns: cols, rows } = r;
  if (r.truncated) throw new Error('O resultado passou de ' + MAX_EXPORT_ROWS.toLocaleString('pt-BR') + ' linhas (limite do casStudio); filtre a consulta.');
  if (c.destKind === 'csv' || c.destKind === 'json') {
    const ext = c.destKind;
    const file = I.exportFileName('', String(t.dest).trim().replace(/\.(csv|json)$/i, ''), ext);
    const path = S_join(c.folder, file);
    try { await api.fsMkdir(c.folder); } catch { /* já existe */ }
    const text = c.destKind === 'csv' ? I.csvText(cols, rows, { delimiter: c.delimiter, header: c.header, bom: c.bom }) : I.jsonText(cols, rows);
    await studio.writeFile(path, text);
    onProgress(rows.length);
    return rows.length;
  }
  return copyToDb(c, t, cols, rows, onProgress);
}
const S_join = (dir, name) => (/[\\/]$/.test(dir) ? dir : dir + (dir.includes('\\') ? '\\' : '/')) + name;

const TYPE_MAP_NUM = new Set(['tinyint', 'smallint', 'int', 'bigint', 'bit', 'decimal', 'numeric', 'float', 'real', 'money', 'smallmoney']);
async function copyToDb(c, t, cols, rows, onProgress) {
  const dsv = c.destServer, ddb = c.destDb;
  const dschema = t.query ? 'dbo' : t.schema;
  const dname = String(t.dest).trim();
  const exists = await tableExists(dsv, ddb, dschema, dname);
  const colSpecs = cols.map((col) => ({ name: col.name, type: String(col.type), nullable: col.nullable !== false }));
  const typed = colSpecs.map((x) => ({ ...x, type: I.normalizeType(x.type.replace(/\s+identity$/i, '')) }));
  const literals = (row) => typed.map((col, j) => {
    const v = row[j];
    if (v == null) return 'NULL';
    const base = col.type.replace(/\(.*$/, '');
    if (base === 'bit') return v === '1' || /^true$/i.test(v) ? '1' : '0';
    if (TYPE_MAP_NUM.has(base)) return v;
    if (/^(binary|varbinary)/.test(base)) return /^0x[0-9a-f]*$/i.test(v) ? v : qs(v);
    return qs(v);
  });
  if (!exists && !c.createMissing) throw new Error(`A tabela de destino ${dschema}.${dname} não existe e a criação está desligada.`);
  return withConn(dsv, ddb, async (conn) => {
    const run = (sql) => studio.exec(dsv, sql, { conn, db: ddb });
    await run('SET XACT_ABORT ON; BEGIN TRANSACTION');
    try {
      if (!exists) await run(I.createTableSql(dschema, dname, typed.map((x) => ({ name: x.name, type: x.type, nullable: x.nullable, pk: false }))));
      else if (c.truncateFirst) await run(`DELETE FROM ${q2(dschema, dname)}`);
      let done = 0;
      for (let i = 0; i < rows.length; i += BATCH) {
        const chunk = rows.slice(i, i + BATCH).map(literals);
        for (const st of I.insertStatements(dschema, dname, typed.map((x) => x.name), chunk, BATCH)) await run(st);
        done += chunk.length; onProgress(done);
      }
      await run('COMMIT TRANSACTION');
      return rows.length;
    } catch (e) {
      try { await studio.exec(dsv, 'IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION', { conn, db: ddb, noThrow: true }); } catch { /* sem transação */ }
      throw e;
    }
  });
}
