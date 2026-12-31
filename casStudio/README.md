# cas Management Studio (casStudio)

Ferramenta gráfica de administração e consultas do casSQL, equivalente ao SQL Server Management Studio.
Mesma stack do casSQL: um binário Rust (`casstudio`) que fala MS-TDS 7.4/8.0 com o servidor e serve a
interface (HTML/CSS/JS sem dependências, embutida no binário) em `127.0.0.1`. A janela é aberta no
modo aplicativo do navegador Chromium do sistema (Edge no Windows; Chrome/Edge/Chromium/Brave no macOS
e no Linux) e, na falta dele, no navegador padrão. Funciona em Windows, macOS e Linux.

```
casstudio [ARQUIVOS.sql...] [-S host[,porta]] [-U login] [-d banco] [--port N] [--no-window]
```

Instalação: vem no instalador completo do casSQL e, desde a `0.2.5`, num instalador só dele (veja
[`install/packaging/README.md`](../install/packaging/README.md)).

Desde a `0.2.6`, o painel Always On mostra o líder, a conexão e o atraso de cada nó do cluster Raft. Conecte pelo gateway e abra o painel no Pesquisador de Objetos. O login precisa de `VIEW SERVER STATE`. Se um nó voltar vazio com o mesmo ID, o painel orienta a reposição com identidade nova, TLS mútuo e `replacement_learner`. A descrição da opção “Verificar existência do objeto” também aparece em inglês quando esse idioma está selecionado. Desde a `0.2.7`, o painel também cria e exclui o grupo de disponibilidade, adere o nó conectado e faz failover para ele. Essas ações pedem confirmação e exigem `CONTROL SERVER`.

Desenvolvimento: `CASSTUDIO_UI_DIR=casStudio/ui cargo run -p casstudio` serve a UI direto do disco.

**Idioma:** português ou inglês, nesta ordem: variável `CASSTUDIO_LANG`, `language.txt` na pasta de configuração e
`language.txt` ao lado do executável, gravado pelo instalador do Windows. O fonte é em português. Na compilação, o
`build.rs` troca os literais dos `.js` pelos de `en.tsv` (formato no início de `i18n_build.rs`), e os textos do backend
ficam em `src/i18n.rs`. Texto sem tradução aparece em português. `CASSTUDIO_UI_DIR` serve sempre o fonte.

---

## Layout e donos

| Caminho | Conteúdo |
|---|---|
| `src/*.rs` (exceto `plan.rs`) `build.rs` | backend: CLI, janela, HTTP, cliente TDS, rotas, config/segredos, UI embutida |
| `src/plan.rs` `ui/js/planview.js` `templates.js` `solution.js` `css/tools.css` | plano de execução, Navegador de Modelos, Gerenciador de Soluções |
| `ui/index.html` `css/studio.css` `js/app.js` `options.js` `registered.js` | casca: menus, barras, abas, painéis, conexão, opções, Servidores Registrados |
| `js/editor.js` `css/editor.css` | editor T-SQL (realce, IntelliSense, localizar/substituir) |
| `js/query.js` `grid.js` `css/query.css` | janela de consulta, resultados (grade/texto/arquivo), mensagens, estatísticas |
| `js/explorer*.js` `details*.js` `css/explorer.css` | Pesquisador de Objetos, Detalhes, Propriedades (`explorer.js` é a entrada; `explorer-meta/-load/-menu/-actions/-dialogs/-sql/-props/-propdlg.js` são internos) |
| `js/scripting.js` `designer.js` `editdata.js` `diagram.js` `css/designer.css` | scripts, assistente Gerar Scripts, designers, edição de dados, diagramas |
| `js/admin/database.js` `css/admin-db.css` | bancos: novo, propriedades, backup, restauração, anexar, reduzir, importar/exportar |
| `js/admin/security*.js` `agent*.js` `css/admin-sec.css` | segurança e SQL Server Agent (`security.js` e `agent.js` são as entradas e reexportam os internos) |
| `js/admin/server.js` `css/admin.css` | propriedades do servidor, Monitor de Atividades, logs, relatórios, Profiler |
| `ui/js/ui.js` `ui/js/studio.js` `ui/js/api.js` `ui/js/sql.js` | bibliotecas compartilhadas (congeladas; só acréscimos) |

