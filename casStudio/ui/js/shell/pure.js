// Funções puras da casca (sem DOM, sem imports): testáveis em Node (ui/tests/shell.test.mjs).
import { qs } from '../sql.js';

export const DEFAULT_QUERY_SHORTCUTS = {
  'Alt+F1': 'sp_help',
  'Ctrl+F1': 'sp_spaceused',
  'Ctrl+1': 'sp_who',
  'Ctrl+2': 'SELECT * FROM sys.dm_tran_locks',
  'Ctrl+3': '', 'Ctrl+4': '', 'Ctrl+5': '', 'Ctrl+6': '', 'Ctrl+7': '', 'Ctrl+8': '', 'Ctrl+9': '', 'Ctrl+0': '',
};

export const DEFAULT_SETTINGS = {
  general: {
    theme: 'blue', startup: 'explorer-query', recentFiles: [], mruServers: [], showStatusBar: true,
    statusBarColor: null, autoRecoverMinutes: 5,
    registeredServers: { groups: [], servers: [] },
    queryShortcuts: { ...DEFAULT_QUERY_SHORTCUTS },
    toolbars: { standard: true, sqlEditor: true },
  },
  editor: {
    fontFamily: 'Consolas, "Cascadia Mono", Menlo, monospace', fontSize: 13, tabSize: 4, insertSpaces: true,
    wordWrap: false, lineNumbers: true, intellisense: true, autoCloseBrackets: true, highlightCurrentLine: true,
    uppercaseKeywords: false,
  },
  query: {
    resultsMode: 'grid', maxCharsGrid: 65535, maxCharsText: 256, includeHeaders: true, copyWithHeaders: false,
    separateTab: false, discardResults: false, showMessagesTab: true, maxRows: 100000, execTimeout: 0, rowcount: 0,
    textsize: 2147483647, nocount: false, noexec: false, parseonly: false, ansiDefaults: false, xactAbort: false,
    isolation: 'READ COMMITTED', deadlockPriority: 'NORMAL', lockTimeout: -1, quotedIdentifier: true,
    ansiNulls: true, ansiPadding: true, ansiWarnings: true, arithAbort: true, concatNullYieldsNull: true,
    implicitTransactions: false, sqlcmdMode: false, textDelimiter: 'column', customDelimiter: '|',
    playSoundOnDone: false, includeQueryInResults: false, gridFontSize: 12,
    ansiNullDfltOn: true, cursorCloseOnCommit: false, resultsFolder: '',
  },
  explorer: { selectTopN: 1000, editTopN: 200 },
  scripting: {},
  admin: {},
  tools: {},
};

const isObj = (v) => v != null && typeof v === 'object' && !Array.isArray(v);
export const clone = (v) => (v === undefined ? undefined : JSON.parse(JSON.stringify(v)));

/** Mescla `over` sobre `base` (novo objeto). Objetos mesclam chave a chave; arrays e valores simples de `over` vencem. */
export function deepMerge(base, over) {
  if (isObj(base)) {
    const out = clone(base);
    if (!isObj(over)) return out;
    for (const k of Object.keys(over)) out[k] = k in base ? deepMerge(base[k], over[k]) : clone(over[k]);
    return out;
  }
  if (Array.isArray(base)) return Array.isArray(over) ? clone(over) : clone(base);
  return over === undefined ? base : clone(over);
}

export const mergeSettings = (saved) => deepMerge(DEFAULT_SETTINGS, isObj(saved) ? saved : {});

/** Copia `source` para dentro de `target` preservando a identidade dos objetos aninhados (referências mantidas por outros módulos). */
export function deepAssign(target, source) {
  for (const k of Object.keys(target)) if (!(k in source)) delete target[k];
  for (const [k, v] of Object.entries(source)) {
    if (isObj(v) && isObj(target[k])) deepAssign(target[k], v);
    else target[k] = clone(v);
  }
  return target;
}

