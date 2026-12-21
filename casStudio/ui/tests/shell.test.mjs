// Testes das funções puras da casca (js/shell/pure.js). Rodam em Node: node casStudio/ui/tests/run.mjs
import assert from 'node:assert/strict';
import {
  parseServerName, formatServerName, parseExtraParams, secretKey, mruAdd, recentAdd,
  DEFAULT_SETTINGS, mergeSettings, deepMerge, deepAssign,
  formatTabTitle, formatWindowTitle, queryTitle,
  parseShortcut, stepMatches, stepKey, eventStep, buildShortcutIndex, buildQueryShortcutSql,
  basename, dirname, joinPath, extname, matchFilter, ensureExt, sortEntries, fmtDate, findInText,
} from '../js/shell/pure.js';

const sn = (s) => parseServerName(s);

export function serverName_simples() {
  assert.deepEqual(sn('srv'), { host: 'srv', port: 1433 });
  assert.deepEqual(sn('  srv  '), { host: 'srv', port: 1433 });
  assert.deepEqual(sn('127.0.0.1'), { host: '127.0.0.1', port: 1433 });
}
export function serverName_porta() {
  assert.deepEqual(sn('srv,1500'), { host: 'srv', port: 1500 });
  assert.deepEqual(sn('srv, 1500'), { host: 'srv', port: 1500 });
  assert.deepEqual(sn('srv:14343'), { host: 'srv', port: 14343 });
  assert.deepEqual(sn('tcp:srv,1434'), { host: 'srv', port: 1434 });
  assert.deepEqual(sn('TCP:srv'), { host: 'srv', port: 1433 });
}
export function serverName_local() {
  assert.deepEqual(sn('(local)'), { host: 'localhost', port: 1433 });
  assert.deepEqual(sn('(LOCAL),1500'), { host: 'localhost', port: 1500 });
  assert.deepEqual(sn('.'), { host: 'localhost', port: 1433 });
  assert.deepEqual(sn('.,14343'), { host: 'localhost', port: 14343 });
}
export function serverName_ipv6() {
  assert.deepEqual(sn('[::1],1433'), { host: '::1', port: 1433 });
  assert.deepEqual(sn('[::1]'), { host: '::1', port: 1433 });
  assert.deepEqual(sn('[fe80::1]:1500'), { host: 'fe80::1', port: 1500 });
  assert.deepEqual(sn('::1'), { host: '::1', port: 1433 }, 'IPv6 sem colchetes = só host (vários ":")');
}
export function serverName_erros() {
  assert.throws(() => sn(''), /servidor/i);
  assert.throws(() => sn('   '), /servidor/i);
  assert.throws(() => sn('srv,abc'), /Porta inválida/);
  assert.throws(() => sn('srv,0'), /Porta inválida/);
  assert.throws(() => sn('srv,70000'), /Porta inválida/);
  assert.throws(() => sn('srv,'), /Porta ausente/);
  assert.throws(() => sn('host\\inst'), /nomeadas/);
  assert.throws(() => sn('np:\\\\.\\pipe\\x'), /Pipes/);
  assert.throws(() => sn('(localdb)\\MSSQLLocalDB'), /LocalDB/);
  assert.throws(() => sn("a b"), /inválido/);
  assert.throws(() => sn("a;b"), /inválido/);
}
export function serverName_formata() {
  assert.equal(formatServerName('srv', 1433), 'srv');
  assert.equal(formatServerName('srv', 14343), 'srv,14343');
  assert.equal(formatServerName('::1', 1500), '[::1],1500');
  assert.equal(formatServerName('::1', 1433), '::1');
  assert.equal(formatServerName('srv', undefined), 'srv');
  // ida e volta
  for (const s of ['srv', 'srv,1500', '[::1],1500', '127.0.0.1,14343']) {
    const { host, port } = sn(s);
    assert.deepEqual(sn(formatServerName(host, port)), { host, port });
  }
}

export function extraParams() {
  const r = parseExtraParams('App Name=Minha Ferramenta; Connect Timeout=20; Encrypt=Strict; TrustServerCertificate=True; Foo=1; Initial Catalog=db1');
  assert.equal(r.opts.app_name, 'Minha Ferramenta');
  assert.equal(r.opts.timeout_s, 20);
  assert.equal(r.opts.encrypt, 'strict');
  assert.equal(r.opts.trust_cert, true);
  assert.equal(r.opts.database, 'db1');
  assert.deepEqual(r.ignored, ['Foo']);
  assert.equal(parseExtraParams('Encrypt=False').opts.encrypt, 'off');
  assert.equal(parseExtraParams('TrustServerCertificate=no').opts.trust_cert, false);
  assert.deepEqual(parseExtraParams('').opts, {});
  assert.deepEqual(parseExtraParams('solto').ignored, ['solto']);
  assert.equal(parseExtraParams('application name = x \n connect_timeout=5').opts.timeout_s, 5);
}

