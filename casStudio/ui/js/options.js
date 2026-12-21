// Ferramentas > Opções: árvore à esquerda, página à direita. Edita general, editor, query e explorer.
// Dono: agente SHELL. As páginas trabalham sobre uma cópia; OK grava (studio.applySettings) e emite settings-changed.
import { studio } from './studio.js';
import { h, icon, clear, showDialog, field, input, numberInput, select, checkbox, groupBox, toast, errText } from './ui.js';
import { clone, mergeSettings, DEFAULT_QUERY_SHORTCUTS, parseShortcut } from './shell/pure.js';

const FONTS = ['Consolas', 'Cascadia Mono', 'Cascadia Code', 'Courier New', 'Menlo', 'Monaco', 'DejaVu Sans Mono', 'Lucida Console', 'monospace'];
const ISOLATION = ['READ UNCOMMITTED', 'READ COMMITTED', 'REPEATABLE READ', 'SNAPSHOT', 'SERIALIZABLE'];

/** Liga um controle a w[path] (string/número/booleano). */
function bind(ctl, obj, key, kind = 'text') {
  if (kind === 'bool') { ctl.checked = !!obj[key]; ctl.input.addEventListener('change', () => { obj[key] = ctl.input.checked; }); return ctl; }
  const el = ctl;
  if (kind === 'num') { el.value = obj[key] ?? ''; el.addEventListener('input', () => { const n = Number(el.value); if (el.value !== '' && Number.isFinite(n)) obj[key] = n; }); }
  else { el.value = obj[key] ?? ''; el.addEventListener('input', () => { obj[key] = el.value; }); el.addEventListener('change', () => { obj[key] = el.value; }); }
  return el;
}
const chk = (label, obj, key) => bind(checkbox(label, !!obj[key]), obj, key, 'bool');
const num = (obj, key, attrs = {}) => bind(numberInput(obj[key], attrs), obj, key, 'num');
const sel = (opts, obj, key) => bind(select(opts, obj[key]), obj, key);
const note = (t) => h('div', { class: 'hint' }, t);

// ---- páginas ------------------------------------------------------------------------------------
const PAGES = [];
const page = (id, title, parent, render) => PAGES.push({ id, title, parent, render });

page('env', 'Ambiente', null, (c) => c.append(note('Escolha uma categoria à esquerda.')));

page('env.general', 'Geral', 'env', (c, w) => {
  const g = w.general;
  c.append(
    groupBox('Tema de cores', field('Tema:', sel([['blue', 'Azul'], ['dark', 'Escuro']], g, 'theme'))),
    groupBox('Na inicialização', field('Ao iniciar:', sel([['explorer-query', 'Abrir Pesquisador de Objetos e janela de consulta'], ['explorer', 'Abrir Pesquisador de Objetos'], ['empty', 'Abrir um ambiente vazio']], g, 'startup'))),
    groupBox('Barra de status', chk('Mostrar barra de status', g, 'showStatusBar'),
      field('Cor personalizada (vazio = padrão):', (() => {
        const col = h('input', { type: 'color', class: 'inp', style: 'width:60px;padding:0', value: g.statusBarColor || '#007acc', oninput: () => { g.statusBarColor = col.value; } });
        return h('div', { class: 'row' }, col, h('button', { class: 'btn', onclick: () => { g.statusBarColor = null; col.value = '#007acc'; } }, 'Padrão'));
      })())));
});

