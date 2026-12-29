// Diálogos do SQL Server Agent: Etapa do Trabalho e Agenda de Trabalho.
import { studio } from '../studio.js';
import { api } from '../api.js';
import { showDialog, errText } from '../ui.js';
import { h, icon, clear, field, input, checkbox, select } from './security-ui.js';
import * as A from './agent-sql.js';

const radio = (name, label, checked, onchange) => h('label', { class: 'chk' }, h('input', { type: 'radio', name, checked, onchange }), h('span', null, label));
const numIn = (v, attrs = {}) => h('input', { class: 'inp num', type: 'number', min: 0, value: v, style: 'width:80px', ...attrs });

/** Editor T-SQL (createEditor de ../editor.js) com fallback para textarea se o módulo não carregar. */
async function sqlEditor(container, value, s, db) {
  try {
    const { createEditor } = await import('../editor.js');
    const ed = createEditor(container, { value, language: 'tsql', lineNumbers: true, server: s, db });
    return { get: () => ed.getValue(), set: (t) => ed.setValue(t), setDb: (d) => ed.setServer?.(s, d), focus: () => ed.focus() };
  } catch {
    const ta = h('textarea', { class: 'inp asec-cmd', spellcheck: false, value });
    container.append(ta);
    return { get: () => ta.value, set: (t) => { ta.value = t; }, setDb: () => {}, focus: () => ta.focus() };
  }
}