export function mruESegredo() {
  assert.equal(secretKey('SRV', 1433, 'sa'), 'pwd:srv,1433:sa');
  assert.equal(secretKey('srv', undefined, 'sa'), 'pwd:srv,1433:sa');
  let l = mruAdd([], { host: 'a', port: 1433, user: 'sa' });
  l = mruAdd(l, { host: 'b', port: 1433, user: 'sa' });
  l = mruAdd(l, { host: 'A', port: 1433, user: 'SA', database: 'x' });
  assert.equal(mruAdd(l, { host: 'a', port: 1433, user: 'sa', auth_method: 'windows' }).length, 3);
  assert.deepEqual(l.map((e) => e.host), ['A', 'b'], 'duplicata sobe ao topo, sem diferenciar maiúsculas');
  assert.equal(mruAdd(Array.from({ length: 25 }, (_, i) => ({ host: 'h' + i, port: 1, user: 'u' })), { host: 'novo', port: 1, user: 'u' }).length, 20);
  assert.deepEqual(recentAdd(['C:\\a.sql', 'C:\\b.sql'], 'c:\\A.sql'), ['c:\\A.sql', 'C:\\b.sql']);
}

export function configuracoes_mescla() {
  const m = mergeSettings({ general: { theme: 'dark', recentFiles: ['x.sql'] }, editor: { fontSize: 15 }, query: { maxRows: 50 }, novoModulo: { a: 1 } });
  assert.equal(m.general.theme, 'dark');
  assert.deepEqual(m.general.recentFiles, ['x.sql']);
  assert.equal(m.general.startup, 'explorer-query', 'padrão preservado');
  assert.equal(m.editor.fontSize, 15);
  assert.equal(m.editor.tabSize, 4);
  assert.equal(m.query.maxRows, 50);
  assert.equal(m.query.isolation, 'READ COMMITTED');
  assert.deepEqual(m.novoModulo, { a: 1 }, 'chaves desconhecidas de outros módulos são mantidas');
  assert.equal(m.explorer.selectTopN, 1000);
  assert.equal(m.explorer.editTopN, 200);
  assert.equal(m.general.queryShortcuts['Alt+F1'], 'sp_help');
}
export function configuracoes_vazias_ou_invalidas() {
  for (const bad of [null, undefined, 5, 'x', []]) {
    const m = mergeSettings(bad);
    assert.equal(m.general.theme, 'blue');
    assert.equal(m.query.resultsMode, 'grid');
  }
}
export function configuracoes_nao_compartilha_referencias() {
  const a = mergeSettings({});
  a.general.recentFiles.push('x');
  a.general.mruServers.push({});
  const b = mergeSettings({});
  assert.deepEqual(b.general.recentFiles, []);
  assert.deepEqual(DEFAULT_SETTINGS.general.recentFiles, []);
  assert.deepEqual(DEFAULT_SETTINGS.general.mruServers, []);
}
export function configuracoes_tipo_diferente() {
  const m = mergeSettings({ general: { recentFiles: 'texto', showStatusBar: false }, editor: 7 });
  assert.deepEqual(m.general.recentFiles, [], 'array padrão quando o salvo não é array');
  assert.equal(m.general.showStatusBar, false);
  assert.equal(m.editor.fontSize, 13);
}
export function configuracoes_deepAssign_mantem_identidade() {
  const alvo = { editor: { fontSize: 13, tabSize: 4 }, extra: 1 };
  const ref = alvo.editor;
  deepAssign(alvo, { editor: { fontSize: 20, tabSize: 2, novo: true } });
  assert.equal(alvo.editor, ref, 'o mesmo objeto aninhado');
  assert.deepEqual(alvo.editor, { fontSize: 20, tabSize: 2, novo: true });
  assert.equal('extra' in alvo, false, 'chave removida');
  assert.deepEqual(deepMerge({ a: { b: 1 } }, { a: { c: 2 } }), { a: { b: 1, c: 2 } });
}

