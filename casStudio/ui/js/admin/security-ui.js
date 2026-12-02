// Componentes de UI compartilhados por security.js e agent.js (diálogos de administração).
import { studio } from '../studio.js';
import { h, icon, clear, showDialog, errText, field, input, checkbox, select, simpleTable, toast } from '../ui.js';
import { qn, qs } from '../sql.js';
import { planScript } from './security-sql.js';

export const rowsOf = (s, sql, db) => studio.query(s, sql, db ? { db } : {});

/** O casSQL aceita AUTHORIZATION/ALTER AUTHORIZATION de esquema e função, mas pode não gravar o proprietário.
 *  Lê de volta e avisa em vez de fingir sucesso. items: [{kind:'schema'|'role', name, owner}] */
export async function verifyOwners(s, db, items = []) {
  const bad = [];
  for (const it of items) {
    const sql = it.kind === 'schema'
      ? `SELECT o.name AS owner FROM ${qn(db)}.sys.schemas x JOIN ${qn(db)}.sys.database_principals o ON o.principal_id = x.principal_id WHERE x.name = ${qs(it.name)}`
      : `SELECT o.name AS owner FROM ${qn(db)}.sys.database_principals x JOIN ${qn(db)}.sys.database_principals o ON o.principal_id = x.owning_principal_id WHERE x.name = ${qs(it.name)}`;
    const [r] = await rowsOf(s, sql).catch(() => []);
    if (r && String(r.owner).toLowerCase() !== String(it.owner).toLowerCase()) bad.push(`${it.kind === 'schema' ? 'esquema' : 'função'} '${it.name}' (proprietário atual: ${r.owner})`);
  }
  if (bad.length) toast(`O servidor aceitou o comando, mas não alterou o proprietário de: ${bad.join('; ')}. O casSQL ainda não grava o proprietário.`, 'warning', 9000);
}
export const num = (v) => (v == null || v === '' ? 0 : Number(v));
export const str = (v) => (v == null ? '' : String(v));

/** Executa o plano passo a passo. Em erro, a mensagem diz qual comando falhou (os anteriores já foram aplicados). */
export async function runPlan(s, plan) {
  let done = 0;
  for (const p of plan) {
    try {
      await studio.exec(s, p.sql, p.db ? { db: p.db } : {});
    } catch (e) {
      const prefix = done ? `Falha no comando ${done + 1} de ${plan.length} (${done} já aplicado(s)): ` : '';
      const err = new Error(prefix + errText(e));
      err.done = done;
      throw err;
    }
    done++;
  }
  return done;
}

