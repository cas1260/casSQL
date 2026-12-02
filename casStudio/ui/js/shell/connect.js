// Conexão: diálogo "Conectar ao Servidor", connectServer/disconnectServer e exec/query/queryAll.
import { studio } from '../studio.js';
import { api } from '../api.js';
import { SqlError, formatSqlMessage } from '../sql.js';
import { h, icon, showDialog, field, input, password, numberInput, select, checkbox, tabStrip, contextMenu, errText, toast, groupBox } from '../ui.js';
import { parseServerName, formatServerName, parseExtraParams, secretKey, mruAdd } from './pure.js';

let nextId = 1;

function makeNode(resp, o) {
  return {
    id: 'srv' + nextId++, conn: resp.conn, name: formatServerName(o.host, o.port), host: o.host, port: o.port, user: o.user,
    login: resp.login || o.user, version: resp.version, product_version: resp.product_version, edition: resp.edition,
    engine_edition: resp.engine_edition, spid: resp.spid, encrypt: o.encrypt || 'off', trust_cert: !!o.trust_cert,
    ca_cert: o.ca_cert || '', database: resp.database, server_name: resp.server, packet_size: resp.packet_size,
    statusColor: o.statusColor || null, exec_timeout: o.exec_timeout || 0, app_name: o.app_name || null, detached: !!o.detached,
  };
}

function rememberMru(node) {
  const g = studio.settings.general;
  g.mruServers = mruAdd(g.mruServers || [], { host: node.host, port: node.port, user: node.user, database: node.database === 'master' ? '' : node.database, encrypt: node.encrypt, trust_cert: node.trust_cert });
  studio.saveSettings().catch(() => {});
}

/** Conecta sem diálogo. opts = corpo de /api/connect (+ statusColor, exec_timeout, detached). Sem senha: usa a lembrada. */
async function connectServer(opts) {
  const o = { port: 1433, database: 'master', encrypt: 'off', ...opts };
  if (o.password == null && o.user) {
    try { o.password = (await api.secretGet(secretKey(o.host, o.port, o.user))).value ?? ''; } catch { o.password = ''; }
  }
  const body = { host: o.host, port: o.port, user: o.user, password: o.password ?? '', database: o.database || 'master', encrypt: o.encrypt, trust_cert: !!o.trust_cert, ca_cert: o.ca_cert || undefined, app_name: o.app_name || 'cas Management Studio', timeout_s: o.timeout_s || 15 };
  if (o.packet_size && o.packet_size !== 4096) body.packet_size = o.packet_size;
  studio.status(`Conectando a ${formatServerName(o.host, o.port)}...`, 'busy');
  let resp;
  try { resp = await api.connect(body); } catch (e) { studio.status('Falha na conexão.', 'error'); throw e; }
  const node = makeNode(resp, o);
  if (node.detached) (studio._detached ||= new Set()).add(node); else studio.attachServer(node);
  studio.status(`Conectado a ${node.name}.`, 'ok');
  studio.emit('output', `Conectado a ${node.name} como ${node.login} (${node.version || 'casSQL'}).`);
  return node;
}

function attachServer(node) {
  node.detached = false;
  studio._detached?.delete(node);
  if (!studio.servers.includes(node)) studio.servers.push(node);
  // Com o painel ainda não montado, o próprio painel adiciona todos os servidores ao montar.
  studio.showPanel?.('explorer');
  studio.explorer?.addServer(node);
  studio.emit('server-connected', node);
}

async function disconnectServer(server) {
  const i = studio.servers.indexOf(server);
  if (i >= 0) studio.servers.splice(i, 1);
  try { studio.explorer?.removeServer(server); } catch (e) { console.error(e); }
  try { await api.disconnect(server.conn); } catch (e) { console.warn('disconnect:', errText(e)); }
  studio.emit('server-disconnected', server);
  studio.emit('output', `Desconectado de ${server.name}.`);
}

