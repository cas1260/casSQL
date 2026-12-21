// Funções puras do planejador, dos modelos e das soluções (sem DOM: carregam em Node para os testes).
// Dono: agente PLAN. planview.js, templates.js e solution.js reexportam o que o contrato do README pede.


/** Número como o SSMS: inteiros sem casas; frações com até 6 casas, sem zeros à direita. */
export function fmtNum(n, max = 6) {
  if (n == null || n === '' || Number.isNaN(Number(n))) return '';
  const v = Number(n);
  if (Number.isInteger(v)) return String(v);
  return v.toFixed(max).replace(/0+$/, '').replace(/\.$/, '') || '0';
}
/** Custos do otimizador: 7 casas (0.0032831). */
export const fmtCost = (n) => (n == null ? '' : fmtNum(n, 7));
/** Linhas estimadas: arredonda quando >= 1 (o SSMS mostra 1, 10000, 3.5...). */
export const fmtRows = (n) => (n == null ? '' : Number(n) >= 100 ? String(Math.round(n)) : fmtNum(n, 4));
/** Percentual inteiro: "37 %". */
export const fmtPct = (p) => `${Math.round(Number(p) || 0)} %`;
export function fmtBytes(n) {
  n = Number(n) || 0;
  if (n < 1024) return `${Math.round(n)} B`;
  if (n < 1048576) return `${(n / 1024).toFixed(n < 10240 ? 1 : 0)} KB`;
  return `${(n / 1048576).toFixed(1)} MB`;
}

/** Espessura da seta (px), proporcional ao logaritmo das linhas estimadas. */
export function arrowWidth(rows) {
  const r = Math.max(1, Number(rows) || 1);
  return Math.min(12, Math.max(1, 1 + Math.log10(r) * 1.6));
}

/** `[db].[dbo].[Tabela].[Indice]` → `[Tabela].[Indice]` (como o SSMS); outros nomes ficam como estão. */
export function shortObject(obj) {
  if (!obj) return '';
  const parts = String(obj).split('].[');
  if (parts.length >= 3 && obj.startsWith('[')) return '[' + parts.slice(2).join('].[');
  return String(obj);
}

/** Texto do nome do operador no nó: "Nested Loops" + "(Inner Join)". */
export function nodeTitle(n) {
  const sub = ['Nested Loops', 'Hash Match', 'Merge Join', 'Sort', 'Stream Aggregate', 'Compute Scalar', 'Sequence Project'];
  const l = n.logical_op || '';
  if (sub.includes(n.op) && l && l.toLowerCase() !== n.op.toLowerCase() && n.op !== 'Compute Scalar') return [n.op, `(${l})`];
  return [n.op];
}

/**
 * Posição dos nós. Raiz à esquerda, filhos à direita; o primeiro filho fica na mesma linha do pai
 * (como no SSMS) e os demais descem. → {nodes:[{node, depth, row, x, y, parent}], edges:[{from, to}], width, height}
 */
export function layoutPlan(root, o = {}) {
  const { nodeW = 168, nodeH = 92, gapX = 62, gapY = 16, pad = 14 } = o;
  const nodes = [];
  const edges = [];
  let row = 0;
  const visit = (n, depth, parent) => {
    const e = { node: n, depth, parent, row: 0, x: 0, y: 0, w: nodeW, h: nodeH };
    nodes.push(e);
    const kids = n.children || [];
    if (!kids.length) e.row = row++;
    kids.forEach((c, i) => {
      const ce = visit(c, depth + 1, e);
      if (i === 0) e.row = ce.row;
      edges.push({ from: e, to: ce });
    });
    e.x = pad + depth * (nodeW + gapX);
    e.y = pad + e.row * (nodeH + gapY);
    return e;
  };
  visit(root, 0, null);
  const maxDepth = Math.max(...nodes.map((n) => n.depth));
  return {
    nodes, edges,
    width: pad * 2 + (maxDepth + 1) * nodeW + maxDepth * gapX,
    height: pad * 2 + Math.max(1, row) * nodeH + Math.max(0, row - 1) * gapY,
  };
}

