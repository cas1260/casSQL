// Gerar Script como (SSMS): T-SQL a partir do catálogo do casSQL. Contrato (README):
//   scriptAs(server, db, obj, action, target) · getScript(server, db, obj, action) · generateScriptsWizard(server, db)
//   SCRIPT_OPTIONS · renderOptionsPage(container)
// obj = {schema, name, type|kind, parent?:{schema,name}} ; action ∈ CREATE ALTER DROP DROP_CREATE SELECT INSERT UPDATE DELETE EXECUTE
// target ∈ window file clipboard agent.
// Geração pura em scripting-gen/-table/-obj.js; leitura do catálogo em scripting-meta.js.
import { studio } from './studio.js';
import { h, propertyGrid, toast, copyText, showError } from './ui.js';
import { SCRIPT_OPTIONS, DEFAULT_OPTIONS, normKind } from './scripting-gen.js';
import { getScript, scriptBatches, scriptOptions, ACTIONS } from './scripting-core.js';

export { SCRIPT_OPTIONS, getScript, scriptBatches, scriptOptions, ACTIONS };

/** Assistente Gerar e Publicar Scripts. preselect = objetos {schema,name,kind} já marcados (opcional). */
export async function generateScriptsWizard(server, db, preselect = null) {
  return (await import('./scripting-wizard.js')).generateScriptsWizard(server, db, preselect);
}

const TYPE_LABEL = { table: 'Tabela', view: 'Exibição', procedure: 'Procedimento', function: 'Função', trigger: 'Gatilho', sequence: 'Sequência', synonym: 'Sinônimo', type: 'Tipo', schema: 'Esquema', user: 'Usuário', role: 'Fun\u00e7\u00e3o', login: 'Logon', database: 'Banco de Dados', job: 'Trabalho', index: 'Índice', key: 'Chave', constraint: 'Restrição', statistic: 'Estatística', 'message-type': 'Tipo de Mensagem', contract: 'Contrato', queue: 'Fila', service: 'Serviço', assembly: 'Assembly' };

/** target: window (nova consulta) | file | clipboard | agent (não suportado). */
export async function scriptAs(server, db, obj, action, target = 'window') {
  if (target === 'agent') {
    toast('Gerar script como trabalho do SQL Server Agent não é suportado pelo casSQL; use "Nova Janela do Editor de Consultas".', 'warning');
    return null;
  }
  let text;
  try {
    text = await getScript(server, db, obj, action);
  } catch (e) {
    showError(e, `Gerar Script - ${TYPE_LABEL[normKind(obj)] || ''} ${obj.name}`.trim());
    return null;
  }
  const dbq = ['login', 'database'].includes(normKind(obj)) ? 'master' : normKind(obj) === 'job' ? 'msdb' : db;
  if (target === 'clipboard') {
    await copyText(text);
    toast('Script copiado para a Área de Transferência.', 'ok');
  } else if (target === 'file') {
    const verb = { DROP_CREATE: 'DropCreate' }[action] || action[0] + action.slice(1).toLowerCase();
    const path = await studio.saveFileDialog({ title: 'Salvar Script como', defaultName: `${obj.name}_${verb}.sql`, filters: [['Arquivos SQL', '.sql']] });
    if (!path) return null;
    await studio.writeFile(path, text);
    toast(`Script salvo em ${path}`, 'ok');
  } else {
    await studio.openQuery({ server, db: dbq, text });
  }
  return text;
}

/** Página de Ferramentas > Opções > Pesquisador de Objetos > Scripts. Edita studio.settings.scripting (a casca salva no OK). */
export function renderOptionsPage(container) {
  const s = (studio.settings.scripting = { ...DEFAULT_OPTIONS, ...(studio.settings.scripting || {}) });
  const items = SCRIPT_OPTIONS.map((opt) => ({
    category: opt.category, name: opt.label, value: s[opt.key], type: opt.type, options: opt.options, description: opt.description,
    onChange: (v) => { s[opt.key] = v; },
  }));
  container.append(
    h('div', { class: 'dsg-opts' },
      h('div', { class: 'hint', style: 'padding:6px 8px' }, 'Opções usadas por Gerar Script como e pelo assistente Gerar Scripts.'),
      propertyGrid(items)));
}