/** Desconecta nós avulsos (consultas sem Pesquisador) que nenhum documento usa mais. */
function reapDetached() {
  const used = new Set((studio.queryDocs?.() || []).map((q) => q.server));
  for (const n of [...(studio._detached || [])]) {
    if (!used.has(n) && !studio.servers.includes(n)) { studio._detached.delete(n); api.disconnect(n.conn).catch(() => {}); }
  }
}

// ---------------------------------------------------------------------------------------------
// Diálogo
// ---------------------------------------------------------------------------------------------
/** prefill: {host, port, user, database, encrypt, trust_cert, name, password, title, attach}.
 *  attach (padrão: true quando não há `host`): adiciona o servidor ao Pesquisador de Objetos. Janelas de consulta
 *  (que passam o host atual) e "Nova Consulta" sem servidor conectam sem poluir o Pesquisador, como o SSMS. */
function connectDialog(prefill = {}) {
  const attach = prefill.attach ?? prefill.host == null;
  const g = studio.settings.general;
  const mru = g.mruServers || [];
  const last = mru[0] || {};
  const init = {
    host: prefill.host ?? last.host ?? '127.0.0.1', port: prefill.port ?? last.port ?? 1433, user: prefill.user ?? last.user ?? 'sa',
    database: prefill.database ?? '', encrypt: prefill.encrypt ?? last.encrypt ?? 'off', trust_cert: prefill.trust_cert ?? last.trust_cert ?? false,
  };
  const serverIn = input(prefill.name || (prefill.host == null && !mru.length ? '127.0.0.1' : formatServerName(init.host, init.port)), { spellcheck: false, autofocus: !prefill.host && !mru.length });
  if (!prefill.name && prefill.host == null && mru.length === 0) serverIn.value = '127.0.0.1';
  const userIn = input(init.user, { spellcheck: false, autocomplete: 'username' });
  const pwdIn = password('', { autocomplete: 'current-password' });
  const remember = checkbox('Lembrar senha', false);
  const dbSel = input(init.database, { placeholder: '<padrão>', spellcheck: false });
  const pkt = numberInput(4096, { min: 512, max: 32767 });
  const connTimeout = numberInput(15, { min: 0, max: 600 });
  const execTimeout = numberInput(0, { min: 0 });
  const enc = select([['off', 'Opcional'], ['strict', 'Strict (TDS 8.0)']], init.encrypt);
  const trust = checkbox('Confiar no certificado do servidor', init.trust_cert);
  const ca = input('', { placeholder: 'Caminho do certificado da CA (opcional)', spellcheck: false });
  const colorOn = checkbox('Usar cor personalizada:', false);
  const color = h('input', { type: 'color', value: '#c0392b', class: 'inp', style: 'width:60px;padding:0' });
  const extra = h('textarea', { class: 'inp', rows: 6, spellcheck: false, placeholder: 'Ex.: App Name=Minha Ferramenta; Connect Timeout=20' });

  const pickServer = (e) => {
    const items = mru.map((m) => ({ text: formatServerName(m.host, m.port) + (m.user ? `  (${m.user})` : ''), icon: 'server', onClick: () => {
      serverIn.value = formatServerName(m.host, m.port); userIn.value = m.user || userIn.value; enc.value = m.encrypt || 'off';
      trust.checked = !!m.trust_cert; fillPassword(); } }));
    const reg = (g.registeredServers?.servers || []).map((s) => ({ text: `${s.name || formatServerName(s.host, s.port)}  (registrado)`, icon: 'registered', onClick: () => {
      serverIn.value = formatServerName(s.host, s.port); userIn.value = s.user || ''; fillPassword(); } }));
    const r = serverIn.getBoundingClientRect();
    contextMenu({ x: r.left, y: r.bottom }, [...items, items.length && reg.length ? '-' : null, ...reg,
      items.length || reg.length ? '-' : null,
      { text: '<Procurar mais...>', icon: 'find', onClick: browseMore }]);
  };

  async function browseMore() {
    const local = [{ host: '127.0.0.1', port: 1433 }, { host: 'localhost', port: 1433 }];
    studio.status('Procurando servidores locais...', 'busy');
    const found = [];
    for (const c of local) {
      try {
        const n = await api.connect({ host: c.host, port: c.port, user: '', password: '', database: 'master', timeout_s: 2 }).catch((e) => ({ err: errText(e) }));
        if (n.conn) { api.disconnect(n.conn).catch(() => {}); found.push(c); }
        else if (/18456|Login failed|falha de logon|logon/i.test(n.err || '')) found.push(c);
      } catch { /* indisponível */ }
    }
    studio.status('', 'info');
    const items = found.length ? found.map((c) => ({ text: formatServerName(c.host, c.port), icon: 'server', onClick: () => { serverIn.value = formatServerName(c.host, c.port); fillPassword(); } }))
      : [{ text: 'Nenhum servidor local respondeu na porta 1433.', disabled: true }];
    const r = serverIn.getBoundingClientRect();
    contextMenu({ x: r.left, y: r.bottom }, items);
  }

  let fillTimer;
  async function fillPassword() {
    try {
      const { host, port } = parseServerName(serverIn.value);
      const user = userIn.value.trim();
      if (!user) return;
      const v = (await api.secretGet(secretKey(host, port, user))).value;
      if (v != null) { pwdIn.value = v; remember.checked = true; }
    } catch { /* nome inválido ainda */ }
  }
  const scheduleFill = () => { clearTimeout(fillTimer); fillTimer = setTimeout(fillPassword, 250); };
  serverIn.addEventListener('input', scheduleFill);
  userIn.addEventListener('input', scheduleFill);
  if (prefill.password != null) { pwdIn.value = prefill.password; } else fillPassword();

  const optionsPane = tabStrip([
    { title: 'Propriedades da Conexão', render: (p) => {
      p.classList.add('conn-opts');
      p.append(
        field('Conectar ao banco de dados:', dbSel), h('div', { class: 'hint' }, 'Vazio = banco padrão do logon (master).'),
        groupBox('Rede', field('Tamanho do pacote de rede (bytes):', pkt)),
        groupBox('Conexão', field('Tempo limite de conexão (segundos):', connTimeout), field('Tempo limite de execução (segundos):', execTimeout),
          field('Criptografar conexão:', enc), trust, field('Certificado CA:', ca)),
        groupBox('Barra de status', h('div', { class: 'row' }, colorOn, color)));
    } },
    { title: 'Parâmetros de Conexão Adicionais', render: (p) => p.append(h('div', { class: 'lbl' }, 'Especifique parâmetros adicionais da cadeia de conexão (separados por ponto e vírgula):'), extra,
      h('div', { class: 'hint' }, 'Reconhecidos: App Name, Connect Timeout, Encrypt, TrustServerCertificate, Database, Packet Size.')) },
  ]);
  optionsPane.hidden = true;
  optionsPane.classList.add('conn-options');
  optionsPane.select(0);
  optionsPane.select(1); optionsPane.select(0);

  let dlg;
  const optBtn = { text: 'Opções >>', onClick: () => {
    optionsPane.hidden = !optionsPane.hidden;
    const b = dlg.el.querySelector('[data-opt]');
    if (b) b.textContent = optionsPane.hidden ? 'Opções >>' : '<< Opções';
    dlg.el.style.height = optionsPane.hidden ? '' : '560px';
    return false;
  } };

  const doConnect = async (d) => {
    const { host, port } = parseServerName(serverIn.value);
    const user = userIn.value.trim();
    if (!user) throw new Error('Informe o logon.');
    const extraP = parseExtraParams(extra.value);
    const o = { host, port, user, password: pwdIn.value, database: dbSel.value.trim() || extraP.opts.database || 'master',
      encrypt: extraP.opts.encrypt || enc.value, trust_cert: extraP.opts.trust_cert ?? trust.checked, ca_cert: ca.value.trim(),
      app_name: extraP.opts.app_name || 'cas Management Studio', timeout_s: extraP.opts.timeout_s || Number(connTimeout.value) || 15,
      packet_size: Number(pkt.value) || 4096, exec_timeout: Number(execTimeout.value) || 0,
      statusColor: colorOn.checked ? color.value : null, detached: !attach };
    d.setBusy(true);
    d.setStatus('Conectando...', 'busy');
    let node;
    try { node = await connectServer(o); } finally { d.setBusy(false); }
    const key = secretKey(host, port, user);
    try { await api.secretPut(key, remember.checked ? pwdIn.value : null); } catch (e) { toast('Não foi possível salvar a senha: ' + errText(e), 'warning'); }
    rememberMru(node);
    if (extraP.ignored.length) toast(`Parâmetros ignorados: ${extraP.ignored.join(', ')}`, 'warning');
    return node;
  };

  dlg = showDialog({
    title: prefill.title || 'Conectar ao Servidor', icon: 'connect', width: 480, resizable: false,
    content: (body) => {
      body.classList.add('conn-dlg');
      const typeSel = select([['db', 'Mecanismo de Banco de Dados']], 'db', { disabled: true });
      const srvRow = h('div', { class: 'combo' }, serverIn, h('button', { class: 'btn combo-btn', title: 'Servidores recentes', onclick: pickServer, tabIndex: -1 }, icon('chevronDown')));
      const authSel = select([['sql', 'Autenticação do SQL Server']], 'sql', { disabled: true });
      const logoRow = h('div', { class: 'combo' }, userIn, h('button', { class: 'btn combo-btn', title: 'Logons recentes', tabIndex: -1, onclick: () => {
        const r = userIn.getBoundingClientRect();
        const users = [...new Set(mru.map((m) => m.user).filter(Boolean))];
        contextMenu({ x: r.left, y: r.bottom }, users.length ? users.map((u) => ({ text: u, icon: 'login', onClick: () => { userIn.value = u; fillPassword(); } })) : [{ text: '(nenhum)', disabled: true }]);
      } }, icon('chevronDown')));
      body.append(
        h('div', { class: 'conn-head' }, icon('server', 'big'), h('div', null, h('b', null, 'cas Management Studio'), h('div', { class: 'hint' }, 'Mecanismo de Banco de Dados do casSQL'))),
        field('Tipo de servidor:', typeSel), field('Nome do servidor:', srvRow), field('Autenticação:', authSel),
        field('Logon:', logoRow), field('Senha:', pwdIn), h('div', { class: 'conn-remember' }, remember), optionsPane);
    },
    buttons: [
      { text: 'Conectar', primary: true, onClick: doConnect },
      { text: 'Cancelar', cancel: true },
      { text: 'Ajuda', onClick: () => { toast('Informe host[,porta], o logon do SQL Server e a senha. Windows Authentication não é suportada pelo casSQL.', 'info', 7000); return false; } },
      optBtn,
    ],
  });
  [...dlg.el.querySelectorAll('.dlg-buttons button')].at(-1)?.setAttribute('data-opt', '1');
  return dlg.result.then((r) => (r && r.conn ? r : null));
}

