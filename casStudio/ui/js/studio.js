// Singleton compartilhado do casStudio. Sem imports: qualquer módulo pode importá-lo sem ciclo.
// app.js preenche os métodos na inicialização (Object.assign(studio, {...})). Contrato completo: casStudio/README.md.
//
// ServerNode = { id, conn, name, host, port, user, login, version, product_version, edition, spid, encrypt,
//                trust_cert, ca_cert, database }
//   conn = conexão do backend usada pelo Pesquisador de Objetos e pelos diálogos (metadados).
//
// studio.settings                                   objeto persistido (DEFAULT_SETTINGS em app.js)
// studio.servers                                    ServerNode[] conectados ao Pesquisador de Objetos
// studio.connectDialog(prefill?) → Promise<ServerNode|null>      diálogo "Conectar ao Servidor"
// studio.connectServer(opts) → Promise<ServerNode>               sem diálogo (opts de /api/connect)
// studio.disconnectServer(server) → Promise
// studio.exec(server, sql, {db, conn, maxRows, noThrow}) → Promise<Response>   lança SqlError (sql.js) se houver erro
// studio.query(server, sql, opts) → Promise<object[]>         linhas do 1º result set como objetos {coluna: valor}
// studio.queryAll(server, sql, opts) → Promise<object[][]>    um array de objetos por result set
// studio.openQuery({server, db, text, title, path, execute}) → Promise<QueryDocument>
//   app.js cria o documento e chama mountQuery(container, doc, opts) de query.js, que devolve o QueryDocument:
//   QueryDocument = { doc, editor, server, conn, db, path, dirty,
//     getText(), setText(t), getSelectionText(), insertText(t),
//     execute(), cancel(), parse(), estimatedPlan(), toggleActualPlan(), toggleClientStats(), isExecuting(),
//     setResultsMode('grid'|'text'|'file'), toggleResultsPane(), changeConnection(), disconnect(), setDatabase(db),
//     toggleSqlcmdMode(), queryOptions(), save() → Promise<bool>, saveAs() → Promise<bool>, setPath(p) }
//   (editor = instância de createEditor, editor.js). A casca encaminha menus/atalhos ao QueryDocument ativo.
// studio.openDocument({id, title, icon, render(container, doc), onClose, onActivate}) → Document
//   Document = { id, el, title, setTitle(t), setDirty(b), close(), focus() }   (id repetido reativa a aba)
//   onClose() → false|Promise<false> impede o fechamento
// studio.activeDocument ; studio.activeQuery() → QueryDocument|null
// studio.explorer                                   instância de ObjectExplorer (explorer.js)
// studio.invoke(modulePath, fnName, ...args) → Promise   chamada entre módulos por import dinâmico
// studio.on(evento, cb) → unsubscribe ; studio.emit(evento, payload)
//   'objects-changed' {server, db?, folder?} | 'server-connected' server | 'server-disconnected' server
//   'settings-changed' settings | 'document-activated' doc | 'selection-changed' selection (explorer.getSelection())
// studio.status(text, kind='info'|'busy'|'ok'|'error')
// studio.saveSettings() → Promise
// studio.openFileDialog({title, filters:[['Arquivos SQL','.sql']], startPath}) → Promise<{path, text}|null>
// studio.saveFileDialog({title, defaultName, filters, startPath}) → Promise<path|null>
// studio.readFile(path) → Promise<string> ; studio.writeFile(path, text) → Promise
// studio.pickFolderDialog({title, startPath}) → Promise<path|null>
// studio.pickFileDialog({title, filters, startPath, save=false}) → Promise<path|null>   só escolhe o caminho (não lê:
//   use para .bak/.mdf/.csv); save=true permite nome novo
export const studio = {
  settings: {},
  servers: [],
  explorer: null,
  activeDocument: null,
};