export function titulos() {
  assert.equal(formatTabTitle('SQLQuery1.sql - srv.master (sa (54))', false), 'SQLQuery1.sql - srv.master (sa (54))');
  assert.equal(formatTabTitle('SQLQuery1.sql - srv.master (sa (54))', true), 'SQLQuery1.sql - srv.master (sa (54))*');
  assert.equal(formatTabTitle('a.sql*', true), 'a.sql*', 'sem duplicar o *');
  assert.equal(formatWindowTitle('SQLQuery1.sql - srv.master (sa (54))*'), 'SQLQuery1.sql - srv.master (sa (54)) - cas Management Studio');
  assert.equal(formatWindowTitle(''), 'cas Management Studio');
  assert.equal(formatWindowTitle(null), 'cas Management Studio');
  assert.equal(queryTitle({ name: 'SQLQuery2.sql', server: 'srv,14343', db: 'master', login: 'sa', spid: 54, dirty: true }), 'SQLQuery2.sql - srv,14343.master (sa (54))*');
  assert.equal(queryTitle({ name: 'a.sql' }), 'a.sql - Desconectado');
  assert.equal(queryTitle({ name: 'a.sql', server: 's' }), 'a.sql - s');
}

export function atalhos_parse() {
  assert.deepEqual(parseShortcut('F5'), [{ ctrl: false, alt: false, shift: false, key: 'f5' }]);
  assert.deepEqual(parseShortcut('Ctrl+Shift+S'), [{ ctrl: true, alt: false, shift: true, key: 's' }]);
  assert.deepEqual(parseShortcut('Alt+Break'), [{ ctrl: false, alt: true, shift: false, key: 'break' }]);
  assert.deepEqual(parseShortcut('Ctrl+\\ Ctrl+E').map((s) => s.key), ['\\', 'e']);
  assert.equal(parseShortcut('Ctrl+K Ctrl+C').length, 2);
  assert.equal(parseShortcut('Ctrl++')[0].key, '+');
  assert.deepEqual(parseShortcut('Shift+Alt+Enter'), [{ ctrl: false, alt: true, shift: true, key: 'enter' }]);
  assert.deepEqual(parseShortcut(''), []);
}
export function atalhos_evento() {
  const [f5] = parseShortcut('F5');
  assert.equal(stepMatches({ key: 'F5' }, f5), true);
  assert.equal(stepMatches({ key: 'F5', ctrlKey: true }, f5), false);
  assert.equal(stepMatches({ key: 'f5' }, f5), true);
  const [cs] = parseShortcut('Ctrl+Shift+S');
  assert.equal(stepMatches({ key: 'S', ctrlKey: true, shiftKey: true }, cs), true);
  assert.equal(stepMatches({ key: 's', ctrlKey: true }, cs), false);
  const [ce] = parseShortcut('Ctrl+E');
  assert.equal(stepMatches({ key: 'e' }, ce, true), true, '2ª etapa de acorde aceita Ctrl solto');
  assert.equal(stepMatches({ key: 'e' }, ce, false), false);
  const [ab] = parseShortcut('Alt+Break');
  assert.equal(stepMatches({ key: 'Pause', altKey: true }, parseShortcut('Alt+Pause')[0]), true);
  assert.equal(stepMatches({ key: 'Cancel', altKey: true }, ab), true, 'Cancel = Break');
  assert.equal(stepKey(eventStep({ key: 'F5' })), 'f5');
  assert.equal(stepKey(eventStep({ key: 'E', ctrlKey: true })), 'ctrl+e');
  assert.equal(stepKey(eventStep({ key: 'Enter', shiftKey: true, altKey: true })), 'alt+shift+enter');
}
export function atalhos_indice() {
  const idx = buildShortcutIndex([{ id: 'run', keys: ['F5', 'Ctrl+E'] }, { id: 'err', keys: ['Ctrl+\\ Ctrl+E'] }, { id: 'sem', keys: [] }, { id: 'x' }]);
  assert.equal(idx.get('f5')[0].id, 'run');
  assert.equal(idx.get('ctrl+e')[0].id, 'run');
  assert.equal(idx.get('ctrl+\\')[0].steps.length, 2);
  assert.equal(idx.has('ctrl+k'), false);
}

export function atalhos_de_consulta() {
  assert.equal(buildQueryShortcutSql('sp_help', 'dbo.Clientes'), "sp_help N'dbo.Clientes'");
  assert.equal(buildQueryShortcutSql('sp_help', "o'brien"), "sp_help N'o''brien'", 'aspas escapadas');
  assert.equal(buildQueryShortcutSql('sp_who', ''), 'sp_who');
  assert.equal(buildQueryShortcutSql('sp_who', '   '), 'sp_who');
  assert.equal(buildQueryShortcutSql('SELECT * FROM sys.dm_tran_locks', 'qualquer'), 'SELECT * FROM sys.dm_tran_locks', 'instrução completa ignora a seleção');
  assert.equal(buildQueryShortcutSql('EXEC sp_helptext', 'dbo.p'), "EXEC sp_helptext N'dbo.p'");
  assert.equal(buildQueryShortcutSql('', 'x'), null);
  assert.equal(buildQueryShortcutSql(undefined, ''), null);
  assert.equal(DEFAULT_SETTINGS.general.queryShortcuts['Ctrl+2'], 'SELECT * FROM sys.dm_tran_locks');
}