// ---------------------------------------------------------------------------------------------
// exec/query
// ---------------------------------------------------------------------------------------------
async function exec(server, sql, opts = {}) {
  const conn = opts.conn || server?.conn;
  if (!conn) throw new Error('Sem conexão com o servidor.');
  const body = { max_rows: opts.maxRows ?? 100000 };
  if (opts.db) body.db = opts.db;
  const to = opts.timeout ?? server?.exec_timeout;
  if (to) body.timeout_s = to;
  const res = await api.exec(conn, sql, body);
  if (!opts.noThrow && res.has_errors) {
    const m = (res.messages || []).find((x) => x.kind === 'error');
    throw new SqlError(m ? formatSqlMessage(m) : 'Erro ao executar a instrução.', res);
  }
  return res;
}

const toObjects = (r) => (r.rows || []).map((row) => Object.fromEntries(r.columns.map((c, i) => [c.name, row[i]])));
async function query(server, sql, opts) { const r = await exec(server, sql, opts); return r.results[0] ? toObjects(r.results[0]) : []; }
async function queryAll(server, sql, opts) { const r = await exec(server, sql, opts); return r.results.map(toObjects); }

export function installConnection() {
  Object.assign(studio, { connectDialog, connectServer, attachServer, disconnectServer, reapDetached, exec, query, queryAll });
}
