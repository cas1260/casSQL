// Assistente "Gerar e Publicar Scripts": Introdução → Escolher Objetos → Definir Opções de Script → Resumo → Salvar Scripts.
import { studio } from './studio.js';
import { h, showDialog, icon, checkbox, radio, input, showError, propertyGrid, clear, toast, copyText } from './ui.js';
import { SCRIPT_OPTIONS, withDefaults } from './scripting-gen.js';
import { generateAll, combine, entryText, fileNameOf, KIND_TITLE, KIND_ORDER, keyOf } from './scripting-batch.js';
import { listObjects } from './scripting-meta.js';

const GROUPS = [
  ['tables', 'Tabelas', 'table'], ['views', 'Exibições', 'view'], ['procedures', 'Procedimentos Armazenados', 'procedure'],
  ['functions', 'Funções', 'function'], ['types', 'Tipos de Dados Definidos pelo Usuário', 'type'], ['schemas', 'Esquemas', 'schema'],
  ['users', 'Usuários', 'user'], ['roles', 'Funções de Banco de Dados', 'role'], ['synonyms', 'Sinônimos', 'synonym'],
  ['sequences', 'Sequências', 'sequence'], ['triggers', 'Gatilhos de Banco de Dados', 'trigger'],
];
const STEPS = ['Introdução', 'Escolher Objetos', 'Definir Opções de Script', 'Resumo', 'Salvar Scripts'];

