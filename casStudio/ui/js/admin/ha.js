// Painel Always On: estado do cluster Raft, atraso por nó, limites e como configurar. Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, errText, input, numberInput, checkbox, textarea, confirmBox, showError, toast } from '../ui.js';
import { isTrue, sqlHaAccess } from '../explorer-meta.js';
import { qn } from '../sql.js';
import { availabilityGroupScript, haGroup, haRows, haSummary } from './server-pure.js';
import { fgrid, section, serverLabel, ownConnection } from './server-ui.js';
import { editGrid, wizard } from './db-ui.js';
import { note, row } from './db-common.js';

const REFRESH_MS = 3000;
const JOIN_HELP = 'Depois de criar o grupo, conecte-se a cada secundária pela porta de leitura do nó, que é a porta principal mais um, e use Aderir ao grupo.';
const LOG_LOST = 'O nó voltou vazio com o mesmo ID. Reponha com identidade nova, TLS mútuo e replacement_learner.';
// s.* inclui raft_log_lost quando o servidor oferece essa coluna.
const SQL = `SELECT r.replica_server_name, r.endpoint_url, d.synchronization_state_desc, d.raft_entries_behind, s.*
 FROM sys.availability_replicas r JOIN sys.dm_hadr_availability_replica_states s ON s.replica_id = r.replica_id
 LEFT JOIN sys.dm_hadr_database_replica_states d ON d.replica_id = s.replica_id AND d.database_id = 1
 ORDER BY s.raft_node_id;`;
const GROUP_SQL = `SELECT g.name AS ag_name, c.replica_server_name, c.join_state, s.raft_node_id, l.dns_name, l.port
 FROM sys.dm_hadr_availability_replica_cluster_states c JOIN sys.availability_groups g ON g.group_id = c.group_id
 JOIN sys.dm_hadr_availability_replica_states s ON s.replica_id = c.replica_id
 LEFT JOIN sys.availability_group_listeners l ON l.group_id = c.group_id
 ORDER BY s.raft_node_id;`;

