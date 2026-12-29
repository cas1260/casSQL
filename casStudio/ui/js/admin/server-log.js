// Visualizador do Arquivo de Log (SSMS: Visualizador de Arquivos de Log). Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, clear, input, checkbox, showDialog, confirmBox, alertBox, field, errText, copyText } from '../ui.js';
import { fmtLogDate, isoToMs, filterLog, parseLogText, csv, logFiles, logFileLabel, agentLevel, logErrorText } from './server-pure.js';
import { fgrid, saveText, saveCsv, serverLabel } from './server-ui.js';

/** xp_readerrorlog devolve LogDate como datetime; vira texto 'YYYY-MM-DD HH:MM:SS.mmm' para filtrar e formatar. */
const READ = (n, kind) => `CREATE TABLE #adm_log (LogDate DATETIME, ProcessInfo NVARCHAR(64), Text NVARCHAR(4000));
INSERT #adm_log EXEC xp_readerrorlog ${Number(n) || 0}, ${kind === 2 ? 2 : 1};
SELECT CONVERT(NVARCHAR(23), LogDate, 121) AS d, ProcessInfo AS source, Text AS text FROM #adm_log ORDER BY LogDate DESC;
DROP TABLE #adm_log;`;

/** kind: 1 = SQL Server, 2 = SQL Server Agent. */
export async function listErrorLogs(s, kind = 1) {
  return logFiles(await studio.query(s, `EXEC sp_enumerrorlogs ${kind === 2 ? 2 : 1}`));
}

export async function recycleErrorLog(s, kind = 1) {
  const who = kind === 2 ? 'SQL Server Agent' : 'SQL Server';
  const r = await confirmBox(`Reciclar o log de erros do ${who}? O log atual será arquivado e outro começará. São guardados seis arquivos: o mais antigo além desses pode ser excluído.`, 'Reciclar Log', ['Sim', 'Não']);
  if (r !== 'Sim') return;
  try {
    await studio.query(s, kind === 2 ? 'EXEC msdb.dbo.sp_cycle_agent_errorlog' : 'EXEC sp_cycle_errorlog');
  } catch (e) { await alertBox(logErrorText(e, kind), 'Reciclar Log', 'error'); return; }
  studio.emit('objects-changed', { server: s, folder: 'error-logs' });
}

export async function readErrorLog(s, archive, kind = 1) {
  const res = await studio.query(s, READ(archive, kind));
  return res.map((r) => ({ date: r.d ?? '', source: kind === 2 ? agentLevel(r.source) : r.source ?? '', text: r.text ?? '' }));
}

/** archive: número do log arquivado a abrir (0 = atual). */
export async function errorLogViewer(s, archive) {
  const doc = studio.openDocument({
    id: `error-log:${s.id ?? s.name}`, title: `Visualizador do Arquivo de Log - ${serverLabel(s)}`, icon: 'log',
    render: (c, d) => mount(c, d, s, Number(archive) || 0),
    onClose: () => { doc.off?.(); },
  });
  if (archive != null && doc.selectArchive) doc.selectArchive(Number(archive) || 0);
  return doc;
}