---

## API HTTP (backend → UI)

Todas as rotas são `POST` JSON em `/api/...`, com o cabeçalho `X-Studio-Token: <token>` (o token vem
na URL inicial `/?t=<token>`). Resposta sempre `{"ok":true,...}` ou `{"ok":false,"error":"texto"}`.
O backend só aceita conexões de loopback, confere o cabeçalho `Host` (127.0.0.1/localhost na porta
dele) e rejeita `Origin` diferente. Corpo máximo: 64 MiB.

`GET /` exige `?t=<token>` válido. Arquivos estáticos (`/js/*`, `/css/*`, `/favicon.svg`) não exigem.
`POST /api/bye?t=<token>` (sendBeacon ao fechar a janela): se nenhuma requisição chegar em 15 s, o
processo encerra. Se a janela foi aberta em modo aplicativo com perfil próprio, o processo também
encerra quando o processo do navegador termina.

### Tipos

```
Column   = {name, type, size, precision, scale, nullable}     // type: "int", "nvarchar(100)", "decimal(18,2)", "datetime2(7)"...
Result   = {columns:[Column], rows:[[string|null]], truncated:bool, batch:int}
Message  = {kind:"info"|"error"|"rows", text, number, severity, state, line, abs_line, proc, server, batch}
           // kind "rows": text = "(N linhas afetadas)", number = N. Ordem = ordem de chegada (intercalada).
           // abs_line = linha no editor (1-based) = line_offset + linha de início do lote + line - 1.
Stats    = {elapsed_ms, wait_ms, client_ms, batches, roundtrips, packets_sent, packets_received,
            bytes_sent, bytes_received, result_sets, rows_returned, rows_affected, transactions}
Response = {results:[Result], messages:[Message], database, in_transaction, elapsed_ms, stats, cancelled, has_errors}
```

Formatação dos valores (igual ao SSMS): NULL → `null`; bit `0/1`; decimal exato; money com 4 casas;
float/real na representação mais curta; `datetime` `2026-12-01 18:21:41.123`; `smalldatetime`
`2026-12-01 18:21:00`; `date` `2026-12-01`; `time(n)`/`datetime2(n)` com n casas; `datetimeoffset`
`2026-12-01 18:21:41.1234567 -03:00`; `uniqueidentifier` maiúsculo `09C5B650-06CE-0C47-B752-97D426537F3F`;
binários `0x0AFF` (maiúsculo); `xml` e `sql_variant` decodificados. Lotes separados por `GO [n]`
(linha própria) são enviados um a um, como no SSMS.

### Rotas

