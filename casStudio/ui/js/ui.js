// Biblioteca de UI do casStudio: construção de DOM, ícones, diálogos, menus, divisores, formulários.
// Sem dependências. Todos os módulos usam estas funções para manter o visual consistente.

/** Cria elemento. attrs: class, style (string|objeto), on<Evento> (função), dataset, e demais
 *  propriedades/atributos (value, checked, disabled, title, type...). children: string|Node|array|null. */
export function h(tag, attrs, ...children) {
  const el = document.createElement(tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (v == null || v === false && k !== 'value' && k !== 'checked') continue;
      if (k === 'class') el.className = v;
      else if (k === 'style') {
        if (typeof v === 'string') el.style.cssText = v; else Object.assign(el.style, v);
      } else if (k === 'dataset') Object.assign(el.dataset, v);
      else if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2).toLowerCase(), v);
      else if (k in el && k !== 'list' && k !== 'form') { try { el[k] = v; } catch { el.setAttribute(k, v); } }
      else el.setAttribute(k, v === true ? '' : v);
    }
  }
  append(el, children);
  return el;
}

function append(el, children) {
  for (const c of children) {
    if (c == null || c === false) continue;
    if (Array.isArray(c)) append(el, c);
    else el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
}

export function clear(el) { while (el.firstChild) el.firstChild.remove(); return el; }

export function escapeHtml(s) {
  return String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);
}