// ---------------------------------------------------------------------------------------------
// Nome do servidor
// ---------------------------------------------------------------------------------------------
/** "host", "host,porta", "host:porta", "(local)", ".", "[::1],1433", "tcp:host,porta" → {host, port}. Lança Error em português. */
export function parseServerName(text) {
  let s = String(text ?? '').trim();
  if (!s) throw new Error('Informe o nome do servidor.');
  if (/^np:/i.test(s)) throw new Error('Pipes nomeados não são suportados: use host,porta.');
  s = s.replace(/^tcp:/i, '').trim();
  let host = s, port = 1433, portText = null;
  const br = /^\[([^\]]+)\](?:[,:](.*))?$/.exec(s);
  if (br) { host = br[1]; portText = br[2]; }
  else if (s.includes(',')) { const i = s.lastIndexOf(','); host = s.slice(0, i); portText = s.slice(i + 1); }
  else if ((s.match(/:/g) || []).length === 1) { const i = s.indexOf(':'); host = s.slice(0, i); portText = s.slice(i + 1); }
  host = host.trim();
  if (portText != null && portText.trim() !== '') {
    const p = portText.trim();
    if (!/^\d+$/.test(p) || Number(p) < 1 || Number(p) > 65535) throw new Error(`Porta inválida: "${p}". Use um número de 1 a 65535.`);
    port = Number(p);
  } else if (portText != null && br == null) throw new Error('Porta ausente depois da vírgula.');
  if (host === '.' || /^\(local\)$/i.test(host)) host = 'localhost';
  if (/^\(localdb\)/i.test(host)) throw new Error('LocalDB não é suportado: informe host,porta do casSQL.');
  if (!host) throw new Error('Informe o nome do servidor.');
  if (host.includes('\\')) throw new Error('Instâncias nomeadas (host\\instância) não são suportadas: use host,porta.');
  if (/[\s;'"]/.test(host)) throw new Error(`Nome de servidor inválido: "${host}".`);
  return { host, port };
}

/** host + porta → "host" (porta 1433) ou "host,porta"; IPv6 entre colchetes quando há porta. */
export function formatServerName(host, port) {
  const p = Number(port) || 1433;
  const h = host.includes(':') && p !== 1433 ? `[${host}]` : host;
  return p === 1433 ? host : `${h},${p}`;
}

/** "App Name=x; Connect Timeout=5; Encrypt=Strict; TrustServerCertificate=True" → {opts, ignored:[chaves]} */
export function parseExtraParams(text) {
  const opts = {}, ignored = [];
  for (const part of String(text || '').split(/[;\r\n]+/)) {
    const i = part.indexOf('=');
    if (i < 0) { if (part.trim()) ignored.push(part.trim()); continue; }
    const key = part.slice(0, i).trim(), val = part.slice(i + 1).trim();
    const k = key.toLowerCase().replace(/[\s_-]/g, '');
    const yes = /^(true|yes|1|sspi|mandatory|strict)$/i.test(val);
    if (['appname', 'applicationname'].includes(k)) opts.app_name = val;
    else if (['connecttimeout', 'connectiontimeout', 'logintimeout'].includes(k) && /^\d+$/.test(val)) opts.timeout_s = Number(val);
    else if (k === 'encrypt') opts.encrypt = /^strict$/i.test(val) || yes ? 'strict' : 'off';
    else if (k === 'trustservercertificate') opts.trust_cert = yes;
    else if (['database', 'initialcatalog'].includes(k)) opts.database = val;
    else if (k === 'packetsize' && /^\d+$/.test(val)) opts.packet_size = Number(val);
    else ignored.push(key);
  }
  return { opts, ignored };
}

/** Chave de segredo da senha lembrada. */
export const secretKey = (host, port, user) => `pwd:${String(host).toLowerCase()},${port || 1433}:${user}`;

export function mruAdd(list, entry, max = 20) {
  const id = (e) => `${String(e.host).toLowerCase()},${e.port || 1433},${String(e.user || '').toLowerCase()},${e.auth_method || 'sql'}`;
  return [entry, ...list.filter((e) => id(e) !== id(entry))].slice(0, max);
}

export function recentAdd(list, path, max = 20) {
  const key = (p) => String(p).toLowerCase();
  return [path, ...list.filter((p) => key(p) !== key(path))].slice(0, max);
}

// ---------------------------------------------------------------------------------------------
// Títulos
// ---------------------------------------------------------------------------------------------
/** Texto da aba: título + '*' quando alterado (sem duplicar um '*' que o módulo já tenha posto). */
export const formatTabTitle = (title, dirty) => (dirty && !String(title).endsWith('*') ? title + '*' : String(title));
/** Título da janela do navegador. */
export const formatWindowTitle = (docTitle) => (docTitle ? `${String(docTitle).replace(/\*$/, '')} - cas Management Studio` : 'cas Management Studio');
/** "SQLQuery1.sql - servidor.banco (login (spid))*" */
export function queryTitle({ name, server, db, login, spid, dirty }) {
  let t = name;
  if (server) t += ` - ${server}${db ? '.' + db : ''}${login ? ` (${login}${spid != null ? ` (${spid})` : ''})` : ''}`;
  else t += ' - Desconectado';
  return t + (dirty ? '*' : '');
}

// ---------------------------------------------------------------------------------------------
// Atalhos de teclado
// ---------------------------------------------------------------------------------------------
export const IS_MAC = typeof navigator !== 'undefined' && /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent || '');