| Rota | Requisição | Resposta |
|---|---|---|
| `/api/connect` | `{host, port=1433, auth_method:"sql"\|"windows"\|"entra_interactive"\|"entra_password"\|"entra_integrated"\|"entra_service_principal"\|"entra_managed_identity"\|"entra_default", user?, password?, database="master", encrypt:"off"\|"strict", trust_cert, ca_cert, app_name, timeout_s=15}` **ou** `{like: conn, database?, app_name?}` (a senha nunca volta à UI; os métodos `entra_*` exigem as variáveis `CASSQL_ENTRA_*` e o auxiliar `cassql-entra`; experimental, veja o README principal) | `{conn, spid, database, server, version, product_version, edition, engine_edition, login, host, port, packet_size, encrypt}` |
| `/api/disconnect` | `{conn}` | `{}` |
| `/api/exec` | `{conn, sql, db?, max_rows=100000, timeout_s=0, line_offset=0}` síncrono; com `db`, o backend faz `USE` antes se o banco atual for outro | `Response` |
| `/api/query` | igual a `/api/exec` (editor de consultas; assíncrono) | `{job}` |
| `/api/poll` | `{job, cursor, wait_ms=400}` (cursor opaco; na 1ª chamada `null`) | `{results:[{index, columns?, rows, truncated, batch}], messages, cursor, done, elapsed_ms, database, in_transaction, stats?, cancelled?}` — só o que chegou desde o cursor; `columns` só na 1ª vez de cada result set; `stats` quando `done` |
| `/api/cancel` | `{conn}` envia ATTENTION do lote em andamento | `{}` |
| `/api/parse` | `{sql, line_offset=0}` analisa com o parser do casSQL, lote a lote | `{valid, errors:[{batch, line, abs_line, number, message}]}` |
| `/api/plan` | `{conn, sql, db?, actual_rows?:[n]}` | `{plans:[{statement, batch, text, xml, root: PlanNode}]}` |
| `/api/fs/list` | `{path}` (vazio = pasta pessoal) | `{path, parent, sep, home, roots:[path], entries:[{name, path, dir, size, modified}]}` |
| `/api/fs/read` | `{path}` (UTF-8/UTF-16 com BOM; máx. 64 MiB) | `{path, text}` |
| `/api/fs/write` | `{path, text}` (UTF-8, gravação atômica) | `{path}` |
| `/api/fs/mkdir` | `{path}` (cria pais) | `{path}` |
| `/api/fs/rename` | `{from, to}` (falha se `to` existir) | `{path}` |
| `/api/fs/delete` | `{path}` (só arquivos ou pastas vazias) | `{}` |
| `/api/settings/get` | `{}` | `{settings, path}` (`settings` = `{}` na 1ª vez) |
| `/api/settings/put` | `{settings}` | `{}` |
| `/api/secret/get` | `{key}` | `{value}` (`null` se não houver) |
| `/api/secret/put` | `{key, value}` (`null` apaga) — cifrado com AES-256-GCM (`cassql-crypto`), chave local com permissão restrita | `{}` |
| `/api/startup` | `{}` | `{files:[{name, path, text}], connect:{host, port, user, database}\|null, version, os, arch, hostname, home, config_dir}` |
| `/api/ping` `/api/quit` | `{}` | `{}` |

```
PlanNode = {id, op, logical_op, object, est_rows, actual_rows?, est_cost, est_io, est_cpu, cost_pct,
            output:[string], predicate?, seek_predicate?, ordered, warnings:[string], children:[PlanNode]}
            // op físico: "SELECT","INSERT","UPDATE","DELETE","Clustered Index Scan","Clustered Index Seek",
            // "Index Seek","Index Scan","Table Scan","Key Lookup","Nested Loops","Hash Match","Merge Join",
            // "Sort","Top","Compute Scalar","Stream Aggregate","Filter","Concatenation","Constant Scan",
            // "Clustered Index Insert","Clustered Index Update","Clustered Index Delete","Table Insert"...
```

---

## Contrato da UI (`ui/js/studio.js`)

Ver o cabeçalho de `ui/js/studio.js`. Resumo dos pontos de extensão chamados entre módulos — os
módulos chamam uns aos outros SEMPRE por `studio.invoke('./modulo.js', 'funcao', ...args)` (import
dinâmico; se o módulo/função não existir, mostra aviso em vez de quebrar):

| Módulo | Exporta |
|---|---|
| `explorer.js` | `class ObjectExplorer(container)` com `addServer(s)`, `removeServer(s)`, `refresh(s, {db, folder})`, `getSelection()` → `{server, db, kind, schema, name, objectType, node}`, `focus()`; emite `selection-changed` (seleção) · `nodeProperties(selection)` → `Promise<itens de ui.propertyGrid>` (janela Propriedades, F4) |
| `registered.js` | `mountRegisteredServers(container)` (Servidores Registrados) |
| `solution.js` | `mountSolutionExplorer(container)` (Gerenciador de Soluções) |
| `templates.js` | `mountTemplateBrowser(container)` (Navegador de Modelos) · `specifyTemplateParameters(queryDoc)` · `templateText(id)` → string (`procedure`, `function-scalar`, `function-inline`, `function-table`, `trigger-dml`, `trigger-ddl`, `view`, `table`, `index`, `statistics`, `synonym`, `sequence`, `type`, `table-type`, `schema`, `login`, `user`, `role`, `database`, `credential`, `linked-server`) |
| `planview.js` | `renderPlan(container, plans)` (plans = resposta de `/api/plan`) · `openPlanDocument(server, sql, db, title?)` |