export function caminhos() {
  assert.equal(basename('C:\\a\\b\\arq.sql'), 'arq.sql');
  assert.equal(basename('/home/u/arq.sql'), 'arq.sql');
  assert.equal(basename('C:\\a\\b\\'), 'b');
  assert.equal(dirname('C:\\a\\b\\arq.sql'), 'C:\\a\\b');
  assert.equal(dirname('C:\\arq.sql'), 'C:\\');
  assert.equal(dirname('/home/u/arq.sql'), '/home/u');
  assert.equal(dirname('/arq.sql'), '/');
  assert.equal(dirname('arq.sql'), '');
  assert.equal(joinPath('C:\\a', 'b.sql'), 'C:\\a\\b.sql');
  assert.equal(joinPath('C:\\', 'b.sql'), 'C:\\b.sql');
  assert.equal(joinPath('/a', 'b.sql', '/'), '/a/b.sql');
  assert.equal(joinPath('', 'b.sql'), 'b.sql');
  assert.equal(extname('x.SQL'), '.sql');
  assert.equal(extname('.gitignore'), '');
  assert.equal(extname('semext'), '');
}
export function filtros_de_arquivo() {
  assert.equal(matchFilter('a.SQL', ['.sql']), true);
  assert.equal(matchFilter('a.txt', ['.sql']), false);
  assert.equal(matchFilter('a.txt', ['*']), true);
  assert.equal(matchFilter('a.txt', ['.sql', '.txt']), true);
  assert.equal(matchFilter('a.txt', []), true);
  assert.equal(matchFilter('a.txt', undefined), true);
  assert.equal(ensureExt('consulta', ['.sql']), 'consulta.sql');
  assert.equal(ensureExt('consulta.txt', ['.sql']), 'consulta.txt');
  assert.equal(ensureExt('consulta', ['*']), 'consulta');
  assert.equal(ensureExt('  ', ['.sql']), '');
}
export function ordenacao_de_entradas() {
  const e = [
    { name: 'b.sql', dir: false, size: 10, modified: '2026-01-02' }, { name: 'Zeta', dir: true }, { name: 'a.sql', dir: false, size: 99, modified: '2026-01-01' },
    { name: 'alfa', dir: true }, { name: 'arq10.sql', dir: false, size: 1 }, { name: 'arq2.sql', dir: false, size: 1 },
  ];
  assert.deepEqual(sortEntries(e).map((x) => x.name), ['alfa', 'Zeta', 'a.sql', 'arq2.sql', 'arq10.sql', 'b.sql'], 'pastas primeiro, ordem natural, sem diferenciar maiúsculas');
  assert.deepEqual(sortEntries(e, 'name', true).map((x) => x.name).slice(0, 2), ['Zeta', 'alfa']);
  assert.equal(sortEntries(e, 'size').filter((x) => !x.dir).at(-1).name, 'a.sql');
  assert.equal(sortEntries(e, 'modified').filter((x) => !x.dir).at(-1).name, 'b.sql');
  assert.deepEqual(e.map((x) => x.name)[0], 'b.sql', 'não altera o original');
}
export function datas() {
  assert.equal(fmtDate(null), '');
  assert.equal(fmtDate('lixo'), '');
  assert.match(fmtDate('2026-12-01T18:21:00'), /^01\/12\/2026 18:21$/);
  assert.match(fmtDate(1796167053), /^\d{2}\/\d{2}\/\d{4} \d{2}:\d{2}$/, 'segundos Unix');
  assert.match(fmtDate(1796167053000), /^\d{2}\/\d{2}\/\d{4} \d{2}:\d{2}$/, 'milissegundos');
}
export function busca_em_texto() {
  const t = 'SELECT 1\r\nselect Nome FROM t\n-- nada';
  assert.deepEqual(findInText(t, 'select').map((x) => x.line), [1, 2]);
  assert.deepEqual(findInText(t, 'select', { matchCase: true }).map((x) => x.line), [2]);
  assert.deepEqual(findInText(t, ''), []);
  assert.deepEqual(findInText(t, 'inexistente'), []);
  assert.equal(findInText(t, 'nome')[0].text, 'select Nome FROM t');
}