/** Caminho da seta: sai da esquerda do filho e chega à direita do pai (dados fluem da direita para a esquerda). */
export function edgePath(edge) {
  const { from: p, to: c } = edge;
  const x1 = c.x, y1 = c.y + c.h * 0.36;
  const x2 = p.x + p.w, y2 = p.y + p.h * 0.36;
  const mx = x2 + (x1 - x2) / 2;
  return { d: `M${x1} ${y1} H${mx} V${y2} H${x2}`, x2, y2 };
}

const DESCR = {
  'Clustered Index Scan': 'Examina o índice clusterizado, percorrendo todas as linhas (ou as que atendem ao predicado).',
  'Clustered Index Seek': 'Usa a capacidade de busca do índice clusterizado para ler só as linhas necessárias.',
  'Index Scan': 'Examina um índice não clusterizado inteiro.',
  'Index Seek': 'Usa a capacidade de busca de um índice não clusterizado para ler só as linhas necessárias.',
  'Table Scan': 'Examina todas as linhas da tabela (heap, sem índice clusterizado).',
  'Key Lookup': 'Usa a chave do índice clusterizado para obter da tabela as colunas que o índice não contém.',
  'RID Lookup': 'Usa o RID para obter da tabela (heap) as colunas que o índice não contém.',
  'Nested Loops': 'Para cada linha da entrada externa, procura as linhas correspondentes na entrada interna.',
  'Hash Match': 'Constrói uma tabela de hash com a primeira entrada e a consulta com cada linha da segunda.',
  'Merge Join': 'Junta duas entradas já ordenadas pela chave, avançando nas duas em paralelo.',
  'Sort': 'Ordena as linhas recebidas.',
  'Top': 'Devolve apenas as primeiras linhas da entrada.',
  'Compute Scalar': 'Calcula um valor escalar a partir das colunas da linha.',
  'Stream Aggregate': 'Agrupa linhas já ordenadas pela chave de agrupamento e calcula os agregados.',
  'Filter': 'Descarta as linhas que não atendem ao predicado.',
  'Concatenation': 'Concatena várias entradas em uma só (UNION ALL).',
  'Constant Scan': 'Produz uma ou mais linhas constantes, sem ler tabela.',
  'Segment': 'Divide a entrada em grupos (partições de função de janela).',
  'Sequence Project': 'Calcula funções de janela (ROW_NUMBER, RANK...).',
  'Table Valued Function': 'Executa uma função com valor de tabela.',
  'Table Spool': 'Guarda as linhas em uma tabela de trabalho para reutilizá-las.',
  SELECT: 'Devolve o resultado da consulta ao cliente.',
  INSERT: 'Insere linhas em uma tabela.',
  UPDATE: 'Atualiza linhas de uma tabela.',
  DELETE: 'Exclui linhas de uma tabela.',
  MERGE: 'Aplica inserções, atualizações e exclusões em uma tabela a partir de uma origem.',
  'SELECT INTO': 'Cria uma tabela com o resultado da consulta.',
};
export function opDescription(op) {
  if (DESCR[op]) return DESCR[op];
  if (/Insert$/.test(op)) return 'Insere linhas na tabela ou no índice.';
  if (/Update$/.test(op)) return 'Atualiza linhas da tabela ou do índice.';
  if (/Delete$/.test(op)) return 'Exclui linhas da tabela ou do índice.';
  return 'Instrução sem plano de execução: o servidor executa diretamente, sem leitura de dados.';
}

