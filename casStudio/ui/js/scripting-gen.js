// Núcleo puro (sem DOM, sem servidor) dos geradores de script: opções, quadro (USE/cabeçalho/SET) e lotes GO.
// Os geradores recebem metadados já lidos (scripting-meta.js) e devolvem listas de lotes (strings).
import { qn, scriptDate } from './sql.js';

/** Opções de script (Ferramentas > Opções > Pesquisador de Objetos > Scripts). Valores em studio.settings.scripting. */
export const SCRIPT_OPTIONS = [
  { key: 'includeUse', category: 'Geral', label: 'Gerar script de USE <banco de dados>', type: 'bool', default: true, description: 'Inclui USE [banco] no início do script.' },
  { key: 'headers', category: 'Geral', label: 'Incluir cabeçalhos descritivos', type: 'bool', default: true, description: 'Inclui o comentário "Object: ... Script Date: ..." antes de cada objeto.' },
  { key: 'checkExists', category: 'Geral', label: 'Verificar existência do objeto', type: 'bool', default: false, description: 'CREATE só se o objeto não existir (IF NOT EXISTS) e DROP IF EXISTS.' },
  { key: 'createOrAlter', category: 'Geral', label: 'Usar CREATE OR ALTER', type: 'bool', default: false, description: 'Em exibições, procedimentos, funções e gatilhos, escreve CREATE OR ALTER.' },
  { key: 'targetVersion', category: 'Geral', label: 'Script para a versão do servidor', type: 'select', options: ['SQL Server 2025', 'SQL Server 2022', 'SQL Server 2019', 'SQL Server 2017', 'SQL Server 2016'], default: 'SQL Server 2025', description: 'Versão de destino (informativa; o casSQL gera a sintaxe do SQL Server 2025).' },
  { key: 'scriptType', category: 'Geral', label: 'Tipos de dados para script', type: 'select', options: [['schema', 'Somente esquema'], ['data', 'Somente dados'], ['both', 'Esquema e dados']], default: 'schema', description: 'Usado pelo assistente Gerar Scripts.' },
  { key: 'dataBatchSize', category: 'Geral', label: 'Linhas por INSERT (dados)', type: 'number', default: 100, description: 'Quantas linhas cada INSERT ... VALUES contém ao gerar dados.' },
  { key: 'primaryKeys', category: 'Tabela/Exibição', label: 'Chaves primárias', type: 'bool', default: true, description: 'Inclui a chave primária.' },
  { key: 'uniqueKeys', category: 'Tabela/Exibição', label: 'Chaves exclusivas', type: 'bool', default: true, description: 'Inclui as restrições UNIQUE.' },
  { key: 'foreignKeys', category: 'Tabela/Exibição', label: 'Restrições de chave estrangeira', type: 'bool', default: true, description: 'Inclui as chaves estrangeiras.' },
  { key: 'checkConstraints', category: 'Tabela/Exibição', label: 'Restrições de verificação', type: 'bool', default: true, description: 'Inclui as restrições CHECK.' },
  { key: 'defaults', category: 'Tabela/Exibição', label: 'Restrições padrão (DEFAULT)', type: 'bool', default: true, description: 'Inclui as restrições DEFAULT.' },
  { key: 'indexes', category: 'Tabela/Exibição', label: 'Índices', type: 'bool', default: true, description: 'Inclui os índices não clusterizados.' },
  { key: 'triggers', category: 'Tabela/Exibição', label: 'Gatilhos', type: 'bool', default: true, description: 'Inclui os gatilhos da tabela.' },
  { key: 'statistics', category: 'Tabela/Exibição', label: 'Estatísticas', type: 'bool', default: false, description: 'Inclui as estatísticas criadas pelo usuário.' },
  { key: 'collation', category: 'Tabela/Exibição', label: 'Incluir collation', type: 'bool', default: false, description: 'Escreve COLLATE nas colunas cuja collation difere da do banco.' },
  { key: 'extendedProps', category: 'Tabela/Exibição', label: 'Propriedades estendidas', type: 'bool', default: true, description: 'Inclui sp_addextendedproperty.' },
  { key: 'permissions', category: 'Tabela/Exibição', label: 'Permissões em nível de objeto', type: 'bool', default: false, description: 'Inclui GRANT/DENY do objeto.' },
];

export const DEFAULT_OPTIONS = Object.fromEntries(SCRIPT_OPTIONS.map((o) => [o.key, o.default]));
export const withDefaults = (o) => ({ ...DEFAULT_OPTIONS, ...(o || {}) });

