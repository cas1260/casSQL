// Navegador de Modelos (Template Browser, Ctrl+Alt+T) e "Especificar Valores para Parâmetros de Modelo".
// Dono: agente PLAN. Contrato: README (`mountTemplateBrowser`, `specifyTemplateParameters`, `templateText`).
// A lógica pura (parâmetros `<nome, tipo, valor>`, filtros) fica em toolslib.js; os modelos em templatedata.js.
import { h, icon, clear, contextMenu, showDialog, confirmBox, promptBox, showError, simpleTable, toast, errText, input, textarea, field } from './ui.js';
import { studio } from './studio.js';
import { TEMPLATES, CATEGORIES } from './templatedata.js';
import { uniqueTemplateParams, applyTemplateParams, filterTemplates, groupByCategory } from './toolslib.js';

const BY_ID = new Map(TEMPLATES.map((t) => [t.id, t]));

/** Texto (cru, com `<nome, tipo, valor>`) do modelo `id`. */
export function templateText(id) {
  const t = BY_ID.get(id);
  if (!t) throw new Error(`Modelo desconhecido: ${id}`);
  return t.text;
}

const custom = () => {
  const tools = (studio.settings.tools ||= {});
  return (tools.customTemplates ||= []);
};
const persist = () => studio.saveSettings?.().catch((e) => toast('Não foi possível salvar os modelos: ' + errText(e), 'error'));

const customAsTemplates = () => custom().map((c) => ({ id: c.id, category: 'Modelos do Usuário', name: c.name, text: c.text, custom: true }));
export const allTemplates = () => [...TEMPLATES, ...customAsTemplates()];
const ORDER = [...CATEGORIES, 'Modelos do Usuário'];

function explorerTarget() {
  try {
    const sel = studio.explorer?.getSelection?.();
    if (sel?.server) return { server: sel.server, db: sel.db || undefined };
  } catch { /* sem seleção */ }
  return null;
}

/** Abre o modelo em uma nova janela de consulta (o texto cru: os parâmetros são preenchidos por Ctrl+Shift+M). */
async function openTemplate(t) {
  const target = explorerTarget();
  const opts = { text: t.text, title: `${t.name}.sql` };
  if (target) Object.assign(opts, target);
  const q = await studio.openQuery(opts);
  if (t.note) studio.status?.(t.note, 'info');
  return q;
}

// ---------------------------------------------------------------------------------------------
// Especificar valores dos parâmetros
// ---------------------------------------------------------------------------------------------

/** Diálogo "Especificar Valores para Parâmetros de Modelo". `queryDoc` = QueryDocument (getText/setText). */
export async function specifyTemplateParameters(queryDoc) {
  const doc = queryDoc || studio.activeQuery?.();
  if (!doc) { await showError('Abra uma janela de consulta para especificar os parâmetros do modelo.', 'Parâmetros de Modelo'); return false; }
  const text = doc.getText();
  const params = uniqueTemplateParams(text);
  if (!params.length) {
    await confirmBox('Não há parâmetros de modelo no formato <nome, tipo, valor> nesta janela de consulta.', 'Parâmetros de Modelo', ['OK'], 'info');
    return false;
  }
  const values = new Map(params.map((p) => [p.name, p.value]));
  const rows = params.map((p) => ({ name: p.name, type: p.type, value: p.value }));
  const inputs = new Map();
  const table = simpleTable([
    { title: 'Parâmetro', width: 210, render: (r) => r.name },
    { title: 'Tipo', width: 150, render: (r) => r.type },
    {
      title: 'Valor',
      render: (r) => {
        const i = h('input', { class: 'inp tpl-param-input', value: r.value, spellcheck: false, 'aria-label': `Valor de ${r.name}`, oninput: () => values.set(r.name, i.value) });
        inputs.set(r.name, i);
        return i;
      },
    },
  ], rows, { height: 280, class: 'tpl-params' });
  const ok = await showDialog({
    title: 'Especificar Valores para Parâmetros de Modelo', icon: 'template', width: 640,
    content: h('div', { class: 'form tpl-params-form' },
      h('div', { class: 'tpl-hint' }, `${params.length} parâmetro${params.length > 1 ? 's' : ''} encontrado${params.length > 1 ? 's' : ''}. O valor informado substitui todas as ocorrências do parâmetro.`),
      table),
    buttons: [
      { text: 'OK', primary: true, onClick: () => true },
      { text: 'Cancelar', cancel: true },
    ],
  }).result;
  if (!ok) return false;
  doc.setText(applyTemplateParams(doc.getText(), Object.fromEntries(values)));
  return true;
}