/** Linhas [rótulo, valor] do tooltip (sem as vazias). */
export function tooltipRows(n) {
  const rows = [];
  const add = (k, v) => { if (v !== '' && v != null) rows.push([k, v]); };
  add('Operação Física', n.op);
  add('Operação Lógica', n.logical_op);
  if (n.actual_rows != null) add('Número real de linhas', String(n.actual_rows));
  add('Número estimado de linhas', fmtRows(n.est_rows));
  if (n.est_cost || n.est_io || n.est_cpu) {
    add('Custo estimado de E/S', fmtCost(n.est_io));
    add('Custo estimado de CPU', fmtCost(n.est_cpu));
    add('Número estimado de execuções', fmtNum(n.executions ?? 1));
    add('Custo estimado do operador', `${fmtCost(n.est_cost)} (${fmtPct(n.cost_pct)})`);
    add('Custo estimado da subárvore', fmtCost(n.subtree_cost ?? n.est_cost));
  }
  if (n.avg_row_size) add('Tamanho estimado da linha', `${n.avg_row_size} B`);
  if (n.ordered) add('Ordenado', 'True');
  if (n.scan_direction && n.ordered) add('Direção da varredura', n.scan_direction);
  add('ID do nó', String(n.id));
  if (n.object) add('Objeto', n.object);
  if (n.seek_predicate) add('Predicado de busca', n.seek_predicate);
  if (n.predicate) add('Predicado', n.predicate);
  if (n.output?.length) add('Lista de saída', n.output.join(', '));
  return rows;
}

/** Itens do propertyGrid (janela Propriedades) de um nó. */
export function nodeProperties(n) {
  const it = (name, value, description = '') => ({ category: 'Diversos', name, value, description });
  const out = [
    it('Operação Física', n.op, opDescription(n.op)),
    it('Operação Lógica', n.logical_op),
    it('Modo de Execução Estimado', 'Row'),
  ];
  if (n.actual_rows != null) out.push(it('Número Real de Linhas', n.actual_rows));
  out.push(
    it('Número Estimado de Linhas', fmtRows(n.est_rows)),
    it('Número Estimado de Execuções', fmtNum(n.executions ?? 1)),
    it('Custo Estimado do Operador', `${fmtCost(n.est_cost)} (${fmtPct(n.cost_pct)})`),
    it('Custo Estimado de E/S', fmtCost(n.est_io)),
    it('Custo Estimado de CPU', fmtCost(n.est_cpu)),
    it('Custo Estimado da Subárvore', fmtCost(n.subtree_cost ?? n.est_cost)),
    it('Tamanho Estimado da Linha', n.avg_row_size ? `${n.avg_row_size} B` : ''),
    it('Ordenado', n.ordered ? 'True' : 'False'),
    it('ID do Nó', n.id),
  );
  if (n.object) out.push(it('Objeto', n.object));
  if (n.seek_predicate) out.push(it('Predicado de Busca', n.seek_predicate));
  if (n.predicate) out.push(it('Predicado', n.predicate));
  if (n.args) out.push(it('Argumentos', n.args));
  if (n.output?.length) out.push(it('Lista de Saída', n.output.join(', ')));
  if (n.warnings?.length) out.push(it('Avisos', n.warnings.join(' | ')));
  return out;
}

/** Texto copiável de um nó (Copiar). */
export function nodeText(n) {
  return [n.op, ...tooltipRows(n).map(([k, v]) => `${k}: ${v}`)].join('\n');
}

/** Resumo por instrução: percentual relativo ao lote (usa o do backend; senão calcula pelo custo). */
export function planCosts(plans) {
  const byBatch = new Map();
  for (const p of plans) {
    const c = Number(p.cost ?? p.root?.subtree_cost ?? 0);
    byBatch.set(p.batch, (byBatch.get(p.batch) || 0) + c);
  }
  return plans.map((p) => {
    if (p.cost_pct_batch != null) return Number(p.cost_pct_batch);
    const total = byBatch.get(p.batch) || 0;
    return total > 0 ? (Number(p.cost ?? p.root?.subtree_cost ?? 0) / total) * 100 : 0;
  });
}


