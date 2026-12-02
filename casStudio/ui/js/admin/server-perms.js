// Página "Permissões" das Propriedades do Servidor (sys.server_permissions → GRANT/DENY/REVOKE). Dono: ADMIN-SRV.
import { studio } from '../studio.js';
import { h, icon, clear, select, checkbox, simpleTable } from '../ui.js';
import { permissionSql } from './server-config.js';

const KEY = (p, perm) => `${p}\u0001${perm}`;

/** Carrega principais, permissões existentes e a lista de permissões de servidor conhecidas pelo servidor. */
export async function loadPermissions(s) {
  const principals = await studio.query(s, "SELECT name, type_desc FROM sys.server_principals WHERE type IN ('S','U','G','R','C','K') ORDER BY CASE WHEN name = N'public' THEN 0 ELSE 1 END, type_desc, name");
  const rows = await studio.query(s, "SELECT p.name AS grantee, sp.permission_name, sp.state FROM sys.server_permissions sp JOIN sys.server_principals p ON p.principal_id = sp.grantee_principal_id WHERE sp.class = 100");
  let known = [];
  try { known = (await studio.query(s, "SELECT permission_name FROM sys.fn_my_permissions(NULL, N'SERVER')")).map((r) => r.permission_name); } catch { /* sem fn_my_permissions */ }
  const current = new Map();
  for (const r of rows) current.set(KEY(r.grantee, r.permission_name), r.state);
  const names = [...new Set([...known, ...rows.map((r) => r.permission_name)])].sort((a, b) => a.localeCompare(b));
  return { principals, current, names };
}

/** Constrói a página. Devolve {el, sql(): string[], dirty(): boolean}. */
export function permissionsPage(container, data) {
  const pending = new Map(); // KEY → estado desejado ('' revoga)
  let who = data.principals[0]?.name;
  const stateOf = (perm) => pending.has(KEY(who, perm)) ? pending.get(KEY(who, perm)) : data.current.get(KEY(who, perm)) || '';
  const body = h('div', { class: 'adm-perm-body' });
  const combo = select(data.principals.map((p) => [p.name, `${p.name} (${p.type_desc})`]), who, { onchange: (e) => { who = e.target.value; draw(); } });

  function setState(perm, st) {
    const orig = data.current.get(KEY(who, perm)) || '';
    if (st === orig) pending.delete(KEY(who, perm)); else pending.set(KEY(who, perm), st);
    draw();
  }

  function draw() {
    clear(body);
    if (!who) { body.append(h('div', { class: 'adm-note' }, icon('info'), 'Nenhum logon ou função de servidor encontrado.')); return; }
    const rows = data.names.map((perm) => ({ perm, st: stateOf(perm) }));
    const cell = (perm, st, kind) => {
      const on = kind === 'G' ? st === 'G' || st === 'W' : kind === 'W' ? st === 'W' : st === 'D';
      return checkbox('', on, {
        onchange: (e) => {
          const c = e.target.checked;
          if (kind === 'G') setState(perm, c ? 'G' : '');
          else if (kind === 'W') setState(perm, c ? 'W' : st === 'W' ? 'G' : st);
          else setState(perm, c ? 'D' : '');
        },
      });
    };
    body.append(simpleTable([
      { title: 'Permissão', render: (r) => h('span', { class: pending.has(KEY(who, r.perm)) ? 'adm-changed' : '' }, r.perm) },
      { title: 'Conceder', width: 80, render: (r) => cell(r.perm, r.st, 'G') },
      { title: 'Com concessão', width: 110, render: (r) => cell(r.perm, r.st, 'W') },
      { title: 'Negar', width: 70, render: (r) => cell(r.perm, r.st, 'D') },
    ], rows, { class: 'adm-perm-table' }));
  }

  container.append(
    h('div', { class: 'adm-row' }, h('label', { class: 'lbl' }, 'Logons ou funções:'), combo),
    body,
    h('div', { class: 'adm-note' }, icon('info'), 'Permissões marcadas são aplicadas ao clicar em OK. Desmarcar Conceder/Negar revoga a permissão.'));
  draw();

  return {
    sql() {
      const out = [];
      for (const [k, st] of pending) {
        const [p, perm] = k.split('\u0001');
        const q = permissionSql(p, perm, data.current.get(k) || '', st);
        if (q) out.push(q);
      }
      return out;
    },
    dirty: () => pending.size > 0,
  };
}
