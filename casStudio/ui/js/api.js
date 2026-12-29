// Cliente da API local do casStudio (backend Rust em 127.0.0.1). Contrato completo em casStudio/README.md.
// Todas as rotas são POST JSON com o token de sessão no cabeçalho X-Studio-Token.
export const TOKEN = new URLSearchParams(location.search).get('t') || sessionStorage.getItem('casstudio.t') || '';
if (TOKEN) sessionStorage.setItem('casstudio.t', TOKEN);

export async function post(path, body = {}) {
  let res;
  try {
    res = await fetch(path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Studio-Token': TOKEN },
      body: JSON.stringify(body),
    });
  } catch (e) {
    throw new Error('O serviço local do casStudio não está respondendo (' + e.message + '). Reabra o aplicativo.');
  }
  const data = await res.json().catch(() => ({ ok: false, error: `HTTP ${res.status}` }));
  if (!data.ok) throw new Error(data.error || `HTTP ${res.status}`);
  return data;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export const api = {
  connect: (opts) => post('/api/connect', opts),
  disconnect: (conn) => post('/api/disconnect', { conn }),
  /** Execução síncrona (metadados, diálogos). Lança se o transporte falhar; erros SQL vêm em messages. */
  exec: (conn, sql, opts = {}) => post('/api/exec', { conn, sql, ...opts }),
  /** Execução assíncrona do editor de consultas. → {job} */
  query: (conn, sql, opts = {}) => post('/api/query', { conn, sql, ...opts }),
  poll: (job, cursor, wait_ms = 400) => post('/api/poll', { job, cursor, wait_ms }),
  cancel: (conn) => post('/api/cancel', { conn }),
  parse: (sql, opts = {}) => post('/api/parse', { sql, ...opts }),
  plan: (conn, sql, opts = {}) => post('/api/plan', { conn, sql, ...opts }),
  fsList: (path) => post('/api/fs/list', { path }),
  fsRead: (path) => post('/api/fs/read', { path }),
  fsWrite: (path, text) => post('/api/fs/write', { path, text }),
  fsMkdir: (path) => post('/api/fs/mkdir', { path }),
  fsRename: (from, to) => post('/api/fs/rename', { from, to }),
  fsDelete: (path) => post('/api/fs/delete', { path }),
  settings: () => post('/api/settings/get'),
  saveSettings: (settings) => post('/api/settings/put', { settings }),
  secretGet: (key) => post('/api/secret/get', { key }),
  secretPut: (key, value) => post('/api/secret/put', { key, value }),
  startup: () => post('/api/startup'),
  ping: () => post('/api/ping'),
  quit: () => post('/api/quit'),

  /** Executa com /api/query + /api/poll e entrega cada lote de dados a onProgress(delta, acumulado).
   *  Retorna o acumulado final: {results:[{columns, rows, truncated, batch}], messages:[...], stats, done:true}. */
  async run(conn, sql, opts = {}, onProgress = null) {
    const { job } = await api.query(conn, sql, opts);
    const acc = { job, results: [], messages: [], stats: null, done: false, elapsed_ms: 0, database: null, in_transaction: false };
    let cursor = { r: 0, row: 0, m: 0 };
    for (;;) {
      let p;
      try {
        p = await api.poll(job, cursor, 400);
      } catch (e) {
        if (/n[ãa]o encontrad|not found|unknown job/i.test(e.message)) throw e;
        await sleep(300);
        continue;
      }
      for (const r of p.results || []) {
        if (!acc.results[r.index]) acc.results[r.index] = { columns: r.columns || [], rows: [], truncated: false, batch: r.batch };
        const t = acc.results[r.index];
        if (r.columns) t.columns = r.columns;
        if (r.rows?.length) t.rows.push(...r.rows);
        if (r.truncated) t.truncated = true;
      }
      if (p.messages?.length) acc.messages.push(...p.messages);
      acc.elapsed_ms = p.elapsed_ms;
      if (p.database) acc.database = p.database;
      acc.in_transaction = !!p.in_transaction;
      cursor = p.cursor || cursor;
      onProgress?.(p, acc);
      if (p.done) {
        acc.done = true;
        acc.stats = p.stats || null;
        return acc;
      }
    }
  },
};

/** Avisa o backend que a janela fechou (o processo encerra se nenhuma janela voltar em poucos segundos). */
addEventListener('pagehide', () => {
  try { navigator.sendBeacon('/api/bye?t=' + encodeURIComponent(TOKEN), ''); } catch { /* sem beacon */ }
});