/** Chave do ícone para um operador físico. */
export function opIconKey(op) {
  const o = String(op || '');
  if (/Lookup$/.test(o)) return 'lookup';
  if (/Seek$/.test(o)) return 'seek';
  if (/Scan$/.test(o) && o !== 'Constant Scan') return 'scan';
  if (o === 'Constant Scan') return 'constant';
  if (o === 'Nested Loops') return 'nl';
  if (o === 'Hash Match') return 'hash';
  if (o === 'Merge Join') return 'merge';
  if (o === 'Sort') return 'sort';
  if (o === 'Top') return 'top';
  if (o === 'Compute Scalar' || o === 'Sequence Project') return 'compute';
  if (o === 'Stream Aggregate') return 'aggregate';
  if (o === 'Filter') return 'filter';
  if (o === 'Concatenation') return 'concat';
  if (o === 'Table Spool') return 'spool';
  if (o === 'Segment') return 'segment';
  if (o === 'Table Valued Function') return 'func';
  if (/(Insert|Update|Delete)$/.test(o) || o === 'MERGE') return 'dml';
  if (['SELECT', 'INSERT', 'UPDATE', 'DELETE', 'SELECT INTO'].includes(o)) return 'select';
  return 'stmt';
}


// ---------------------------------------------------------------------------------------------
// Modelos: parâmetros no formato SSMS `<nome, tipo, valor_padrão>`
// ---------------------------------------------------------------------------------------------

/** Tenta casar um parâmetro em `text[i]` (que é '<'). → {name, type, value, start, end} | null.
 *  Nome e tipo não têm `<`, `>` nem quebra de linha; o valor vai até o `>` que fecha o parâmetro
 *  (admite vírgulas, `<=`, `<>` e `<...>` aninhados; se não fechar equilibrado, vai até o 1º `>` da linha). */
export function matchParam(text, i) {
  if (text[i] !== '<') return null;
  const bad = /[<>\r\n]/;
  let j = i + 1;
  const c1 = text.indexOf(',', j);
  if (c1 < 0) return null;
  const name = text.slice(j, c1);
  if (!name.trim() || bad.test(name)) return null;
  const c2 = text.indexOf(',', c1 + 1);
  if (c2 < 0) return null;
  const type = text.slice(c1 + 1, c2);
  if (bad.test(type)) return null;
  j = c2 + 1;
  const eol = (() => { const k = text.slice(j).search(/[\r\n]/); return k < 0 ? text.length : j + k; })();
  let depth = 1, k = j, end = -1;
  while (k < eol) {
    const ch = text[k];
    if (ch === '<') {
      if (text[k + 1] === '=' || text[k + 1] === '>') { k += 2; continue; }
      depth++;
    } else if (ch === '>') {
      depth--;
      if (depth === 0) { end = k; break; }
    }
    k++;
  }
  if (end < 0) {
    const f = text.indexOf('>', j);
    if (f < 0 || f > eol) return null;
    end = f;
  }
  return { name: name.trim(), type: type.trim(), value: text.slice(j, end).trim(), start: i, end: end + 1 };
}

/** Todas as ocorrências de parâmetros, em ordem. */
export function parseTemplateParams(text) {
  const out = [];
  const s = String(text ?? '');
  for (let i = 0; i < s.length; i++) {
    if (s[i] !== '<') continue;
    const m = matchParam(s, i);
    if (m) { out.push(m); i = m.end - 1; }
  }
  return out;
}

/** Parâmetros únicos por nome (case-insensitive), com o tipo e o valor padrão da 1ª ocorrência. */
export function uniqueTemplateParams(text) {
  const seen = new Map();
  for (const p of parseTemplateParams(text)) {
    const k = p.name.toLowerCase();
    if (!seen.has(k)) seen.set(k, { name: p.name, type: p.type, value: p.value, count: 1 });
    else seen.get(k).count++;
  }
  return [...seen.values()];
}

/** Substitui cada `<nome, tipo, padrão>` pelo valor de `values[nome]` (sem valor informado → usa o padrão). */
export function applyTemplateParams(text, values = {}) {
  const s = String(text ?? '');
  const map = new Map(Object.entries(values).map(([k, v]) => [k.toLowerCase(), v]));
  let out = '', last = 0;
  for (const p of parseTemplateParams(s)) {
    out += s.slice(last, p.start);
    const v = map.get(p.name.toLowerCase());
    out += v == null ? p.value : v;
    last = p.end;
  }
  return out + s.slice(last);
}

