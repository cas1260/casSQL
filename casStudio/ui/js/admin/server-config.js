// Lógica pura das Propriedades do Servidor (sys.configurations → sp_configure). Sem DOM. Dono: ADMIN-SRV.
import { qs } from '../sql.js';

/** Bits de `user options` (Opções de conexão padrão do SSMS). */
export const USER_OPTION_BITS = [
  [1, 'DISABLE_DEF_CNST_CHK'], [2, 'IMPLICIT_TRANSACTIONS'], [4, 'CURSOR_CLOSE_ON_COMMIT'], [8, 'ANSI_WARNINGS'],
  [16, 'ANSI_PADDING'], [32, 'ANSI_NULLS'], [64, 'ARITHABORT'], [128, 'ARITHIGNORE'], [256, 'QUOTED_IDENTIFIER'],
  [512, 'NOCOUNT'], [1024, 'ANSI_NULL_DFLT_ON'], [2048, 'ANSI_NULL_DFLT_OFF'], [4096, 'CONCAT_NULL_YIELDS_NULL'],
  [8192, 'NUMERIC_ROUNDABORT'], [16384, 'XACT_ABORT'],
];
export const userOptionsValue = (checked) => USER_OPTION_BITS.reduce((v, [bit, name]) => v + (checked.has(name) ? bit : 0), 0);
export const userOptionsSet = (value) => new Set(USER_OPTION_BITS.filter(([bit]) => (Number(value) & bit) !== 0).map(([, n]) => n));

const num = (v) => (v == null || v === '' ? NaN : Number(v));

/** Mapa nome(minúsculo) → linha de sys.configurations, com números convertidos. */
export function configMap(rows) {
  const m = new Map();
  for (const r of rows) {
    m.set(String(r.name).toLowerCase(), {
      name: r.name, value: num(r.value), inUse: num(r.value_in_use), min: num(r.minimum), max: num(r.maximum),
      description: r.description ?? '', dynamic: r.is_dynamic === true || r.is_dynamic === '1' || r.is_dynamic === 1,
      advanced: r.is_advanced === true || r.is_advanced === '1' || r.is_advanced === 1,
    });
  }
  return m;
}

/** Diferença entre o que foi carregado e o que está na tela. original/edited: Map nome(minúsculo) → número.
 *  → [{name, from, to, advanced, dynamic}] só do que mudou. Valor inválido ou fora de [min,max] lança Error. */
export function diffConfig(cfg, edited) {
  const out = [];
  for (const [key, to] of edited) {
    const c = cfg.get(key);
    if (!c) continue;
    if (!Number.isInteger(to)) throw new Error(`Valor inválido para "${c.name}": informe um número inteiro.`);
    if (to < c.min || to > c.max) throw new Error(`O valor de "${c.name}" deve estar entre ${c.min} e ${c.max}.`);
    if (to !== c.value) out.push({ name: c.name, from: c.value, to, advanced: c.advanced, dynamic: c.dynamic });
  }
  return out;
}

/** T-SQL que aplica as mudanças (só do que mudou). `showAdvanced` = valor atual de "show advanced options".
 *  Liga "show advanced options" quando preciso e o devolve ao valor anterior no fim. */
export function buildConfigSql(changes, showAdvanced = 0) {
  if (!changes.length) return '';
  const needAdv = changes.some((c) => c.advanced) && !showAdvanced;
  const lines = [];
  const rc = 'RECONFIGURE WITH OVERRIDE;';
  if (needAdv) lines.push(`EXEC sp_configure N'show advanced options', 1;`, rc, 'GO');
  for (const c of changes) lines.push(`EXEC sp_configure ${qs(c.name)}, ${c.to};`);
  lines.push(rc);
  if (needAdv) lines.push('GO', `EXEC sp_configure N'show advanced options', 0;`, rc);
  return lines.join('\n');
}

/** Lotes para executar (sem GO): cada item é um lote. */
export function splitGo(sql) {
  return sql.split(/^\s*GO\s*$/im).map((s) => s.trim()).filter(Boolean);
}

/** Após aplicar: opções cujo valor em uso difere do configurado (is_dynamic=0 ⇒ requer reinicialização). */
export function pendingRestart(cfgAfter, names) {
  return names.filter((n) => {
    const c = cfgAfter.get(n.toLowerCase());
    return c && c.value !== c.inUse;
  });
}

/** Estado atual de uma permissão de servidor ('' | 'G' | 'W' | 'D') → T-SQL para chegar em `to`. '' = sem permissão (REVOKE). */
export function permissionSql(principal, perm, from, to) {
  if (from === to) return '';
  const who = '[' + String(principal).replace(/]/g, ']]') + ']';
  if (to === 'G') return `${from === 'W' || from === 'D' ? `REVOKE ${perm} FROM ${who};\n` : ''}GRANT ${perm} TO ${who};`;
  if (to === 'W') return `GRANT ${perm} TO ${who} WITH GRANT OPTION;`;
  if (to === 'D') return `DENY ${perm} TO ${who};`;
  return `REVOKE ${perm} FROM ${who};`;
}

/** Auditoria de logon (AuditLevel do registro) → rótulo; ordem do SSMS. */
export const AUDIT_LEVELS = [[0, 'Nenhuma'], [1, 'Somente logons com êxito'], [2, 'Somente logons com falha'], [3, 'Ambos: com êxito e com falha']];
