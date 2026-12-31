// Funções puras (sem DOM) do Monitor de Atividades, Visualizador de Log, relatórios e Profiler. Dono: ADMIN-SRV.
import { qn, qs } from '../sql.js';

const pad = (n, w = 2) => String(n).padStart(w, '0');

/** CSV RFC 4180 (CRLF, BOM fica a cargo de quem grava). columns: [string|{title}] */
export function csv(columns, rows) {
  const f = (v) => (v == null ? '' : /[",\r\n]/.test(String(v)) ? '"' + String(v).replace(/"/g, '""') + '"' : String(v));
  const head = columns.map((c) => f(typeof c === 'string' ? c : c.title ?? c.name));
  return [head, ...rows.map((r) => r.map(f))].map((l) => l.join(',')).join('\r\n') + '\r\n';
}

/** '2026-12-01 21:36:54.363' | ISO → '01/12/2026 21:36:54'. Texto desconhecido volta como veio. */
export function fmtLogDate(v) {
  if (v == null || v === '') return '';
  const m = /^(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2}):(\d{2})/.exec(String(v));
  return m ? `${m[3]}/${m[2]}/${m[1]} ${m[4]}:${m[5]}:${m[6]}` : String(v);
}

/** Texto de data/hora → ms (UTC se tiver fuso; local se não). NaN se inválido. Aceita frações com mais de 3 dígitos. */
export function isoToMs(v) {
  if (v == null) return NaN;
  let s = String(v).trim().replace(' ', 'T').replace(/(\.\d{3})\d+/, '$1');
  if (!/[zZ]|[+-]\d{2}:?\d{2}$/.test(s) && !/T/.test(s)) s += 'T00:00:00';
  return Date.parse(s);
}

export function fmtNum(n, digits = 0) {
  if (n == null || n === '' || Number.isNaN(Number(n))) return '';
  return Number(n).toLocaleString('pt-BR', { minimumFractionDigits: digits, maximumFractionDigits: digits });
}

// --- correlação sql_handle × sql_sample ---------------------------------------------------------
// O casSQL monta sql_handle = 0x02000000 + FNV-1a64(texto do lote, LE) + request_id; sql_hash de dm_exec_query_stats usa
// outra normalização. Dá para achar o texto de um pedido em execução quando o mesmo lote já terminou antes.
export function fnv1a64(text) {
  let h = 0xcbf29ce484222325n;
  for (const b of new TextEncoder().encode(String(text))) h = BigInt.asUintN(64, (h ^ BigInt(b)) * 0x100000001b3n);
  return h;
}
export const fnvHex = (text) => fnv1a64(text).toString(16).padStart(16, '0');

/** '0x02000000' + 8 bytes LE do hash + ... → hash em hex (16 dígitos) ou null. */
export function handleHash(handle) {
  const m = /^0x[0-9a-f]{8}((?:[0-9a-f]{2}){8})/i.exec(String(handle ?? ''));
  if (!m) return null;
  return m[1].match(/../g).reverse().join('').toLowerCase();
}

/** Texto conhecido para um sql_handle: procura em stats [{sql_sample}] um lote com o mesmo hash. */
export function textForHandle(handle, stats) {
  const h = handleHash(handle);
  if (!h) return null;
  for (const s of stats) {
    const t = s.sql_sample ?? '';
    if (fnvHex(t) === h || fnvHex(t + '\n') === h) return t;
  }
  return null;
}

// --- conexões próprias do Monitor/Profiler (lista em sessionStorage 'casstudio.monitorConns') -------
// Entrada = {conn, token}. O id de conexão só vale para o processo do backend que o criou (a numeração recomeça em 1);
// por isso só se desconhece o que for do token atual, para nunca fechar a conexão de outro (ex.: Pesquisador de Objetos).
export function parseConnList(raw) {
  try {
    const v = JSON.parse(raw || '[]');
    return Array.isArray(v) ? v.filter((x) => x && Number.isInteger(x.conn) && typeof x.token === 'string') : [];
  } catch { return []; }
}
export const addConn = (list, conn, token) => [...list.filter((x) => !(x.conn === conn && x.token === token)), { conn, token }];
export const removeConn = (list, conn, token) => list.filter((x) => !(x.conn === conn && x.token === token));
/** Na carga do módulo: reap = conexões do token atual a desconectar; drop = entradas de outro backend, só descartadas. */
export function staleConns(list, token) {
  return { reap: list.filter((x) => x.token === token).map((x) => x.conn), drop: list.filter((x) => x.token !== token).length };
}

// --- taxas e gráficos ---------------------------------------------------------------------------
/** Variação por segundo de um contador cumulativo; se o contador zerou (cur < prev) assume que recomeçou de 0. */
export function perSecond(prev, cur, dtMs) {
  if (prev == null || cur == null || !(dtMs > 0)) return 0;
  const d = Number(cur) >= Number(prev) ? Number(cur) - Number(prev) : Number(cur);
  return d * 1000 / dtMs;
}

export function pushRolling(arr, v, max = 60) {
  arr.push(v);
  while (arr.length > max) arr.shift();
  return arr;
}

/** Escala "bonita" do eixo Y: 1/2/5 × 10^k acima do maior valor. → {max, ticks:[0, max/2, max]} */
export function chartScale(values, { fixedMax = null, minMax = 1 } = {}) {
  if (fixedMax) return { max: fixedMax, ticks: [0, fixedMax / 2, fixedMax] };
  const top = Math.max(minMax, ...values.filter((v) => Number.isFinite(v)), 0);
  const p = Math.pow(10, Math.floor(Math.log10(top)));
  const max = [1, 2, 5, 10].map((k) => k * p).find((m) => m >= top) ?? 10 * p;
  return { max, ticks: [0, max / 2, max] };
}

/** Solicitações em Lotes/s: usa o contador `Batch Requests/sec` quando o servidor o alimenta (valor > 0);
 *  senão estima pela variação da soma de execution_count de dm_exec_query_stats. → {value, estimated} */
export function batchRate(prev, cur, dtMs) {
  if (!prev) return { value: 0, estimated: !(cur.counter > 0) };
  if (cur.counter > 0 || prev.counter > 0) return { value: perSecond(prev.counter, cur.counter, dtMs), estimated: false };
  return { value: perSecond(prev.stats, cur.stats, dtMs), estimated: true };
}

/** % de CPU estimado (o casSQL não expõe CPU): pedidos ativos ÷ CPUs, no máximo 100. */
export const cpuEstimate = (activeRequests, cpus) => Math.min(100, Math.max(0, (Number(activeRequests) || 0) / Math.max(1, Number(cpus) || 1) * 100));

// --- esperas ------------------------------------------------------------------------------------
const WAIT_RULES = [
  ['Backup', /^(BACKUP|DISKIO_SUSPEND)/], ['E/S de Buffer', /^(PAGEIOLATCH_|IO_COMPLETION|ASYNC_IO_COMPLETION)/],
  ['Trava de Buffer', /^PAGELATCH_/], ['Compilação', /^(RESOURCE_SEMAPHORE_QUERY_COMPILE|SQLTRACE_)/],
  ['CPU', /^(SOS_SCHEDULER_YIELD|CPU)/], ['Trava', /^LATCH_/], ['Bloqueio', /^LCK_M_/],
  ['Log', /^(WRITELOG|LOGBUFFER|LOGMGR|LOGPOOL)/], ['Memória', /^(RESOURCE_SEMAPHORE|CMEMTHREAD)/],
  ['E/S de Rede', /^(ASYNC_NETWORK_IO|NET_WAITFOR_PACKET|NETWORK_IO)/], ['Paralelismo', /^(CXPACKET|CXCONSUMER|EXCHANGE)/],
  ['Replicação', /^(REPL|HADR_)/], ['Service Broker', /^BROKER_/], ['SQL CLR', /^CLR_/], ['Transação', /^(TRANSACTION|DTC|XACT)/],
  ['Thread de Trabalho', /^THREADPOOL/],
];
export const waitCategory = (type) => WAIT_RULES.find(([, re]) => re.test(String(type ?? '').toUpperCase()))?.[0] ?? 'Outros';

/** rows de dm_os_wait_stats → Map categoria → {ms, count, signal} (todas as categorias presentes, mesmo com 0). */
export function aggregateWaits(rows) {
  const out = new Map();
  for (const r of rows) {
    const k = waitCategory(r.wait_type);
    const a = out.get(k) || { ms: 0, count: 0, signal: 0 };
    a.ms += Number(r.wait_time_ms) || 0;
    a.count += Number(r.waiting_tasks_count) || 0;
    a.signal += Number(r.signal_wait_time_ms) || 0;
    out.set(k, a);
  }
  return out;
}

/** Duas agregações → linhas {category, msPerSec, tasksPerSec, cumulativeSec, cumulativeCount}. */
export function waitDeltas(prevAgg, curAgg, dtMs) {
  return [...curAgg].map(([category, c]) => {
    const p = prevAgg?.get(category);
    return {
      category,
      msPerSec: p ? perSecond(p.ms, c.ms, dtMs) : 0,
      tasksPerSec: p ? perSecond(p.count, c.count, dtMs) : 0,
      cumulativeSec: c.ms / 1000,
      cumulativeCount: c.count,
    };
  }).sort((a, b) => b.msPerSec - a.msPerSec || b.cumulativeSec - a.cumulativeSec || a.category.localeCompare(b.category));
}

// --- tabelas ------------------------------------------------------------------------------------
const cmp = (a, b) => {
  if (a == null && b == null) return 0;
  if (a == null) return -1;
  if (b == null) return 1;
  const na = Number(a), nb = Number(b);
  if (a !== '' && b !== '' && !Number.isNaN(na) && !Number.isNaN(nb)) return na - nb;
  return String(a).localeCompare(String(b), 'pt-BR', { numeric: true, sensitivity: 'base' });
};
export function sortRows(rows, key, dir = 'asc') {
  if (!key) return rows.slice();
  const s = dir === 'desc' ? -1 : 1;
  return rows.map((r, i) => [r, i]).sort((x, y) => s * cmp(x[0][key], y[0][key]) || x[1] - y[1]).map((x) => x[0]);
}
export function distinctValues(rows, key) {
  return [...new Set(rows.map((r) => (r[key] == null ? '' : String(r[key]))))].sort((a, b) => cmp(a, b));
}
/** filters: {coluna: valor}; valor vazio/undefined = sem filtro. */
export function filterRows(rows, filters) {
  const act = Object.entries(filters || {}).filter(([, v]) => v !== '' && v != null);
  return act.length ? rows.filter((r) => act.every(([k, v]) => String(r[k] ?? '') === v)) : rows;
}

/** Sessões bloqueadoras raiz: bloqueiam alguém e não estão bloqueadas. → Set de session_id */
export function headBlockers(rows) {
  const blocked = new Set(rows.filter((r) => Number(r.blocking_session_id) > 0).map((r) => Number(r.blocking_session_id)));
  return new Set(rows.filter((r) => blocked.has(Number(r.session_id)) && !(Number(r.blocking_session_id) > 0)).map((r) => Number(r.session_id)));
}

// --- Visualizador de Log ------------------------------------------------------------------------
/** Interpreta texto de log: formato SQL Server (`2026-12-01 18:36:05.70 spid51 msg`), do casSQL (tracing:
 *  `2026-12-01T21:36:05.659Z  INFO alvo: msg`) ou linha solta. → [{date, source, text}] (linhas de continuação anexadas). */
export function parseLogText(text) {
  const out = [];
  for (const line of String(text ?? '').split(/\r?\n/)) {
    if (!line.trim()) continue;
    let m = /^(\d{4}-\d{2}-\d{2}T[\d:.]+(?:Z|[+-]\d{2}:?\d{2})?)\s+(TRACE|DEBUG|INFO|WARN|ERROR)\s+([^\s:]+(?:::[^\s:]+)*):?\s*(.*)$/.exec(line);
    if (m) {
      const ms = isoToMs(m[1]);
      const d = Number.isNaN(ms) ? null : new Date(ms);
      const local = d ? `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}` : m[1];
      out.push({ date: local, source: m[3], text: `${m[2]} ${m[4]}`.trim() });
      continue;
    }
    m = /^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(?:\.\d+)?)\s+(\S+)\s+(.*)$/.exec(line);
    if (m) { out.push({ date: m[1], source: m[2], text: m[3] }); continue; }
    if (out.length && /^\s/.test(line)) out[out.length - 1].text += '\n' + line.trim();
    else out.push({ date: '', source: '', text: line });
  }
  return out;
}