### Componentes reutilizáveis (importação estática permitida: `import { createEditor } from './editor.js'`)

```
editor.js  createEditor(container, {value='', readOnly=false, lineNumbers=true, wordWrap=false, language='tsql'|'text',
                                     onChange(text), onCursor({line, col, sel}), onExecute(), onCommand(name)
                                     (name ∈ 'execute','parse','estimatedPlan','queryOptions' — menu de contexto),
                                     server?, db? (IntelliSense de objetos)})
           → { getValue(), setValue(text), getSelectionText(), getSelectionRange() → {start, end, startLine},
               setSelection(start, end) (deslocamentos de caractere), selectLine(n) (1-based, rola até ela),
               insertText(text), replaceSelection(text), focus(), setReadOnly(b), setServer(server, db),
               goToLine(n), getCursor() → {line, col}, find(), replace(), findNext(), commentSelection(),
               uncommentSelection(), indentSelection(), outdentSelection(), toUpperCase(), toLowerCase(),
               setErrorMarkers([{line, message}]), clearErrorMarkers(), applySettings(settings.editor),
               undo(), redo(), selectAll(), el, destroy() }
           Exporta também (puros, sem DOM): tokenize(sql) → [{type, text, start}], splitBatches(sql) →
           [{text, startLine, repeat}] (GO [n]), formatSql(sql) → string (Formatar seleção).
grid.js    new DataGrid(container, {columns:[{name, type?, width?}], rows:[[string|null]], rowNumbers=true,
                                    onContextMenu(e, {row, col}), onDblClick(row, col), onSelect(sel)})
           → .setData(columns, rows) .appendRows(rows) .getSelection() → {rows:[i], cols:[j]}
             .copySelection(withHeaders) .selectedRowObjects() → [{coluna: valor}] .destroy()
             (somente leitura; virtualizada, aguenta 100 mil linhas. Grades editáveis pequenas: tabela própria.)
```
| `details.js` | `openDetails(selection?)` (Detalhes do Pesquisador de Objetos, F7) |
| `scripting.js` | `scriptAs(server, db, obj, action, target)` — `obj={schema,name,type}`, `action` ∈ CREATE, ALTER, DROP, DROP_CREATE, SELECT, INSERT, UPDATE, DELETE, EXECUTE; `target` ∈ window, file, clipboard · `getScript(server, db, obj, action)` → string · `generateScriptsWizard(server, db)` · `SCRIPT_OPTIONS` · `renderOptionsPage(container)` (página de Ferramentas > Opções) |
| `designer.js` | `tableDesigner(server, db, obj\|null)` · `viewDesigner(server, db, obj\|null)` · `queryDesigner(server, db, sql)` → `Promise<string\|null>` (Design Query in Editor, Ctrl+Shift+Q) |
| `editdata.js` | `editTopRows(server, db, obj, top)` · `selectTopRows(server, db, obj, top)` |
| `diagram.js` | `openDiagram(server, db, name\|null)` |
| `admin/database.js` | `newDatabase(s)` `databaseProperties(s, db, page?)` `deleteDatabase(s, db)` `backupDatabase(s, db)` `restoreDatabase(s, db?)` `attachDatabase(s)` `detachDatabase(s, db)` `shrinkDatabase(s, db)` `shrinkFiles(s, db)` `takeOffline(s, db)` `bringOnline(s, db)` `checkDatabase(s, db)` `importFlatFile(s, db)` `exportData(s, db)` `backupDeviceProperties(s, name\|null)` |
| `admin/security.js` | `loginProperties(s, name\|null)` `deleteLogin(s, name)` `serverRoleProperties(s, role)` `credentialProperties(s, name\|null)` `userProperties(s, db, name\|null)` `databaseRoleProperties(s, db, name\|null)` `schemaProperties(s, db, name\|null)` `objectPermissions(s, db, obj)` |
| `admin/agent.js` | `jobProperties(s, job\|null)` `startJob(s, job, step?)` `stopJob(s, job)` `enableJob(s, job, on)` `deleteJob(s, job)` `jobHistory(s, job\|null)` `jobActivityMonitor(s)` `operatorProperties(s, name\|null)` `alertProperties(s, name\|null)` `agentProperties(s)` |
| `admin/server.js` | `serverProperties(s, page?)` `activityMonitor(s)` `errorLogViewer(s, archive?)` `reportMenuItems(s, db?)` → itens de menu · `standardReport(s, name, db?)` `killProcess(s, spid)` `xeventProfiler(s)` (Profiler ao vivo) |