// ---------------------------------------------------------------------------------------------
// Ícones (SVG 16x16). icon(nome) → <span class="ic">.
// ---------------------------------------------------------------------------------------------
const P = {
  server: '<rect x="3" y="1.5" width="10" height="13" rx="1" fill="#5b6b7f"/><rect x="4.5" y="3" width="7" height="2" fill="#c9d4e2"/><rect x="4.5" y="6.5" width="7" height="2" fill="#c9d4e2"/><circle cx="11" cy="12" r="1" fill="#3fbf5f"/>',
  serverOff: '<rect x="3" y="1.5" width="10" height="13" rx="1" fill="#9aa5b1"/><rect x="4.5" y="3" width="7" height="2" fill="#e3e8ee"/><rect x="4.5" y="6.5" width="7" height="2" fill="#e3e8ee"/><circle cx="11" cy="12" r="1" fill="#d33"/>',
  folder: '<path d="M1.5 3.5h5l1.5 1.5h6.5v8.5h-13z" fill="#e8b84a"/><path d="M1.5 6h13v7.5h-13z" fill="#f5cf6b"/>',
  database: '<ellipse cx="8" cy="3.5" rx="5.5" ry="2" fill="#d9a32b"/><path d="M2.5 3.5v9c0 1.1 2.5 2 5.5 2s5.5-.9 5.5-2v-9c0 1.1-2.5 2-5.5 2s-5.5-.9-5.5-2z" fill="#f0c04a"/><path d="M2.5 7c0 1.1 2.5 2 5.5 2s5.5-.9 5.5-2M2.5 10c0 1.1 2.5 2 5.5 2s5.5-.9 5.5-2" stroke="#c48d16" fill="none"/>',
  databaseOff: '<ellipse cx="8" cy="3.5" rx="5.5" ry="2" fill="#aaa"/><path d="M2.5 3.5v9c0 1.1 2.5 2 5.5 2s5.5-.9 5.5-2v-9c0 1.1-2.5 2-5.5 2s-5.5-.9-5.5-2z" fill="#ccc"/><path d="M10 9l4 4m0-4l-4 4" stroke="#d33" stroke-width="1.5"/>',
  table: '<rect x="1.5" y="2.5" width="13" height="11" fill="#fff" stroke="#3a6ea5"/><rect x="1.5" y="2.5" width="13" height="3" fill="#3a6ea5"/><path d="M1.5 9h13M6 5.5v8M10.5 5.5v8" stroke="#3a6ea5"/>',
  view: '<rect x="1.5" y="2.5" width="13" height="11" fill="#fff" stroke="#3a8a6e"/><rect x="1.5" y="2.5" width="13" height="3" fill="#3a8a6e"/><circle cx="8" cy="9.5" r="2.5" fill="none" stroke="#3a8a6e"/><circle cx="8" cy="9.5" r="1" fill="#3a8a6e"/>',
  column: '<rect x="5" y="1.5" width="6" height="13" fill="#fff" stroke="#3a6ea5"/><rect x="5" y="1.5" width="6" height="3" fill="#3a6ea5"/>',
  key: '<circle cx="5" cy="8" r="3" fill="none" stroke="#c9a10c" stroke-width="1.8"/><path d="M8 8h6.5M12 8v2.5M14 8v2" stroke="#c9a10c" stroke-width="1.8"/>',
  fkey: '<circle cx="5" cy="8" r="3" fill="none" stroke="#8c8c8c" stroke-width="1.8"/><path d="M8 8h6.5M12 8v2.5M14 8v2" stroke="#8c8c8c" stroke-width="1.8"/>',
  index: '<path d="M2 3h12M2 6.5h9M2 10h12M2 13.5h7" stroke="#3a6ea5" stroke-width="1.6"/>',
  constraint: '<rect x="2" y="2" width="12" height="12" rx="2" fill="#e9eef5" stroke="#6b7c93"/><path d="M5 8.2l2 2 4-4.4" stroke="#2e9d4f" stroke-width="1.6" fill="none"/>',
  trigger: '<path d="M9 1L3 9h4l-1 6 6-8H8z" fill="#e6a700"/>',
  procedure: '<rect x="1.5" y="2.5" width="13" height="11" rx="1" fill="#eef3fa" stroke="#5c7ea8"/><path d="M4 6h8M4 8.5h6M4 11h7" stroke="#5c7ea8"/>',
  function: '<rect x="1.5" y="2.5" width="13" height="11" rx="1" fill="#f3eefa" stroke="#7d5ca8"/><text x="4" y="11.5" font-size="8" font-style="italic" font-family="serif" fill="#7d5ca8">fx</text>',
  synonym: '<path d="M2 5h9l-2-2M14 11H5l2 2" stroke="#3a6ea5" stroke-width="1.6" fill="none"/>',
  sequence: '<text x="1" y="11.5" font-size="8.5" font-family="monospace" fill="#3a6ea5">123</text>',
  type: '<rect x="2" y="3" width="12" height="10" rx="1" fill="#fff" stroke="#6b7c93"/><text x="4.2" y="11" font-size="8" font-family="monospace" fill="#6b7c93">T</text>',
  user: '<circle cx="8" cy="5" r="3" fill="#5b8cc2"/><path d="M2.5 14.5c0-3.3 2.5-5 5.5-5s5.5 1.7 5.5 5z" fill="#5b8cc2"/>',
  login: '<circle cx="7" cy="5" r="3" fill="#4f7f4f"/><path d="M1.5 14.5c0-3.3 2.5-5 5.5-5s5.5 1.7 5.5 5z" fill="#4f7f4f"/><rect x="10.5" y="9" width="4.5" height="4" fill="#e6a700"/>',
  role: '<circle cx="5.5" cy="5" r="2.5" fill="#8a6fb8"/><circle cx="10.5" cy="5" r="2.5" fill="#b49ad9"/><path d="M1 13.5c0-2.8 2-4.3 4.5-4.3S10 10.7 10 13.5zM6 13.5c0-2.8 2-4.3 4.5-4.3s4.5 1.5 4.5 4.3z" fill="#8a6fb8"/>',
  schema: '<rect x="2" y="2" width="5" height="5" fill="#5b8cc2"/><rect x="9" y="9" width="5" height="5" fill="#5b8cc2"/><path d="M4.5 7v4.5H9" stroke="#5b8cc2" fill="none"/>',
  job: '<circle cx="8" cy="8" r="6" fill="#fff" stroke="#5b6b7f" stroke-width="1.4"/><path d="M8 4v4l3 2" stroke="#5b6b7f" stroke-width="1.4" fill="none"/>',
  jobDisabled: '<circle cx="8" cy="8" r="6" fill="#eee" stroke="#aaa" stroke-width="1.4"/><path d="M8 4v4l3 2" stroke="#aaa" stroke-width="1.4" fill="none"/><path d="M3 13L13 3" stroke="#d33" stroke-width="1.5"/>',
  agent: '<rect x="2" y="3" width="12" height="9" rx="1.5" fill="#5b6b7f"/><circle cx="6" cy="7.5" r="1.3" fill="#7fe08f"/><circle cx="10" cy="7.5" r="1.3" fill="#7fe08f"/><path d="M5 14h6" stroke="#5b6b7f" stroke-width="1.5"/>',
  alert: '<path d="M8 1.5l6.5 12h-13z" fill="#f0c04a" stroke="#b8860b"/><path d="M8 6v3.5" stroke="#333" stroke-width="1.5"/><circle cx="8" cy="11.5" r=".9" fill="#333"/>',
  operator: '<circle cx="8" cy="5" r="3" fill="#c27a5b"/><path d="M2.5 14.5c0-3.3 2.5-5 5.5-5s5.5 1.7 5.5 5z" fill="#c27a5b"/>',
  log: '<rect x="3" y="1.5" width="10" height="13" fill="#fff" stroke="#6b7c93"/><path d="M5 5h6M5 7.5h6M5 10h4" stroke="#6b7c93"/>',
  backup: '<rect x="2" y="9" width="12" height="5" rx="1" fill="#5b6b7f"/><path d="M8 1.5v6M5 5l3 3 3-3" stroke="#3a6ea5" stroke-width="1.8" fill="none"/>',
  restore: '<rect x="2" y="9" width="12" height="5" rx="1" fill="#5b6b7f"/><path d="M8 8V2M5 4.5l3-3 3 3" stroke="#2e9d4f" stroke-width="1.8" fill="none"/>',
  security: '<path d="M8 1.5l5.5 2v4.5c0 3.2-2.4 5.6-5.5 6.5-3.1-.9-5.5-3.3-5.5-6.5V3.5z" fill="#5b8cc2"/><path d="M5.5 8l2 2 3.5-3.5" stroke="#fff" stroke-width="1.5" fill="none"/>',
  certificate: '<rect x="1.5" y="3" width="13" height="9" fill="#fff" stroke="#6b7c93"/><circle cx="11" cy="11" r="2.5" fill="#d33"/><path d="M3.5 6h6M3.5 8.5h4" stroke="#6b7c93"/>',
  query: '<rect x="2.5" y="1.5" width="11" height="13" fill="#fff" stroke="#5c7ea8"/><path d="M4.5 5h7M4.5 7.5h7M4.5 10h5" stroke="#5c7ea8"/><circle cx="12" cy="12" r="3" fill="#f5c542"/>',
  newQuery: '<rect x="2.5" y="1.5" width="10" height="13" fill="#fff" stroke="#5c7ea8"/><path d="M4.5 5h6M4.5 7.5h6M4.5 10h4" stroke="#5c7ea8"/><path d="M12.5 8.5v6M9.5 11.5h6" stroke="#2e9d4f" stroke-width="2"/>',
  open: '<path d="M1.5 4h5l1.5 1.5h6v8h-12.5z" fill="#e8b84a"/><path d="M3 8h12l-2 5.5H1.5z" fill="#f5cf6b"/>',
  save: '<rect x="2" y="2" width="12" height="12" rx="1" fill="#5c7ea8"/><rect x="4.5" y="2" width="7" height="4.5" fill="#fff"/><rect x="4" y="9" width="8" height="5" fill="#dfe8f3"/>',
  saveAll: '<rect x="1" y="1" width="10" height="10" rx="1" fill="#8aa3c4"/><rect x="5" y="5" width="10" height="10" rx="1" fill="#5c7ea8"/><rect x="7" y="5" width="6" height="3.5" fill="#fff"/>',
  execute: '<path d="M4 2.5l10 5.5-10 5.5z" fill="#2e9d4f"/>',
  stop: '<rect x="3" y="3" width="10" height="10" fill="#d33"/>',
  parse: '<path d="M2.5 8.5l3.5 3.5 7.5-8" stroke="#3a6ea5" stroke-width="2.2" fill="none"/>',
  plan: '<rect x="1" y="6" width="4" height="4" fill="#3a6ea5"/><rect x="11" y="2" width="4" height="4" fill="#3a6ea5"/><rect x="11" y="10" width="4" height="4" fill="#3a6ea5"/><path d="M5 8h3M8 4v8M8 4h3M8 12h3" stroke="#3a6ea5" fill="none"/>',
  grid: '<rect x="1.5" y="2.5" width="13" height="11" fill="#fff" stroke="#3a6ea5"/><path d="M1.5 6h13M1.5 9.5h13M6 2.5v11M10.5 2.5v11" stroke="#3a6ea5"/>',
  text: '<path d="M2 3.5h12M2 6.5h9M2 9.5h12M2 12.5h7" stroke="#555" stroke-width="1.4"/>',
  file: '<path d="M3 1.5h7l3 3v10H3z" fill="#fff" stroke="#6b7c93"/><path d="M10 1.5v3h3" fill="none" stroke="#6b7c93"/>',
  sqlFile: '<path d="M3 1.5h7l3 3v10H3z" fill="#fff" stroke="#5c7ea8"/><text x="3.6" y="12" font-size="5.2" font-weight="bold" font-family="sans-serif" fill="#5c7ea8">SQL</text>',
  refresh: '<path d="M13 8a5 5 0 1 1-1.5-3.6" stroke="#2e7d32" stroke-width="1.8" fill="none"/><path d="M12.5 1.5v3.5H9" stroke="#2e7d32" stroke-width="1.8" fill="none"/>',
  filter: '<path d="M1.5 2.5h13l-5 6v5l-3 1.5v-6.5z" fill="#6b7c93"/>',
  connect: '<path d="M2 8h4M10 8h4" stroke="#5b6b7f" stroke-width="1.6"/><rect x="5.5" y="5" width="2.5" height="6" fill="#2e9d4f"/><rect x="8" y="5" width="2.5" height="6" fill="#2e9d4f"/>',
  disconnect: '<path d="M1.5 8h4M10.5 8h4" stroke="#5b6b7f" stroke-width="1.6"/><rect x="4.5" y="5" width="2.5" height="6" fill="#d33"/><rect x="9" y="5" width="2.5" height="6" fill="#d33"/>',
  properties: '<rect x="2" y="2" width="12" height="12" fill="#fff" stroke="#6b7c93"/><path d="M4 5h2M8 5h4M4 8h2M8 8h4M4 11h2M8 11h4" stroke="#6b7c93"/>',
  delete: '<path d="M3.5 3.5l9 9m0-9l-9 9" stroke="#d33" stroke-width="2.2"/>',
  add: '<path d="M8 2.5v11M2.5 8h11" stroke="#2e9d4f" stroke-width="2.2"/>',
  edit: '<path d="M2 14l1-4 8-8 3 3-8 8z" fill="#e8b84a" stroke="#8a6a20"/>',
  script: '<path d="M3 1.5h8l2 2v11H3z" fill="#fff" stroke="#6b7c93"/><path d="M5 6l-1.5 2L5 10M9 6l1.5 2L9 10" stroke="#3a6ea5" fill="none"/>',
  activity: '<rect x="1.5" y="2" width="13" height="12" fill="#fff" stroke="#6b7c93"/><path d="M2.5 10l3-4 2.5 3 2.5-5 3 6" stroke="#2e9d4f" stroke-width="1.5" fill="none"/>',
  report: '<rect x="2" y="1.5" width="12" height="13" fill="#fff" stroke="#6b7c93"/><rect x="4" y="9" width="2" height="4" fill="#3a6ea5"/><rect x="7" y="6" width="2" height="7" fill="#e6a700"/><rect x="10" y="4" width="2" height="9" fill="#2e9d4f"/>',
  template: '<rect x="2" y="1.5" width="12" height="13" fill="#fff" stroke="#6b7c93" stroke-dasharray="2 1"/><path d="M4.5 5h7M4.5 8h7M4.5 11h4" stroke="#6b7c93"/>',
  registered: '<rect x="1.5" y="2" width="9" height="12" rx="1" fill="#5b6b7f"/><rect x="3" y="3.5" width="6" height="1.5" fill="#c9d4e2"/><circle cx="12" cy="11" r="3.2" fill="#2e9d4f"/><path d="M10.5 11l1 1 2-2" stroke="#fff" fill="none"/>',
  diagram: '<rect x="1" y="1.5" width="6" height="5" fill="#fff" stroke="#3a6ea5"/><rect x="9" y="9.5" width="6" height="5" fill="#fff" stroke="#3a6ea5"/><path d="M4 6.5v5.5h5" stroke="#3a6ea5" fill="none"/>',
  tools: '<path d="M10.5 1.5a3.5 3.5 0 0 0-3.3 4.6L2 11.3 4.7 14l5.2-5.2a3.5 3.5 0 0 0 4.6-3.3l-2 2-2-.5-.5-2z" fill="#6b7c93"/>',
  info: '<circle cx="8" cy="8" r="6.5" fill="#3a6ea5"/><path d="M8 7v5" stroke="#fff" stroke-width="1.8"/><circle cx="8" cy="4.6" r="1" fill="#fff"/>',
  warning: '<path d="M8 1.5l6.5 12h-13z" fill="#f0c04a"/><path d="M8 6v3.5" stroke="#333" stroke-width="1.5"/><circle cx="8" cy="11.5" r=".9" fill="#333"/>',
  error: '<circle cx="8" cy="8" r="6.5" fill="#d33"/><path d="M5.5 5.5l5 5m0-5l-5 5" stroke="#fff" stroke-width="1.8"/>',
  ok: '<circle cx="8" cy="8" r="6.5" fill="#2e9d4f"/><path d="M5 8.2l2 2 4-4.4" stroke="#fff" stroke-width="1.8" fill="none"/>',
  comment: '<path d="M3 4h6M3 8h10M3 12h7" stroke="#2e7d32" stroke-width="1.5"/>',
  uncomment: '<path d="M3 4h6M3 8h10M3 12h7" stroke="#555" stroke-width="1.5"/>',
  indent: '<path d="M7 3h7M7 6.5h7M7 10h7M2 13h12M2 4.5l3 2-3 2" stroke="#555" stroke-width="1.3" fill="none"/>',
  outdent: '<path d="M7 3h7M7 6.5h7M7 10h7M2 13h12M5 4.5l-3 2 3 2" stroke="#555" stroke-width="1.3" fill="none"/>',
  find: '<circle cx="6.5" cy="6.5" r="4.5" fill="none" stroke="#555" stroke-width="1.6"/><path d="M10 10l4.5 4.5" stroke="#555" stroke-width="2"/>',
  stats: '<rect x="2" y="8" width="3" height="6" fill="#3a6ea5"/><rect x="6.5" y="4" width="3" height="10" fill="#3a6ea5"/><rect x="11" y="6" width="3" height="8" fill="#3a6ea5"/>',
  linked: '<circle cx="5" cy="8" r="3" fill="none" stroke="#3a6ea5" stroke-width="1.6"/><circle cx="11" cy="8" r="3" fill="none" stroke="#3a6ea5" stroke-width="1.6"/>',
  device: '<rect x="2" y="4" width="12" height="8" rx="1" fill="#5b6b7f"/><circle cx="11.5" cy="8" r="1.2" fill="#7fe08f"/>',
  credential: '<rect x="2" y="4" width="12" height="9" rx="1" fill="#fff" stroke="#6b7c93"/><circle cx="6" cy="8.5" r="1.7" fill="#6b7c93"/><path d="M9 7.5h3.5M9 10h2.5" stroke="#6b7c93"/>',
  up: '<path d="M8 3l5 6H3z" fill="#555"/>',
  down: '<path d="M8 13l5-6H3z" fill="#555"/>',
  close: '<path d="M4 4l8 8m0-8l-8 8" stroke="currentColor" stroke-width="1.6"/>',
  chevronRight: '<path d="M6 3.5l4.5 4.5L6 12.5" stroke="currentColor" stroke-width="1.5" fill="none"/>',
  chevronDown: '<path d="M3.5 6l4.5 4.5L12.5 6" stroke="currentColor" stroke-width="1.5" fill="none"/>',
  copy: '<rect x="5" y="5" width="9" height="9.5" fill="#fff" stroke="#6b7c93"/><path d="M3 11V2h8" stroke="#6b7c93" fill="none"/>',
  wrench: '<path d="M10.5 1.5a3.5 3.5 0 0 0-3.3 4.6L2 11.3 4.7 14l5.2-5.2a3.5 3.5 0 0 0 4.6-3.3l-2 2-2-.5-.5-2z" fill="#6b7c93"/>',
  monitor: '<rect x="1.5" y="2" width="13" height="9" rx="1" fill="#fff" stroke="#5b6b7f"/><path d="M6 14h4M8 11v3" stroke="#5b6b7f"/><path d="M3 8.5l2.5-3 2 2 2.5-3.5 3 4" stroke="#2e9d4f" fill="none"/>',
  // acréscimos da casca (SHELL)
  undo: '<path d="M4 6.5h5.5a3.5 3.5 0 0 1 0 7H6" stroke="#555" stroke-width="1.7" fill="none"/><path d="M6.5 3.5L3.5 6.5l3 3" stroke="#555" stroke-width="1.7" fill="none"/>',
  redo: '<path d="M12 6.5H6.5a3.5 3.5 0 0 0 0 7H10" stroke="#555" stroke-width="1.7" fill="none"/><path d="M9.5 3.5l3 3-3 3" stroke="#555" stroke-width="1.7" fill="none"/>',
  explorer: '<rect x="1.5" y="2" width="13" height="12" fill="#fff" stroke="#6b7c93"/><path d="M4 5v6M4 5h2M4 8h2M4 11h2" stroke="#5b6b7f" fill="none"/><path d="M8 5h4M8 8h4M8 11h4" stroke="#aab4c2"/>',
  intellisense: '<rect x="1.5" y="2" width="13" height="12" rx="1" fill="#fff" stroke="#6b7c93"/><path d="M4 5.5h5M4 8h8M4 10.5h6" stroke="#5c7ea8"/><rect x="9" y="9" width="5" height="5" fill="#e8b84a" stroke="#8a6a20"/>',
  fullscreen: '<path d="M2 6V2h4M10 2h4v4M14 10v4h-4M6 14H2v-4" stroke="#555" stroke-width="1.6" fill="none"/>',
  param: '<path d="M4 3H2.5v10H4M12 3h1.5v10H12" stroke="#6b7c93" stroke-width="1.5" fill="none"/><path d="M6 6h4M6 8.5h4M6 11h3" stroke="#3a6ea5"/>',
  print: '<rect x="4" y="1.5" width="8" height="4" fill="#fff" stroke="#6b7c93"/><rect x="1.5" y="5.5" width="13" height="6" rx="1" fill="#8aa3c4"/><rect x="4" y="9" width="8" height="5.5" fill="#fff" stroke="#6b7c93"/>',
  cut: '<circle cx="4.5" cy="12" r="2" fill="none" stroke="#555" stroke-width="1.4"/><circle cx="11.5" cy="12" r="2" fill="none" stroke="#555" stroke-width="1.4"/><path d="M5.5 10L11 2M10.5 10L5 2" stroke="#555" stroke-width="1.4"/>',
  paste: '<rect x="2.5" y="3" width="9" height="11" fill="#e8b84a" stroke="#8a6a20"/><rect x="5" y="1.5" width="4" height="3" fill="#8a6a20"/><rect x="8" y="6" width="6" height="8.5" fill="#fff" stroke="#6b7c93"/>',
  exit: '<path d="M6 2.5H2.5v11H6M7 8h7M11.5 5.5L14 8l-2.5 2.5" stroke="#555" stroke-width="1.5" fill="none"/>',
  results: '<rect x="1.5" y="2" width="13" height="12" fill="#fff" stroke="#6b7c93"/><path d="M1.5 8h13" stroke="#6b7c93"/><path d="M4 10.5h8M4 12.5h5" stroke="#3a6ea5"/>',
};