// ---------------------------------------------------------------------------------------------
// Modelos do usuário (Novo > Modelo, Editar, Excluir)
// ---------------------------------------------------------------------------------------------

async function editCustom(existing) {
  const name = input(existing?.name || '', { autofocus: true, placeholder: 'Nome do modelo' });
  const body = textarea(existing?.text || '', { rows: 16, style: 'width:100%;font-family:var(--font-mono);min-height:260px', placeholder: 'T-SQL do modelo. Use <nome, tipo, valor_padrão> para parâmetros.' });
  const dlg = showDialog({
    title: existing ? `Editar Modelo — ${existing.name}` : 'Novo Modelo', icon: 'template', width: 640,
    content: h('div', { class: 'form' }, field('Nome:', name), field('Texto T-SQL:', body, { wide: true })),
    buttons: [
      {
        text: 'Salvar', primary: true,
        onClick: () => {
          const n = name.value.trim();
          if (!n) throw new Error('Informe o nome do modelo.');
          if (!body.value.trim()) throw new Error('O modelo está vazio.');
          if (custom().some((c) => c.name.toLowerCase() === n.toLowerCase() && c.id !== existing?.id)) throw new Error('Já existe um modelo com esse nome.');
          return { name: n, text: body.value };
        },
      },
      { text: 'Cancelar', cancel: true },
    ],
  });
  const r = await dlg.result;
  if (!r) return null;
  if (existing) Object.assign(existing, r);
  else custom().push({ id: 'custom-' + Date.now().toString(36), ...r });
  await persist();
  return r;
}

async function deleteCustom(t) {
  const r = await confirmBox(`Excluir o modelo "${t.name}"?`, 'Excluir Modelo', ['Excluir', 'Cancelar']);
  if (r !== 'Excluir') return false;
  const list = custom();
  const i = list.findIndex((c) => c.id === t.id);
  if (i >= 0) list.splice(i, 1);
  await persist();
  return true;
}

// ---------------------------------------------------------------------------------------------
// Painel
// ---------------------------------------------------------------------------------------------