export async function generateScriptsWizard(server, db, preselect = null) {
  const state = {
    step: 0, all: true, objs: null, checked: new Set(), output: 'file', file: '', folder: '', opts: withDefaults(studio.settings?.scripting), running: false, done: false, entries: [],
  };
  try { state.objs = await listObjects(server, db); } catch (e) { return showError(e, 'Gerar Scripts'); }
  if (preselect) { state.all = false; for (const o of [].concat(preselect)) state.checked.add(`${o.kind}|${keyOf(o)}`); }
  const total = GROUPS.reduce((n, [k]) => n + state.objs[k].length, 0);

  const stepList = h('div', { class: 'dsg-wiz-steps' });
  const page = h('div', { class: 'dsg-wiz-page' });
  const title = h('div', { class: 'dsg-wiz-title' });
  const btnBack = h('button', { class: 'btn', onclick: () => go(state.step - 1) }, '< Anterior');
  const btnNext = h('button', { class: 'btn primary', onclick: () => next() }, 'Próximo >');
  const btnCancel = h('button', { class: 'btn', onclick: () => dlg.close(null) }, 'Cancelar');
  const body = h('div', { class: 'dsg-wiz' }, stepList, h('div', { class: 'dsg-wiz-main' }, title, page,
    h('div', { class: 'dsg-wiz-buttons' }, btnBack, btnNext, btnCancel)));
  const dlg = showDialog({ title: `Gerar e Publicar Scripts - ${db}`, icon: 'script', width: 760, height: 540, content: body, buttons: [], class: 'dsg-wizard' });

  const selected = () => {
    const out = [];
    for (const [k, , kind] of GROUPS) for (const o of state.objs[k]) if (state.all || state.checked.has(`${kind}|${keyOf(o)}`)) out.push(o);
    return out;
  };

  function renderSteps() {
    clear(stepList);
    STEPS.forEach((t, i) => stepList.append(h('div', { class: 'dsg-wiz-step' + (i === state.step ? ' active' : '') + (i < state.step ? ' done' : '') }, h('span', { class: 'n' }, i < state.step ? '✓' : i + 1), t)));
  }

  function pageIntro() {
    page.append(h('p', null, 'Este assistente ajuda a gerar scripts T-SQL para os objetos do banco de dados ', h('b', null, db), '.'),
      h('p', null, 'Você pode escolher os objetos, definir as opções de script e salvar o resultado em um arquivo, em vários arquivos, na Área de Transferência ou em uma nova janela de consulta.'),
      h('p', null, 'Os scripts são gerados a partir do catálogo do casSQL; as tabelas são ordenadas pelas chaves estrangeiras, de modo que o script possa ser executado do início ao fim.'));
  }

  function pageObjects() {
    const all = radio('wz-obj', 'Gerar script de todo o banco de dados e de todos os objetos de banco de dados', state.all);
    const some = radio('wz-obj', 'Selecionar objetos de banco de dados específicos', !state.all);
    const tree = h('div', { class: 'dsg-wiz-tree' });
    const count = h('div', { class: 'hint' });
    const upd = () => { tree.classList.toggle('disabled', state.all); const n = selected().length; count.textContent = `${n} de ${total} objeto(s) selecionado(s).`; };
    for (const [k, label, kind] of GROUPS) {
      const list = state.objs[k];
      if (!list.length) continue;
      const items = h('div', { class: 'dsg-wiz-items' });
      const cbs = list.map((o) => {
        const cb = checkbox(keyOf(o), state.checked.has(`${kind}|${keyOf(o)}`), { onchange: () => { cb.checked ? state.checked.add(`${kind}|${keyOf(o)}`) : state.checked.delete(`${kind}|${keyOf(o)}`); syncHead(); upd(); } });
        items.append(h('div', { class: 'dsg-wiz-item' }, cb));
        return { cb, o };
      });
      const head = checkbox(`${label} (${list.length})`, false, { onchange: () => { for (const { cb, o } of cbs) { cb.checked = head.checked; head.checked ? state.checked.add(`${kind}|${keyOf(o)}`) : state.checked.delete(`${kind}|${keyOf(o)}`); } upd(); } });
      const syncHead = () => { head.input.checked = cbs.every((x) => x.cb.checked); head.input.indeterminate = !head.input.checked && cbs.some((x) => x.cb.checked); };
      syncHead();
      tree.append(h('div', { class: 'dsg-wiz-group' }, h('div', { class: 'dsg-wiz-ghead' }, icon(kind), head), items));
    }
    all.input.onchange = some.input.onchange = () => { state.all = all.checked; upd(); };
    page.append(all, some, tree, count);
    upd();
  }

  function pageOptions() {
    const mk = (v, label) => radio('wz-out', label, state.output === v, { onchange: () => { state.output = v; sync(); } });
    const rFile = mk('file', 'Salvar em arquivo único'), rDir = mk('dir', 'Salvar um script por objeto (em uma pasta)');
    const rClip = mk('clipboard', 'Salvar na Área de Transferência'), rWin = mk('window', 'Abrir em uma nova janela de consulta');
    const pathBox = input(state.output === 'dir' ? state.folder : state.file, { style: 'flex:1', placeholder: 'Caminho' });
    pathBox.oninput = () => { if (state.output === 'dir') state.folder = pathBox.value; else state.file = pathBox.value; };
    const browse = h('button', { class: 'btn', onclick: async () => {
      const p = state.output === 'dir'
        ? await studio.pickFolderDialog({ title: 'Escolher pasta' })
        : await studio.saveFileDialog({ title: 'Salvar script', defaultName: `${db}.sql`, filters: [['Arquivos SQL', '.sql']] });
      if (p) { pathBox.value = p; pathBox.oninput(); }
    } }, 'Procurar...');
    const row = h('div', { class: 'dsg-wiz-path' }, pathBox, browse);
    const sync = () => { row.hidden = !['file', 'dir'].includes(state.output); pathBox.value = state.output === 'dir' ? state.folder : state.file; };
    const adv = h('button', { class: 'btn', onclick: () => advanced() }, 'Avançado...');
    page.append(h('div', { class: 'dsg-wiz-sub' }, 'Especifique como os scripts devem ser salvos'), rFile, rDir, row, rClip, rWin,
      h('div', { class: 'dsg-wiz-sub' }, 'Opções de script'), h('div', { class: 'hint' }, `Tipos de dados para script: ${scriptTypeLabel()}.`), adv);
    sync();
  }

  const scriptTypeLabel = () => ({ schema: 'somente esquema', data: 'somente dados', both: 'esquema e dados' })[state.opts.scriptType] || 'somente esquema';

  function advanced() {
    const items = SCRIPT_OPTIONS.map((opt) => ({ category: opt.category, name: opt.label, value: state.opts[opt.key], type: opt.type, options: opt.options, description: opt.description, onChange: (v) => { state.opts[opt.key] = v; } }));
    const grid = propertyGrid(items);
    showDialog({ title: 'Opções Avançadas de Script', icon: 'script', width: 620, height: 520, content: h('div', { style: 'display:flex;flex-direction:column;flex:1;min-height:0' }, grid), buttons: [{ text: 'OK', primary: true }] })
      .result.then(() => { if (state.step === 2) go(2); });
  }

  function pageSummary() {
    const sel = selected();
    const byKind = KIND_ORDER.map((k) => [k, sel.filter((o) => o.kind === k).length]).filter(([, n]) => n);
    const dest = { file: `Arquivo único: ${state.file || '(não definido)'}`, dir: `Um arquivo por objeto na pasta: ${state.folder || '(não definida)'}`, clipboard: 'Área de Transferência', window: 'Nova janela de consulta' }[state.output];
    page.append(h('div', { class: 'dsg-wiz-sub' }, 'Revise suas seleções'),
      h('ul', { class: 'dsg-wiz-sum' },
        h('li', null, h('b', null, 'Banco de dados: '), db),
        h('li', null, h('b', null, 'Destino: '), dest),
        h('li', null, h('b', null, 'Tipos de dados para script: '), scriptTypeLabel()),
        h('li', null, h('b', null, 'Objetos: '), `${sel.length}`, h('ul', null, byKind.map(([k, n]) => h('li', null, `${KIND_TITLE[k]}: ${n}`))))));
  }

  const table = h('table', { class: 'stable dsg-wiz-result' }, h('thead', null, h('tr', null, h('th', { style: 'width:55%' }, 'Tarefa'), h('th', { style: 'width:90px' }, 'Resultado'), h('th', null, 'Detalhes'))), h('tbody'));
  const addRow = (task, res, det) => {
    const r = h('tr', null, h('td', null, task), h('td', { class: res === 'Erro' ? 'err' : res === 'Êxito' ? 'ok' : '' }, res), h('td', { title: det || '' }, det || ''));
    table.tBodies[0].append(r);
    r.scrollIntoView({ block: 'nearest' });
    return r;
  };
  const setRow = (r, res, det) => { r.cells[1].textContent = res; r.cells[1].className = res === 'Erro' ? 'err' : res === 'Êxito' ? 'ok' : ''; r.cells[2].textContent = det || ''; r.cells[2].title = det || ''; };

  async function pageSave() {
    page.append(h('div', { class: 'dsg-wiz-sub' }, 'Salvando scripts...'), h('div', { class: 'dsg-wiz-tablewrap' }, table));
    if (state.done || state.running) return;
    state.running = true; btnBack.disabled = btnNext.disabled = true;
    clear(table.tBodies[0]);
    const sel = selected();
    let errors = 0;
    try {
      const r0 = addRow('Gerando scripts', 'Em andamento');
      const entries = await generateAll(server, db, sel, state.opts, (e) => {
        if (e.error) { errors++; addRow(e.label, 'Erro', e.error); } else addRow(e.label, 'Êxito', e.rows != null ? `${e.rows} linha(s)${e.truncated ? ' (truncado)' : ''}` : '');
      });
      setRow(r0, errors ? 'Erro' : 'Êxito', `${entries.length} tarefa(s)`);
      state.entries = entries;
      const good = entries.filter((e) => !e.error);
      const o = state.opts;
      const r1 = addRow('Gravando o resultado', 'Em andamento');
      try {
        const text = () => combine(good, db, o);
        if (state.output === 'file') {
          if (!state.file) throw new Error('Informe o arquivo de destino.');
          await studio.writeFile(state.file, text());
          setRow(r1, 'Êxito', state.file);
        } else if (state.output === 'dir') {
          if (!state.folder) throw new Error('Informe a pasta de destino.');
          const sep = state.folder.includes('\\') ? '\\' : '/';
          let n = 0;
          for (const e of good) { await studio.writeFile(state.folder.replace(/[\\/]+$/, '') + sep + fileNameOf(e), entryText(e, db, o)); n++; }
          setRow(r1, 'Êxito', `${n} arquivo(s) em ${state.folder}`);
        } else if (state.output === 'clipboard') {
          await copyText(text());
          setRow(r1, 'Êxito', 'Copiado para a Área de Transferência');
        } else {
          await studio.openQuery({ server, db, text: text() });
          setRow(r1, 'Êxito', 'Aberto em uma nova janela de consulta');
        }
      } catch (e) { errors++; setRow(r1, 'Erro', e.message || String(e)); }
    } catch (e) {
      errors++; addRow('Gerando scripts', 'Erro', e.message || String(e));
    }
    state.running = false; state.done = true;
    btnBack.disabled = false; btnNext.disabled = false; btnNext.textContent = 'Concluir'; btnCancel.disabled = true;
    title.textContent = errors ? 'Salvar Scripts (com erros)' : 'Salvar Scripts (concluído)';
  }

  function validate(i) {
    if (i === 1 && !state.all && !selected().length) return 'Selecione ao menos um objeto.';
    if (i === 2 && state.output === 'file' && !state.file) return 'Informe o arquivo de destino.';
    if (i === 2 && state.output === 'dir' && !state.folder) return 'Informe a pasta de destino.';
    return null;
  }

  function go(i) {
    if (state.running) return;
    state.step = Math.max(0, Math.min(STEPS.length - 1, i));
    state.done = state.step === 4 ? state.done : false;
    clear(page);
    dlg.setStatus('');
    title.textContent = STEPS[state.step];
    renderSteps();
    btnBack.hidden = state.step === 0 || (state.step === 4 && !state.done && false);
    btnNext.textContent = state.step === 3 ? 'Concluir' : 'Próximo >';
    btnNext.disabled = false; btnCancel.disabled = false;
    [pageIntro, pageObjects, pageOptions, pageSummary, pageSave][state.step]();
  }

  async function next() {
    if (state.step === 4) return dlg.close(true);
    const bad = validate(state.step);
    if (bad) return dlg.setStatus(bad, 'error');
    if (state.step === 3) { state.done = false; return go(4); }
    go(state.step + 1);
  }

  go(0);
  return dlg.result;
}