export function icon(name, cls = '') {
  const s = document.createElement('span');
  s.className = 'ic ' + cls;
  s.innerHTML = `<svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true">${P[name] || P.file}</svg>`;
  return s;
}
export const ICONS = Object.keys(P);

// ---------------------------------------------------------------------------------------------
// Menus de contexto / suspensos
// ---------------------------------------------------------------------------------------------
let openMenus = [];
function closeMenus(depth = 0) {
  while (openMenus.length > depth) openMenus.pop().remove();
}
document.addEventListener('mousedown', (e) => {
  if (!e.target.closest('.menu-popup')) closeMenus();
}, true);
window.addEventListener('blur', () => closeMenus());
document.addEventListener('keydown', (e) => { if (e.key === 'Escape' && openMenus.length) { closeMenus(); e.stopPropagation(); } }, true);

/** items: [{text, icon, shortcut, disabled, checked, onClick, submenu:[...]}, '-'].
 *  pos: MouseEvent ou {x, y}. Retorna o elemento do menu. */
export function contextMenu(pos, items, depth = 0) {
  closeMenus(depth);
  if (pos && pos.preventDefault) { pos.preventDefault(); pos.stopPropagation?.(); }
  const menu = h('div', { class: 'menu-popup', role: 'menu' });
  for (const it of items.filter((x) => x != null)) {
    if (it === '-') { menu.append(h('div', { class: 'menu-sep' })); continue; }
    const row = h('div', {
      class: 'menu-item' + (it.disabled ? ' disabled' : '') + (it.submenu ? ' has-sub' : ''),
      role: 'menuitem', title: it.title || '',
    },
    h('span', { class: 'menu-check' }, it.checked ? '✓' : ''),
    it.icon ? icon(it.icon) : h('span', { class: 'ic' }),
    h('span', { class: 'menu-text' }, it.text),
    h('span', { class: 'menu-shortcut' }, it.shortcut || ''),
    h('span', { class: 'menu-arrow' }, it.submenu ? icon('chevronRight') : ''));
    if (!it.disabled) {
      if (it.submenu) {
        const openSub = () => {
          const r = row.getBoundingClientRect();
          const sub = typeof it.submenu === 'function' ? it.submenu() : it.submenu;
          contextMenu({ x: r.right - 2, y: r.top - 3, alignRight: r.left }, sub, depth + 1);
        };
        row.addEventListener('mouseenter', openSub);
        row.addEventListener('click', openSub);
      } else {
        row.addEventListener('mouseenter', () => closeMenus(depth + 1));
        row.addEventListener('click', (e) => {
          e.stopPropagation();
          closeMenus();
          try { const r = it.onClick?.(); if (r?.catch) r.catch(showError); } catch (err) { showError(err); }
        });
      }
    }
    menu.append(row);
  }
  document.body.append(menu);
  openMenus.push(menu);
  const x = pos?.clientX ?? pos?.x ?? 0;
  const y = pos?.clientY ?? pos?.y ?? 0;
  const mw = menu.offsetWidth, mh = menu.offsetHeight;
  let left = x, top = y;
  if (left + mw > innerWidth - 4) left = pos?.alignRight != null ? pos.alignRight - mw + 2 : innerWidth - mw - 4;
  if (top + mh > innerHeight - 4) top = Math.max(4, innerHeight - mh - 4);
  menu.style.left = Math.max(2, left) + 'px';
  menu.style.top = top + 'px';
  return menu;
}
export { closeMenus };

