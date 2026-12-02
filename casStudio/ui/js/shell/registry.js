// Registro de comandos: um comando alimenta menu, barra de ferramentas e atalho de teclado.
import { toast, showError } from '../ui.js';

export const commands = new Map();

/** def(id, texto|()=>texto, {icon, keys:['F5','Ctrl+E'] (tratados pela casca; o 1º é exibido), display (só rótulo: o atalho é
 *  tratado por outro módulo, ex.: o editor), enabled(), checked(), run()}) */
export function def(id, text, o = {}) {
  const c = { id, text, keys: [], ...o };
  c.shortcut = String(o.display ?? c.keys[0] ?? '').replace(/ (?=\S)/g, ', ');
  commands.set(id, c);
  return c;
}

export const isEnabled = (c) => { try { return !c.enabled || !!c.enabled(); } catch { return false; } };
export const isChecked = (c) => { try { return !!c.checked?.(); } catch { return false; } };
export const textOf = (c) => (typeof c.text === 'function' ? c.text() : c.text);

export async function run(id, ...args) {
  const c = commands.get(id);
  if (!c) { toast(`Comando desconhecido: ${id}`, 'warning'); return undefined; }
  if (!isEnabled(c)) return undefined;
  try { return await c.run(...args); } catch (e) { showError(e); return undefined; }
}

/** Item de ui.contextMenu a partir de um comando. `over` sobrepõe campos. */
export function item(id, over = {}) {
  const c = commands.get(id);
  if (!c) return { text: id, disabled: true };
  return {
    text: textOf(c), icon: c.icon, shortcut: c.shortcut, checked: isChecked(c), disabled: !isEnabled(c), title: c.title,
    onClick: () => run(id), ...over,
  };
}

export const allKeyDefs = () => [...commands.values()].filter((c) => c.keys?.length).map((c) => ({ id: c.id, keys: c.keys }));