const KEY_ALIASES = { esc: 'escape', del: 'delete', return: 'enter', pause: 'break', cancel: 'break', ' ': 'space' };
const normKey = (k) => { const l = String(k).toLowerCase(); return KEY_ALIASES[l] || l; };

/** "Ctrl+K Ctrl+C" → [{ctrl, alt, shift, key}, ...] (uma etapa por acorde). */
export function parseShortcut(text) {
  return String(text).trim().split(/\s+/).filter(Boolean).map((step) => {
    // a tecla "+" aparece como "Ctrl++": o último "+" é a própria tecla quando termina em "++"
    let i = step.lastIndexOf('+');
    if (step.endsWith('++')) i = step.length - 2;
    else if (step === '+') i = -1;
    const mods = (i > 0 ? step.slice(0, i) : '').toLowerCase().split('+');
    const key = i > 0 ? step.slice(i + 1) : step;
    return { ctrl: mods.includes('ctrl'), alt: mods.includes('alt'), shift: mods.includes('shift'), key: normKey(key) };
  });
}

/** `e` = KeyboardEvent (ou objeto parecido). `lenientCtrl`: 2ª etapa de acorde aceita Ctrl pressionado ou não. */
export function stepMatches(e, step, lenientCtrl = false) {
  const ctrl = !!(e.ctrlKey || (IS_MAC && e.metaKey));
  if (normKey(e.key) !== step.key) return false;
  if (!!e.altKey !== step.alt || !!e.shiftKey !== step.shift) return false;
  return lenientCtrl || ctrl === step.ctrl;
}

/** Chave canônica de uma etapa: "ctrl+shift+f5". */
export const stepKey = (s) => `${s.ctrl ? 'ctrl+' : ''}${s.alt ? 'alt+' : ''}${s.shift ? 'shift+' : ''}${s.key}`;
/** Etapa de um KeyboardEvent (Cmd conta como Ctrl no macOS). */
export const eventStep = (e) => ({ ctrl: !!(e.ctrlKey || (IS_MAC && e.metaKey)), alt: !!e.altKey, shift: !!e.shiftKey, key: normKey(e.key) });

/** defs: [{id, keys:['F5','Ctrl+K Ctrl+C']}] → Map<chave da 1ª etapa, [{id, steps}]> */
export function buildShortcutIndex(defs) {
  const idx = new Map();
  for (const d of defs) {
    for (const k of d.keys || []) {
      const steps = parseShortcut(k);
      if (!steps.length) continue;
      const key = stepKey(steps[0]);
      if (!idx.has(key)) idx.set(key, []);
      idx.get(key).push({ id: d.id, steps });
    }
  }
  return idx;
}