// ---------------------------------------------------------------------------------------------
// Diálogos
// ---------------------------------------------------------------------------------------------
let dialogZ = 1000;

/** Diálogo modal no estilo SSMS.
 *  opts: { title, icon, width, height, content: Node | (body, dlg) => void,
 *          pages: [{title, icon, render(container, dlg)}]  → layout "Selecionar uma página",
 *          buttons: [{text, primary, cancel, disabled, onClick: async (dlg) => false para manter aberto}],
 *          script: async (dlg) => string  → adiciona botão "Script" (abre em nova janela de consulta),
 *          onClose(result), resizable (default true), modal (default true) }
 *  Retorna dlg = { el, body, close(result), result: Promise, setBusy(b), setStatus(text, kind), showPage(i) } */
export function showDialog(opts) {
  const overlay = h('div', { class: 'dlg-overlay' + (opts.modal === false ? ' modeless' : ''), style: { zIndex: ++dialogZ } });
  const status = h('div', { class: 'dlg-status' });
  const body = h('div', { class: 'dlg-body' });
  const footer = h('div', { class: 'dlg-footer' }, status);
  const titleBar = h('div', { class: 'dlg-title' },
    opts.icon ? icon(opts.icon) : null,
    h('span', { class: 'dlg-title-text' }, opts.title || ''),
    h('button', { class: 'dlg-x', title: 'Fechar', onclick: () => dlg.close(null) }, icon('close')));
  const box = h('div', {
    class: 'dlg' + (opts.resizable === false ? '' : ' resizable') + (opts.class ? ' ' + opts.class : ''),
    style: { width: (opts.width || 520) + 'px', height: opts.height ? opts.height + 'px' : null },
    role: 'dialog', 'aria-label': opts.title || '',
  }, titleBar, body, footer);
  overlay.append(box);

  let resolve;
  const dlg = {
    el: box, body, overlay,
    result: new Promise((r) => (resolve = r)),
    closed: false,
    close(result) {
      if (dlg.closed) return;
      dlg.closed = true;
      overlay.remove();
      document.removeEventListener('keydown', onKey, true);
      try { opts.onClose?.(result); } catch (e) { console.error(e); }
      resolve(result);
    },
    setBusy(b) {
      box.classList.toggle('busy', !!b);
      footer.querySelectorAll('button').forEach((x) => { if (!x.dataset.cancel) x.disabled = !!b || x.dataset.disabled === '1'; });
    },
    setStatus(text, kind = 'info') {
      clear(status);
      if (text) status.append(icon(kind === 'error' ? 'error' : kind === 'ok' ? 'ok' : kind === 'busy' ? 'refresh' : 'info', kind === 'busy' ? 'spin' : ''), h('span', null, text));
      status.title = text || '';
    },
    showPage: () => {},
  };

  if (opts.pages?.length) {
    const nav = h('div', { class: 'dlg-pages' }, h('div', { class: 'dlg-pages-head' }, 'Selecionar uma página'));
    const pageHost = h('div', { class: 'dlg-page-host' });
    const rendered = new Map();
    const links = opts.pages.map((p, i) => {
      const a = h('div', { class: 'dlg-page-link', onclick: () => dlg.showPage(i) }, icon(p.icon || 'properties'), h('span', null, p.title));
      nav.append(a);
      return a;
    });
    dlg.showPage = (i) => {
      links.forEach((a, j) => a.classList.toggle('active', i === j));
      for (const [j, el] of rendered) el.hidden = j !== i;
      if (!rendered.has(i)) {
        const c = h('div', { class: 'dlg-page' });
        rendered.set(i, c);
        pageHost.append(c);
        try { const r = opts.pages[i].render(c, dlg); if (r?.catch) r.catch((e) => dlg.setStatus(errText(e), 'error')); } catch (e) { dlg.setStatus(errText(e), 'error'); }
      }
      dlg.page = i;
    };
    body.classList.add('with-pages');
    body.append(nav, h('div', { class: 'dlg-page-wrap' }, h('div', { class: 'dlg-page-title' }), pageHost));
    const titleEl = body.querySelector('.dlg-page-title');
    const origShow = dlg.showPage;
    dlg.showPage = (i) => { origShow(i); titleEl.textContent = opts.pages[i].title; };
  } else if (typeof opts.content === 'function') {
    try { const r = opts.content(body, dlg); if (r?.catch) r.catch((e) => dlg.setStatus(errText(e), 'error')); } catch (e) { dlg.setStatus(errText(e), 'error'); }
  } else if (opts.content) body.append(opts.content);

  const buttons = opts.buttons || [{ text: 'OK', primary: true }, { text: 'Cancelar', cancel: true }];
  const btnRow = h('div', { class: 'dlg-buttons' });
  if (opts.script) {
    btnRow.append(h('button', {
      class: 'btn', title: 'Gerar o script T-SQL desta ação em uma nova janela de consulta',
      onclick: async () => {
        try {
          const sql = await opts.script(dlg);
          if (sql) {
            const { studio } = await import('./studio.js');
            await studio.openQuery({ server: opts.server, db: opts.db, text: sql });
          }
        } catch (e) { dlg.setStatus(errText(e), 'error'); }
      },
    }, icon('script'), ' Script'));
    btnRow.append(h('span', { class: 'spacer' }));
  }
  for (const b of buttons) {
    const btn = h('button', {
      class: 'btn' + (b.primary ? ' primary' : ''), disabled: !!b.disabled,
      dataset: { cancel: b.cancel ? '1' : '', disabled: b.disabled ? '1' : '' },
      onclick: async () => {
        if (b.cancel && !b.onClick) return dlg.close(null);
        try {
          dlg.setStatus('');
          const r = await b.onClick?.(dlg);
          if (r !== false) dlg.close(r === undefined ? true : r);
        } catch (e) {
          dlg.setBusy(false);
          dlg.setStatus(errText(e), 'error');
        }
      },
    }, b.text);
    if (b.primary) dlg.primaryButton = btn;
    btnRow.append(btn);
  }
  footer.append(btnRow);

  const onKey = (e) => {
    if (overlay.style.zIndex != dialogZ) return;
    if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); dlg.close(null); }
    else if (e.key === 'Enter' && !e.shiftKey && dlg.primaryButton && !dlg.primaryButton.disabled
      && !['TEXTAREA', 'SELECT', 'BUTTON'].includes(e.target.tagName) && !e.target.closest('.no-enter')
      && box.contains(e.target)) {
      e.preventDefault(); dlg.primaryButton.click();
    }
  };
  document.addEventListener('keydown', onKey, true);
  makeDraggable(box, titleBar);
  document.body.append(overlay);
  if (opts.pages?.length) dlg.showPage(0);
  setTimeout(() => {
    const f = box.querySelector('[autofocus]') || box.querySelector('.dlg-body input:not([type=checkbox]):not([disabled]), .dlg-body textarea, .dlg-body select');
    f?.focus();
  }, 0);
  return dlg;
}