// ---------------------------------------------------------------------------------------------
// Etapa do trabalho. Retorna a etapa editada (objeto interno de agent-sql.js) ou null.
// ---------------------------------------------------------------------------------------------
export function stepDialog(s, { step, steps, dbs, isNew }) {
  const st = { ...step };
  const nameIn = input(st.name, { style: 'width:100%' });
  const typeSel = select([['TSQL', 'Script Transact-SQL (T-SQL)']], 'TSQL');
  const runAs = input(st.runAs, { placeholder: '(usuário do proprietário do trabalho)' });
  const dbSel = select(dbs, st.db || 'master');
  const cmdHost = h('div', { class: 'asec-cmdhost' });
  let editor = null;
  const sqlReady = sqlEditor(cmdHost, st.command, s, st.db || 'master').then((e) => { editor = e; });
  dbSel.onchange = () => editor?.setDb(dbSel.value);

  const onOk = select(A.ACTIONS, st.onSuccess), onFail = select(A.ACTIONS, st.onFail);
  const others = steps.filter((x) => x._key !== st._key);
  const mkTarget = (key) => select(others.map((x) => [x._key, `${steps.indexOf(x) + 1}: ${x.name}`]), key || others[0]?._key);
  const okTarget = mkTarget(st.onSuccessKey), failTarget = mkTarget(st.onFailKey);
  const sync = () => { okTarget.disabled = Number(onOk.value) !== 4 || !others.length; failTarget.disabled = Number(onFail.value) !== 4 || !others.length; };
  onOk.onchange = onFail.onchange = sync;
  sync();
  const retries = numIn(st.retries), interval = numIn(st.retryInterval);
  const outFile = input(st.outputFile, { style: 'width:100%' });
  const append = checkbox('Acrescentar a saída ao arquivo existente', st.appendFile);
  const logTable = checkbox('Registrar saída da etapa em tabela', st.logTable);
  const appendTable = checkbox('Acrescentar a saída à entrada existente na tabela', st.appendTable);
  const inHistory = checkbox('Incluir a saída da etapa no histórico', st.includeInHistory);
  logTable.input.disabled = appendTable.input.disabled = true;
  logTable.title = appendTable.title = 'Registro em tabela não é suportado pelo casSQL Agent.';

  const pages = [
    {
      title: 'Geral', icon: 'script', render: (c) => {
        const status = h('div', { class: 'asec-note' });
        c.append(h('div', { class: 'asec-form asec-stepgeneral' },
          field('Nome da etapa:', nameIn), field('Tipo:', typeSel), field('Executar como:', runAs), field('Banco de dados:', dbSel),
          h('label', { class: 'lbl' }, 'Comando:'), cmdHost,
          h('div', { class: 'asec-btnrow' },
            h('button', { class: 'btn', type: 'button', onclick: async () => {
              const f = await studio.openFileDialog({ title: 'Abrir', filters: [['Arquivos SQL', '.sql']] });
              if (f) editor.set(f.text);
            } }, 'Abrir...'),
            h('button', { class: 'btn', type: 'button', onclick: async () => {
              try {
                const r = await api.parse(editor.get());
                status.textContent = r.valid ? 'A análise do comando foi bem-sucedida.' : r.errors.map((e) => `Linha ${e.line}: ${e.message}`).join('\n');
                status.className = 'asec-note ' + (r.valid ? 'ok' : 'err');
              } catch (e) { status.textContent = errText(e); status.className = 'asec-note err'; }
            } }, icon('parse'), ' Analisar')), status,
          h('div', { class: 'asec-note' }, 'O casSQL Agent executa apenas etapas Transact-SQL; outros subsistemas (CmdExec, PowerShell, SSIS) não são suportados.')));
      },
    },
    {
      title: 'Avançado', icon: 'properties', render: (c) => c.append(h('div', { class: 'asec-form' },
        field('Em caso de êxito:', h('div', { class: 'asec-inline' }, onOk, okTarget)),
        field('Tentativas de repetição:', retries), field('Intervalo de repetição (minutos):', interval),
        field('Em caso de falha:', h('div', { class: 'asec-inline' }, onFail, failTarget)),
        field('Arquivo de saída:', outFile), append, logTable, appendTable, inHistory)),
    },
  ];

  const dlg = showDialog({
    title: isNew ? 'Nova Etapa do Trabalho' : `Propriedades da Etapa do Trabalho - ${step.name}`, icon: 'script', width: 700, height: 560, pages,
    buttons: [{
      text: 'OK', primary: true, onClick: async (d) => {
        d.showPage(0); d.showPage(1); d.showPage(0);
        await sqlReady;
        const out = {
          ...st, name: nameIn.value.trim(), db: dbSel.value, command: editor.get(), runAs: runAs.value.trim(),
          onSuccess: Number(onOk.value), onSuccessKey: okTarget.value || '', onFail: Number(onFail.value), onFailKey: failTarget.value || '',
          retries: Number(retries.value) || 0, retryInterval: Number(interval.value) || 0, outputFile: outFile.value.trim(),
          appendFile: append.checked, logTable: false, appendTable: false, includeInHistory: inHistory.checked,
        };
        const bad = A.validateStep(out, others.concat(out), st._key);
        if (bad) throw new Error(bad);
        return out;
      },
    }, { text: 'Cancelar', cancel: true }],
  });
  return dlg.result.then((r) => (r && typeof r === 'object' ? r : null));
}