/** SQL de um atalho de consulta (Alt+F1 etc.) + texto selecionado: só procedimento simples (sp_help) recebe o texto como literal; instruções completas rodam como estão. */
export function buildQueryShortcutSql(command, selection = '') {
  const cmd = String(command || '').trim();
  const sel = String(selection || '').trim();
  if (!cmd) return null;
  if (sel && /^(exec(ute)?\s+)?[\w.\[\]]+$/i.test(cmd)) return `${cmd} ${qs(sel)}`;
  return cmd;
}

// ---------------------------------------------------------------------------------------------
// Caminhos e arquivos
// ---------------------------------------------------------------------------------------------
export const basename = (p) => String(p).replace(/[\\/]+$/, '').split(/[\\/]/).pop();
export function dirname(p) {
  const s = String(p).replace(/[\\/]+$/, '');
  const i = Math.max(s.lastIndexOf('\\'), s.lastIndexOf('/'));
  if (i < 0) return '';
  if (i === 0) return s[0];
  if (/^[A-Za-z]:$/.test(s.slice(0, i))) return s.slice(0, i) + s[i];
  return s.slice(0, i);
}
export const joinPath = (dir, name, sep = '\\') => (!dir ? name : /[\\/]$/.test(dir) ? dir + name : dir + sep + name);
export const extname = (name) => { const b = basename(name); const i = b.lastIndexOf('.'); return i > 0 ? b.slice(i).toLowerCase() : ''; };

const isAll = (e) => e === '*' || e === '.*' || e === '*.*';
/** exts = ['.sql', '.txt'] ou ['*']; vazio = tudo. */
export const matchFilter = (name, exts) => !exts?.length || exts.some((e) => isAll(e) || name.toLowerCase().endsWith(e.toLowerCase()));
/** Acrescenta a 1ª extensão do filtro quando o nome não tem extensão. */
export function ensureExt(name, exts) {
  const n = name.trim();
  if (!n || extname(n) || !exts?.length || isAll(exts[0])) return n;
  return n + exts[0];
}

export function fmtDate(v) {
  if (v == null || v === '') return '';
  let ms = typeof v === 'number' ? v : /^\d+(\.\d+)?$/.test(String(v)) ? Number(v) : Date.parse(v);
  if (typeof v === 'number' || /^\d+(\.\d+)?$/.test(String(v))) { if (ms < 1e11) ms *= 1000; }
  const d = new Date(ms);
  if (isNaN(d)) return '';
  const p = (n) => String(n).padStart(2, '0');
  return `${p(d.getDate())}/${p(d.getMonth() + 1)}/${d.getFullYear()} ${p(d.getHours())}:${p(d.getMinutes())}`;
}
export const fmtSizeKb = (n) => (n == null ? '' : `${Math.ceil(Number(n) / 1024).toLocaleString('pt-BR')} KB`);

/** Pastas primeiro; depois pelo campo `key` (name|modified|size). */
export function sortEntries(entries, key = 'name', desc = false) {
  const dir = desc ? -1 : 1;
  return [...entries].sort((a, b) => {
    if (!!a.dir !== !!b.dir) return a.dir ? -1 : 1;
    let c;
    if (key === 'size') c = (Number(a.size) || 0) - (Number(b.size) || 0);
    else if (key === 'modified') c = (Date.parse(a.modified) || Number(a.modified) || 0) - (Date.parse(b.modified) || Number(b.modified) || 0);
    else c = a.name.localeCompare(b.name, 'pt-BR', { sensitivity: 'base', numeric: true });
    return (c || a.name.localeCompare(b.name, 'pt-BR', { sensitivity: 'base' })) * dir;
  });
}

/** Busca simples de texto em linhas (Localizar nos Arquivos): → [{line, text}] */
export function findInText(text, needle, { matchCase = false } = {}) {
  const out = [];
  if (!needle) return out;
  const n = matchCase ? needle : needle.toLowerCase();
  text.split(/\r?\n/).forEach((l, i) => { if ((matchCase ? l : l.toLowerCase()).includes(n)) out.push({ line: i + 1, text: l.trim().slice(0, 300) }); });
  return out;
}