function makeDraggable(box, handle) {
  handle.addEventListener('mousedown', (e) => {
    if (e.target.closest('button')) return;
    const r = box.getBoundingClientRect();
    const dx = e.clientX - r.left, dy = e.clientY - r.top;
    box.style.position = 'fixed';
    box.style.margin = '0';
    const move = (ev) => {
      box.style.left = Math.min(innerWidth - 60, Math.max(0, ev.clientX - dx)) + 'px';
      box.style.top = Math.min(innerHeight - 30, Math.max(0, ev.clientY - dy)) + 'px';
    };
    const up = () => { removeEventListener('mousemove', move); removeEventListener('mouseup', up); };
    addEventListener('mousemove', move);
    addEventListener('mouseup', up);
    move(e);
  });
}

export function errText(e) {
  if (!e) return 'Erro desconhecido';
  if (typeof e === 'string') return e;
  return e.message || String(e);
}

/** Caixa de mensagem simples. kind: info|warning|error. */
export function alertBox(message, title = 'cas Management Studio', kind = 'info') {
  return showDialog({
    title, width: 460, resizable: false,
    content: h('div', { class: 'msgbox' }, icon(kind === 'error' ? 'error' : kind === 'warning' ? 'warning' : 'info', 'big'),
      h('div', { class: 'msgbox-text' }, message)),
    buttons: [{ text: 'OK', primary: true }],
  }).result;
}