// ---------------------------------------------------------------------------------------------
// Agenda de trabalho. Retorna o formulário da agenda ou null. `names` = nomes já usados (validação).
// ---------------------------------------------------------------------------------------------
export function scheduleDialog({ form, names = [], isNew = true, today }) {
  const f = { ...A.defaultSchedule(today), ...form };
  const nameIn = input(f.name, { style: 'width:100%' });
  const enabled = checkbox('Habilitada', f.enabled);
  const kindSel = select([['recurring', 'Periódica'], ['once', 'Uma vez'], ['startup', 'Iniciar automaticamente quando o SQL Server Agent iniciar'], ['idle', 'Iniciar sempre que as CPUs ficarem ociosas']], f.kind);
  const freqSel = select([['daily', 'Diariamente'], ['weekly', 'Semanalmente'], ['monthly', 'Mensalmente']], f.freq);
  const every = numIn(f.every, { min: 1 });
  const everyLbl = h('span', null, 'dia(s)');
  const dayBoxes = A.DAYS.map(([b, n]) => [b, checkbox(n.replace('-feira', ''), !!(f.weekDays & b))]);
  const weekBox = h('div', { class: 'asec-days' }, dayBoxes.map(([, c]) => c));
  const monthDay = numIn(f.monthDay, { min: 1, max: 31 });
  const monthEvery = numIn(f.monthEvery, { min: 1 });
  const relInt = select([[1, 'primeiro(a)'], [2, 'segundo(a)'], [4, 'terceiro(a)'], [8, 'quarto(a)'], [16, 'último(a)']], f.relInterval);
  const relDay = select(A.MONTH_DAYS, f.relDay);
  const modeDay = h('input', { type: 'radio', name: 'asec-mm', checked: f.monthMode === 'day' });
  const modeRel = h('input', { type: 'radio', name: 'asec-mm', checked: f.monthMode === 'rel' });
  const monthBox = h('div', { class: 'asec-form' },
    h('div', { class: 'asec-inline' }, h('label', { class: 'chk' }, modeDay, h('span', null, 'Dia')), monthDay),
    h('div', { class: 'asec-inline' }, h('label', { class: 'chk' }, modeRel, h('span', null, 'O')), relInt, relDay),
    h('div', { class: 'asec-inline' }, h('span', null, 'de cada'), monthEvery, h('span', null, 'mês(es)')));
  const onceDate = h('input', { class: 'inp', type: 'date', value: A.intToDate(f.onceDate) });
  const onceTime = h('input', { class: 'inp', type: 'time', step: 1, value: f.onceTime });
  const dOnce = h('input', { type: 'radio', name: 'asec-dd', checked: f.daily === 'once' });
  const dRep = h('input', { type: 'radio', name: 'asec-dd', checked: f.daily === 'repeat' });
  const at = h('input', { class: 'inp', type: 'time', step: 1, value: f.at });
  const subEvery = numIn(f.subEvery, { min: 1 });
  const subUnit = select([['hour', 'hora(s)'], ['minute', 'minuto(s)'], ['second', 'segundo(s)']], f.subUnit);
  const from = h('input', { class: 'inp', type: 'time', step: 1, value: f.from });
  const to = h('input', { class: 'inp', type: 'time', step: 1, value: f.to });
  const start = h('input', { class: 'inp', type: 'date', value: A.intToDate(f.startDate) });
  const noEnd = h('input', { type: 'radio', name: 'asec-end', checked: f.noEnd });
  const hasEnd = h('input', { type: 'radio', name: 'asec-end', checked: !f.noEnd });
  const end = h('input', { class: 'inp', type: 'date', value: A.intToDate(f.noEnd ? 0 : f.endDate) });
  const summary = h('div', { class: 'asec-summary' });

  const read = () => ({
    ...f, name: nameIn.value.trim(), enabled: enabled.checked, kind: kindSel.value, freq: freqSel.value, every: Number(every.value) || 1,
    weekDays: dayBoxes.reduce((m, [b, c]) => m | (c.checked ? b : 0), 0), monthMode: modeRel.checked ? 'rel' : 'day', monthDay: Number(monthDay.value) || 1,
    monthEvery: Number(monthEvery.value) || 1, relInterval: Number(relInt.value), relDay: Number(relDay.value),
    daily: dRep.checked ? 'repeat' : 'once', at: at.value || '00:00:00', subEvery: Number(subEvery.value) || 1, subUnit: subUnit.value,
    from: from.value || '00:00:00', to: to.value || '23:59:59', startDate: A.dateToInt(start.value), noEnd: noEnd.checked || !end.value, endDate: A.dateToInt(end.value) || 99991231,
    onceDate: A.dateToInt(onceDate.value), onceTime: onceTime.value || '00:00:00',
  });
  const rec = [freqSel, every, monthDay, monthEvery, relInt, relDay, modeDay, modeRel, dOnce, dRep, at, subEvery, subUnit, from, to, end, noEnd, hasEnd, ...dayBoxes.map(([, c]) => c.input)];
  const refresh = () => {
    const v = read();
    const recurring = v.kind === 'recurring';
    for (const el of rec) el.disabled = !recurring;
    onceDate.disabled = onceTime.disabled = v.kind !== 'once';
    start.disabled = v.kind === 'once';
    weekBox.hidden = v.freq !== 'weekly'; monthBox.hidden = v.freq !== 'monthly';
    everyLbl.textContent = v.freq === 'daily' ? 'dia(s)' : v.freq === 'weekly' ? 'semana(s)' : '(mês: veja abaixo)';
    every.hidden = everyLbl.hidden = v.freq === 'monthly';
    if (recurring) {
      at.disabled = v.daily !== 'once';
      subEvery.disabled = subUnit.disabled = from.disabled = to.disabled = v.daily !== 'repeat';
      end.disabled = v.noEnd;
      monthDay.disabled = v.freq !== 'monthly' || v.monthMode !== 'day';
      relInt.disabled = relDay.disabled = v.freq !== 'monthly' || v.monthMode !== 'rel';
      monthEvery.disabled = v.freq !== 'monthly';
      for (const [, c] of dayBoxes) c.input.disabled = v.freq !== 'weekly';
    }
    summary.textContent = A.scheduleSummary(v);
  };
  for (const el of [nameIn, enabled.input, kindSel, onceDate, onceTime, start, ...rec]) { el.addEventListener('change', refresh); el.addEventListener('input', refresh); }
  refresh();

  const body = h('div', { class: 'asec-form asec-sched' },
    h('div', { class: 'asec-inline' }, field('Nome:', nameIn), enabled),
    field('Tipo de agenda:', kindSel),
    h('fieldset', { class: 'group' }, h('legend', null, 'Uma vez'), h('div', { class: 'asec-inline' }, field('Data:', onceDate), field('Hora:', onceTime))),
    h('fieldset', { class: 'group' }, h('legend', null, 'Frequência'),
      field('Ocorre:', freqSel), h('div', { class: 'asec-inline' }, h('span', null, 'Repetir a cada'), every, everyLbl), weekBox, monthBox),
    h('fieldset', { class: 'group' }, h('legend', null, 'Frequência diária'),
      h('div', { class: 'asec-inline' }, h('label', { class: 'chk' }, dOnce, h('span', null, 'Ocorre uma vez às')), at),
      h('div', { class: 'asec-inline' }, h('label', { class: 'chk' }, dRep, h('span', null, 'Ocorre a cada')), subEvery, subUnit, h('span', null, 'entre'), from, h('span', null, '\u0065'), to)),
    h('fieldset', { class: 'group' }, h('legend', null, 'Duração'),
      h('div', { class: 'asec-inline' }, field('Data de início:', start), h('label', { class: 'chk' }, noEnd, h('span', null, 'Sem data de término')), h('label', { class: 'chk' }, hasEnd, h('span', null, 'Data de término:')), end)),
    h('fieldset', { class: 'group' }, h('legend', null, 'Resumo'), summary));

  return showDialog({
    title: isNew ? 'Nova Agenda de Trabalho' : `Propriedades da Agenda - ${form.name}`, icon: 'job', width: 700, height: 640, content: body,
    buttons: [{
      text: 'OK', primary: true, onClick: () => {
        const v = read();
        const bad = A.validateSchedule(v) || (names.some((n) => n.toLowerCase() === v.name.toLowerCase()) ? `Já existe uma agenda chamada '${v.name}'.` : null);
        if (bad) throw new Error(bad);
        return v;
      },
    }, { text: 'Cancelar', cancel: true }],
  }).result.then((r) => (r && typeof r === 'object' ? r : null));
}
