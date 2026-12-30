// Painel Always On: estado do cluster Raft, atraso por nó, limites e como configurar. Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, errText } from '../ui.js';
import { isTrue, sqlHaAccess } from '../explorer-meta.js';
import { haRows, haSummary } from './server-pure.js';
import { fgrid, section, serverLabel, ownConnection } from './server-ui.js';

const REFRESH_MS = 3000;
const LOG_LOST = 'O nó voltou vazio com o mesmo ID. Reponha com identidade nova, TLS mútuo e replacement_learner.';
// s.* inclui raft_log_lost quando o servidor oferece essa coluna.
const SQL = `SELECT r.replica_server_name, r.endpoint_url, d.synchronization_state_desc, d.raft_entries_behind, s.*
 FROM sys.availability_replicas r JOIN sys.dm_hadr_availability_replica_states s ON s.replica_id = r.replica_id
 LEFT JOIN sys.dm_hadr_database_replica_states d ON d.replica_id = s.replica_id AND d.database_id = 1
 ORDER BY s.raft_node_id;`;

const LIMITS = [
  'O cluster Raft é experimental. A maioria dos nós votantes precisa estar ativa.',
  'Procedimentos, exibições, gatilhos e funções de usuário não são aceitos no cluster até a versão 0.2.7. A conferência de entrada de um servidor existente lista esses objetos.',
  'Gravações com SELECT, junção, OUTPUT ou MERGE e lotes com várias gravações ficam para a versão 0.2.7.',
  'Conflitos de escrita retornam 1222 imediatamente. O limite de texto SQL é de 64 KiB por comando.',
  'CREATE AVAILABILITY GROUP e failover manual ainda não estão disponíveis; a troca de líder é automática, por maioria.',
];
const SETUP = [
  'Para iniciar um cluster novo, use de preferência 3 nós, cada um com pasta de dados vazia e a mesma versão do casSQL.',
  'No arquivo de configuração de cada nó, preencha o bloco "cluster": mode "raft", node_id próprio, raft_listen e a mesma lista peers (id, raft_addr, tds_addr) em todos.',
  'Defina em todos o mesmo segredo de pelo menos 32 bytes (cluster.secret_file) e a mesma senha inicial na variável CASSQL_SA_PASSWORD.',
  'Na primeira vez, inicie cada nó com: cassql --bootstrap-raft --config <arquivo.json>. Nas seguintes, sem --bootstrap-raft.',
  'Fora do loopback, informe --tls-cert e --tls-key. O README ("Cluster Raft experimental") traz o exemplo completo.',
];
const list = (items) => h('ul', { style: 'margin:6px 0;padding-left:22px;line-height:1.5' }, items.map((t) => h('li', null, t)));

export async function haDashboard(s) {
  const doc = studio.openDocument({
    id: `ha-dashboard:${s.id ?? s.name}`, title: `Painel do Cluster - ${serverLabel(s)}`, icon: 'activity',
    render: (c, d) => mount(c, d, s), onClose: () => doc?.teardown?.(),
  });
  return doc;
}

function mount(container, doc, s) {
  let handle = null, timer = 0, busy = false, stopped = false, last = null, changed = false, hasRows = false;
  const grid = fgrid([
    { key: 'id', title: 'Nó', width: 50, align: 'right' }, { key: 'name', title: 'Réplica de Disponibilidade', width: 200, render: (r) => r.local ? `${r.name} (Nó local)` : r.name },
    { key: 'role', title: 'Papel', width: 110 }, { key: 'link', title: 'Conexão', width: 130 }, { key: 'sync', title: 'Sincronização', width: 140 },
    { key: 'behind', title: 'Atraso (entradas do log)', width: 160, align: 'right' }, { key: 'endpoint', title: 'Ponto de extremidade Raft', width: 200 },
    { key: 'logLost', title: 'Aviso', width: 390, tip: (r) => r.logLost ? LOG_LOST : null,
      render: (r) => r.logLost ? h('div', { class: 'adm-note warn', style: 'white-space:normal' }, icon('warning'), h('span', null, LOG_LOST)) : '' },
  ], { rowKey: (r) => r.id, sort: null, empty: 'Nenhum nó para mostrar.' });
  const summary = h('strong', null, 'Carregando...');
  const status = h('span', { class: 'adm-dim', role: 'status' });
  const events = h('ul', { style: 'margin:6px 0;padding-left:22px' }, h('li', { class: 'adm-dim' }, 'Nenhuma troca de líder desde a abertura do painel.'));
  const setup = section('Como configurar o cluster', list(SETUP), { open: false });
  const bar = h('div', { class: 'adm-mon-bar' }, h('button', { class: 'btn', onclick: () => tick() }, icon('refresh'), ' Atualizar'), summary, status);
  container.append(h('div', { class: 'adm-mon' }, bar, h('div', { class: 'adm-mon-scroll' },
    section('Nós', grid.el).el, section('Trocas de líder', events).el, section('Limites atuais do cluster', list(LIMITS)).el, setup.el)));

  function show(replicas, access) {
    const rows = haRows(replicas);
    grid.setRows(rows);
    hasRows = rows.length > 0;
    if (!isTrue(access.enabled)) {
      summary.textContent = 'Always On não configurado neste servidor';
      if (!setup.isOpen()) setup.set(true);
      return;
    }
    if (!isTrue(access.allowed)) {
      summary.textContent = 'É necessária a permissão VIEW SERVER STATE para ver o cluster.';
      return;
    }
    if (!rows.length) {
      summary.textContent = 'Nenhum nó para mostrar.';
      return;
    }
    const now = haSummary(rows, replicas[0].raft_term, last);
    summary.textContent = now.text;
    if (now.change) {
      if (!changed) { events.replaceChildren(); changed = true; }
      events.prepend(h('li', null, `${new Date().toLocaleTimeString(document.documentElement.lang)} - ${now.change}`));
    }
    last = now.leader || last;
  }

  async function tick() {
    if (stopped || busy) return;
    clearTimeout(timer);
    busy = true;
    try {
      if (container.offsetParent) {
        // após uma queda, a conexão nova pode cair em outro nó pelo gateway
        if (!handle) handle = await ownConnection(s, 'cas Cluster Dashboard');
        if (stopped) return;
        const opts = { conn: handle.conn, db: 'master' };
        const [access = {}] = await studio.query(s, sqlHaAccess(), opts);
        const rows = isTrue(access.enabled) && isTrue(access.allowed) ? await studio.query(s, SQL, opts) : [];
        if (stopped) return;
        show(rows, access);
        status.textContent = `Atualizado às ${new Date().toLocaleTimeString(document.documentElement.lang)}`;
      }
    } catch (e) {
      if (!stopped) {
        status.textContent = `Falha ao atualizar: ${errText(e)}`;
        summary.textContent = hasRows ? 'Estado atual do cluster desconhecido; a tabela mostra a última leitura.' : 'Estado atual do cluster desconhecido.';
      }
      handle?.release();
      handle = null;
    } finally {
      busy = false;
      if (stopped) handle?.release(); else timer = setTimeout(tick, REFRESH_MS);
    }
  }

  doc.onActivate = () => tick();
  doc.teardown = () => { stopped = true; clearTimeout(timer); if (!busy) handle?.release(); };
  timer = setTimeout(tick, 0);
}