export function showError(e, title = 'Erro') {
  console.error(e);
  return alertBox(errText(e), title, 'error');
}

/** Confirmação. buttons: lista de rótulos; retorna o rótulo clicado ou null (Esc). */
export function confirmBox(message, title = 'cas Management Studio', buttons = ['Sim', 'Não'], kind = 'warning') {
  return showDialog({
    title, width: 480, resizable: false,
    content: h('div', { class: 'msgbox' }, icon(kind, 'big'), h('div', { class: 'msgbox-text' }, message)),
    buttons: buttons.map((t, i) => ({ text: t, primary: i === 0, onClick: () => t })),
  }).result;
}

/** Pergunta um texto. Retorna string ou null. */
export function promptBox(label, value = '', title = 'cas Management Studio') {
  const input = h('input', { class: 'inp', value, autofocus: true, style: 'width:100%' });
  return showDialog({
    title, width: 440, resizable: false,
    content: h('div', { class: 'form' }, h('label', { class: 'lbl' }, label), input),
    buttons: [{ text: 'OK', primary: true, onClick: () => input.value }, { text: 'Cancelar', cancel: true }],
  }).result;
}

// ---------------------------------------------------------------------------------------------
// Formulários
// ---------------------------------------------------------------------------------------------
/** Linha rótulo + controle. */
export function field(label, control, opts = {}) {
  return h('div', { class: 'field' + (opts.wide ? ' wide' : '') + (opts.class ? ' ' + opts.class : '') },
    h('label', { class: 'lbl' }, label), control);
}
export function input(value = '', attrs = {}) { return h('input', { class: 'inp', value: value ?? '', ...attrs }); }
export function password(value = '', attrs = {}) { return h('input', { class: 'inp', type: 'password', value, autocomplete: 'off', ...attrs }); }
export function numberInput(value, attrs = {}) { return h('input', { class: 'inp num', type: 'number', value: value ?? '', ...attrs }); }
export function textarea(value = '', attrs = {}) { return h('textarea', { class: 'inp', value, spellcheck: false, ...attrs }); }
/** options: [valor] ou [[valor, rótulo]] */
export function select(options, value, attrs = {}) {
  const s = h('select', { class: 'inp', ...attrs });
  for (const o of options) {
    const [v, t] = Array.isArray(o) ? o : [o, o];
    s.append(h('option', { value: v, selected: String(v) === String(value) }, t));
  }
  if (value != null) s.value = value;
  return s;
}
export function checkbox(label, checked = false, attrs = {}) {
  const cb = h('input', { type: 'checkbox', checked: !!checked, ...attrs });
  const l = h('label', { class: 'chk' }, cb, h('span', null, label));
  l.input = cb;
  Object.defineProperty(l, 'checked', { get: () => cb.checked, set: (v) => { cb.checked = v; } });
  return l;
}
export function radio(name, label, checked = false, attrs = {}) {
  const r = h('input', { type: 'radio', name, checked: !!checked, ...attrs });
  const l = h('label', { class: 'chk' }, r, h('span', null, label));
  l.input = r;
  Object.defineProperty(l, 'checked', { get: () => r.checked, set: (v) => { r.checked = v; } });
  return l;
}
export function button(text, onClick, attrs = {}) {
  return h('button', { class: 'btn' + (attrs.primary ? ' primary' : ''), onclick: onClick, ...attrs, primary: null },
    attrs.icon ? icon(attrs.icon) : null, attrs.icon && text ? ' ' : null, text);
}
export function groupBox(title, ...children) {
  return h('fieldset', { class: 'group' }, h('legend', null, title), ...children);
}