export const nl = (s) => String(s ?? '').replace(/\r\n?/g, '\n');
export const trimEnd = (s) => String(s ?? '').replace(/\s+$/, '');

/** Lotes → texto com "GO" em linha própria depois de cada lote (como o SSMS). */
export function joinBatches(list) {
  return list.filter((b) => b != null && String(b).trim() !== '').map((b) => trimEnd(b) + '\nGO\n').join('');
}

/** Quadro do objeto: USE, comentário "Object:", SET ANSI_NULLS/QUOTED_IDENTIFIER e o corpo.
 *  label: "Table", "StoredProcedure"... ; flags {ansiNulls, quotedId} (undefined = não escreve SET). */
export function frame(o, db, label, fullName, body, flags = {}) {
  const out = [];
  if (o.includeUse && db) out.push('USE ' + qn(db));
  let pending = o.headers ? `/****** Object:  ${label} ${fullName}    Script Date: ${scriptDate(o.now)} ******/` : '';
  const push = (b) => { out.push(pending ? pending + '\n' + b : b); pending = ''; };
  if (flags.ansiNulls != null) push('SET ANSI_NULLS ' + (flags.ansiNulls ? 'ON' : 'OFF'));
  if (flags.quotedId != null) push('SET QUOTED_IDENTIFIER ' + (flags.quotedId ? 'ON' : 'OFF'));
  for (const b of body) if (b != null && String(b).trim() !== '') push(b);
  return out;
}

/** Quadro só com USE (SELECT/INSERT/UPDATE/DELETE/EXEC não têm cabeçalho "Object:"). */
export function frameDml(o, db, body) {
  const out = [];
  if (o.includeUse && db) out.push('USE ' + qn(db));
  for (const b of body) out.push(b);
  return out;
}

export const SCRIPT_KINDS = ['table', 'view', 'procedure', 'function', 'trigger', 'sequence', 'synonym', 'type', 'schema', 'user', 'role', 'login', 'database', 'job', 'index', 'key', 'constraint', 'statistic', 'default'];

/** Tipo canônico do objeto a partir de {type, kind, objectType}: 'TABLE', 'U', 'StoredProcedure'... → 'table'. */
export function normKind(obj) {
  const raw = String(obj?.kind || obj?.type || '').toLowerCase().replace(/[_\s]+/g, '-');
  const map = {
    table: 'table', 'user-table': 'table', u: 'table', view: 'view', v: 'view',
    procedure: 'procedure', 'stored-procedure': 'procedure', storedprocedure: 'procedure', userdefinedfunction: 'function', userdefinedtype: 'type', p: 'procedure', 'sql-stored-procedure': 'procedure',
    function: 'function', 'user-defined-function': 'function', fn: 'function', if: 'function', tf: 'function', 'scalar-function': 'function',
    trigger: 'trigger', tr: 'trigger', sequence: 'sequence', so: 'sequence', synonym: 'synonym', sn: 'synonym',
    type: 'type', 'user-defined-type': 'type', 'table-type': 'type', tt: 'type', schema: 'schema', user: 'user', role: 'role', 'database-role': 'role',
    login: 'login', database: 'database', job: 'job', index: 'index', key: 'key', constraint: 'constraint', statistic: 'statistic', statistics: 'statistic',
    default: 'default',
  };
  const k = map[raw];
  if (k) return k;
  const ot = String(obj?.objectType || '').toUpperCase();
  return { U: 'table', V: 'view', P: 'procedure', FN: 'function', IF: 'function', TF: 'function', TR: 'trigger', SO: 'sequence', SN: 'synonym', TT: 'type' }[ot] || raw;
}

/** Ordena tabelas para que as referenciadas por FK venham antes. keys = ["schema.nome"]; edges = [{from, to}] (from referencia to).
 *  Ciclos e autorreferências são ignorados (mantêm a ordem alfabética). */
export function orderByDependency(keys, edges) {
  const set = new Set(keys);
  const deps = new Map(keys.map((k) => [k, new Set()]));
  for (const e of edges) if (e.from !== e.to && set.has(e.from) && set.has(e.to)) deps.get(e.from).add(e.to);
  const out = [], state = new Map();
  const visit = (k) => {
    if (state.get(k)) return;
    state.set(k, 1);
    for (const d of [...deps.get(k)].sort()) visit(d);
    out.push(k);
  };
  for (const k of [...keys].sort()) visit(k);
  return out;
}