/** f = {from, to (texto de data ou ms), text, source}; rows = [{date, source, text}] */
export function filterLog(rows, f = {}) {
  const from = f.from ? (typeof f.from === 'number' ? f.from : isoToMs(f.from)) : NaN;
  const to = f.to ? (typeof f.to === 'number' ? f.to : isoToMs(f.to)) : NaN;
  const t = String(f.text ?? '').toLowerCase();
  const src = String(f.source ?? '').toLowerCase();
  return rows.filter((r) => {
    if (!Number.isNaN(from) || !Number.isNaN(to)) {
      const ms = isoToMs(r.date);
      if (!Number.isNaN(from) && !(ms >= from)) return false;
      if (!Number.isNaN(to) && !(ms <= to)) return false;
    }
    if (t && !String(r.text).toLowerCase().includes(t)) return false;
    if (src && !String(r.source).toLowerCase().includes(src)) return false;
    return true;
  });
}

// --- Profiler por amostragem --------------------------------------------------------------------
/** Eventos `sql_batch_completed` a partir de duas amostras de dm_exec_query_stats (linhas com sql_hash, sql_sample,
 *  execution_count, total_elapsed_time (µs), total_rows, last_execution_time). Lotes novos contam desde 0.
 *  Uma execução por evento (máx. 100 por lote/intervalo); n > 1 → duração é a média das n. */