/** Grade de propriedades estilo SSMS (categoria → nome/valor).
 *  items: [{category, name, value, readonly=true, type:'text'|'bool'|'select'|'number', options, onChange(v)}]  */
export function propertyGrid(items, opts = {}) {
  const wrap = h('div', { class: 'propgrid' });
  const cats = new Map();
  for (const it of items) {
    const c = it.category || 'Geral';
    if (!cats.has(c)) cats.set(c, []);
    cats.get(c).push(it);
  }
  const desc = h('div', { class: 'propgrid-desc' });
  const table = h('table', null);
  for (const [cat, list] of cats) {
    const head = h('tr', { class: 'propgrid-cat' }, h('td', { colSpan: 2 }, h('span', { class: 'tw' }, '−'), ' ', cat));
    const rows = [];
    head.onclick = () => {
      const hide = !rows[0]?.hidden;
      rows.forEach((r) => (r.hidden = hide));
      head.querySelector('.tw').textContent = hide ? '+' : '−';
    };
    table.append(head);
    for (const it of list) {
      let ctl;
      const ro = it.readonly !== false && !it.onChange;
      if (ro) ctl = h('span', { class: 'pv' + (it.value == null ? ' null' : '') }, it.value == null ? '' : String(it.value));
      else if (it.type === 'bool') ctl = select([['true', 'True'], ['false', 'False']], String(!!it.value), { onchange: (e) => it.onChange(e.target.value === 'true') });
      else if (it.type === 'select') ctl = select(it.options || [], it.value, { onchange: (e) => it.onChange(e.target.value) });
      else ctl = h('input', { class: 'inp', value: it.value ?? '', type: it.type === 'number' ? 'number' : 'text', onchange: (e) => it.onChange(it.type === 'number' ? Number(e.target.value) : e.target.value) });
      const tr = h('tr', { onclick: () => { table.querySelectorAll('tr.sel').forEach((x) => x.classList.remove('sel')); tr.classList.add('sel'); desc.replaceChildren(h('b', null, it.name), h('div', null, it.description || '')); } },
        h('td', { class: 'pn' + (ro ? ' ro' : '') }, it.name), h('td', null, ctl));
      rows.push(tr);
      table.append(tr);
    }
  }
  wrap.append(h('div', { class: 'propgrid-scroll' }, table));
  if (opts.description !== false) wrap.append(desc);
  return wrap;
}

/** Abas simples dentro de diálogos/documentos. tabs: [{title, render(container)}]. */
export function tabStrip(tabs, opts = {}) {
  const head = h('div', { class: 'tabstrip-head' });
  const host = h('div', { class: 'tabstrip-body' });
  const wrap = h('div', { class: 'tabstrip' + (opts.bottom ? ' bottom' : '') }, opts.bottom ? [host, head] : [head, host]);
  const panes = [];
  const btns = tabs.map((t, i) => {
    const b = h('div', { class: 'tabstrip-tab', onclick: () => wrap.select(i) }, t.icon ? icon(t.icon) : null, h('span', null, t.title));
    head.append(b);
    return b;
  });
  wrap.select = (i) => {
    btns.forEach((b, j) => b.classList.toggle('active', i === j));
    panes.forEach((p, j) => p && (p.hidden = i !== j));
    if (!panes[i]) {
      const p = h('div', { class: 'tabstrip-pane' });
      panes[i] = p;
      host.append(p);
      tabs[i].render?.(p);
    }
    wrap.selected = i;
    opts.onSelect?.(i);
  };
  wrap.tabButton = (i) => btns[i];
  wrap.pane = (i) => panes[i];
  if (tabs.length) wrap.select(opts.initial || 0);
  return wrap;
}

/** Divisor redimensionável entre dois painéis. vertical=true → painéis lado a lado. */
export function splitter(first, second, opts = {}) {
  const vertical = !!opts.vertical;
  const bar = h('div', { class: 'splitter ' + (vertical ? 'v' : 'h') });
  const wrap = h('div', { class: 'split ' + (vertical ? 'v' : 'h') + (opts.class ? ' ' + opts.class : '') }, first, bar, second);
  const key = opts.key ? 'split:' + opts.key : null;
  let ratio = Number(key && localStorage.getItem(key)) || opts.ratio || 0.5;
  const apply = () => {
    first.style.flex = `0 0 ${ratio * 100}%`;
    second.style.flex = '1 1 0';
  };
  apply();
  wrap.setRatio = (r) => { ratio = Math.min(0.95, Math.max(0.05, r)); apply(); };
  wrap.collapseSecond = (c) => { second.hidden = c; bar.hidden = c; first.style.flex = c ? '1 1 auto' : `0 0 ${ratio * 100}%`; };
  bar.addEventListener('mousedown', (e) => {
    e.preventDefault();
    const rect = wrap.getBoundingClientRect();
    document.body.classList.add(vertical ? 'resizing-v' : 'resizing-h');
    const move = (ev) => {
      const r = vertical ? (ev.clientX - rect.left) / rect.width : (ev.clientY - rect.top) / rect.height;
      wrap.setRatio(r);
    };
    const up = () => {
      document.body.classList.remove('resizing-v', 'resizing-h');
      removeEventListener('mousemove', move); removeEventListener('mouseup', up);
      if (key) localStorage.setItem(key, String(ratio));
      opts.onResize?.();
    };
    addEventListener('mousemove', move);
    addEventListener('mouseup', up);
  });
  return wrap;
}