/** Diálogo de administração: Script/OK/Cancelar. collect() → {plan, folders?, db?} (lança erro de validação). */
export function adminDialog({ s, db, title, icon: ic, width = 760, height = 540, pages, content, collect, okText = 'OK', after }) {
  const dlg = showDialog({
    title, icon: ic, width, height, pages, content, server: s, db: db || 'master',
    script: async () => {
      const c = await collect(dlg);
      if (!c.plan.length) { dlg.setStatus('Nada foi alterado: não há script a gerar.', 'info'); return ''; }
      return planScript(c.plan);
    },
    buttons: [{
      text: okText, primary: true,
      onClick: async () => {
        const c = await collect(dlg);
        if (!c.plan.length) return true;
        dlg.setBusy(true);
        dlg.setStatus('Aplicando...', 'busy');
        try {
          await runPlan(s, c.plan);
        } finally {
          for (const f of c.folders || []) studio.emit('objects-changed', { server: s, db: f.db, folder: f.folder });
        }
        if (c.owners?.length) await verifyOwners(s, db, c.owners);
        await after?.(c);
        return true;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  return dlg;
}

/** Diálogo "Selecionar ..." com Procurar, Verificar Nomes. load() → [{name, kind?}]. Retorna nomes[] ou null. */
export function selectDialog({ title, prompt, load, multi = true, exclude = [] }) {
  const area = h('textarea', { class: 'inp asec-names', spellcheck: false, rows: 4 });
  let items = null;
  const ensure = async () => {
    if (!items) items = (await load()).filter((x) => !exclude.some((e) => e.toLowerCase() === x.name.toLowerCase()));
    return items;
  };
  const parse = () => area.value.split(/[;\n]/).map((x) => x.trim()).filter(Boolean);
  const check = async (dlg) => {
    const list = await ensure();
    const names = parse(), bad = [], ok = [];
    for (const n of names) {
      const hit = list.find((x) => x.name.toLowerCase() === n.toLowerCase());
      if (hit) ok.push(hit.name); else bad.push(n);
    }
    area.value = ok.join('; ');
    if (bad.length) { dlg.setStatus(`Nome não encontrado: ${bad.join('; ')}`, 'error'); return null; }
    if (!ok.length) { dlg.setStatus('Informe ao menos um nome.', 'error'); return null; }
    if (!multi && ok.length > 1) { dlg.setStatus('Selecione apenas um nome.', 'error'); return null; }
    dlg.setStatus('Todos os nomes foram encontrados.', 'ok');
    return ok;
  };
  const browse = async (dlg) => {
    const list = await ensure();
    const sel = await browseDialog(title.replace(/^Selecionar /, 'Procurar '), list, multi, parse());
    if (sel) { area.value = sel.join('; '); dlg.setStatus(''); }
  };
  return showDialog({
    title, icon: 'properties', width: 520, resizable: false,
    content: h('div', { class: 'asec-sel' },
      h('label', { class: 'lbl' }, prompt || 'Digite os nomes dos objetos a serem selecionados (separados por ponto e vírgula):'), area),
    buttons: [
      { text: 'Verificar Nomes', onClick: async (d) => { await check(d); return false; } },
      { text: 'Procurar...', onClick: async (d) => { await browse(d); return false; } },
      { text: 'OK', primary: true, onClick: async (d) => (await check(d)) || false },
      { text: 'Cancelar', cancel: true },
    ],
  }).result.then((r) => (Array.isArray(r) ? r : null));
}

function browseDialog(title, list, multi, preset) {
  const filter = input('', { placeholder: 'Filtrar...' });
  const box = h('div', { class: 'asec-browse' });
  const checks = new Map();
  const draw = () => {
    clear(box);
    const f = filter.value.toLowerCase();
    for (const it of list.filter((x) => !f || x.name.toLowerCase().includes(f))) {
      let cb = checks.get(it.name);
      if (!cb) {
        cb = h('input', { type: multi ? 'checkbox' : 'radio', name: 'asec-pick', checked: preset.some((p) => p.toLowerCase() === it.name.toLowerCase()) });
        checks.set(it.name, cb);
      }
      box.append(h('label', { class: 'asec-browse-row' }, cb, icon(it.icon || 'user'), h('span', null, it.name), it.kind ? h('span', { class: 'asec-dim' }, it.kind) : null));
    }
    if (!box.children.length) box.append(h('div', { class: 'asec-empty' }, 'Nenhum objeto encontrado.'));
  };
  filter.addEventListener('input', draw);
  draw();
  return showDialog({
    title, width: 460, height: 420,
    content: h('div', { class: 'asec-browse-wrap' }, h('div', { class: 'asec-browse-head' }, 'Corresponder aos tipos de objeto selecionados:'), filter, box),
    buttons: [{ text: 'OK', primary: true, onClick: () => [...checks].filter(([, c]) => c.checked).map(([n]) => n) }, { text: 'Cancelar', cancel: true }],
  }).result.then((r) => (Array.isArray(r) ? r : null));
}

/** Caixa de seleção do tipo "..." ao lado de um campo de texto: botão que abre selectDialog e escreve no input. */
export function pickerField(label, inp, onPick, opts = {}) {
  const btn = h('button', { class: 'btn asec-dots', title: opts.title || 'Procurar...', type: 'button', onclick: async () => { const r = await onPick(); if (r?.length) { inp.value = r[0]; inp.dispatchEvent(new Event('change')); } } }, '...');
  return field(label, h('div', { class: 'asec-inline' }, inp, btn), opts);
}

// ---------------------------------------------------------------------------------------------
// Grade de permissões (Permissão / Concessor / Conceder / Com Concessão / Negar)
// ---------------------------------------------------------------------------------------------
/** perms: [nome]; orig: {PERM: 'G'|'W'|'D'}; grantors: {PERM: nome}. Retorna {el, get() → mapa atual, set(orig, grantors)}. */
export function permissionGrid(perms, orig = {}, grantors = {}, opts = {}) {
  let cur = { ...orig };
  let gr = grantors;
  const body = h('tbody');
  const cells = new Map();
  const paint = () => {
    for (const [p, c] of cells) {
      const v = cur[p] || null;
      c.g.checked = v === 'G' || v === 'W';
      c.w.checked = v === 'W';
      c.d.checked = v === 'D';
      c.grantor.textContent = gr[p] || '';
    }
  };
  const build = () => {
    clear(body);
    cells.clear();
    for (const p of perms) {
      const g = h('input', { type: 'checkbox', disabled: opts.disabled });
      const w = h('input', { type: 'checkbox', disabled: opts.disabled });
      const d = h('input', { type: 'checkbox', disabled: opts.disabled });
      const grantor = h('td', { class: 'asec-dim' });
      g.addEventListener('change', () => { if (g.checked) cur[p] = 'G'; else delete cur[p]; paint(); opts.onChange?.(); });
      w.addEventListener('change', () => { if (w.checked) cur[p] = 'W'; else if (cur[p] === 'W') cur[p] = 'G'; paint(); opts.onChange?.(); });
      d.addEventListener('change', () => { if (d.checked) cur[p] = 'D'; else delete cur[p]; paint(); opts.onChange?.(); });
      cells.set(p, { g, w, d, grantor });
      body.append(h('tr', null, h('td', null, p), grantor, h('td', { class: 'c' }, g), h('td', { class: 'c' }, w), h('td', { class: 'c' }, d)));
    }
    paint();
  };
  build();
  const el = h('div', { class: 'stable-wrap asec-permgrid' },
    h('table', { class: 'stable' },
      h('thead', null, h('tr', null, ['Permissão', 'Concessor', 'Conceder', 'Com Concessão', 'Negar'].map((t) => h('th', null, t)))), body));
  return {
    el,
    get: () => ({ ...cur }),
    set(o, g) { cur = { ...o }; gr = g || {}; build(); },
    setPerms(list) { perms = list; build(); },
  };
}

// ---------------------------------------------------------------------------------------------
// Grade de propriedades estendidas (Nome / Valor)
// ---------------------------------------------------------------------------------------------
export function extPropsGrid(initial = []) {
  const rows = initial.map((p) => ({ name: p.name, value: p.value ?? '' }));
  const body = h('tbody');
  const draw = () => {
    clear(body);
    rows.forEach((r, i) => {
      body.append(h('tr', null,
        h('td', null, h('input', { class: 'inp', value: r.name, placeholder: 'Nome', onchange: (e) => (r.name = e.target.value) })),
        h('td', null, h('input', { class: 'inp', value: r.value, placeholder: 'Valor', onchange: (e) => (r.value = e.target.value) })),
        h('td', { class: 'c' }, h('button', { class: 'btn', title: 'Remover', type: 'button', onclick: () => { rows.splice(i, 1); draw(); } }, icon('delete')))));
    });
    if (!rows.length) body.append(h('tr', null, h('td', { colSpan: 3, class: 'asec-empty' }, 'Nenhuma propriedade estendida.')));
  };
  draw();
  const el = h('div', { class: 'asec-ext' },
    h('div', { class: 'stable-wrap' }, h('table', { class: 'stable' }, h('thead', null, h('tr', null, h('th', null, 'Nome'), h('th', null, 'Valor'), h('th', { style: 'width:36px' }))), body)),
    h('div', { class: 'asec-btnrow' }, h('button', { class: 'btn', type: 'button', onclick: () => { rows.push({ name: '', value: '' }); draw(); } }, icon('add'), ' Adicionar')));
  return { el, get: () => rows.map((r) => ({ name: r.name.trim(), value: r.value })).filter((r) => r.name) };
}

/** Lista de checkboxes (funções, esquemas). items: [{name, disabled?, note?}]; checked: Set/array de nomes. */
export function checkList(items, checked = [], opts = {}) {
  const set = new Set(checked.map((x) => x.toLowerCase()));
  const boxes = new Map();
  const el = h('div', { class: 'asec-checklist' });
  for (const it of items) {
    const cb = h('input', { type: 'checkbox', checked: set.has(it.name.toLowerCase()), disabled: !!it.disabled, onchange: () => opts.onChange?.(it.name, cb.checked) });
    boxes.set(it.name, cb);
    el.append(h('label', { class: 'asec-check' + (it.disabled ? ' disabled' : '') }, cb, icon(opts.icon || 'role'), h('span', null, it.name), it.note ? h('span', { class: 'asec-dim' }, it.note) : null));
  }
  if (!items.length) el.append(h('div', { class: 'asec-empty' }, opts.empty || 'Nenhum item.'));
  return { el, get: () => [...boxes].filter(([, c]) => c.checked).map(([n]) => n), set(n, v) { const c = boxes.get(n); if (c) c.checked = v; } };
}

export { h, icon, clear, field, input, checkbox, select, simpleTable, toast, qs };