Depois de alterar objetos, o módulo emite `studio.emit('objects-changed', {server, db, folder})`;
o Pesquisador de Objetos atualiza a pasta afetada. `folder` ∈ `databases tables views synonyms
procedures functions types sequences db-triggers users roles schemas logins server-roles credentials
linked-servers backup-devices jobs operators alerts` (sem `folder` = atualiza o banco/servidor inteiro).

### Tema (variáveis CSS; nada de cores fixas fora de `studio.css`)

`--bg --bg-panel --bg-alt --bg-hover --bg-sel --bg-sel-inactive --fg --fg-dim --fg-sel --border
--accent --accent-fg --error --warn --ok --null-bg --grid-line --font-ui --font-mono --font-size
--editor-font-size`. Temas: Azul (claro, padrão) e Escuro.

### Configurações (`studio.settings`)

`DEFAULT_SETTINGS` fica em `app.js`; ao carregar, a casca mescla os padrões com o que foi salvo.
Cada chave tem dono; o diálogo Ferramentas > Opções (`options.js`) edita `general`, `editor`, `query`
e chama `studio.invoke('./scripting.js', 'renderOptionsPage', container)` para a página de scripts.

```
general   {theme:'blue'|'dark', startup:'explorer-query'|'explorer'|'empty', recentFiles:[path], mruServers:[{host,
           port, user, database, encrypt, trust_cert}], showStatusBar:true, statusBarColor:null, autoRecoverMinutes:5}
editor    {fontFamily, fontSize:13, tabSize:4, insertSpaces:true, wordWrap:false, lineNumbers:true,
           intellisense:true, autoCloseBrackets:true, highlightCurrentLine:true, uppercaseKeywords:false}
query     {resultsMode:'grid'|'text'|'file', maxCharsGrid:65535, maxCharsText:256, includeHeaders:true,
           copyWithHeaders:false, separateTab:false, discardResults:false, showMessagesTab:true, maxRows:100000,
           execTimeout:0, rowcount:0, textsize:2147483647, nocount:false, noexec:false, parseonly:false,
           ansiDefaults:false, xactAbort:false, isolation:'READ COMMITTED', deadlockPriority:'NORMAL',
           lockTimeout:-1, quotedIdentifier:true, ansiNulls:true, ansiPadding:true, ansiWarnings:true,
           arithAbort:true, concatNullYieldsNull:true, implicitTransactions:false, sqlcmdMode:false,
           textDelimiter:'column'|'tab'|'comma'|'space'|'custom', customDelimiter:'|', playSoundOnDone:false,
           includeQueryInResults:false, gridFontSize:12}
explorer  (explorer.js) · scripting (scripting.js) · admin (admin/*.js) · tools (templates/solution)
```

### Folhas de estilo (cada uma do seu dono; `index.html` carrega todas, nesta ordem)

`css/studio.css` (tema, variáveis, casca, componentes de `ui.js`) · `css/editor.css` · `css/query.css`
(janela de consulta e grade) · `css/explorer.css` · `css/designer.css` (designers, edição de dados,
diagramas, scripts) · `css/admin.css` · `css/admin-db.css` · `css/admin-sec.css` · `css/tools.css`
(plano, modelos, soluções). Classes prefixadas pelo módulo (`.qry-`, `.ed-`, `.oe-`, `.dsg-`, `.adm-`,
`.plan-`, `.tpl-`, `.sln-`) para não colidir.

---

## Testes

- Backend: `cargo test -p casstudio`.
- UI: `node casStudio/ui/tests/run.mjs` (asserts das partes puras: tokenizador, divisão de lotes, scripts).