function mount(container, doc, s, initial) {
  let rows = [], loaded = null; // loaded = {label}
  let current = { kind: 1, archive: initial }; // log do servidor escolhido; o que o Atualizar relê
  const sel = { sources: new Map() };
  const filter = { from: '', to: '', text: '', source: '' };
  const tree = h('div', { class: 'adm-log-tree' });
  const detail = h('textarea', { class: 'inp adm-log-detail', readOnly: true, spellcheck: false, placeholder: 'Selecione uma mensagem para ver os detalhes.' });
  const detailHead = h('div', { class: 'adm-log-detail-head' });
  const status = h('span', { class: 'adm-dim' });
  const grid = fgrid([
    { key: 'dateText', title: 'Data', width: 150 }, { key: 'source', title: 'Origem', width: 130, filter: true }, { key: 'text', title: 'Mensagem', tip: (r) => r.text, render: (r) => String(r.text).replace(/\s+/g, ' ') },
  ], {
    rowKey: (r) => r.id, limit: 3000, sort: { key: 'id', dir: 'asc' }, empty: 'Nenhuma mensagem de log para os critérios atuais.',
    onSelect: (r) => { detailHead.textContent = `${r.dateText} - ${r.source}`; detail.value = r.text; },
    onRender: (v, t, cut) => { status.textContent = `${v} de ${t} mensagens${cut ? ' (exibindo as primeiras 3000)' : ''}${loaded ? ` - ${loaded.label}` : ''}`; },
  });

  const show = () => grid.setRows(filterLog(rows, filter).map((r, i) => ({ ...r, id: r.id ?? i, dateText: fmtLogDate(r.date) })));
  const setRows = (list, label) => { rows = list.map((r, i) => ({ ...r, id: i })); loaded = { label }; show(); detail.value = ''; detailHead.textContent = ''; };

  const keyOf = ({ kind, archive }) => `${kind === 2 ? 'a' : 's'}${archive}`;
  const mark = () => {
    tree.querySelectorAll('.adm-log-item.sel').forEach((x) => x.classList.remove('sel'));
    tree.querySelector(`[data-k="${keyOf(current)}"]`)?.classList.add('sel');
  };

  async function load(archive, kind = 1) {
    current = { kind, archive };
    mark();
    status.textContent = 'Carregando...';
    try {
      const list = await readErrorLog(s, archive, kind);
      setRows(list, `${kind === 2 ? 'SQL Server Agent' : 'SQL Server'} - ${archive === 0 ? 'Atual' : `Arquivo nº ${archive}`}`);
    } catch (e) { rows = []; show(); status.textContent = `Falha ao ler o log: ${logErrorText(e, kind)}`; }
  }

  const tick = (key, label, ic, on) => {
    const cb = checkbox(label, !!sel.sources.get(key), { onchange: () => { sel.sources.set(key, cb.checked); } });
    on?.(cb);
    return h('div', { class: 'adm-log-node' }, icon(ic), cb);
  };

  async function buildTree() {
    const group = async (kind) => {
      let files;
      try { files = await listErrorLogs(s, kind); } catch (e) {
        const msg = logErrorText(e, kind);
        return [h('div', { class: 'adm-log-item adm-dim', title: msg }, icon('warning'), h('span', null, msg))];
      }
      // A lista do Agent pode vir vazia ou sem o arquivo 0; o log atual continua legível.
      if (!files.some((f) => f.archive === 0)) files.unshift({ archive: 0 });
      return files.map((f) => {
        const label = logFileLabel(f);
        return h('div', { class: 'adm-log-item', title: label, onclick: () => load(f.archive, kind), dataset: { k: keyOf({ kind, archive: f.archive }) } }, icon('log'), h('span', null, label));
      });
    };
    const [server, agent] = await Promise.all([group(1), group(2)]);
    clear(tree);
    tree.append(h('div', { class: 'adm-log-group' }, icon('server'), ' SQL Server'), ...server,
      h('div', { class: 'adm-log-group' }, icon('agent'), ' SQL Server Agent'), ...agent,
      h('div', { class: 'adm-log-group' }, icon('file'), ' Arquivo externo'),
      h('div', { class: 'adm-log-item', onclick: () => loadFile() }, icon('open'), h('span', null, 'Carregar Log de Arquivo...')));
    mark();
  }

  // Relê a lista e o log escolhido; se ele não existir (ou sem permissão no servidor), abre o primeiro disponível.
  async function refresh() {
    await buildTree();
    const item = tree.querySelector(`[data-k="${keyOf(current)}"]`) || tree.querySelector('[data-k]');
    if (item) item.click(); else setRows([], 'Nenhum log disponível');
  }

  async function loadFile() {
    const f = await studio.openFileDialog({ title: 'Carregar Log de Arquivo', filters: [['Arquivos de log', '.log', '.txt', '.out'], ['Todos os arquivos', '*']] });
    if (!f) return;
    setRows(parseLogText(f.text), `Arquivo: ${f.path}`);
  }

  const doFilter = () => {
    const f = input(filter.from, { placeholder: 'AAAA-MM-DD [hh:mm[:ss]]' }), t = input(filter.to, { placeholder: 'AAAA-MM-DD [hh:mm[:ss]]' });
    const txt = input(filter.text), src = input(filter.source);
    return showDialog({
      title: 'Filtro do Log', icon: 'filter', width: 480, resizable: false,
      content: h('div', { class: 'form' }, field('Data inicial:', f), field('Data final:', t), field('Origem contém:', src), field('Mensagem contém:', txt)),
      buttons: [{
        text: 'Aplicar Filtro', primary: true,
        onClick: () => {
          for (const [lbl, v] of [['inicial', f.value], ['final', t.value]]) if (v.trim() && Number.isNaN(isoToMs(v.trim()))) throw new Error(`Data ${lbl} inválida. Use AAAA-MM-DD ou AAAA-MM-DD hh:mm:ss.`);
          Object.assign(filter, { from: f.value.trim(), to: t.value.trim(), text: txt.value.trim(), source: src.value.trim() });
          show(); filterBtn.classList.toggle('on', !!(filter.from || filter.to || filter.text || filter.source));
        },
      }, { text: 'Limpar Filtro', onClick: () => { Object.assign(filter, { from: '', to: '', text: '', source: '' }); show(); filterBtn.classList.remove('on'); } }, { text: 'Cancelar', cancel: true }],
    }).result;
  };

  const search = input('', { placeholder: 'Pesquisar...', style: 'width:170px' });
  let hitIdx = -1;
  const find = (dir = 1) => {
    const q = search.value.trim().toLowerCase();
    if (!q) return;
    const vis = grid.visible();
    if (!vis.length) return;
    const start = hitIdx < 0 ? (dir > 0 ? 0 : vis.length - 1) : hitIdx + dir;
    for (let k = 0; k < vis.length; k++) {
      const i = (start + k * dir + vis.length * 2) % vis.length;
      if (`${vis[i].dateText} ${vis[i].source} ${vis[i].text}`.toLowerCase().includes(q)) {
        hitIdx = i;
        const tr = [...grid.el.querySelectorAll('tbody tr')][i];
        if (tr) { tr.click(); tr.scrollIntoView({ block: 'nearest' }); } else { detail.value = vis[i].text; detailHead.textContent = `${vis[i].dateText} - ${vis[i].source}`; }
        status.textContent = `Encontrado na linha ${i + 1} de ${vis.length}`;
        return;
      }
    }
    status.textContent = `"${search.value}" não encontrado.`;
  };
  search.addEventListener('keydown', (e) => { if (e.key === 'Enter') find(e.shiftKey ? -1 : 1); });

  const btn = (ic, text, fn, title) => h('button', { class: 'btn', title: title || text, onclick: () => Promise.resolve(fn()).catch((e) => { status.textContent = errText(e); }) }, icon(ic), ' ', text);
  const filterBtn = btn('filter', 'Filtro...', doFilter);
  const bar = h('div', { class: 'adm-mon-bar' },
    btn('refresh', 'Atualizar', refresh),
    filterBtn, search, btn('find', 'Pesquisar', () => find(1)), btn('up', '', () => find(-1), 'Anterior'),
    btn('save', 'Exportar', async () => {
      const vis = grid.visible();
      const ok = await saveText(`log-${Date.now() % 100000}.log`, vis.map((r) => `${r.dateText}\t${r.source}\t${String(r.text).replace(/\r?\n/g, ' ')}`).join('\r\n') + '\r\n', [['Arquivos de log', '.log'], ['Todos os arquivos', '*']]);
      return ok;
    }, 'Exportar mensagens visíveis para .log'),
    btn('copy', 'CSV', () => saveCsv('log.csv', ['Data', 'Origem', 'Mensagem'], grid.visible().map((r) => [r.dateText, r.source, r.text])), 'Exportar para CSV'),
    btn('open', 'Carregar Log de Arquivo', loadFile),
    btn('refresh', 'Reciclar Log do Servidor', () => recycleErrorLog(s, 1)),
    btn('refresh', 'Reciclar Log do Agent', () => recycleErrorLog(s, 2)));
  const left = h('div', { class: 'adm-log-left' }, h('div', { class: 'adm-log-left-head' }, 'Selecionar logs'), tree);
  const right = h('div', { class: 'adm-log-right' }, h('div', { class: 'adm-log-grid' }, grid.el), detailHead, detail);
  container.append(h('div', { class: 'adm-log' }, bar, h('div', { class: 'adm-log-main' }, left, right), h('div', { class: 'adm-log-status' }, status)));

  doc.selectArchive = (n) => { tree.querySelector(`[data-k="s${n}"]`)?.click(); };
  doc.off = studio.on('objects-changed', (p) => {
    if (p?.server === s && p.folder === 'error-logs') refresh().catch((e) => { status.textContent = errText(e); });
  });
  refresh().catch((e) => { status.textContent = errText(e); });
}
