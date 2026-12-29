// Repositório de Consultas (Query Store): opções do banco. Dono: agente ADMIN-DB.
import { studio } from '../studio.js';
import { h, clear, confirmBox, select } from '../ui.js';
import { runSteps, row as frow, kv, section, note, unsupportedPage } from './db-common.js';
import { TITLE, supportsQueryStore, OPTIONS_SQL, CAPTURE_MODES, CLEANUP_MODES, MODE_NAME, NUMBERS, stateFromOptions, alterStatements, clearStatement, errorMessage, reasonText } from './query-store-pure.js';
export * from './query-store-pure.js';

export async function readOptions(s, db) {
  const [r] = await studio.query(s, OPTIONS_SQL, { db });
  if (!r) throw new Error('O servidor não devolveu as opções do Repositório de Consultas.');
  return r;
}

/** Página das propriedades do banco. model = {before, after}; preenchido quando a leitura dá certo. */
export async function queryStorePage(c, { s, db, online, model, dlg }) {
  if (!supportsQueryStore(db)) return unsupportedPage(c, TITLE, `O banco de dados '${db}' não aceita o Repositório de Consultas.`);
  if (!online) return unsupportedPage(c, TITLE, 'O banco de dados está indisponível.');
  let r;
  try { r = await readOptions(s, db); } catch (e) { return unsupportedPage(c, TITLE, errorMessage(e)); }
  model.before = stateFromOptions(r);
  model.after = stateFromOptions(r);
  const draw = (cur) => {
    const st = model.after;
    const off = () => st.mode === 'OFF';
    const controls = [];
    const sync = () => { for (const el of controls) el.disabled = off(); };
    const modes = ['OFF', 'READ_WRITE'];
    if (!modes.includes(model.before.mode)) modes.push(model.before.mode);
    const bind = (label, el) => { el.setAttribute('aria-label', label); return frow(label + ':', el); };
    const combo = (key, label, list) => {
      const options = st[key] && !list.some(([v]) => v === st[key]) ? [...list, [st[key], st[key]]] : list;
      const el = select(options, st[key], { onchange: (e) => { st[key] = e.target.value; } });
      controls.push(el);
      return bind(label, el);
    };
    const number = ([key, , label, min]) => {
      const el = h('input', { class: 'inp num', type: 'number', min, step: 1, value: st[key], oninput: (e) => { st[key] = e.target.value; } });
      controls.push(el);
      return bind(label, el);
    };
    const mode = select(modes.map((m) => [m, MODE_NAME[m] || m]), st.mode, { onchange: (e) => { st.mode = e.target.value; sync(); } });
    const purge = h('button', {
      class: 'btn', onclick: async () => {
        const yes = await confirmBox(`Limpar o Repositório de Consultas do banco '${db}'?\n\nTodo o histórico de consultas, planos e estatísticas será apagado. Não há como desfazer.`, TITLE);
        if (yes !== 'Sim') return;
        purge.disabled = true;
        try {
          await runSteps(s, [clearStatement(db)]);
          dlg.setStatus('Repositório de Consultas limpo.', 'ok');
          draw(await readOptions(s, db));
        } catch (e) { dlg.setStatus(errorMessage(e), 'error'); } finally { purge.disabled = false; }
      },
    }, 'Limpar dados de consultas...');
    clear(c).append(
      section('Situação', kv([['Estado atual', MODE_NAME[cur.actual_state_desc] || cur.actual_state_desc], ['Motivo de somente leitura', reasonText(cur.readonly_reason)], ['Espaço usado (MB)', cur.current_storage_size_mb]])),
      section('Geral', bind('Modo de operação (solicitado)', mode), ...NUMBERS.map(number),
        combo('capture', 'Modo de captura de consultas', CAPTURE_MODES), combo('cleanup', 'Limpeza baseada em tamanho', CLEANUP_MODES)),
      h('div', { class: 'adb-buttons' }, purge),
      note('Limpar apaga o histórico imediatamente, sem esperar o botão OK.', 'warn'));
    sync();
  };
  draw(r);
}
