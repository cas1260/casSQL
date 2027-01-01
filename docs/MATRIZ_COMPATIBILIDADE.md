# Matriz de Compatibilidade — casSQL vs. Microsoft SQL Server

Este documento reúne a compatibilidade técnica do casSQL com o Microsoft SQL Server 2008 a 2025. Os resultados são identificados pela versão em que foram medidos. O [cluster Raft experimental](#57-cluster-raft-experimental-027) tem limites próprios.

> **Declaração de Transparência Técnica:** O casSQL **NÃO** declara 100% de compatibilidade com o Microsoft SQL Server enquanto existirem recursos classificados como `PARCIAL`, `NÃO SUPORTADO`, `NÃO VALIDADO` ou `BLOQUEADO`. Nenhuma linha desta matriz utiliza suposições ou resultados simulados: todas as classificações refletem evidências objetivas medidas em **2026-11-30** (`v0.1.0`) — suíte automatizada de **336 testes (336 passed, 0 failed, 1 ignored, 0 warnings de compilação, 0 warnings de Clippy)**; na `0.2.0` (SQL Server 2025), **703 passed, 0 failed, 13 ignored** e 313 testes JavaScript, com Clippy `--workspace --all-targets -D warnings` sem erros no Windows, Linux e macOS (2026-12-21; referência histórica de 2026-12-12: 590/0/7) -, testes ao vivo com **5 drivers externos reais** e a **auditoria completa de 462 comandos T-SQL** (**247 PASS, 76 PARTIAL, 0 FAIL, 131 UNSUPPORTED, 8 DEPRECATED, 0 BLOCKED**).

---

## 1. Critérios de Classificação

### Evidências da versão 0.2.3

| Recurso | Validação | Escopo |
| :--- | :--- | :--- |
| TDS: reset, cancelamento, Transaction Manager | Testes locais de lote, RPC e Transaction Manager | Windows; casos de log suspenso nos dois bits de reset |
| Endereço e porta da conexão | Conexões TDS IPv4 e IPv6; DMV, `sys.sysprocesses` e `CONNECTIONPROPERTY` | Windows; aplicação do log Raft devolve `NULL` |
| Travas e deadlocks | Provas locais, inclusive 600 sessões; seis conflitos reproduzidos no SQL Server Developer 17.0.5075.4 | `REPEATABLE READ`, `UPDLOCK`, `XLOCK`, `HOLDLOCK`, `SERIALIZABLE` e `TABLOCKX` |
| `ROLLBACK` e recuperação de DDL | Testes após quedas e arquivos presos no Windows; DDL e recuperação também no WSL | Sem corte físico de energia |
| casStudio | 313 testes JavaScript aprovados | Suíte local; não equivale à homologação de SSMS |
| Drivers | SqlClient 8.0.0, ODBC 17/18, JDBC 13.6.3 e SMO 181.48.0 | Binário do pacote Windows, com reset, comandos preparados, cancelamento e scripting conforme a sonda |
| Compatibilidade em disco | Abertura e restauração de dados 0.2.0, 0.2.1 e 0.2.2; reabertura de pasta 0.2.3 pela 0.2.2 | Instâncias locais descartáveis; `DBCC CHECKDB` OK |
| macOS | Suíte e executáveis testados num M1 Pro (macOS 27.3.1); instaladores gráficos e Mac Intel, não | `.dmg` e `.pkg` universais, sem assinatura da Apple |

| Classificação | Definição Rigorosa |
| :--- | :--- |
| **`COMPATÍVEL`** | Funcionalidade implementada de forma real no código-fonte e comprovada por testes automatizados, drivers reais e/ou auditoria T-SQL ao vivo no escopo descrito. |
| **`PARCIAL`** | Subconjunto funcional implementado e testado, com lacunas conhecidas em relação à totalidade do recurso no Microsoft SQL Server. |
| **`NÃO SUPORTADO`** | Recurso não implementado no escopo descrito. |
| **`NÃO VALIDADO`** | Interface/protocolo implementado conforme especificação pública, porém ainda não executado em runtime contra o alvo/cliente específico. |
| **`BLOQUEADO`** | Validação impedida por ausência de insumo ou ambiente externo autorizado (ex.: arquivo `.bak` oficial produzido por instância licenciada do Microsoft SQL Server). |

---

## 2. Matriz por Plataforma de Compilação e Execução

Validada em **2026-11-30** (Windows x64 MSVC `rustc 1.97.1` / `cargo 1.97.1`) e em **2026-11-24** (macOS Apple Silicon `rustc 1.92.0`):

| Plataforma / Target Rust | Checagem / Compilação | Serviço Nativo | Status | Evidência / Motivo |
| :--- | :--- | :--- | :--- | :--- |
| **Windows x64 MSVC (`x86_64-pc-windows-msvc`)** | `RUSTFLAGS="-D warnings" cargo build --release --workspace --locked` + `cargo test --workspace --locked` | Windows Service nativo (`sc.exe`; WinSW / NSSM opcionais, `cassql-cli service-config --os windows`) | **`COMPATÍVEL`** | **B1 resolvido (2026-11-30):** build release nativo OK (0 warnings): `cassql.exe` (14.755.328 B) e `cassql-cli.exe` (6.565.888 B); **336/336 testes aprovados**; 0 warnings Clippy; 10/10 smoke tests e 462 comandos T-SQL auditados ao vivo. `cassql.exe` implementa o SCM (`StartServiceCtrlDispatcher`): `sc.exe start`/`stop` validados ao vivo em 2026-12-03. |
| **macOS Apple Silicon (`aarch64-apple-darwin`)** | `cargo build --release --workspace` + `cargo test --workspace` | `launchd` (`LaunchAgent` / `LaunchDaemon`) | **`COMPATÍVEL`** | Build release validado nativamente com 0 warnings; `launchd` plist/helper testado em `cassql-platform`; drivers DBeaver `mssql-jdbc`, SMO/SqlClient, unixODBC e FreeTDS validados em macOS ARM64. |
| **macOS Intel (`x86_64-apple-darwin`)** | `cargo check --workspace --target x86_64-apple-darwin` + workflow CI/Release | `launchd` (`LaunchAgent` / `LaunchDaemon`) | **`PARCIAL`** | `cargo check` aprovado com 0 warnings e empacotamento automatizado em `.github/workflows/release.yml`; execução local em hardware Intel x86_64 não realizada. |
| **Linux x64 (`x86_64-unknown-linux-gnu`) / Docker** | `Dockerfile` multi-stage + `docker-compose.yml` + CI `ubuntu-latest` | `systemd` (`cassql-cli service-config --os linux`) | **`PARCIAL`** | Gerador `SystemdServiceSpec` implementado e testado em `cassql-platform`/`cassql-cli`, imagem multi-stage non-root `cassql` e CI Ubuntu em `.github/workflows/ci.yml`; validação em runtime Linux depende de execução no CI/Docker. |
| **Windows x64 GNU (`x86_64-pc-windows-gnu`)** | `cargo check --workspace --target x86_64-pc-windows-gnu` | Windows Service (WinSW/NSSM) | **`PARCIAL`** | Cross-check aprovado com 0 warnings; alvo oficial Windows é MSVC. |

---

## 3. Matriz por Versão do Microsoft SQL Server (2008 – 2025)

Na `0.2.0` (seção `[0.2.0]` do [`CHANGELOG.md`](../CHANGELOG.md)), o catálogo do casSQL adota `compatibility_level = 170` (SQL Server 2025) para bancos novos, identifica-se no protocolo como `17.0.1000.7` (SQL Server 2025 RTM; TDS 7.4 e 8.0), usa a versão interna de banco `998` e reconhece níveis de compatibilidade `100..170`. Bancos existentes mantêm o nível; ao abrir uma pasta de dados de versão anterior, só `tempdb`, `model` e `msdb` sobem para `170` (uma vez, em memória, gravado na primeira gravação normal do catálogo junto com o campo `catalog_version`), e banco gravado sem o campo assume `160`. Voltar à `v0.1.1` com a mesma pasta funciona; se a `v0.1.1` gravar o catálogo, o campo `catalog_version` some e, ao reabrir na versão nova, os níveis escolhidos em `tempdb`, `model` e `msdb` voltam para `170` (detalhes no README, "Limitações conhecidas"). A `v0.1.1` publicada ainda adota `160` e se identifica como `16.0.1000.6` (SQL Server 2022).

| Versão Microsoft SQL Server | Compat Level | Protocolo TDS | Escopo Nativo casSQL | Classificação Geral |
| :--- | :---: | :---: | :--- | :--- |
| **SQL Server 2008 / 2008 R2** | `100` | TDS 7.3A/B | DQL/DML/DDL, transações, `ON UPDATE`/`ON DELETE`, tipos base, procs/views/triggers, MTF 1.0 | **`PARCIAL`** |
| **SQL Server 2012** | `110` | TDS 7.4 | `OFFSET`/`FETCH`, `SEQUENCE`, `THROW`, `TRY_CAST`/`TRY_CONVERT`/`PARSE`/`TRY_PARSE` com cultura, `IIF`/`CHOOSE`/`FORMAT`/`EOMONTH`/`CONCAT`, `CREATE/DROP SERVER ROLE` | **`PARCIAL`** |
| **SQL Server 2014** | `120` | TDS 7.4 | Backup criptografado (nativo casSQL), núcleo T-SQL; **sem** In-Memory OLTP (`MEMORY_OPTIMIZED`) | **`PARCIAL`** |
| **SQL Server 2016** | `130` | TDS 7.4 | `FOR JSON`, `ISJSON`/`JSON_VALUE`/`JSON_QUERY`/`JSON_MODIFY`/`OPENJSON`, `STRING_SPLIT`, `DROP IF EXISTS`, Query Store (desde a `0.2.5`) | **`PARCIAL`** |
| **SQL Server 2017** | `140` | TDS 7.4 | `CONCAT_WS`, `TRIM`, `TRANSLATE`, suporte multiplataforma (Windows/macOS/Linux); **sem** Graph Tables | **`PARCIAL`** |
| **SQL Server 2019** | `150` | TDS 7.4 | UTF-8 nativo, núcleo relacional/procedural; **sem** PolyBase / Big Data Clusters / Enclaves | **`PARCIAL`** |
| **SQL Server 2022** | `160` | TDS 7.4 / 8.0 | Alvo da `v0.1.1` (`compat 160`, identidade `16.0.1000.6`, **TDS 8.0 Strict TLS** ALPN `tds/8.0`, **`IS [NOT] DISTINCT FROM`**); bancos gravados sem o campo de nível assumem `160`; **sem** Ledger / S3 / Azure Synapse Link | **`PARCIAL`** |
| **SQL Server 2025** | `170` (padrão, desde a `0.2.0`) | TDS 7.4 / 8.0 | Alvo atual: identidade `17.0.1000.7`, versão interna `998`; `json`, `vector(n)` float32 e `VECTOR_DISTANCE`, com `JSONTYPE 0xF4`/`VECTORTYPE 0xF5` nativos no fio para clientes que negociam `FeatureExt`; funções `REGEXP_*`, operador `\|\|`, `CURRENT_DATE`, `PRODUCT`, `JSON_OBJECTAGG`/`JSON_ARRAYAGG`, `BASE64_*`, `UNISTR`, `EDIT_DISTANCE*`, `JARO_WINKLER_*`, `SUBSTRING` com 2 argumentos, `DATEADD` com `bigint`, `VECTOR_NORM`/`VECTOR_NORMALIZE`/`VECTORPROPERTY`; colunas `vector_*` em `sys.columns` e `is_optimized_locking_on` em `sys.databases` (detalhes na seção 5.2). **Sem** `vector` `float16`, índice JSON, `JSON_CONTAINS`, `VECTOR_SEARCH`, `CREATE VECTOR INDEX`, recursos que dependem de serviço externo, Change Event Streaming, backup ZSTD e as otimizações internas do motor (bloqueio otimizado, ADR no `tempdb`) | **`PARCIAL`** |

---

## 4. Resumo da Auditoria T-SQL — Seção 14 (462 Comandos Executados)

> Este placar é da `v0.1.0` (2026-11-30) e não foi repetido na `v0.1.1` nem na `0.2.0`; o roteiro que o executou não existe mais no repositório.

Em **2026-11-30**, o inventário normalizado de **462 comandos T-SQL** do Microsoft SQL Server foi executado comando a comando contra o binário release `target\release\cassql.exe` em instância descartável (`127.0.0.1:14500`, via `sqlcmd` / ODBC 17 com verificação de efeito real anti-falso-PASS):

### 4.1. Placar Global (462 / 462 — 100% de Cobertura)

| Status | Quantidade | Percentual | Significado |
| :--- | :---: | :---: | :--- |
| **`PASS`** | **247** | **53,46%** | Executado com efeito real verificado idêntico ao esperado |
| **`PARTIAL`** | **76** | **16,45%** | Aceito/implementado parcialmente na auditoria (inclui 27 opções `SET` de metadados/no-op, 19 `DBCC` delegados/stub, `CREATE/UPDATE/DROP STATISTICS` stub, `ALTER INDEX DISABLE` implementado depois da auditoria, `TABLESAMPLE` ignorado) |
| **`FAIL`** | **0** | **0,00%** | Todos os 13 defeitos genuínos da Fase 1 foram corrigidos e revalidados |
| **`UNSUPPORTED`** | **131** | **28,35%** | Recursos Enterprise fora de escopo na `v0.1.0` (Service Broker, HADR/AG, PolyBase, CLR, Extended Events, Resource Governor, Full-Text, Partitioning, RLS, Temporal, `BULK INSERT`, etc.) |
| **`DEPRECATED`** | **8** | **1,73%** | Comandos legados/descontinuados no SQL Server (`WRITETEXT`, `UPDATETEXT`, `READTEXT`, `CREATE RULE`/`DEFAULT`, `SET OFFSETS`, `SETUSER`, `FOR BROWSE`) |
| **`BLOCKED`** | **0** | **0,00%** | Nenhum comando bloqueado na execução local |
| **TOTAL** | **462** | **100,00%** | Cobertura integral do inventário |

### 4.2. Detalhamento por Categoria

| Categoria | Total | PASS | PARTIAL | FAIL | UNSUPPORTED | DEPRECATED | BLOCKED |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `DQL` | 51 | **51** | 0 | 0 | 0 | 0 | 0 |
| `CONTROL_FLOW_CURSORS` | 37 | **37** | 0 | 0 | 0 | 0 | 0 |
| `BACKUP_RESTORE` | 9 | **8** | 0 | 0 | 1 | 0 | 0 |
| `DML` | 15 | **11** | 0 | 0 | 1 | 3 | 0 |
| `TCL` | 13 | **11** | 2 | 0 | 0 | 0 | 0 |
| `ADVANCED` | 27 | **16** | 1 | 0 | 9 | 1 | 0 |
| `DDL` | 122 | **67** | 9 | 0 | 44 | 2 | 0 |
| `SECURITY_DCL` | 63 | **29** | 12 | 0 | 22 | 0 | 0 |
| `SET_OPTIONS` | 36 | **7** | 27 | 0 | 0 | 2 | 0 |
| `DBCC` | 25 | **6** | 19 | 0 | 0 | 0 | 0 |
| `HIGH_RISK_ADMIN` | 21 | **4** | 6 | 0 | 11 | 0 | 0 |
| `ENTERPRISE_BROKER_HADR` | 43 | **0** | 0 | 0 | 43 | 0 | 0 |

---

## 5. Matriz Detalhada por Subsistema e Recurso

### 5.1. Linguagem T-SQL (DQL, DML, DDL, Procedural e Transações)

| Recurso | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| `SELECT`, projeções, aliases, `WHERE`, `DISTINCT`, `TOP`, `ORDER BY`, `OFFSET ... FETCH`, **`IS [NOT] DISTINCT FROM`** | **`COMPATÍVEL`** | **51/51 PASS** em `DQL` na auditoria de 462 comandos + testes unitários e E2E (`IS [NOT] DISTINCT FROM` com semântica estrita 2VL). |
| `INNER`/`LEFT`/`RIGHT`/`FULL`/`CROSS JOIN`, `APPLY`, subqueries, `UNION`/`INTERSECT`/`EXCEPT` | **`COMPATÍVEL`** | Validado em `cassql-exec`, `integration_e2e` e auditoria `DQL`. |
| `PIVOT` e `UNPIVOT` (sobre tabelas físicas, qualificadas por schema, `#temp`, views e subqueries) | **`COMPATÍVEL`** | Corrigido e revalidado ao vivo na Seção 12/14 (tabelas físicas e subqueries). |
| `GROUP BY`, `HAVING`, agregações (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`), `ROLLUP`/`CUBE`/`GROUPING SETS` | **`PARCIAL`** | Agregações e `GROUP BY`/`HAVING` comprovados; `ROLLUP`/`CUBE`/`GROUPING SETS` com suporte parcial no executor. |
| Window Functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `SUM`/`COUNT`/`AVG OVER`) e CTEs recursivas | **`COMPATÍVEL`** | Validado em `cassql-exec`, `integration_e2e` e auditoria `ADVANCED`. |
| `INSERT` (single/multi-row, `INSERT ... SELECT`, `INSERT EXEC`, `OUTPUT`), `UPDATE` (com `OUTPUT`), `DELETE`, `MERGE`, `TRUNCATE TABLE`, `SELECT INTO` | **`COMPATÍVEL`** | **11/15 PASS** em `DML` (restantes: `BULK INSERT` não suportado e 3 legados `WRITETEXT`/`UPDATETEXT`/`READTEXT`). |
| DDL (`CREATE`/`ALTER`/`DROP` para `DATABASE`, `SCHEMA`, `ALTER SCHEMA ... TRANSFER`, `TABLE`, `INDEX`, `VIEW`, `PROCEDURE`, `FUNCTION`, `TRIGGER`, `SEQUENCE`, `SYNONYM`, `SERVER ROLE`) | **`COMPATÍVEL`** | Multi-database com persistência, `ALTER SCHEMA ... TRANSFER` validado, `sp_rename` atômico sem corrida concorrente e DDL transacional de tabelas no WAL. |
| Constraints (`PRIMARY KEY`, `FOREIGN KEY` com **`ON DELETE`** e **`ON UPDATE` `CASCADE`/`SET NULL`/`SET DEFAULT`/`NO ACTION`**, `UNIQUE`, `CHECK`, `DEFAULT`, `NOT NULL`, `IDENTITY`) | **`COMPATÍVEL`** | Todas as ações referenciais `ON DELETE` e `ON UPDATE` aplicadas em `UPDATE`/`DELETE`/`MERGE` com rollback atômico e erros SQL (`2627`, `547`, `515`). |
| Procedural T-SQL (`DECLARE`, `SET`, `SET TEXTSIZE`/`@@TEXTSIZE`, `IF`/`ELSE`, `WHILE`, `WAITFOR`, `BEGIN TRY`/`CATCH`, `THROW`, `RAISERROR`, `RETURN`, `PRINT`, `EXEC`, `OUTPUT`, `sp_executesql`, `sp_prepare`/`sp_execute`) e Cursores (`DECLARE`/`OPEN`/`FETCH`/`CLOSE`/`DEALLOCATE`) | **`COMPATÍVEL`** | **37/37 PASS** em `CONTROL_FLOW_CURSORS` na auditoria de 462 comandos (opções avançadas de cursor de servidor como `KEYSET`/`DYNAMIC` permanecem simplificadas). |
| Transações (`BEGIN TRAN`, `COMMIT`, `ROLLBACK`, `SAVE TRAN`, `ROLLBACK TRAN <sp>`, `@@TRANCOUNT`, `XACT_STATE()`, `SET XACT_ABORT`, `SET TRANSACTION ISOLATION LEVEL`, **`CHECKPOINT`**) | **`COMPATÍVEL`** | Validado em `cassql-txn`, `cassql-exec`, `integration_e2e` e auditoria `TCL` (11/13 PASS; `BEGIN DISTRIBUTED TRANSACTION` / `SET REMOTE_PROC_TRANSACTIONS` parciais). |
| `FOR JSON PATH` / `FOR XML` | **`PARCIAL`** | `FOR JSON PATH` e `FOR XML` básicos validados; `FOR XML EXPLICIT` e schemas XSD não suportados. |

### 5.2. Tipos de Dados e Funções Nativas

| Recurso | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| Inteiros e booleanos (`BIT`, `TINYINT`, `SMALLINT`, `INT`, `BIGINT`) com overflow (`8115`) e divisão por zero (`8134`) | **`COMPATÍVEL`** | Validado em `cassql-types` (14 testes). |
| Exatos (`DECIMAL(p,s)`/`NUMERIC(p,s)` até precisão 38, `MONEY`, `SMALLMONEY`) e flutuantes (`REAL`, `FLOAT`) | **`COMPATÍVEL`** | Aritmética exata `i128` validada em `cassql-types`. |
| Texto e binário (`CHAR`, `VARCHAR`, `NCHAR`, `NVARCHAR`, `MAX`/PLP, `BINARY`, `VARBINARY`, `UNIQUEIDENTIFIER`) | **`COMPATÍVEL`** | Validado em `cassql-types`, `cassql-tds` e `cassql-storage` (incluindo LOB > 7.000 bytes). |
| Data e hora (`DATE`, `TIME`, `DATETIME`, `DATETIME2`, `SMALLDATETIME`, `DATETIMEOFFSET`) e `CAST(datetime AS float/real)` bidirecional | **`COMPATÍVEL`** | Aritmética de datas e conversão `CAST(datetime AS float/real)` (epoch `1900-01-01`, erro `242` fora de faixa) validadas; `datetime2(7)`, `time(7)` e `datetimeoffset(7)` guardam ticks de 100 ns (`i64`), com a 7ª casa preservada em armazenamento, índices, backup e TDS (validado ao vivo com `sqlcmd` em 2026-12-03, incluindo dados gravados pela `v0.1.0`). |
| Conversões (`CAST`, `CONVERT` com estilos SQL Server, `TRY_CAST`, `TRY_CONVERT`, **`PARSE` / `TRY_PARSE` com cultura `USING '<cultura>'`**) | **`COMPATÍVEL`** | Validado com culturas `pt-BR`, `de-DE`, `en-US`, etc. (`'1.234,56'`, `'25/12/2026'`, erro `9819` e `NULL` em `TRY_PARSE`). Divergência conhecida, anterior à versão 2025: texto com ponto decimal ou notação científica convertido a inteiro é truncado em vez de dar o erro `245` (`CAST('3.5' AS INT)` = `3`, `CAST('1e3' AS INT)` = `1000`, `TRY_CAST('3.5' AS INT)` = `3`); texto sem fração converte certo. Também anteriores à versão 2025: `CAST(nvarchar AS VARBINARY)` e `HASHBYTES` de `nvarchar`/`nchar` usam 1 byte por caractere (o SQL Server usa UTF-16LE), então o hash de `nvarchar` não confere com o do SQL Server (o de `varchar` confere); `CONVERT(varchar, datetime2 ou datetimeoffset, 121/126/127)` corta a fração em 3 casas (`CAST` e estilo 0 saem com 7). Detalhes no README, "Problemas conhecidos". |
| `ROWVERSION` / `timestamp` | **`PARCIAL`** | Tipo aceito e catalogado (`timestamp`, 8 bytes), preenchido a cada `INSERT` e `UPDATE` com base no relógio do servidor, não em um contador por banco. No cluster Raft não é preenchido. `@@DBTS` e `MIN_ACTIVE_ROWVERSION()` devolvem um valor fixo. |
| Tipos `json` e `vector(n)` + `VECTOR_DISTANCE` (SQL Server 2025) | **`PARCIAL`** | Tipos nativos no motor e no fio: `FEATUREEXTACK` para `JSONSUPPORT`/`VECTORSUPPORT` (versão 1) e `JSONTYPE 0xF4`/`VECTORTYPE 0xF5` em colunas, parâmetros RPC e `RETURNVALUE`, conferidos em 2026-12-03 contra um SQL Server 2025 real com `Microsoft.Data.SqlClient` 8.0.0 (0 diferenças de metadados e de valores). Fallback em texto para clientes sem a negociação. Pendente: `vector` `float16`, `sp_describe_first_result_set` e `DATALENGTH` como `int`. |
| Expressões regulares (SQL Server 2025, desde a `0.2.0`): `REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR`, `REGEXP_INSTR`, `REGEXP_COUNT`, `REGEXP_MATCHES`, `REGEXP_SPLIT_TO_TABLE` | **`PARCIAL`** | Motor próprio compatível com a sintaxe do RE2, Unicode 15.1; flags `i m s c`; erros 19300 a 19303 e 19311; padrão acima de 8000 bytes dá 19300. O motor é uma Pike VM (sem backtracking), não um DFA como o RE2: custo proporcional a texto × padrão compilado; padrões hostis levaram de 12 s a minutos por chamada em release. Teto de 128 MiB de memória por chamada (erro 701; N sessões simultâneas somam N × 128 MiB) e de cerca de 2 bilhões de passos por busca e 3 bilhões somados na chamada (erro 8623), cancelamento pelo ATTENTION do cliente (erro 3617; cerca de 2 s com `CommandTimeout` de 2 s e 1 s com `SqlCommand.Cancel()`), `REGEXP_LIKE` sem capturas, saída de `REGEXP_REPLACE` e `REGEXP_MATCHES` acima de 16 MiB dá 8152; `REGEXP_LIKE`, `REGEXP_MATCHES` e `REGEXP_SPLIT_TO_TABLE` exigem nível 170 (erros 195 e 208 abaixo dele). Testes reproduzem os exemplos das páginas oficiais (`cassql-exec/tests/sql2025_regex.rs`). Diferenças: `\C` casa 1 caractere; aninhamento de grupos limitado a 200; o ponto em que o padrão é recusado por tamanho difere do RE2; tabelas Unicode podem divergir das do SQL Server; `REGEXP_LIKE` na lista do `SELECT` é aceito (o SQL Server recusa); o último padrão compilado fica em cache por thread (padrões diferentes alternados na mesma consulta recompilam). |
| `BASE64_ENCODE`, `BASE64_DECODE` (erro 9803), `SUBSTRING(expressão, início)` sem o terceiro argumento, `DATEADD` com `number` `bigint` (erro 517), `CURRENT_DATE` (SQL Server 2025, desde a `0.2.0`) | **`COMPATÍVEL`** | Exemplos das páginas oficiais reproduzidos em `cassql-exec/tests/sql2025_scalars.rs` e `sql2025_syntax.rs`. |
| `UNISTR` (SQL Server 2025, desde a `0.2.0`) | **`PARCIAL`** | Exemplos oficiais e erros 9841, 9842 e 9843 reproduzidos; a regra de collation UTF-8 (erro 9844) não é aplicada. |
| `EDIT_DISTANCE`, `EDIT_DISTANCE_SIMILARITY`, `JARO_WINKLER_DISTANCE`, `JARO_WINKLER_SIMILARITY` (SQL Server 2025, desde a `0.2.0`) | **`PARCIAL`** | Exemplos oficiais reproduzidos; entrada acima de 8000 caracteres dá erro 8116; `maximum_distance` interrompe o cálculo com o mesmo resultado (duas entradas de 8000 caracteres: `EDIT_DISTANCE` 360 ms em release). Diferenças: `EDIT_DISTANCE` é Levenshtein e não conta transposição adjacente como 1 (a página descreve Damerau-Levenshtein, mas seus exemplos só batem com Levenshtein); `JARO_WINKLER_SIMILARITY` arredonda (`Colour`/`Yellow` dá 56 e `Microsoft`/`Msft` dá 51; o exemplo F da página mostra 55 e 50, truncados); com collation `SQL_*` não binária o casSQL calcula e o SQL Server recusa; sempre habilitadas (no SQL Server 17.0.1000.7 eram preview, GA a partir do CU11). |
| `VECTOR_NORM`, `VECTOR_NORMALIZE`, `VECTORPROPERTY` (SQL Server 2025, desde a `0.2.0`) | **`PARCIAL`** | Exemplos oficiais reproduzidos para `float32`; `float16` não suportado. |
| Operador `\|\|`, atribuição `\|\|=`, agregados `PRODUCT`, `JSON_OBJECTAGG` e `JSON_ARRAYAGG` (SQL Server 2025, desde a `0.2.0`) | **`PARCIAL`** | Exemplos oficiais reproduzidos em `cassql-exec/tests/sql2025_syntax.rs` (`\|\|` com precedência do `+` e `NULL` propagado; `\|\|=` em variável, também aceito em `UPDATE ... SET coluna \|\|=` respeitando o tamanho da coluna; `PRODUCT` com estouro 8115; `NULL ON NULL`, `ABSENT ON NULL`, `ORDER BY` no array). Diferenças: o corte em 8000 bytes do `\|\|` com tipos que não são `max` não é aplicado; `\|\|=`, `\|\|` e `+=` não cortam no tamanho declarado da variável (`VARCHAR(3)` com `'abc' \|\|= 'def'` dá `abcdef`); `RETURNING JSON` é aceito e ignorado (saída `nvarchar(max)`); `JSON_OBJECTAGG`/`JSON_ARRAYAGG` em grupo vazio devolvem `NULL`. |
| `ALTER DATABASE ... SET COMPATIBILITY_LEVEL` e `vector(n)` (SQL Server 2025, desde a `0.2.0`) | **`PARCIAL`** | Só 100, 110, ..., 170; outro valor dá erro 15048 com texto montado sobre o modelo de 5 valores da página de erros do SQL Server (não é cópia do texto do 2025). `vector(n)` fora de 1 a 1998 dá erro 42203. |
| Recursos do SQL Server 2025 em preview ou dependentes de serviço externo: índice JSON, `JSON_CONTAINS`, `VECTOR_SEARCH`, `CREATE VECTOR INDEX`, `vector` `float16`, `sp_invoke_external_rest_endpoint`, `CREATE EXTERNAL MODEL`, `AI_GENERATE_CHUNKS`, `AI_GENERATE_EMBEDDINGS`, Change Event Streaming, compressão ZSTD de backup | **`NÃO SUPORTADO`** | Fora do escopo da versão 2025 do casSQL. |
| Collations (`SQL_Latin1_General_CP1_CI_AS`, `CS_AS`, `Latin1_General_BIN2`), lógica 3VL e `LIKE` | **`PARCIAL`** | 3 collations principais validadas no nível do servidor e da expressão (`expr COLLATE ...`). `COLLATE` na DEFINIÇÃO da coluna é ignorado: a comparação segue a collation do servidor e `sys.columns.collation_name` mostra a do servidor (um `DELETE ... WHERE coluna = 'A'` em coluna `CS_AS` apaga `a` e `A`; `UNIQUE`/`PRIMARY KEY` na coluna dá 2627 ao inserir `'A'` depois de `'a'`; contorno: `COLLATE` na expressão). Catálogo completo de centenas de collations Windows/SQL não implementado. |
| Tipos `GEOGRAPHY`, `GEOMETRY`, `HIERARCHYID` | **`NÃO SUPORTADO`** | Fora de escopo na `v0.1.1`. |

### 5.3. Armazenamento, Índices, WAL, ACID e MVCC

| Recurso | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| Páginas de 8 KB com checksum CRC32 + `BufferPool` LRU configurável (`buffer_pool_pages`) + LOB (> 7.000 B) | **`COMPATÍVEL`** | Validado em `cassql-storage` (18 testes) e `cassql-server`. |
| Índices B-Tree (seek, range scan, unique, clustered/nonclustered, composto) | **`PARCIAL`** | Funcionais e persistidos via `indexes.json`; mantidos em memória (escalabilidade limitada para datasets muito grandes). `ALTER INDEX {nome\|ALL} ... DISABLE` altera o catálogo e para a manutenção dos índices em tabelas persistentes fora do Raft; o estado é preservado no rollback, na recuperação e no RESTORE. |
| Write-Ahead Log (WAL) com CRC32, `repair_tail()` e Crash Recovery ARIES (DML + DDL `CREATE/DROP TABLE`) | **`COMPATÍVEL`** | Validado em `cassql-wal` (6 testes), `cassql-exec` e `integration_e2e`. |
| 6 níveis de isolamento, 12 modos de lock, escalonamento, detector de deadlock (`1205`) e MVCC (`3960`) | **`COMPATÍVEL`** | Validado em `cassql-txn` (23 testes). |
| Índices Columnstore físicos, Full-Text Search, Indexed Views materializadas, Particionamento físico de filegroups | **`NÃO SUPORTADO`** | Não implementados na `v0.1.1` (`CREATE COLUMNSTORE INDEX` / `SWITCH` aceitos apenas como stub parcial). |

### 5.4. Protocolo MS-TDS 7.4/8.0, TLS e Drivers Externos

> **Routing — validação funcional do PT-03:** Microsoft.Data.SqlClient 6.1.8/.NET 8, TLS Strict, pin local e loopback literal. Na rede nativa do Windows, a conexão parou antes de `LOGIN7`; rustls registrou rejeição do nome SNI enviado pelo cliente. Com rede gerenciada, o driver abriu outra conexão, autenticou no destino com TDS 8.0 e executou `SELECT` escalar. Em três nós, a mesma entrada `17610` redirecionou para `17601` e, após eleição, para `17607`; o gateway TCP `17612` também alcançou o novo líder. A DMV `sys.dm_exec_connections` foi recusada pelo subconjunto SQL do Raft. A homologação da candidata e dos demais drivers pertence ao PT-06.

> **Sharding experimental — teste integrado do PT-04:** dois grupos Raft com três nós cada, TDS 8.0 e cliente OpenSSL. `SELECT` por chave `INT`, `INSERT`, `COMMIT` e `ROLLBACK` foram exercitados entre grupos. O teste confirmou reeleição durante preparo e finalização, recusa de leitura durante pendência e recuperação. A matriz de drivers e interfaces do PT-06 permanece pendente.
> **Confiança do destino:** com a CA de Routing trocada por outra, a entrada de redirecionamento recusou o login. A conexão direta por TLS Strict com o pin válido executou a mesma consulta. O controle direto também confirma que o destino não redireciona de volta à entrada.
> **Somente leitura e quórum:** SqlClient gerenciado entrou em `17612`, executou `SELECT` na réplica `17605` e recebeu SQL `3906` ao tentar DDL. Em outra fixture, sem destinos TLS disponíveis nos seguidores e com quórum, a mesma entrada `ro` usou a porta somente leitura do líder, mantendo o erro `3906`. Após a parada dos dois seguidores no primeiro cenário, a entrada `rw` `17609` recusou o login com SQL `976`.
> **Cliente sem Routing:** o teste TCP de três nós usou LOGIN7 TDS 7.3B, recebeu `LOGINACK` sem `ENVCHANGE` tipo 20 e executou `SELECT` pela entrada TCP. O teste usa o cliente TDS da suíte do projeto.

> **PT-06 — rodada da 0.2.0 (2026-12-21), ZIP Windows da revisão `cfa2e41`:** `cassql.exe` SHA-256 `019d52e0ed0ac403642b2ef7557c22d3e46c071398abd506ece62c8b1fac16fc`, instância isolada `127.0.0.1:17689` com TLS de fixture. **7/7 sondas** aprovadas: SqlClient 6.1.8 (TLS Strict, banco padrão e explícito, recusa `18456`), SMO 181.48.0 (enumeração e `KillDatabase` com sessão aberta), ODBC 17 e 18, JDBC 12.10.0, SMO 16.200.48050.0 (SSMS 19.2) e 17.100.40.0 (SSMS 20.2). **Regressão SMO 181.48.0: 43/43 (100%)**; K1 (`KillDatabase` com sessão do pool aberta) passou, o `3702` não se repetiu. Mesmo resultado no ZIP de `16e1213`. **Não homologado (limitação aceita para a 0.2.0):** interface gráfica do SSMS 21/22, login sem `sysadmin` em cópia autorizada e Kerberos de domínio. As linhas abaixo são histórico de rodadas anteriores.

> **Sonda exploratória PT-06 (2026-12-20):** binário local da árvore PT-05 v8 revisada, standalone isolado em `127.0.0.1:17689`. SqlClient NuGet 6.1.8, rede gerenciada, aprovou TLS Strict, LOGIN7 SQL e banco padrão. SMO NuGet 181.48.0 enumerou bancos e encontrou `master`. As bibliotecas instaladas SMO 16.200.48050.0 (SSMS 19.2) e 17.100.40.0 (SSMS 20.2) também confirmaram LOGIN7 e enumeração de `master`. ODBC 17/18, JDBC 12.10.0 e SMO instalado usaram TLS com confiança explícita na fixture. Teste SSPI local em Windows passou separadamente com CA e folha efêmeras. A sonda não foi rodada no ZIP Windows da candidata final e não entra no percentual de homologação. GUI, login comum, Kerberos e rodada final seguem pendentes.

> **Reteste PT-06:** binário de depuração de `6ab6f32` com PT-04 local, SHA-256 `047CC36727B9D86E667797449447BC327C4B535F2623D768B5EE4F51CC82D142`. **7/7 sondas de conexão/enumeração** passaram: SqlClient 6.1.8 em TLS Strict, ODBC 17/18 e JDBC 12.10.0 em TLS com confiança explícita da fixture, e SMO 16.200.48050.0, 17.100.40.0 e 181.48.0. SqlClient confirmou banco padrão, banco explícito e recusa `18456`. O E2E do gateway Raft com três nós passou. O E2E de LOGIN7 recusou comprimentos declarados menores e maiores que a mensagem com `17832`, sem `LOGINACK`, e encerrou as conexões. **SMO `KillDatabase` com outra sessão aberta falhou com `3702`**: a sessão permaneceu ativa após `SINGLE_USER WITH ROLLBACK IMMEDIATE`; ao fechá-la, o mesmo `KillDatabase` passou. Sondas sem o ZIP final. SSMS 21/22, login comum na amostra autorizada e Kerberos de domínio não executados.

> **Regressão SMO 181.48.0 — mesmo binário local:** **42/43 cenários aprovados (97,7%)**, com TLS e confiança explícita do certificado da fixture. A única falha foi K1 (`KillDatabase` com sessão do pool aberta, SQL `3702`); K2 (`ClearAllPools` + `KillDatabase`) passou. Essa rodada usou a biblioteca SMO; ainda falta executar a GUI e a matriz final sobre o ZIP Windows.

> **QA no ZIP Windows candidato:** release de `6ab6f32` com PT-04 local congelado, ZIP SHA-256 `468fd44d2b575c2bac240e7f5f4270f3bf29195b537253b19880c66753597f98`. Testes contra `cassql.exe` extraído em instância isolada `127.0.0.1:17689`: CLI em TLS Strict com CA verificada; **7/7 sondas** SqlClient, ODBC 17/18, JDBC e SMO aprovadas; **42/43** na suíte SMO, com `3702` em K1 e K2 aprovado. SSMS GUI, login comum e Kerberos de domínio continuam pendentes.

| Recurso / Driver | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| Framing MS-TDS, `PreLogin`, `Login7`, `SQL Batch`, `RPC`, `TransactionManager`, `Attention`, timeouts anti-Slowloris (30 s handshake / 600 s idle) | **`COMPATÍVEL`** | Validado em `cassql-tds` (25 testes), `cassql-net` (9 testes) e `integration_e2e` (6 testes). |
| Transporte TLS: MS-TDS 7.4 (PreLogin-encapsulated) e **TDS 8.0 Strict TLS** (`0x16`, ALPN `tds/8.0`) | **`COMPATÍVEL`** | Validado ponta a ponta com `cassql-cli --tls --ca-cert` e `--trust-server-cert`, rejeição de CA não confiável, e `Microsoft.Data.SqlClient`. |
| **SSMS 19.2 e 20.2, designer de tabelas** (desde a `0.2.8`) | **`COMPATÍVEL`** | Interface gráfica testada em 2027-01-01: criar e alterar tabela, recriar com dados, chave primária, `IDENTITY`, `CHECK`, `UNIQUE`, índice, chave estrangeira, "Script as CREATE" e "Edit Top 200", com login com e sem permissão. O servidor informa `16.0.1000.6` ao SSMS 19 e 20 e `17.0.1000.7` aos demais clientes. O nível 170 aparece como 160. SSMS 21 e 22 não testados. |
| **SSMS 19 / 20 + Microsoft SMO (`172.64.0`) + `Microsoft.Data.SqlClient` (`6.0.1`)** | **`COMPATÍVEL`** | Validado ao vivo (39/39 suíte SMO + 19/19 regressão + conexão SSMS 19/20, Object Explorer, `Table.Create()`, `Table.Script()`, `View.Create()` e `BACKUP`/`RESTORE`). |
| **Biblioteca SMO do SSMS 21 / 22 (`181.48.0`)** com o servidor se anunciando 2025 (desde a `0.2.0`) | **`COMPATÍVEL`** (só a biblioteca) | 43 de 43 cenários em 2026-12-21, incluindo `KillDatabase` com sessão aberta (antes 42 de 43, erro `3702`): `Database.Create`, `Table.Create` (inclusive com `vector`), `Script()` com `LEDGER`, `OPTIMIZED_LOCKING` e `ADR`, alteração do nível de compatibilidade. Só a biblioteca SMO; a interface gráfica do SSMS não foi testada. |
| **Bibliotecas SMO do SSMS 19.2 e 20.2 (`16.200` e `17.100`)** com o servidor se anunciando 2025 (desde a `0.2.0`) | **`PARCIAL`** | 15 de 15 cenários por combinação em 2026-12, mas são anteriores ao SQL Server 2025 (a Microsoft as declara até o 2022): tratam o servidor 17.x como `Version140`, o `Script()` do banco sai sem `LEDGER`, `COMPATIBILITY_LEVEL` e `ACCELERATED_DATABASE_RECOVERY`, e `Database.Alter()` do nível de compatibilidade não envia nada (por T-SQL funciona). `Encrypt=true` falha porque o servidor não sobe com TLS por padrão. Interface gráfica não testada. |
| **DBeaver (`mssql-jdbc-13.2.1.jre11.jar`)** | **`COMPATÍVEL`** | Validado ao vivo: **42/42 PASS** com as consultas reais do plugin `org.jkiss.dbeaver.ext.mssql`. |
| **`sqlcmd` (Microsoft ODBC Driver 17)** | **`COMPATÍVEL`** | Validado ao vivo em smoke tests e na auditoria completa de **462 comandos T-SQL**. |
| **unixODBC (`isql` + `libtdsodbc.so`) e FreeTDS (`tsql` TDS 7.4)** | **`COMPATÍVEL`** | Validados ao vivo com DDL, DML e sondas de catálogo. |
| **`cassql-cli`** (MS-TDS 7.4 e TDS 8.0 Strict TLS) | **`COMPATÍVEL`** | Validado com `CASSQL_PASSWORD`, `--file`, `--tls`, `--ca-cert` e `--trust-server-cert` (10 testes unitários + smoke ao vivo). |
| MARS (Multiple Active Result Sets), Bulk Copy (`BulkLoadBCP` `0x07`) | **`NÃO SUPORTADO`** | `PreLogin` negocia `MARS = false`. O `TransferData` do SMO copia só a estrutura: a cópia dos dados dá erro 102. |
| Microsoft Entra (`FEDAUTH`, TDS 8.0) | **`EXPERIMENTAL`** | Validação do token por auxiliar .NET 10 (`tools/cassql-entra`), seis métodos no casStudio. 16 cenários aprovados com emissor OIDC de teste (`e2e_fedauth_oidc_local`). **Nenhum método homologado em tenant Entra real.** |
| Autenticação Windows (`SSPI`) | **`PARCIAL`** | Cliente casStudio e servidor em Windows, conta individual mapeada por SID, TLS obrigatório. Conta local validada por TDS 8.0; domínio Kerberos e clientes externos ainda não validados. |

### 5.5. Backup e Restore (`.bak` / MTF 1.0)

| Recurso | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| `BACKUP DATABASE` / `BACKUP LOG` (`Full`, `Differential`, `TransactionLog`, `CopyOnly`, `COMPRESSION`, `CHECKSUM`/`NO_CHECKSUM` padrão, `INIT`/`NOINIT`, AES-256-GCM) | **`COMPATÍVEL`** | Validado em `cassql-backup` (23 testes), `cassql-cli`, `integration_e2e` e auditoria `BACKUP_RESTORE` (**8/9 PASS**; apenas `RESTORE REWINDONLY` de fita não suportado). `HasBackupChecksums` no `HEADERONLY` reflete fielmente `WITH CHECKSUM`. |
| `RESTORE DATABASE` / `LOG` / `HEADERONLY` / `FILELISTONLY` / `LABELONLY` / `VERIFYONLY` (`FILE`, `MOVE`, `REPLACE`, `RECOVERY`, `NORECOVERY`, `STANDBY`, `CHECKSUM`, `STOPAT`) em `.bak` nativos casSQL | **`COMPATÍVEL`** | Ciclo completo validado com detecção de corrupção/truncamento e cadeias `NORECOVERY -> RECOVERY`. |
| Parser binário MTF 1.0 + decodificador `sql_page.rs` de páginas SQL Server de 8 KB | **`PARCIAL`** | Validado contra páginas reais dos `.mdf` de sistema (`master`: 26.673, `model`: 19.723, `msdb`: 56.950 registros, 0 falhos, checksums 100% válidos, via teste `#[ignore]` `report_real_mdf_pages` + `CASSQL_MDF_FIXTURES`), além de vetores sintéticos; PFS e LOB fora da linha são lidos pelo `mdf_reader.rs`; GAM/IAM não são interpretados. |
| `RESTORE DATABASE` de arquivos `.bak` produzidos por instância oficial do Microsoft SQL Server | **`PARCIAL`** | Desde a `0.2.8`: SQL Server 2016, 2019, 2022 e 2025, completo e diferencial, em um ou mais arquivos, com MS_XPRESS ou sem compressão, com o log do backup aplicado. Importa tabelas (inclusive `ROW`/`PAGE`), chaves, índices, `DEFAULT`, `CHECK`, views, procedures, funções, gatilhos, sequences, sinônimos e tipos; o que fica de fora sai na mensagem, com nome e motivo. Conferido: 368 backups feitos com o banco em uso, iguais à origem, e 275 casos de recusa. Recusados: ZSTD, `WITH ENCRYPTION`, TDE, Ledger, backup de log, `STANDBY`, `STOPAT` e log de tabela em memória (3013). Não importados: tabelas em memória, columnstore clusterizado, usuários, permissões e propriedades estendidas. `geography`, `geometry` e `hierarchyid` entram como binário. Fora do cluster Raft. FILESTREAM não testado. |
| `CREATE DATABASE ... FOR ATTACH` com `.mdf` e `.ndf` do Microsoft SQL Server | **`PARCIAL`** | Desde a `0.2.8`, recusa arquivos que dependem do log (1813), incompletos (5172), de momentos diferentes quando a diferença é detectada (5173) e com TDE (33111). Um `.ndf` mais velho em que só linhas mudaram ainda pode ser aceito. |

### 5.6. Segurança, Catálogos, DMVs, SQL Agent e Recursos Enterprise

| Recurso | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| Autenticação PBKDF2-HMAC-SHA256 (100k), `PasswordPolicy`, lockout (5 falhas / 300 s), `LOGINPROPERTY(..., 'IsLocked')`, `RESTRICTED_USER` (erro `18456` st. 38), `GRANT`/`DENY`/`REVOKE`, roles fixas + **`CREATE`/`ALTER WITH NAME`/`DROP SERVER ROLE`**, auditoria JSONL | **`COMPATÍVEL`** | Validado em `cassql-auth` (12 testes), `cassql-exec`, `integration_e2e` e testes ao vivo Seção 12/14. |
| Encadeamento de propriedade e visibilidade de metadados | **`PARCIAL`** | Procedure, view e função encadeiam (o login só precisa de `EXECUTE`/`SELECT` no objeto de cima); trigger não (o corpo roda com a permissão de quem executa o comando: 229 falso na tabela de auditoria); `ALTER DATABASE`, `RECONFIGURE`, `KILL` e DDL dentro de procedure usam a permissão do dono; `sys.*`, `INFORMATION_SCHEMA`, `OBJECT_DEFINITION` e `sys.dm_exec_sessions` mostram tudo a qualquer login; a procedure `#p` é visível a outras sessões. Reprodução e detalhes no README, "Problemas conhecidos". |
| Hierarquia criptográfica `SMK -> DMK -> Symmetric Keys / Certificates`, `EncryptByKey`/`DecryptByKey` AES-256-GCM, **`DROP MASTER KEY`**, **`CLOSE ALL SYMMETRIC KEYS`** | **`COMPATÍVEL`** | Validado em `cassql-crypto` (6 testes), `cassql-exec` e auditoria `SECURITY_DCL`. (`ALTER MASTER KEY` / chaves assimétricas permanecem stub parcial). |
| 80+ views `sys.*` / `INFORMATION_SCHEMA.*` + 5 DMVs vivas (`sys.dm_exec_*`, `sys.dm_tran_locks`) + `@@CONNECTIONS` ao vivo | **`COMPATÍVEL`** | Validado em `cassql-catalog` (12 testes), `cassql-diag` (4 testes), SMO e DBeaver. |
| Metadado de coluna computada (`AS (expressão)`, também `PERSISTED`) em `sys.columns`, `sys.computed_columns` e `INFORMATION_SCHEMA.COLUMNS` | **`PARCIAL`** | O valor é calculado e gravado certo, mas `sys.columns` mostra o tipo `sql_variant` (`system_type_id` 98) com `max_length 0` (só `is_computed = 1` está certo), `INFORMATION_SCHEMA.COLUMNS` mostra `sql_variant` e `sys.computed_columns` está sempre vazia. "Script Table as > CREATE" do SSMS 21/22 (SMO 181) escreve `[x] [sql_variant] NULL` no lugar de `[x] AS (...)`: rodar o script recria a tabela com uma coluna comum e a computada some, sem aviso. Anterior à versão 2025 (a `v0.1.1` faz igual); declarado, não corrigido. Contorno: guardar a definição da computada fora do script gerado. Reprodução e detalhes no README, "Problemas conhecidos". |
| Colunas do SQL Server 2025 (desde a `0.2.0`): `sys.databases.is_optimized_locking_on` e `vector_dimensions`, `vector_base_type`, `vector_base_type_desc` em `sys.columns` / `sys.all_columns` | **`COMPATÍVEL`** | `is_optimized_locking_on` é sempre 0 (o motor não tem bloqueio otimizado); as colunas `vector_*` trazem as dimensões reais e `float32` (0) em colunas `vector(n)` e `NULL` nas demais. Consultadas sem `IF EXISTS` pelo SMO do SQL Server 2025 quando o servidor se anuncia 17.x. Teste em `cassql-catalog`. |
| Otimizações internas do motor do SQL Server 2025 (bloqueio otimizado de fato, ADR no `tempdb`) | **`NÃO SUPORTADO`** | Fora do escopo; apenas a coluna de catálogo existe. |
| `DBCC CHECKDB`, `DBCC USEROPTIONS`, `sp_configure`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename` atômico, `sp_getapplock`/`sp_releaseapplock` | **`COMPATÍVEL`** | Validado em `cassql-admin` (6 testes), `cassql-exec` e `cassql-cli` (outros `DBCC` auxiliares atuam como delegados/stub parciais). |
| SQL Agent (`AgentManager` + despacho T-SQL `msdb.dbo.sp_*` e views `sysjobs*`) | **`COMPATÍVEL`** | Validado em `cassql-agent` (8 testes) e integrado ao loop de 5 s em `cassql-server`. |
| TDE transparente de páginas em disco, Always Encrypted, RLS, Dynamic Data Masking, Database Mirroring, Log Shipping, Replication, Linked Servers, MSDTC, Filestream | **`NÃO SUPORTADO`** | Fora do escopo atual. |
| Service Broker | **`PARCIAL`** | Previsto para a `0.2.4`. Mesmo banco, entre bancos e entre servidores casSQL; não conversa com o SQL Server da Microsoft. Sem `BROKER PRIORITY`, `EVENT NOTIFICATION` e `VALID_XML` (40517). No cluster Raft, só dentro do banco e com lista restrita de comandos. Guia: [`SERVICE_BROKER.md`](SERVICE_BROKER.md). |
| SQL CLR | **`PARCIAL`** | Previsto para a `0.2.4`. Exige o .NET 10 Runtime. Funções, procedures, agregados, gatilhos e tipos, sem acesso a arquivo nem a rede. Guarda o resultado de função de tabela na memória. No cluster Raft, funções e procedures rodam só no líder; tipo, agregado e gatilho em C# são recusados. Guia: [`CLR.md`](CLR.md). |
| Ledger (Livro-Razão) | **`PARCIAL`** | Previsto para a `0.2.4`. Mostra adulteração, não impede; não importa a cadeia do SQL Server da Microsoft. No cluster Raft, a lista de comandos é restrita. Guia: [`LEDGER.md`](LEDGER.md). |
| Repositório de Consultas (Query Store) | **`PARCIAL`** | Desde a `0.2.5`. Vem desligado. Opções, cinco views e seis procedures; duração, linhas e execuções por intervalo. CPU, leituras, memória e esperas não são medidas (`NULL` ou zero). Força só varredura e busca por índice em consulta de uma tabela. Até 32 MB para todos os bancos; fora do backup. No cluster Raft, 40510. |
| Logs de erros (`sp_readerrorlog`, `xp_readerrorlog`, `sp_enumerrorlogs`, `sp_cycle_errorlog`, `sp_cycle_agent_errorlog`) | **`PARCIAL`** | Desde a `0.2.5`. Lê e arquiva os arquivos reais do servidor e do Agent; as mensagens são as do casSQL, não as do SQL Server. No cluster Raft, desde a `0.2.7` com o T-SQL ampliado ativo, a leitura roda na porta `rw`; reciclar o log dá 40510. |

### 5.7. Cluster Raft experimental (0.2.7)

| Recurso | Status | Escopo |
| :--- | :--- | :--- |
| Consultas nas portas `rw` e `ro` | **`PARCIAL`** | Junções, agrupamento, `TOP`, CTEs, funções de janela, views de sistema e opções `SET` de sessão após confirmação do quórum. `NOLOCK`, `READUNCOMMITTED` e `READCOMMITTED` não expõem alterações não confirmadas de outras sessões. |
| Bancos de usuário | **`PARCIAL`** | Conexão direta, banco padrão do login, `DROP DATABASE` e `ALTER DATABASE` com `ONLINE`, `OFFLINE`, `READ_ONLY`, `READ_WRITE`, `RECOVERY` e `COMPATIBILITY_LEVEL`. Permissões reavaliadas a cada comando. |
| Tabelas `dbo` | **`PARCIAL`** | Inteiros, `bit`, texto, decimal, dinheiro, ponto flutuante, binário, data e hora e `uniqueidentifier`. `PRIMARY KEY`, `UNIQUE`, `FOREIGN KEY`, `CHECK`, `DEFAULT`, `IDENTITY`, `SCOPE_IDENTITY()`, parte de `ALTER TABLE`, `CREATE INDEX` e `DROP INDEX`. FK só `NO ACTION`, em tabelas distintas e com tipos iguais de inteiro ou `uniqueidentifier`. Sem índice filtrado ou `ALTER INDEX`. |
| T-SQL na porta `rw` | **`PARCIAL`** | Desde a `0.2.7`, após `EXEC cassql_enable_raft_v4`. Procedures, views, funções, gatilhos, `MERGE`, `OUTPUT`, gravação com `SELECT` e junção e lotes com várias gravações, executados no líder. Definição permanente em transação ou módulo e `SELECT INTO` permanente dão 40510. |
| Grupo de disponibilidade | **`PARCIAL`** | Desde a `0.2.7`. `CREATE`, `ALTER` e `DROP AVAILABILITY GROUP`, `JOIN`, failover manual, ouvinte e rota de leitura. Um grupo por cluster, com todos os votantes e bancos de usuário. Sem modo assíncrono, failover forçado nem `cluster.sharding`; a rota de leitura exige TLS. |
| Monitoramento Always On | **`PARCIAL`** | Views `sys.availability_*` e `sys.dm_hadr_*` e painel no casStudio, com `VIEW SERVER STATE`. O painel e o log avisam quando um nó volta vazio com o mesmo ID. |
| Cópia e conversão Raft | **`EXPERIMENTAL`** | Imagens acima de 1 GiB, em blocos, com retomada e SHA-256. Conversão de servidor casSQL parado sem alterar a origem. Conversão e cópia para os outros nós testadas com 5 GiB no Windows. |

Até 32 MiB de alterações por transação, 64 KiB no texto de uma definição, 1 MiB por linha serializada e 1.700 bytes por chave de índice. Conflito de escrita espera a trava, conforme `SET LOCK_TIMEOUT`. A porta `ro` aceita menos comandos. Consulte o [guia do cluster](../README.md#cluster-raft-experimental) antes de atualizar ou converter.