export function statEvents(prev, cur, maxPer = 100) {
  const before = new Map((prev || []).map((s) => [s.sql_hash, s]));
  const out = [];
  for (const c of cur) {
    const p = before.get(c.sql_hash);
    const dn = Number(c.execution_count) - (p ? Number(p.execution_count) : 0);
    if (!(dn > 0)) continue;
    const dt = Number(c.total_elapsed_time) - (p ? Number(p.total_elapsed_time) : 0);
    const dr = Number(c.total_rows) - (p ? Number(p.total_rows) : 0);
    const ms = isoToMs(c.last_execution_time);
    for (let i = 0; i < Math.min(dn, maxPer); i++) {
      out.push({
        name: 'sql_batch_completed', time: ms, session: null, db: null,
        durationMs: dt / dn / 1000, rows: Math.round(dr / dn), text: c.sql_sample, hash: c.sql_hash, count: dn,
      });
    }
  }
  return out.sort((a, b) => a.time - b.time);
}

/** Pedidos em execução entre duas amostras: [{session_id, request_id, ...}] → {started, finished}. */
export function requestChanges(prev, cur) {
  const key = (r) => `${r.session_id}:${r.request_id}`;
  const a = new Map((prev || []).map((r) => [key(r), r])), b = new Map(cur.map((r) => [key(r), r]));
  return { started: cur.filter((r) => !a.has(key(r))), finished: (prev || []).filter((r) => !b.has(key(r))) };
}