/** Barra de ferramentas. items: [{icon, text, title, onClick, toggle, active, disabled, id} | '-' | Node] */
export function toolbar(items, cls = '') {
  const bar = h('div', { class: 'toolbar ' + cls });
  bar.buttons = {};
  for (const it of items) {
    if (it === '-') { bar.append(h('div', { class: 'tb-sep' })); continue; }
    if (it instanceof Node) { bar.append(it); continue; }
    const b = h('button', {
      class: 'tb-btn' + (it.active ? ' active' : '') + (it.text ? ' with-text' : ''),
      title: it.title || it.text || '', disabled: !!it.disabled,
      onclick: (e) => { try { const r = it.onClick?.(e); if (r?.catch) r.catch(showError); } catch (err) { showError(err); } },
    }, it.icon ? icon(it.icon) : null, it.text ? h('span', null, it.text) : null);
    if (it.id) bar.buttons[it.id] = b;
    bar.append(b);
  }
  return bar;
}

// ---------------------------------------------------------------------------------------------
// Diversos
// ---------------------------------------------------------------------------------------------
export function toast(text, kind = 'info', ms = 3500) {
  let host = document.getElementById('toasts');
  if (!host) { host = h('div', { id: 'toasts' }); document.body.append(host); }
  const t = h('div', { class: 'toast ' + kind }, icon(kind === 'error' ? 'error' : kind === 'ok' ? 'ok' : kind === 'warning' ? 'warning' : 'info'), h('span', null, text));
  host.append(t);
  setTimeout(() => t.classList.add('out'), ms);
  setTimeout(() => t.remove(), ms + 400);
}

export async function copyText(text) {
  try { await navigator.clipboard.writeText(text); return; } catch { /* fallback abaixo */ }
  const ta = h('textarea', { value: text, style: 'position:fixed;left:-9999px;top:0' });
  document.body.append(ta);
  ta.select();
  document.execCommand('copy');
  ta.remove();
}

export function downloadText(filename, text, mime = 'text/plain;charset=utf-8') {
  const a = h('a', { href: URL.createObjectURL(new Blob([text], { type: mime })), download: filename });
  document.body.append(a);
  a.click();
  setTimeout(() => { URL.revokeObjectURL(a.href); a.remove(); }, 1000);
}

export function formatBytes(n) {
  if (n == null || isNaN(n)) return '';
  const u = ['B', 'KB', 'MB', 'GB', 'TB'];
  let i = 0; n = Number(n);
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return (i ? n.toFixed(2) : n) + ' ' + u[i];
}

export function formatDuration(ms) {
  const s = Math.floor(ms / 1000);
  const hh = String(Math.floor(s / 3600)).padStart(2, '0');
  const mm = String(Math.floor((s % 3600) / 60)).padStart(2, '0');
  const ss = String(s % 60).padStart(2, '0');
  return `${hh}:${mm}:${ss}`;
}

export function debounce(fn, ms = 200) {
  let t;
  return (...a) => { clearTimeout(t); t = setTimeout(() => fn(...a), ms); };
}

/** Lista simples com seleção (usada em diálogos). items: [{text, icon, value}] */
export function listBox(items, opts = {}) {
  const box = h('div', { class: 'listbox' + (opts.class ? ' ' + opts.class : ''), tabIndex: 0, style: opts.height ? `height:${opts.height}px` : null });
  box.selectedIndex = -1;
  box.render = (list) => {
    clear(box);
    items = list;
    list.forEach((it, i) => {
      const row = h('div', { class: 'listbox-item', onclick: () => box.select(i), ondblclick: () => opts.onDblClick?.(it, i) },
        it.icon ? icon(it.icon) : null, h('span', null, it.text));
      box.append(row);
    });
    box.selectedIndex = -1;
  };
  box.select = (i) => {
    [...box.children].forEach((r, j) => r.classList.toggle('sel', i === j));
    box.selectedIndex = i;
    opts.onSelect?.(items[i], i);
  };
  box.selected = () => items[box.selectedIndex];
  box.items = () => items;
  box.addEventListener('keydown', (e) => {
    if (e.key === 'ArrowDown') { e.preventDefault(); box.select(Math.min(items.length - 1, box.selectedIndex + 1)); }
    if (e.key === 'ArrowUp') { e.preventDefault(); box.select(Math.max(0, box.selectedIndex - 1)); }
  });
  box.render(items);
  return box;
}

/** Tabela simples (não virtualizada) para listas pequenas em diálogos.
 *  columns: [{title, width, render(row)→Node|string}] ; rows: array qualquer. */
export function simpleTable(columns, rows, opts = {}) {
  const tbody = h('tbody');
  const table = h('table', { class: 'stable' + (opts.class ? ' ' + opts.class : '') },
    h('thead', null, h('tr', null, columns.map((c) => h('th', { style: c.width ? `width:${c.width}px` : null }, c.title)))), tbody);
  const wrap = h('div', { class: 'stable-wrap', style: opts.height ? `height:${opts.height}px` : null }, table);
  wrap.setRows = (list) => {
    clear(tbody);
    rows = list;
    list.forEach((r, i) => {
      const tr = h('tr', {
        onclick: () => { tbody.querySelectorAll('tr.sel').forEach((x) => x.classList.remove('sel')); tr.classList.add('sel'); wrap.selectedIndex = i; opts.onSelect?.(r, i); },
        ondblclick: () => opts.onDblClick?.(r, i),
      }, columns.map((c) => { const v = c.render ? c.render(r, i) : r[c.key]; return h('td', { class: c.class || '' }, v instanceof Node ? v : (v == null ? '' : String(v))); }));
      tbody.append(tr);
    });
    wrap.selectedIndex = -1;
  };
  wrap.rows = () => rows;
  wrap.selected = () => rows[wrap.selectedIndex];
  wrap.setRows(rows || []);
  return wrap;
}