const LIMITS = [
  'O cluster Raft é experimental. A maioria dos nós votantes precisa estar ativa.',
  'Um cluster criado na versão 0.2.6 precisa executar EXEC cassql_enable_raft_v4 para aceitar o T-SQL ampliado. Depois disso, voltar à versão 0.2.6 exige um backup.',
  'CREATE, ALTER e DROP permanentes não são aceitos dentro de transação, gatilho ou procedimento. SELECT INTO só cria tabela temporária.',
  'Uma transação grava até 32 MiB, e o texto de uma definição tem até 64 KiB. A porta de leitura aceita menos comandos que a principal.',
  'Há um só grupo de disponibilidade, com pelo menos três nós votantes e todos os bancos de usuário. Failover forçado com perda de dados não existe.',
  'A rota de leitura e as mudanças no ouvinte são feitas por T-SQL, com ALTER AVAILABILITY GROUP.',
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
  let voters = [], group = {};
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
  const button = (text, onclick) => h('button', { class: 'btn', disabled: true, onclick }, text);
  const actions = {
    create: button('Criar grupo...', () => availabilityWizard(s, voters, run)),
    join: button('Aderir ao grupo', () => act(`Aderir o nó ${group.node} ao grupo ${group.name}? Ele passa a aceitar failover manual e a rota de leitura.`,
      `ALTER AVAILABILITY GROUP ${qn(group.name)} JOIN;`, 'O nó aderiu ao grupo.')),
    failover: button('Failover para este nó', () => act(`Tornar o nó ${group.node} a primária do grupo ${group.name}? Transação ainda aberta no fim da espera cancela o failover. Depois da troca, os aplicativos precisam reconectar.`,
      `ALTER AVAILABILITY GROUP ${qn(group.name)} FAILOVER;`, 'Este nó é a nova primária.')),
    drop: button('Excluir grupo', () => act(`Excluir o grupo ${group.name}? O ouvinte fecha, e as regras de leitura deixam de valer. O cluster e os bancos continuam.`,
      `DROP AVAILABILITY GROUP ${qn(group.name)};`, 'Grupo excluído.')),
  };
  const groupText = h('p', null, 'Carregando...');
  const bar = h('div', { class: 'adm-mon-bar' }, h('button', { class: 'btn', onclick: () => tick() }, icon('refresh'), ' Atualizar'), summary, status);
  container.append(h('div', { class: 'adm-mon' }, bar, h('div', { class: 'adm-mon-scroll' },
    section('Nós', grid.el).el, section('Grupo de disponibilidade', h('div', null, groupText, h('div', { class: 'adm-mon-bar' }, Object.values(actions)), note(JOIN_HELP))).el,
    section('Trocas de líder', events).el, section('Limites atuais do cluster', list(LIMITS)).el, setup.el)));

  function setGroup(next) {
    group = next;
    for (const [name, el] of Object.entries(actions)) el.disabled = !next[name];
    groupText.textContent = next.text ?? '';
  }

  /** Roda na conexão do painel: JOIN e FAILOVER valem para o nó que recebe o comando. `confirmed`: o grupo e o nó que o usuário viu. */
  async function run(sql, confirmed) {
    while (busy && !stopped) await new Promise((resolve) => setTimeout(resolve, 100));
    if (stopped || !handle) throw new Error('O painel perdeu a conexão. Espere a próxima atualização e tente de novo.');
    if (confirmed && (confirmed.node !== group.node || confirmed.name !== group.name)) throw new Error('O painel mudou de nó ou de grupo depois da confirmação. Nada foi executado; confira e repita.');
    busy = true;
    clearTimeout(timer);
    try { await studio.exec(s, sql, { conn: handle.conn, db: 'master', timeout: 0 }); } finally {
      busy = false;
      if (stopped) handle.release(); else timer = setTimeout(tick, 0);
    }
  }

  async function act(message, sql, done) {
    const confirmed = group;
    if (await confirmBox(message, 'Grupo de disponibilidade') !== 'Sim') return;
    try { await run(sql, confirmed); toast(done, 'ok'); } catch (e) { showError(e); }
  }

  function show(replicas, access, members) {
    const rows = haRows(replicas);
    voters = replicas.filter((r) => isTrue(r.raft_is_voter))
      .map((r) => ({ name: r.replica_server_name ?? '', endpoint: r.endpoint_url ?? '' }));
    setGroup(rows.length ? haGroup(replicas, members) : {});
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
        // 208: servidor anterior à 0.2.7, sem essas visões.
        const members = rows.length ? await studio.query(s, GROUP_SQL, opts).catch((e) => { if (e.number === 208) return null; throw e; }) : [];
        if (stopped) return;
        show(rows, access, members);
        status.textContent = `Atualizado às ${new Date().toLocaleTimeString(document.documentElement.lang)}`;
      }
    } catch (e) {
      if (!stopped) {
        setGroup({ text: 'Estado do grupo desconhecido.' });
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

function availabilityWizard(server, replicas, run) {
  // ALL mantém a leitura que as secundárias já aceitam sem grupo.
  const ctx = { name: '', replicas: replicas.map((replica) => ({ ...replica, read: 'ALL' })), withListener: false,
    listener: { name: '', ip: '', mask: '', port: null }, sql: '' };
  const prepare = (w, withListener) => {
    try { ctx.sql = availabilityGroupScript(ctx.name, ctx.replicas, withListener ? ctx.listener : null); }
    catch (error) { w.dlg.setStatus(errText(error), 'error'); return false; }
  };
  const create = async (_ctx, w) => {
    try { await run(ctx.sql); } catch (error) { w.dlg.setStatus(errText(error), 'error'); return false; }
    toast('Grupo criado. Falta aderir em cada secundária.', 'ok');
  };
  wizard({
    server, db: 'master', title: 'Criar grupo de disponibilidade', icon: 'activity', ctx,
    steps: [
      { title: 'Nome e réplicas', onNext: (_ctx, w) => prepare(w, false), render: (pane) => pane.append(
        row('Nome do grupo de disponibilidade', input(ctx.name, { 'aria-label': 'Nome do grupo de disponibilidade', oninput: (e) => { ctx.name = e.target.value; } })),
        editGrid([
          { key: 'name', title: 'Réplica de Disponibilidade' },
          { key: 'endpoint', title: 'Ponto de extremidade Raft', kind: 'ro' },
          { key: 'read', title: 'Leitura quando secundária', kind: 'select',
            options: () => [['ALL', 'Todas as conexões'], ['READ_ONLY', 'Só com ApplicationIntent=ReadOnly'], ['NO', 'Nenhuma']] },
        ], ctx.replicas),
        note('O grupo usa todas as réplicas votantes e todos os bancos de usuário do cluster.')) },
      { title: 'Ouvinte opcional', onNext: (_ctx, w) => prepare(w, ctx.withListener), render: (pane) => {
        const text = (key, label) => row(label, input(ctx.listener[key], { 'aria-label': label, oninput: (e) => { ctx.listener[key] = e.target.value.trim(); } }));
        const fields = h('fieldset', { class: 'adb-section', disabled: !ctx.withListener },
          text('name', 'Nome DNS do ouvinte'), text('ip', 'Endereço IP'), text('mask', 'Máscara IPv4'),
          row('Porta', numberInput(ctx.listener.port, { 'aria-label': 'Porta', min: 1, max: 65535, oninput: (e) => { ctx.listener.port = Number(e.target.value); } })));
        pane.append(checkbox('Criar um ouvinte', ctx.withListener, { onchange: (e) => {
          ctx.withListener = e.target.checked;
          fields.disabled = !ctx.withListener;
        } }), fields, note('O endereço IP e o DNS do ouvinte precisam ser configurados fora do casSQL.'));
      } },
      { title: 'Resumo', nextText: 'Criar', onNext: create, render: (pane) => pane.append(note(JOIN_HELP),
        row('Script SQL', textarea(ctx.sql, { 'aria-label': 'Script SQL', readonly: true, rows: 12 }))) },
    ],
  });
}