/** Atribui sessão/banco a eventos de conclusão: um pedido finalizado cujo handle tem o hash do texto do evento. */
export function attributeEvents(events, finished) {
  const pool = finished.map((r) => ({ r, h: handleHash(r.sql_handle) }));
  for (const e of events) {
    const h = fnvHex(e.text ?? '');
    const i = pool.findIndex((x) => x.h === h);
    if (i < 0) continue;
    e.session = Number(pool[i].r.session_id);
    e.db = pool[i].r.db ?? null;
    pool.splice(i, 1);
  }
  return events;
}

// --- Always On (cluster Raft) -------------------------------------------------------------------
const HA_ROLE = { PRIMARY: 'Primária', SECONDARY: 'Secundária', RESOLVING: 'Resolvendo' };
const HA_SYNC = { SYNCHRONIZED: 'Sincronizada', SYNCHRONIZING: 'Sincronizando', 'NOT SYNCHRONIZING': 'Sem sincronização' };
const HA_LINK = { CONNECTED: 'Conectada', DISCONNECTED: 'Desconectada' };
const HA_UNKNOWN = 'Desconhecido';

export function haRows(replicas) {
  return replicas.map((r) => ({
    id: r.raft_node_id, name: r.replica_server_name ?? `Nó ${r.raft_node_id}`, endpoint: r.endpoint_url,
    primary: r.role_desc === 'PRIMARY', role: HA_ROLE[r.role_desc] ?? HA_UNKNOWN,
    link: HA_LINK[r.connected_state_desc] ?? HA_UNKNOWN, sync: HA_SYNC[r.synchronization_state_desc] ?? HA_UNKNOWN,
    behind: r.connected_state_desc === 'DISCONNECTED' ? 'Desconhecido (nó desconectado)'
      : r.raft_entries_behind == null || r.raft_entries_behind === '' ? HA_UNKNOWN : fmtNum(r.raft_entries_behind),
    local: r.is_local === true || String(r.is_local) === '1', down: r.connected_state_desc === 'DISCONNECTED',
    logLost: r.raft_log_lost === true || String(r.raft_log_lost) === '1',
  }));
}