/** Texto do modelo com os padrões já aplicados (usado em "Abrir": o SSMS abre o modelo cru; aqui só para pré-visualizar). */
export const templateWithDefaults = (text) => applyTemplateParams(text, {});

/** Filtra a lista de modelos por texto (nome, categoria e conteúdo). */
export function filterTemplates(list, query) {
  const q = String(query || '').trim().toLowerCase();
  if (!q) return list;
  const words = q.split(/\s+/);
  return list.filter((t) => {
    const hay = `${t.category} ${t.name}`.toLowerCase();
    return words.every((w) => hay.includes(w));
  });
}

/** Agrupa modelos por categoria mantendo a ordem de `order` e depois as demais em ordem alfabética. */
export function groupByCategory(list, order = []) {
  const m = new Map();
  for (const t of list) {
    if (!m.has(t.category)) m.set(t.category, []);
    m.get(t.category).push(t);
  }
  const cats = [...m.keys()].sort((a, b) => {
    const ia = order.indexOf(a), ib = order.indexOf(b);
    if (ia >= 0 && ib >= 0) return ia - ib;
    if (ia >= 0) return -1;
    if (ib >= 0) return 1;
    return a.localeCompare(b, 'pt-BR');
  });
  return cats.map((c) => [c, m.get(c).slice().sort((a, b) => a.name.localeCompare(b.name, 'pt-BR'))]);
}

// ---------------------------------------------------------------------------------------------
// Soluções (.cassln) e projetos (.casproj)
// ---------------------------------------------------------------------------------------------

/** Separador do caminho: o 1º que aparecer; "/" se não houver nenhum. */
export const sepOf = (p) => (/[\\/]/.exec(String(p ?? ''))?.[0] === '\\' ? '\\' : '/');
export const baseName = (p) => String(p ?? '').replace(/[\\/]+$/, '').split(/[\\/]/).pop();
export function dirName(p) {
  const s = String(p ?? '').replace(/[\\/]+$/, '');
  const i = Math.max(s.lastIndexOf('/'), s.lastIndexOf('\\'));
  if (i < 0) return '';
  if (i === 0) return s[0];
  if (i === 2 && /^[A-Za-z]:/.test(s)) return s.slice(0, 3);
  return s.slice(0, i);
}
export function joinPath(base, ...parts) {
  const sep = sepOf(base);
  let out = String(base ?? '').replace(/[\\/]+$/, '');
  for (const p of parts) {
    const q = String(p).replace(/^[\\/]+|[\\/]+$/g, '');
    if (!q) continue;
    out += sep + q.replace(/[\\/]/g, sep);
  }
  return out;
}
const norm = (p) => String(p).replace(/\\/g, '/').replace(/\/+$/, '');
/** Caminho de `file` relativo à pasta `dir` (com "/" como separador, ou o caminho absoluto se estiver em outra unidade).
 *  Caminhos com letra de unidade (Windows) são comparados sem diferenciar maiúsculas. */
export function relPath(dir, file) {
  const d = norm(dir).split('/'), f = norm(file).split('/');
  const win = /^[A-Za-z]:$/.test(d[0]);
  const same = win ? (a, b) => a.toLowerCase() === b.toLowerCase() : (a, b) => a === b;
  if (win && !same(d[0], f[0])) return String(file);
  let i = 0;
  while (i < d.length && i < f.length - 1 && same(d[i], f[i])) i++;
  const ups = d.length - i;
  const out = [...Array(ups).fill('..'), ...f.slice(i)];
  return out.join('/');
}

