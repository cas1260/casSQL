// Encerrar processo, detalhes de sessão e texto conhecido de lotes. Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, showDialog, confirmBox, textarea, toast, copyText } from '../ui.js';
import { textForHandle } from './server-pure.js';

/** Encerra uma sessão (KILL) depois de confirmar. Devolve true se encerrou. */
export async function killProcess(s, spid) {
  const n = Number(spid);
  if (!Number.isInteger(n) || n <= 0) throw new Error(`ID de sessão inválido: ${spid}`);
  const r = await confirmBox(`Tem certeza de que deseja encerrar o processo ${n}?`, 'Encerrar Processo', ['Sim', 'Não']);
  if (r !== 'Sim') return false;
  studio.status(`Encerrando o processo ${n}...`, 'busy');
  try {
    await studio.exec(s, `KILL ${n}`);
  } catch (e) {
    studio.status(`Falha ao encerrar o processo ${n}.`, 'error');
    throw e;
  }
  studio.status(`Processo ${n} encerrado.`, 'ok');
  toast(`Processo ${n} encerrado.`, 'ok');
  return true;
}

/** Estatísticas de consultas (única fonte de texto SQL no casSQL: não há dm_exec_sql_text). */
export async function queryStats(s) {
  try { return await studio.query(s, 'SELECT sql_hash, sql_sample, execution_count, total_elapsed_time, min_elapsed_time, max_elapsed_time, avg_elapsed_time, total_rows, last_execution_time FROM sys.dm_exec_query_stats'); } catch { return []; }
}

/** Texto do lote em execução de uma sessão, se o casSQL permitir descobrir:
 *  1) mesmo lote já concluído antes (dm_exec_query_stats casa pelo hash do sql_handle); senão null. */
export async function sessionSql(s, row, stats) {
  const list = stats || await queryStats(s);
  return row?.sql_handle ? textForHandle(row.sql_handle, list) : null;
}

/** Diálogo "Detalhes do Processo" (Monitor de Atividades). row: linha da grade Processos. */
export async function processDetails(s, row, opts = {}) {
  const text = await sessionSql(s, row);
  const box = textarea(text ?? '', { readOnly: true, rows: 12, style: 'width:100%;font-family:var(--font-mono);resize:vertical' });
  const info = [['ID da Sessão', row.session_id], ['Logon', row.login_name], ['Banco de Dados', row.db], ['Comando', row.command], ['Aplicativo', row.program_name],
    ['Nome do Host', row.host_name], ['Status', row.task_state], ['Bloqueado por', Number(row.blocking_session_id) > 0 ? row.blocking_session_id : '']];
  return showDialog({
    title: `Detalhes do Processo ${row.session_id}`, icon: 'properties', width: 640, resizable: true, server: s, db: row.db,
    content: h('div', { class: 'form' },
      h('table', { class: 'adm-kv' }, info.map(([k, v]) => h('tr', null, h('td', { class: 'k' }, k), h('td', null, v == null ? '' : String(v))))),
      h('label', { class: 'lbl' }, 'Último lote Transact-SQL'),
      box,
      text == null ? h('div', { class: 'adm-note warn' }, icon('warning'),
        h('span', null, 'O casSQL não expõe o texto de lotes em execução (não existe sys.dm_exec_sql_text/input_buffer). O texto aparece aqui quando o mesmo lote já foi concluído antes e consta em sys.dm_exec_query_stats.')) : null),
    buttons: [
      ...(text ? [{ text: 'Copiar', onClick: () => { copyText(text); return false; } }, { text: 'Abrir em Nova Consulta', onClick: () => studio.openQuery({ server: s, db: row.db || undefined, text }) && true }] : []),
      ...(opts.onKill ? [{ text: 'Encerrar Processo', onClick: async (d) => { if (await opts.onKill(row)) return true; return false; } }] : []),
      { text: 'Fechar', primary: true, cancel: true },
    ],
  }).result;
}