/** Resumo do painel; `last` é o líder da amostra anterior, para avisar a troca. */
export function haSummary(rows, term, last) {
  const leader = rows.find((r) => r.primary)?.name ?? null;
  const down = rows.filter((r) => r.down).length;
  const leaderText = leader ? `Líder: ${leader}` : 'Sem líder confirmado';
  const downText = down ? `, ${down} desconectado(s)` : '';
  return {
    leader,
    text: `${leaderText} · mandato ${term ?? '-'} · ${rows.length} nó(s)${downText}`,
    change: last && leader && last !== leader ? `Troca de líder: ${last} para ${leader}` : null,
  };
}

/** Grupo criado e o que este nó pode fazer com ele. `members` vem vazio sem grupo e null em servidor sem esse recurso. */
export function haGroup(replicas, members) {
  const on = (v) => v === true || String(v) === '1';
  const local = replicas.find((r) => on(r.is_local));
  const own = members?.find((m) => String(m.raft_node_id) === String(local?.raft_node_id));
  const voters = replicas.filter((r) => on(r.raft_is_voter));
  const led = replicas.some((r) => r.role_desc === 'PRIMARY');
  const primary = local?.role_desc === 'PRIMARY';
  const { ag_name: name = null, dns_name: dns, port } = members?.[0] ?? {};
  const pending = (members ?? []).filter((m) => !on(m.join_state)).map((m) => m.replica_server_name);
  let text = 'Nenhum grupo criado. Os nós já replicam todos os bancos; o grupo acrescenta nomes, ouvinte, regra de leitura e failover manual.';
  if (!members) text = 'Este servidor não oferece grupos de disponibilidade.';
  else if (name) text = `Grupo: ${name}${dns ? ` · ouvinte ${dns}:${port}` : ''}${pending.length ? ` · sem adesão: ${pending.join(', ')}` : ''}`;
  return {
    name, text, node: own?.replica_server_name ?? '',
    create: !!members && !name && primary && voters.length >= 3 && voters.every((r) => r.endpoint_url),
    join: led && !!own && !on(own.join_state),
    failover: led && !!own && on(own.join_state) && local.role_desc === 'SECONDARY',
    drop: !!name && primary,
  };
}

export function availabilityGroupScript(name, replicas, listener) {
  name = name.trim();
  if (!name || name.length > 128 || /[\r\n\0]/.test(name)) throw new Error('Informe um nome de grupo válido.');
  if (replicas.length < 3) throw new Error('São necessárias pelo menos três réplicas votantes.');
  const names = replicas.map((r) => r.name.trim());
  if (names.some((n) => !n || n.length > 128 || /[\r\n\0]/.test(n)) || new Set(names.map((n) => n.toLowerCase())).size !== names.length) {
    throw new Error('Informe nomes válidos e distintos para as réplicas.');
  }
  const declarations = replicas.map((r, i) =>
    `  ${qs(names[i])} WITH (ENDPOINT_URL = ${qs(r.endpoint)}, AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC${r.read ? `, SECONDARY_ROLE (ALLOW_CONNECTIONS = ${r.read})` : ''})`);
  let sql = `CREATE AVAILABILITY GROUP ${qn(name)} WITH (CLUSTER_TYPE = EXTERNAL)\nFOR REPLICA ON\n${declarations.join(',\n')}`;
  if (listener) {
    const { name, ip, mask, port } = listener;
    const dnsLabel = /^[a-z\d](?:[a-z\d-]{0,61}[a-z\d])?$/i;
    const ipv4 = (value) => {
      const parts = value.split('.');
      return parts.length === 4 && parts.every((part) => /^(?:0|[1-9]\d{0,2})$/.test(part) && Number(part) <= 255);
    };
    const validMask = (value) => ipv4(value) && /^1*0*$/.test(value.split('.').map((part) => Number(part).toString(2).padStart(8, '0')).join(''));
    const ipv6 = (value) => {
      if (!/^[\da-f:.]+$/i.test(value) || !value.includes(':')) return false;
      try { new URL(`http://[${value}]/`); return true; } catch { return false; }
    };
    if (name.length > 63 || !name.split('.').every((label) => dnsLabel.test(label))) throw new Error('Informe um nome DNS válido para o ouvinte.');
    const v4 = ipv4(ip);
    if (!(v4 ? validMask(mask) : ipv6(ip) && !mask)) throw new Error('Informe um IPv4 com máscara ou um IPv6 sem máscara.');
    if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error('Informe uma porta de 1 a 65535.');
    sql += `\nLISTENER ${qs(name)} (WITH IP ((${qs(ip)}${v4 ? `, ${qs(mask)}` : ''})), PORT = ${port})`;
  }
  return `${sql};`;
}