page('env.fonts', 'Fontes e Cores', 'env', (c, w) => {
  const e = w.editor, q = w.query;
  const family = h('input', { class: 'inp', list: 'opt-fonts', value: String(e.fontFamily || '').split(',')[0].replace(/["']/g, '').trim(), oninput: () => { e.fontFamily = family.value ? `"${family.value}", Consolas, Menlo, monospace` : ''; } });
  const dl = h('datalist', { id: 'opt-fonts' }, FONTS.map((f) => h('option', { value: f })));
  const preview = h('pre', { class: 'opt-preview' }, 'SELECT TOP (10) name, create_date\nFROM sys.databases\nWHERE name <> N\'tempdb\';');
  const upd = () => { preview.style.fontFamily = e.fontFamily || 'var(--font-mono)'; preview.style.fontSize = (e.fontSize || 13) + 'px'; };
  family.addEventListener('input', upd);
  const size = num(e, 'fontSize', { min: 8, max: 40 }); size.addEventListener('input', upd);
  upd();
  c.append(
    groupBox('Editor de texto', field('Fonte (largura fixa):', h('div', { class: 'grow' }, family, dl)), field('Tamanho:', size), preview),
    groupBox('Resultados em grade', field('Tamanho da fonte da grade:', num(q, 'gridFontSize', { min: 8, max: 32 }))));
});

page('env.keyboard', 'Teclado', 'env', (c, w) => {
  const sc = w.general.queryShortcuts;
  const keys = Object.keys(DEFAULT_QUERY_SHORTCUTS);
  const rows = keys.map((k) => {
    const inp = h('input', { class: 'inp', value: sc[k] || '', spellcheck: false, placeholder: '(vazio)', oninput: () => { sc[k] = inp.value; } });
    return h('tr', null, h('td', { class: 'kb-key' }, k), h('td', null, inp));
  });
  c.append(
    note('Atalhos de consulta: executam o comando numa nova janela com a mesma conexão. Se houver texto selecionado, ele é passado como argumento do procedimento (como Alt+F1 = sp_help).'),
    h('table', { class: 'opt-table' }, h('thead', null, h('tr', null, h('th', null, 'Atalho'), h('th', null, 'Procedimento armazenado ou instrução SQL'))), h('tbody', null, rows)),
    h('div', null, h('button', { class: 'btn', onclick: () => { Object.assign(sc, clone(DEFAULT_QUERY_SHORTCUTS)); c.replaceChildren(); PAGES.find((p) => p.id === 'env.keyboard').render(c, w); } }, 'Restaurar padrões')));
});

page('env.recover', 'Recuperação Automática', 'env', (c, w) => {
  const g = w.general;
  c.append(
    groupBox('Recuperação automática', note('Rascunhos de consultas não salvas são guardados neste navegador e oferecidos ao reabrir.'),
      field('Salvar informações de recuperação a cada (minutos, 0 = desligado):', num(g, 'autoRecoverMinutes', { min: 0, max: 120 }))),
    groupBox('Arquivos recentes', h('div', { class: 'row' }, h('span', null, `${(g.recentFiles || []).length} arquivo(s) na lista`), h('button', { class: 'btn', onclick: () => { g.recentFiles = []; toast('Lista de arquivos recentes limpa (aplicado ao clicar OK).', 'info'); } }, 'Limpar lista')),
      h('div', { class: 'row' }, h('span', null, `${(g.mruServers || []).length} servidor(es) recente(s)`), h('button', { class: 'btn', onclick: () => { g.mruServers = []; toast('Lista de servidores recentes limpa (aplicado ao clicar OK).', 'info'); } }, 'Limpar lista'))));
});

page('editor', 'Editor de Texto', null, (c) => c.append(note('Escolha uma categoria à esquerda.')));
page('editor.general', 'Transact-SQL > Geral', 'editor', (c, w) => {
  const e = w.editor;
  c.append(groupBox('Configurações', chk('Números de linha', e, 'lineNumbers'), chk('Quebra automática de linha', e, 'wordWrap'), chk('Realçar a linha atual', e, 'highlightCurrentLine'), chk('Fechar parênteses, colchetes e aspas automaticamente', e, 'autoCloseBrackets')));
});
page('editor.tabs', 'Transact-SQL > Guias', 'editor', (c, w) => {
  const e = w.editor;
  const mode = h('div', { class: 'col' }, ...['Inserir espaços', 'Manter guias'].map((t, i) => { const r = h('input', { type: 'radio', name: 'tabmode', checked: (i === 0) === !!e.insertSpaces, onchange: () => { e.insertSpaces = i === 0; } }); return h('label', { class: 'chk' }, r, h('span', null, t)); }));
  c.append(groupBox('Guias', field('Tamanho da guia:', num(e, 'tabSize', { min: 1, max: 16 })), mode));
});
page('editor.intellisense', 'Transact-SQL > IntelliSense', 'editor', (c, w) => {
  const e = w.editor;
  c.append(groupBox('IntelliSense', chk('Habilitar IntelliSense', e, 'intellisense'), chk('Colocar palavras-chave em maiúsculas ao completar', e, 'uppercaseKeywords')));
});

page('exec', 'Execução da Consulta', null, (c) => c.append(note('Escolha uma categoria à esquerda.')));
page('exec.general', 'SQL Server > Geral', 'exec', (c, w) => {
  const q = w.query;
  const rc = num(q, 'rowcount', { min: 0 });
  const ts = num(q, 'textsize', { min: 0 });
  c.append(
    groupBox('Execução', field('Definir SET ROWCOUNT (0 = ilimitado):', rc), field('Definir SET TEXTSIZE:', ts),
      field('Tempo limite de execução (segundos, 0 = sem limite):', num(q, 'execTimeout', { min: 0 })),
      field('Máximo de linhas recebidas por resultado:', num(q, 'maxRows', { min: 1 }))),
    groupBox('Separador de lotes', field('Separador:', h('input', { class: 'inp', value: 'GO', disabled: true, style: 'width:80px' })), note('O separador GO (em linha própria, com repetição opcional: GO 3) é fixo no casStudio.')),
    groupBox('Opções', chk('Ao executar a consulta, definir SET NOCOUNT ON', q, 'nocount'), chk('Modo SQLCMD por padrão em novas consultas', q, 'sqlcmdMode')));
});
page('exec.advanced', 'SQL Server > Avançado', 'exec', (c, w) => {
  const q = w.query;
  c.append(
    groupBox('Opções SET', chk('SET NOCOUNT', q, 'nocount'), chk('SET NOEXEC', q, 'noexec'), chk('SET PARSEONLY', q, 'parseonly'), chk('SET CONCAT_NULL_YIELDS_NULL', q, 'concatNullYieldsNull'),
      chk('SET ARITHABORT', q, 'arithAbort'), chk('SET XACT_ABORT', q, 'xactAbort')),
    groupBox('Comportamento', field('Nível de isolamento da transação:', sel(ISOLATION, q, 'isolation')), field('SET DEADLOCK_PRIORITY:', sel(['LOW', 'NORMAL', 'HIGH'], q, 'deadlockPriority')),
      field('SET LOCK_TIMEOUT (ms, -1 = infinito):', num(q, 'lockTimeout', { min: -1 }))));
});
page('exec.ansi', 'SQL Server > ANSI', 'exec', (c, w) => {
  const q = w.query;
  c.append(groupBox('ANSI', chk('SET ANSI_DEFAULTS', q, 'ansiDefaults'), chk('SET QUOTED_IDENTIFIER', q, 'quotedIdentifier'), chk('SET ANSI_NULL_DFLT_ON', q, 'ansiNullDfltOn'),
    chk('SET IMPLICIT_TRANSACTIONS', q, 'implicitTransactions'), chk('SET CURSOR_CLOSE_ON_COMMIT', q, 'cursorCloseOnCommit'), chk('SET ANSI_PADDING', q, 'ansiPadding'),
    chk('SET ANSI_WARNINGS', q, 'ansiWarnings'), chk('SET ANSI_NULLS', q, 'ansiNulls')));
});

page('res', 'Resultados da Consulta', null, (c) => c.append(note('Escolha uma categoria à esquerda.')));
page('res.general', 'SQL Server > Geral', 'res', (c, w) => {
  const q = w.query;
  c.append(
    groupBox('Formato padrão de saída', field('Padrão dos resultados:', sel([['grid', 'Resultados em grade'], ['text', 'Resultados em texto'], ['file', 'Resultados em arquivo']], q, 'resultsMode'))),
    groupBox('Opções', chk('Incluir cabeçalhos de coluna ao copiar ou salvar os resultados', q, 'copyWithHeaders'), chk('Exibir a guia Mensagens', q, 'showMessagesTab'), chk('Tocar o som do Windows ao concluir a consulta', q, 'playSoundOnDone')));
});
page('res.grid', 'SQL Server > Resultados em Grade', 'res', (c, w) => {
  const q = w.query;
  c.append(groupBox('Resultados em grade', field('Máximo de caracteres recuperados (dados não XML):', num(q, 'maxCharsGrid', { min: 1 })),
    chk('Incluir a consulta nos resultados', q, 'includeQueryInResults'), chk('Incluir cabeçalhos de coluna ao copiar ou salvar os resultados', q, 'copyWithHeaders'),
    chk('Descartar resultados após a execução', q, 'discardResults'), chk('Exibir resultados em uma guia separada', q, 'separateTab')));
});
page('res.text', 'SQL Server > Resultados em Texto', 'res', (c, w) => {
  const q = w.query;
  const delim = sel([['column', 'Alinhado por colunas'], ['tab', 'Delimitado por tabulação'], ['comma', 'Delimitado por vírgula'], ['space', 'Delimitado por espaço'], ['custom', 'Personalizado']], q, 'textDelimiter');
  c.append(groupBox('Resultados em texto', field('Formato de saída:', delim), field('Delimitador personalizado:', bind(input(''), q, 'customDelimiter')),
    chk('Incluir cabeçalhos de coluna no conjunto de resultados', q, 'includeHeaders'), field('Número máximo de caracteres exibidos em cada coluna:', num(q, 'maxCharsText', { min: 1, max: 8192 }))));
});

page('oe', 'Pesquisador de Objetos', null, (c) => c.append(note('Escolha uma categoria à esquerda.')));
page('oe.commands', 'Comandos', 'oe', (c, w) => {
  const x = (w.explorer ||= {});
  c.append(groupBox('Valor para a instrução "Selecionar as N linhas superiores"', field('Selecionar as N linhas superiores:', num(x, 'selectTopN', { min: 1 }))),
    groupBox('Valor para "Editar as N linhas superiores"', field('Editar as N linhas superiores:', num(x, 'editTopN', { min: 1 }))));
});
page('oe.scripting', 'Scripts', 'oe', async (c) => {
  try {
    const mod = await import('./scripting.js');
    if (typeof mod.renderOptionsPage !== 'function') throw new Error('scripting.renderOptionsPage não existe');
    await mod.renderOptionsPage(c);
  } catch (e) { c.append(h('div', { class: 'dock-error' }, icon('warning'), h('span', null, `Recurso indisponível: ${errText(e)}`))); }
});

// ---- diálogo --------------------------------------------------------------------------------------
export async function showOptions(initialPage = 'env.general') {
  const work = clone(mergeSettings(studio.settings));
  work.general.queryShortcuts = { ...DEFAULT_QUERY_SHORTCUTS, ...(work.general.queryShortcuts || {}) };
  const pane = h('div', { class: 'opt-page-body' });
  const title = h('div', { class: 'dlg-page-title' });
  const tree = h('div', { class: 'opt-tree', tabIndex: 0 });
  const open = new Set(['env', 'editor', 'exec', 'res', 'oe']);
  const rendered = new Map();
  let current = null;

  function show(id) {
    const p = PAGES.find((x) => x.id === id);
    if (!p) return;
    if (!p.parent) open.add(id);
    current = id;
    title.textContent = (p.parent ? PAGES.find((x) => x.id === p.parent).title + ' > ' : '') + p.title;
    for (const el of rendered.values()) el.hidden = true;
    if (!rendered.has(id)) {
      const c = h('div', { class: 'dlg-page' });
      rendered.set(id, c);
      pane.append(c);
      try { const r = p.render(c, work); if (r?.catch) r.catch((e) => c.append(h('div', { class: 'err-text' }, errText(e)))); } catch (e) { c.append(h('div', { class: 'err-text' }, errText(e))); }
    }
    rendered.get(id).hidden = false;
    drawTree();
  }
  function drawTree() {
    clear(tree);
    for (const p of PAGES.filter((x) => !x.parent)) {
      const kids = PAGES.filter((x) => x.parent === p.id);
      const isOpen = open.has(p.id);
      tree.append(h('div', { class: 'opt-node top' + (current === p.id ? ' active' : ''), onclick: () => { if (isOpen && current === p.id) open.delete(p.id); else open.add(p.id); show(kids[0]?.id || p.id); } },
        h('span', { class: 'tw' }, isOpen ? '▾' : '▸'), h('span', null, p.title)));
      if (isOpen) for (const k of kids) tree.append(h('div', { class: 'opt-node kid' + (current === k.id ? ' active' : ''), onclick: () => show(k.id) }, h('span', null, k.title)));
    }
  }

  const dlg = showDialog({
    title: 'Opções', icon: 'properties', width: 860, height: 560, class: 'opt-dlg',
    content: (body) => {
      body.classList.add('with-pages');
      body.append(h('div', { class: 'dlg-pages opt-nav' }, tree), h('div', { class: 'dlg-page-wrap' }, title, h('div', { class: 'dlg-page-host' }, pane)));
      show(PAGES.some((p) => p.id === initialPage) ? initialPage : 'env.general');
    },
    buttons: [
      { text: 'OK', primary: true, onClick: async () => {
        for (const sc of Object.values(work.general.queryShortcuts)) if (String(sc).length > 4000) throw new Error('Um atalho de consulta é longo demais.');
        for (const k of Object.keys(work.general.queryShortcuts)) { if (!parseShortcut(k).length) throw new Error(`Atalho inválido: ${k}`); }
        for (const k of ['fontSize', 'tabSize']) if (!(work.editor[k] > 0)) throw new Error('Informe um tamanho de fonte e de guia válidos.');
        await studio.applySettings(work);
      } },
      { text: 'Cancelar', cancel: true },
      { text: 'Redefinir tudo', onClick: async () => {
        const { DEFAULT_SETTINGS } = await import('./shell/pure.js');
        Object.assign(work.editor, clone(DEFAULT_SETTINGS.editor)); Object.assign(work.query, clone(DEFAULT_SETTINGS.query));
        Object.assign(work.explorer, clone(DEFAULT_SETTINGS.explorer)); work.general.theme = 'blue';
        work.general.queryShortcuts = clone(DEFAULT_QUERY_SHORTCUTS);
        rendered.forEach((el) => el.remove()); rendered.clear(); show(current);
        dlg.setStatus('Padrões restaurados (clique em OK para aplicar).', 'info');
        return false;
      } },
    ],
  });
  return dlg.result;
}