/** Monta o Navegador de Modelos em `container`. */
export function mountTemplateBrowser(container) {
  clear(container);
  container.classList.add('tpl-root');
  let query = '';
  let selected = null;
  const open = new Set(JSON.parse(sessionStorage.getItem('casstudio.tpl.open') || '[]'));

  const search = h('input', { class: 'inp tpl-search', placeholder: 'Pesquisar modelos...', 'aria-label': 'Pesquisar modelos', spellcheck: false,
    oninput: () => { query = search.value; render(); } });
  const bar = h('div', { class: 'tpl-bar' },
    search,
    h('button', { class: 'tb-btn', title: 'Novo Modelo', onclick: () => newMenu() }, icon('add')),
    h('button', { class: 'tb-btn', title: 'Recolher tudo', onclick: () => { open.clear(); saveOpen(); render(); } }, icon('chevronRight')));
  const tree = h('div', { class: 'tpl-tree', tabIndex: 0, role: 'tree' });
  const note = h('div', { class: 'tpl-note', hidden: true });
  container.append(bar, tree, note);

  const saveOpen = () => sessionStorage.setItem('casstudio.tpl.open', JSON.stringify([...open]));
  const newMenu = (ev) => {
    const items = [{ text: 'Modelo...', icon: 'template', onClick: async () => { const r = await editCustom(null); if (r) render(); } }];
    const r = (ev?.currentTarget || bar.querySelector('.tb-btn')).getBoundingClientRect();
    contextMenu({ x: r.left, y: r.bottom }, items);
  };
  bar.querySelector('.tb-btn').onclick = (e) => newMenu(e);

  const showNote = (t) => {
    note.hidden = !(t && t.note);
    note.textContent = t?.note || '';
  };

  const itemMenu = (ev, t) => {
    contextMenu(ev, [
      { text: 'Abrir', icon: 'newQuery', onClick: () => openTemplate(t) },
      { text: 'Abrir e Especificar Parâmetros...', icon: 'template', onClick: async () => { const q = await openTemplate(t); if (q) await specifyTemplateParameters(q); } },
      '-',
      { text: 'Novo Modelo...', icon: 'add', onClick: async () => { if (await editCustom(null)) render(); } },
      t.custom ? { text: 'Editar', icon: 'edit', onClick: async () => { const c = custom().find((x) => x.id === t.id); if (c && await editCustom(c)) render(); } } : null,
      t.custom ? { text: 'Excluir', icon: 'delete', onClick: async () => { if (await deleteCustom(t)) render(); } } : null,
      !t.custom ? { text: 'Copiar como Modelo do Usuário...', icon: 'copy', onClick: async () => {
        const r = await promptBox('Nome do novo modelo:', `${t.name} (cópia)`, 'Copiar Modelo');
        if (!r?.trim()) return;
        if (custom().some((c) => c.name.toLowerCase() === r.trim().toLowerCase())) { await showError('Já existe um modelo com esse nome.'); return; }
        custom().push({ id: 'custom-' + Date.now().toString(36), name: r.trim(), text: t.text });
        await persist();
        open.add('Modelos do Usuário');
        render();
      } } : null,
    ]);
  };

  function render() {
    clear(tree);
    const all = allTemplates();
    const list = filterTemplates(all, query);
    const groups = groupByCategory(list, ORDER);
    if (!groups.length) {
      tree.append(h('div', { class: 'tpl-empty' }, query ? 'Nenhum modelo corresponde à pesquisa.' : 'Nenhum modelo.'));
      return;
    }
    const searching = !!query.trim();
    for (const [cat, items] of groups) {
      const expanded = searching || open.has(cat);
      const kids = h('div', { class: 'tpl-kids', hidden: !expanded });
      const row = h('div', { class: 'tpl-row tpl-cat', role: 'treeitem', tabIndex: 0, 'aria-expanded': String(expanded),
        onclick: () => {
          if (searching) return;
          if (open.has(cat)) open.delete(cat); else open.add(cat);
          saveOpen();
          const now = open.has(cat);
          kids.hidden = !now;
          row.setAttribute('aria-expanded', String(now));
          tw.replaceChildren(icon(now ? 'chevronDown' : 'chevronRight'));
        } });
      const tw = h('span', { class: 'tpl-tw' }, icon(expanded ? 'chevronDown' : 'chevronRight'));
      row.append(tw, icon('folder'), h('span', { class: 'tpl-label' }, cat), h('span', { class: 'tpl-count' }, String(items.length)));
      tree.append(row, kids);
      for (const t of items) {
        const el = h('div', {
          class: 'tpl-row tpl-item' + (t.custom ? ' custom' : '') + (selected === t.id ? ' sel' : ''), role: 'treeitem', draggable: 'true', title: t.note ? `${t.name}\n${t.note}` : t.name,
          onclick: () => { selected = t.id; tree.querySelectorAll('.tpl-item.sel').forEach((x) => x.classList.remove('sel')); el.classList.add('sel'); showNote(t); },
          ondblclick: () => openTemplate(t).catch(showError),
          oncontextmenu: (ev) => { selected = t.id; tree.querySelectorAll('.tpl-item.sel').forEach((x) => x.classList.remove('sel')); el.classList.add('sel'); showNote(t); itemMenu(ev, t); },
          ondragstart: (ev) => { ev.dataTransfer.setData('text/plain', t.text); ev.dataTransfer.effectAllowed = 'copy'; },
          onkeydown: (ev) => { if (ev.key === 'Enter') { ev.preventDefault(); openTemplate(t).catch(showError); } },
          tabIndex: -1,
        }, h('span', { class: 'tpl-tw' }), icon(t.custom ? 'edit' : 'template'), h('span', { class: 'tpl-label' }, t.name));
        kids.append(el);
      }
    }
  }

  tree.addEventListener('keydown', (ev) => {
    const rows = [...tree.querySelectorAll('.tpl-row')].filter((r) => !r.closest('[hidden]'));
    const cur = rows.findIndex((r) => r.classList.contains('sel') || r === document.activeElement);
    if (ev.key === 'ArrowDown') { ev.preventDefault(); const n = rows[Math.min(rows.length - 1, cur + 1)]; n?.focus(); if (n?.classList.contains('tpl-item')) n.click(); }
    else if (ev.key === 'ArrowUp') { ev.preventDefault(); const n = rows[Math.max(0, cur - 1)]; n?.focus(); if (n?.classList.contains('tpl-item')) n.click(); }
    else if (ev.key === 'Enter' && document.activeElement?.classList.contains('tpl-cat')) { ev.preventDefault(); document.activeElement.click(); }
  });
  render();
  return { refresh: render, destroy: () => clear(container) };
}
