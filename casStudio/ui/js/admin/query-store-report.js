// Repositório de Consultas: relatórios "Maior consumo" e "Consultas em regressão". Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { h, clear, confirmBox, select, simpleTable, showDialog } from '../ui.js';
import { note, textDialog } from './db-common.js';
import { readOptions } from './query-store.js';
import { TITLE, REPORTS, METRICS, PERIODS, metricOf, topSql, regressedSql, regressionPercent, formatNumber, localTime, plansSql, forcePlanSql, unforcePlanSql, removeQuerySql, forceFailure, errorMessage } from './query-store-pure.js';

const bool = (v) => v === true || Number(v) === 1;
const labeled = (label, el) => h('label', null, label + ': ', el);
const short = (v) => { const s = String(v ?? '').replace(/\s+/g, ' ').trim(); return s.length > 120 ? s.slice(0, 120) + '…' : s; };

async function queryDetail(s, db, row, hours, onChange) {
  const body = h('div', { class: 'adb-pad adb-fill' });
  const dlg = showDialog({ title: `Consulta ${row.query_id} - ${db}`, icon: 'query', width: 900, height: 600, content: body, buttons: [{ text: 'Fechar', cancel: true }] });
  const run = async (sql, done, after) => {
    dlg.setBusy(true);
    try {
      await studio.exec(s, sql, { db });
      dlg.setStatus(done, 'ok');
      onChange();
      await after();
    } catch (e) { dlg.setStatus(errorMessage(e), 'error'); } finally { dlg.setBusy(false); }
  };
  const load = async () => {
    const plans = await studio.query(s, plansSql(row.query_id, hours), { db });
    const button = (label, onclick) => h('button', { class: 'btn', onclick }, label);
    const table = simpleTable([
      { title: 'Plano', key: 'plan_id' }, { title: 'Forçado', render: (p) => (bool(p.is_forced_plan) ? 'Sim' : 'Não') },
      { title: 'Execuções', render: (p) => formatNumber(p.executions) }, { title: 'Duração média (ms)', render: (p) => formatNumber(p.avg_duration, 1000) },
      { title: 'Linhas médias', render: (p) => formatNumber(p.avg_rowcount) }, { title: 'Falha ao forçar', render: forceFailure },
      { title: 'Ações', render: (p) => h('div', { class: 'adb-buttons' },
        button('Ver plano', () => textDialog(`Plano ${p.plan_id}`, String(p.query_plan ?? ''), { icon: 'plan' })),
        bool(p.is_forced_plan)
          ? button('Deixar de forçar', () => run(unforcePlanSql(row.query_id, p.plan_id), 'Plano liberado.', load))
          : button('Forçar plano', () => run(forcePlanSql(row.query_id, p.plan_id), 'Plano forçado.', load))) },
    ], plans, { height: 260 });
    const remove = button('Remover consulta...', async () => {
      const yes = await confirmBox(`Remover a consulta ${row.query_id} do Repositório de Consultas?\n\nSeus planos e estatísticas serão apagados. Não há como desfazer.`, TITLE);
      if (yes === 'Sim') await run(removeQuerySql(row.query_id), 'Consulta removida.', async () => dlg.close(true));
    });
    clear(body).append(h('pre', { class: 'adb-pre', tabIndex: 0 }, String(row.query_sql_text ?? '')),
      ...plans.filter((p) => forceFailure(p)).map((p) => note(`Plano ${p.plan_id}. ${forceFailure(p)}`, 'warn')),
      table, h('div', { class: 'adb-buttons' }, remove));
  };
  try { await load(); } catch (e) { dlg.setStatus(errorMessage(e), 'error'); }
}

function renderReport(container, s, db, kind) {
  const st = { metric: 'duration', hours: '24' };
  const out = h('div', { class: 'adb-fill' });
  let seq = 0;
  const load = async () => {
    const mine = ++seq;
    clear(out).append(note('Carregando...'));
    try {
      const options = await readOptions(s, db);
      if (mine !== seq) return;
      if (options.actual_state_desc === 'OFF') {
        clear(out).append(note(`O Repositório de Consultas está desligado no banco '${db}'. Ligue-o nas propriedades do banco para coletar o histórico.`, 'warn'),
          h('div', { class: 'adb-buttons' }, h('button', { class: 'btn', onclick: async () => {
            await studio.invoke('./admin/database.js', 'databaseProperties', s, db, 'repositorio');
            load();
          } }, 'Abrir propriedades...')));
        return;
      }
      const rows = await studio.query(s, (kind === 'top' ? topSql : regressedSql)(st.metric, st.hours), { db });
      if (mine !== seq) return;
      const [key, label, , scale] = metricOf(st.metric);
      const value = (col) => (r) => formatNumber(r[col], scale);
      const columns = kind === 'top'
        ? [{ title: 'Execuções', render: (r) => formatNumber(r.executions) },
          ...(key === 'executions' ? [] : [{ title: `${label} - média`, render: value('avg_value') }, { title: `${label} - total`, render: value('total_value') }]),
          { title: 'Última execução', render: (r) => localTime(r.last_execution_time) }]
        : [{ title: 'Execuções (antes)', render: (r) => formatNumber(r.previous_executions) }, { title: 'Execuções (recente)', render: (r) => formatNumber(r.recent_executions) },
          { title: `${label} (antes)`, render: value('previous_value') }, { title: `${label} (recente)`, render: value('recent_value') },
          { title: 'Piora (%)', render: (r) => formatNumber(regressionPercent(r.previous_value, r.recent_value)) }];
      const open = (r) => queryDetail(s, db, r, st.hours, load);
      clear(out).append(rows.length ? simpleTable([
        { title: 'Consulta', render: (r) => h('button', { class: 'btn', title: 'Detalhes da consulta', onclick: () => open(r) }, String(r.query_id)) },
        { title: 'Texto', render: (r) => short(r.query_sql_text) }, ...columns,
      ], rows, { onDblClick: open }) : note('Nenhuma consulta encontrada no período.'));
    } catch (e) {
      if (mine === seq) clear(out).append(note(errorMessage(e), 'warn'));
    }
  };
  const pick = (key, list) => select(list, st[key], { onchange: (e) => { st[key] = e.target.value; load(); } });
  container.append(h('div', { class: 'adb-pad', style: 'height:100%' },
    h('div', { class: 'adb-buttons' }, labeled('Métrica', pick('metric', METRICS.map(([k, t]) => [k, t]))), labeled('Período', pick('hours', PERIODS)),
      h('button', { class: 'btn', onclick: load }, 'Atualizar')),
    kind === 'regressed' ? note('Compara o período escolhido com o período anterior de mesma duração.') : null, out));
  load();
}

export async function openQueryReport(s, db, kind) {
  const report = REPORTS[kind] ? kind : 'top';
  return studio.openDocument({
    id: `query-store:${s.id}:${db}:${report}`, title: `${REPORTS[report]} - ${db}`, icon: 'report',
    render(container) { renderReport(container, s, db, report); },
  });
}