/** Caminho absoluto a partir de `dir` + `rel` (aceita "..", "." e caminhos já absolutos). */
export function absPath(dir, rel) {
  const r = String(rel ?? '');
  if (/^([A-Za-z]:[\\/]|[\\/])/.test(r)) return r;
  const sep = sepOf(dir);
  const parts = norm(dir).split('/');
  for (const seg of r.split(/[\\/]+/)) {
    if (!seg || seg === '.') continue;
    if (seg === '..') { if (parts.length > 1) parts.pop(); } else parts.push(seg);
  }
  return parts.join(sep);
}

/** Remove caracteres inválidos em nomes de arquivo. */
export const safeFileName = (s) => String(s ?? '').replace(/[<>:"/\\|?*\x00-\x1f]/g, '_').replace(/[. ]+$/, '').trim();

/** "SQLQuery1.sql", "SQLQuery2.sql"... → primeiro nome livre. */
export function uniqueName(existing, base, ext) {
  const have = new Set(existing.map((x) => String(x).toLowerCase()));
  for (let i = 1; i < 10000; i++) {
    const n = `${base}${i}${ext}`;
    if (!have.has(n.toLowerCase())) return n;
  }
  return `${base}${Date.now()}${ext}`;
}

export const newSolution = (name) => ({ name, projects: [] });
export const newProject = (name) => ({ name, connections: [], queries: [], misc: [] });

function parseJson(text, what) {
  let o;
  try { o = JSON.parse(String(text).replace(/^\uFEFF/, '')); } catch (e) { throw new Error(`${what} inválido: ${e.message}`); }
  if (!o || typeof o !== 'object' || Array.isArray(o)) throw new Error(`${what} inválido: esperado um objeto JSON.`);
  return o;
}

/** Lê e valida o conteúdo de um .cassln. */
export function parseSolution(text) {
  const o = parseJson(text, 'Arquivo de solução');
  const projects = (Array.isArray(o.projects) ? o.projects : [])
    .filter((p) => p && typeof p.path === 'string' && p.path)
    .map((p) => ({ name: String(p.name || baseName(p.path)), path: p.path }));
  return { name: String(o.name || 'Solução'), projects };
}

/** Lê e valida o conteúdo de um .casproj. */
export function parseProject(text) {
  const o = parseJson(text, 'Arquivo de projeto');
  const strs = (a) => (Array.isArray(a) ? a.filter((x) => typeof x === 'string' && x) : []);
  const connections = (Array.isArray(o.connections) ? o.connections : [])
    .filter((c) => c && c.host)
    .map((c) => ({ name: String(c.name || `${c.host}${c.port && Number(c.port) !== 1433 ? ',' + c.port : ''}`), host: String(c.host), port: Number(c.port) || 1433, user: String(c.user ?? ''), database: String(c.database || 'master'),
      ...(c.auth_method === 'windows' ? { auth_method: 'windows', ca_cert: String(c.ca_cert || '') } : {}) }));
  return { name: String(o.name || 'Projeto'), connections, queries: strs(o.queries), misc: strs(o.misc) };
}

export const stringifySolution = (s) => JSON.stringify({ name: s.name, projects: s.projects.map((p) => ({ name: p.name, path: p.path })) }, null, 2) + '\n';
/** Só grava os campos conhecidos de cada conexão: senha nunca vai para o disco. */
export const stringifyProject = (p) => JSON.stringify({
  name: p.name,
  connections: p.connections.map((c) => ({ name: c.name, host: c.host, port: c.port, user: c.user, database: c.database,
    ...(c.auth_method === 'windows' ? { auth_method: 'windows', ca_cert: c.ca_cert || '' } : {}) })),
  queries: p.queries,
  misc: p.misc,
}, null, 2) + '\n';

/** Mesma conexão (host, porta, usuário e banco)? */
export const sameConnection = (a, b) =>
  String(a.host).toLowerCase() === String(b.host).toLowerCase() && Number(a.port || 1433) === Number(b.port || 1433)
  && String(a.user || '').toLowerCase() === String(b.user || '').toLowerCase() && String(a.database || 'master').toLowerCase() === String(b.database || 'master').toLowerCase()
  && (a.auth_method || 'sql') === (b.auth_method || 'sql');