// --- gráfico de pizza (SVG) ---------------------------------------------------------------------
/** Fatias de pizza: valores → [{start, end, frac}] em radianos a partir das 12h. Valores ≤ 0 somem. */
export function pieSlices(values) {
  const total = values.reduce((s, v) => s + Math.max(0, Number(v) || 0), 0);
  let a = 0;
  return values.map((v) => {
    const frac = total ? Math.max(0, Number(v) || 0) / total : 0;
    const s = { start: a, end: a + frac * Math.PI * 2, frac };
    a = s.end;
    return s;
  });
}
export function arcPath(cx, cy, r, a0, a1) {
  if (a1 - a0 >= Math.PI * 2 - 1e-9) return `M${cx} ${cy - r} A${r} ${r} 0 1 1 ${cx - 0.001} ${cy - r} Z`;
  const p = (a) => `${(cx + r * Math.sin(a)).toFixed(2)} ${(cy - r * Math.cos(a)).toFixed(2)}`;
  return `M${cx} ${cy} L${p(a0)} A${r} ${r} 0 ${a1 - a0 > Math.PI ? 1 : 0} 1 ${p(a1)} Z`;
}

// --- arquivos de log de erros -------------------------------------------------------------------
/** Linhas de sp_enumerrorlogs (sem ordem garantida) ordenadas pelo número do arquivo. */
export function logFiles(rows) {
  return rows.map((r) => ({ archive: Number(r['Archive #']), date: r.Date, size: Number(r['Log File Size (Byte)']) || 0, row: r }))
    .sort((a, b) => a.archive - b.archive);
}

export function fmtLogSize(bytes) {
  if (bytes == null || bytes === '') return '';
  let n = Number(bytes), i = 0;
  while (n >= 1024 && i < 3) { n /= 1024; i++; }
  return `${i ? n.toLocaleString('pt-BR', { minimumFractionDigits: 1, maximumFractionDigits: 1, useGrouping: false }) : n} ${['B', 'KB', 'MB', 'GB'][i]}`;
}

/** f = {archive, date ('MM/DD/AAAA  hh:mm'), size (bytes)}; data e tamanho são opcionais. */
export function logFileLabel({ archive, date, size }) {
  const d = String(date ?? '').replace(/^(\d\d)\/(\d\d)\/(\d{4})\s+/, '$2/$1/$3 ');
  const s = fmtLogSize(size);
  return `${archive === 0 ? 'Atual' : `Arquivo nº ${archive}`}${d ? ` - ${d}` : ''}${s ? ` (${s})` : ''}`;
}

/** ErrorLevel do log do Agent. */
export const agentLevel = (v) => ({ 1: 'Erro', 2: 'Aviso', 3: 'Informação' })[Number(v)] ?? String(v ?? '');

export const isPermissionError = (e) => [e?.number, ...(e?.response?.messages || []).filter((m) => m.kind === 'error').map((m) => m.number)]
  .some((n) => Number(n) === 229 || Number(n) === 27219);

export function logErrorText(e, kind = 1) {
  if (isPermissionError(e)) return `Sem permissão no log de erros do ${kind === 2 ? 'SQL Server Agent' : 'SQL Server'}.`;
  return e?.message || String(e);
}
