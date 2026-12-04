# Matriz de Compatibilidade — casSQL vs. Microsoft SQL Server

Este documento estabelece a matriz oficial de compatibilidade técnica do **casSQL (`v0.1.1`)** frente às versões do **Microsoft SQL Server (2008 / 2008 R2 até 2025)**, aos drivers clientes reais e às plataformas-alvo (**Windows x64**, **macOS** e **Linux / Docker**).

> **Declaração de Transparência Técnica:** O casSQL **NÃO** declara 100% de compatibilidade com o Microsoft SQL Server enquanto existirem recursos classificados como `PARCIAL`, `NÃO SUPORTADO`, `NÃO VALIDADO` ou `BLOQUEADO`. Nenhuma linha desta matriz utiliza suposições ou resultados simulados: todas as classificações refletem evidências objetivas medidas em **2026-11-30** — suíte automatizada de **336 testes (336 passed, 0 failed, 1 ignored, 0 warnings de compilação, 0 warnings de Clippy)**, testes ao vivo com **5 drivers externos reais** e a **auditoria completa de 462 comandos T-SQL** (**247 PASS, 76 PARTIAL, 0 FAIL, 131 UNSUPPORTED, 8 DEPRECATED, 0 BLOCKED**).

---

## 1. Critérios de Classificação

| Classificação | Definição Rigorosa |
| :--- | :--- |
| **`COMPATÍVEL`** | Funcionalidade implementada de forma real no código-fonte e comprovada por testes automatizados, drivers reais e/ou auditoria T-SQL ao vivo no escopo descrito. |
| **`PARCIAL`** | Subconjunto funcional implementado e testado, com lacunas conhecidas em relação à totalidade do recurso no Microsoft SQL Server. |
| **`NÃO SUPORTADO`** | Recurso não implementado na versão atual (`v0.1.1`). |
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

O catálogo do casSQL adota `compatibility_level = 160` (SQL Server 2022) por padrão, identifica-se no protocolo como `16.0.1000.6` (TDS 7.4 e 8.0) e reconhece níveis de compatibilidade `100..170`.

| Versão Microsoft SQL Server | Compat Level | Protocolo TDS | Escopo Nativo casSQL | Classificação Geral |
| :--- | :---: | :---: | :--- | :--- |
| **SQL Server 2008 / 2008 R2** | `100` | TDS 7.3A/B | DQL/DML/DDL, transações, `ON UPDATE`/`ON DELETE`, tipos base, procs/views/triggers, MTF 1.0 | **`PARCIAL`** |
| **SQL Server 2012** | `110` | TDS 7.4 | `OFFSET`/`FETCH`, `SEQUENCE`, `THROW`, `TRY_CAST`/`TRY_CONVERT`/`PARSE`/`TRY_PARSE` com cultura, `IIF`/`CHOOSE`/`FORMAT`/`EOMONTH`/`CONCAT`, `CREATE/DROP SERVER ROLE` | **`PARCIAL`** |
| **SQL Server 2014** | `120` | TDS 7.4 | Backup criptografado (nativo casSQL), núcleo T-SQL; **sem** In-Memory OLTP (`MEMORY_OPTIMIZED`) | **`PARCIAL`** |
| **SQL Server 2016** | `130` | TDS 7.4 | `FOR JSON`, `ISJSON`/`JSON_VALUE`/`JSON_QUERY`/`JSON_MODIFY`/`OPENJSON`, `STRING_SPLIT`, `DROP IF EXISTS`, base Query Store (`dm_exec_query_stats`) | **`PARCIAL`** |
| **SQL Server 2017** | `140` | TDS 7.4 | `CONCAT_WS`, `TRIM`, `TRANSLATE`, suporte multiplataforma (Windows/macOS/Linux); **sem** Graph Tables | **`PARCIAL`** |
| **SQL Server 2019** | `150` | TDS 7.4 | UTF-8 nativo, núcleo relacional/procedural; **sem** PolyBase / Big Data Clusters / Enclaves | **`PARCIAL`** |
| **SQL Server 2022** | `160` (padrão) | TDS 7.4 / 8.0 | Alvo principal (`PreLoginVersion::SQL_SERVER_2022`, `compat 160`, **TDS 8.0 Strict TLS** ALPN `tds/8.0`, **`IS [NOT] DISTINCT FROM`**); **sem** Ledger / S3 / Azure Synapse Link | **`PARCIAL`** |
| **SQL Server 2025** | `170` | TDS 8.0 | Negociação TDS 8.0 Strict + `json`, `vector(n)` float32 e `VECTOR_DISTANCE`, com `JSONTYPE 0xF4`/`VECTORTYPE 0xF5` nativos no fio para clientes que negociam `FeatureExt` (sem `float16`) | **`PARCIAL`** |

---

## 4. Resumo da Auditoria T-SQL — Seção 14 (462 Comandos Executados)

Em **2026-11-30**, o inventário normalizado de **462 comandos T-SQL** do Microsoft SQL Server foi executado comando a comando contra o binário release `target\release\cassql.exe` em instância descartável (`127.0.0.1:14500`, via `sqlcmd` / ODBC 17 com verificação de efeito real anti-falso-PASS):

### 4.1. Placar Global (462 / 462 — 100% de Cobertura)

| Status | Quantidade | Percentual | Significado |
| :--- | :---: | :---: | :--- |
| **`PASS`** | **247** | **53,46%** | Executado com efeito real verificado idêntico ao esperado |
| **`PARTIAL`** | **76** | **16,45%** | Aceito/implementado parcialmente (inclui 27 opções `SET` de metadados/no-op, 19 `DBCC` delegados/stub, `CREATE/UPDATE/DROP STATISTICS` stub, `ALTER INDEX DISABLE`, `TABLESAMPLE` ignorado) |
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
| Conversões (`CAST`, `CONVERT` com estilos SQL Server, `TRY_CAST`, `TRY_CONVERT`, **`PARSE` / `TRY_PARSE` com cultura `USING '<cultura>'`**) | **`COMPATÍVEL`** | Validado com culturas `pt-BR`, `de-DE`, `en-US`, etc. (`'1.234,56'`, `'25/12/2026'`, erro `9819` e `NULL` em `TRY_PARSE`). |
| Tipos `json` e `vector(n)` + `VECTOR_DISTANCE` (SQL Server 2025) | **`PARCIAL`** | Tipos nativos no motor e no fio: `FEATUREEXTACK` para `JSONSUPPORT`/`VECTORSUPPORT` (versão 1) e `JSONTYPE 0xF4`/`VECTORTYPE 0xF5` em colunas, parâmetros RPC e `RETURNVALUE`, conferidos em 2026-12-03 contra um SQL Server 2025 real com `Microsoft.Data.SqlClient` 8.0.0 (0 diferenças de metadados e de valores). Fallback em texto para clientes sem a negociação. Pendente: `vector` `float16`, `sp_describe_first_result_set` e `DATALENGTH` como `int`. |
| Collations (`SQL_Latin1_General_CP1_CI_AS`, `CS_AS`, `Latin1_General_BIN2`), lógica 3VL e `LIKE` | **`PARCIAL`** | 3 collations principais validadas; catálogo completo de centenas de collations Windows/SQL não implementado. |
| Tipos `GEOGRAPHY`, `GEOMETRY`, `HIERARCHYID` | **`NÃO SUPORTADO`** | Fora de escopo na `v0.1.1`. |

### 5.3. Armazenamento, Índices, WAL, ACID e MVCC

| Recurso | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| Páginas de 8 KB com checksum CRC32 + `BufferPool` LRU configurável (`buffer_pool_pages`) + LOB (> 7.000 B) | **`COMPATÍVEL`** | Validado em `cassql-storage` (18 testes) e `cassql-server`. |
| Índices B-Tree (seek, range scan, unique, clustered/nonclustered, composto) | **`PARCIAL`** | Funcionais e persistidos via `indexes.json`; mantidos em memória (escalabilidade limitada para datasets muito grandes) e `ALTER INDEX DISABLE` ainda parcial. |
| Write-Ahead Log (WAL) com CRC32, `repair_tail()` e Crash Recovery ARIES (DML + DDL `CREATE/DROP TABLE`) | **`COMPATÍVEL`** | Validado em `cassql-wal` (6 testes), `cassql-exec` e `integration_e2e`. |
| 6 níveis de isolamento, 12 modos de lock, escalonamento, detector de deadlock (`1205`) e MVCC (`3960`) | **`COMPATÍVEL`** | Validado em `cassql-txn` (23 testes). |
| Índices Columnstore físicos, Full-Text Search, Indexed Views materializadas, Particionamento físico de filegroups | **`NÃO SUPORTADO`** | Não implementados na `v0.1.1` (`CREATE COLUMNSTORE INDEX` / `SWITCH` aceitos apenas como stub parcial). |

### 5.4. Protocolo MS-TDS 7.4/8.0, TLS e Drivers Externos

| Recurso / Driver | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| Framing MS-TDS, `PreLogin`, `Login7`, `SQL Batch`, `RPC`, `TransactionManager`, `Attention`, timeouts anti-Slowloris (30 s handshake / 600 s idle) | **`COMPATÍVEL`** | Validado em `cassql-tds` (25 testes), `cassql-net` (9 testes) e `integration_e2e` (6 testes). |
| Transporte TLS: MS-TDS 7.4 (PreLogin-encapsulated) e **TDS 8.0 Strict TLS** (`0x16`, ALPN `tds/8.0`) | **`COMPATÍVEL`** | Validado ponta a ponta com `cassql-cli --tls --ca-cert` e `--trust-server-cert`, rejeição de CA não confiável, e `Microsoft.Data.SqlClient`. |
| **SSMS 19 / 20 + Microsoft SMO (`172.64.0`) + `Microsoft.Data.SqlClient` (`6.0.1`)** | **`COMPATÍVEL`** | Validado ao vivo (39/39 suíte SMO + 19/19 regressão + conexão SSMS 19/20, Object Explorer, `Table.Create()`, `Table.Script()`, `View.Create()` e `BACKUP`/`RESTORE`). |
| **DBeaver (`mssql-jdbc-13.2.1.jre11.jar`)** | **`COMPATÍVEL`** | Validado ao vivo: **42/42 PASS** com as consultas reais do plugin `org.jkiss.dbeaver.ext.mssql`. |
| **`sqlcmd` (Microsoft ODBC Driver 17)** | **`COMPATÍVEL`** | Validado ao vivo em smoke tests e na auditoria completa de **462 comandos T-SQL**. |
| **unixODBC (`isql` + `libtdsodbc.so`) e FreeTDS (`tsql` TDS 7.4)** | **`COMPATÍVEL`** | Validados ao vivo com DDL, DML e sondas de catálogo. |
| **`cassql-cli`** (MS-TDS 7.4 e TDS 8.0 Strict TLS) | **`COMPATÍVEL`** | Validado com `CASSQL_PASSWORD`, `--file`, `--tls`, `--ca-cert` e `--trust-server-cert` (10 testes unitários + smoke ao vivo). |
| MARS (Multiple Active Result Sets), Bulk Copy (`BulkLoadBCP` `0x07`), SSPI/Kerberos/Entra ID (`FedAuth`) | **`NÃO SUPORTADO`** | `PreLogin` negocia `MARS = false`; autenticação suportada é SQL Authentication via `Login7`. |

### 5.5. Backup e Restore (`.bak` / MTF 1.0)

| Recurso | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| `BACKUP DATABASE` / `BACKUP LOG` (`Full`, `Differential`, `TransactionLog`, `CopyOnly`, `COMPRESSION`, `CHECKSUM`/`NO_CHECKSUM` padrão, `INIT`/`NOINIT`, AES-256-GCM) | **`COMPATÍVEL`** | Validado em `cassql-backup` (23 testes), `cassql-cli`, `integration_e2e` e auditoria `BACKUP_RESTORE` (**8/9 PASS**; apenas `RESTORE REWINDONLY` de fita não suportado). `HasBackupChecksums` no `HEADERONLY` reflete fielmente `WITH CHECKSUM`. |
| `RESTORE DATABASE` / `LOG` / `HEADERONLY` / `FILELISTONLY` / `LABELONLY` / `VERIFYONLY` (`FILE`, `MOVE`, `REPLACE`, `RECOVERY`, `NORECOVERY`, `STANDBY`, `CHECKSUM`, `STOPAT`) em `.bak` nativos casSQL | **`COMPATÍVEL`** | Ciclo completo validado com detecção de corrupção/truncamento e cadeias `NORECOVERY -> RECOVERY`. |
| Parser binário MTF 1.0 + decodificador `sql_page.rs` de páginas SQL Server de 8 KB | **`PARCIAL`** | Validado contra páginas reais dos `.mdf` de sistema (`master`: 26.673, `model`: 19.723, `msdb`: 56.950 registros, 0 falhos, checksums 100% válidos, via teste `#[ignore]` `report_real_mdf_pages` + `CASSQL_MDF_FIXTURES`), além de vetores sintéticos; PFS e LOB fora da linha são lidos pelo `mdf_reader.rs`; GAM/IAM não são interpretados. |
| `RESTORE DATABASE` de arquivos `.bak` produzidos por instância oficial do Microsoft SQL Server | **`PARCIAL`** | Backup completo em um único arquivo, sem compressão e sem criptografia (`cassql-backup/src/msbak.rs`): tabelas, colunas, linhas e `IDENTITY`. Conferido em 2026-12-03 valor a valor contra SQL Server 2019 e 2025 e por contagem nas amostras `AdventureWorksLT` 2012 a 2022 (teste `#[ignore]` `ms_bak_fixtures` + `CASSQL_BAK_FIXTURES`; os `.bak` não ficam no repositório). Recusados com erro próprio: comprimidos, diferenciais, de log, de filegroup, em stripe e os tirados com transações em andamento (log não reaplicado). Não importados: índices, constraints, módulos, tabelas com compressão `ROW`/`PAGE`, `sql_variant`, `hierarchyid`, colunas sparse. Criptografados: não testado. |

### 5.6. Segurança, Catálogos, DMVs, SQL Agent e Recursos Enterprise

| Recurso | Status | Detalhes e Evidência |
| :--- | :--- | :--- |
| Autenticação PBKDF2-HMAC-SHA256 (100k), `PasswordPolicy`, lockout (5 falhas / 300 s), `LOGINPROPERTY(..., 'IsLocked')`, `RESTRICTED_USER` (erro `18456` st. 38), `GRANT`/`DENY`/`REVOKE`, roles fixas + **`CREATE`/`ALTER WITH NAME`/`DROP SERVER ROLE`**, auditoria JSONL | **`COMPATÍVEL`** | Validado em `cassql-auth` (12 testes), `cassql-exec`, `integration_e2e` e testes ao vivo Seção 12/14. |
| Hierarquia criptográfica `SMK -> DMK -> Symmetric Keys / Certificates`, `EncryptByKey`/`DecryptByKey` AES-256-GCM, **`DROP MASTER KEY`**, **`CLOSE ALL SYMMETRIC KEYS`** | **`COMPATÍVEL`** | Validado em `cassql-crypto` (6 testes), `cassql-exec` e auditoria `SECURITY_DCL`. (`ALTER MASTER KEY` / chaves assimétricas permanecem stub parcial). |
| 80+ views `sys.*` / `INFORMATION_SCHEMA.*` + 5 DMVs vivas (`sys.dm_exec_*`, `sys.dm_tran_locks`) + `@@CONNECTIONS` ao vivo | **`COMPATÍVEL`** | Validado em `cassql-catalog` (12 testes), `cassql-diag` (4 testes), SMO e DBeaver. |
| `DBCC CHECKDB`, `DBCC USEROPTIONS`, `sp_configure`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename` atômico, `sp_getapplock`/`sp_releaseapplock` | **`COMPATÍVEL`** | Validado em `cassql-admin` (6 testes), `cassql-exec` e `cassql-cli` (outros `DBCC` auxiliares atuam como delegados/stub parciais). |
| SQL Agent (`AgentManager` + despacho T-SQL `msdb.dbo.sp_*` e views `sysjobs*`) | **`COMPATÍVEL`** | Validado em `cassql-agent` (8 testes) e integrado ao loop de 5 s em `cassql-server`. |
| TDE transparente de páginas em disco, Always Encrypted, RLS, Dynamic Data Masking, SQL CLR, Availability Groups, Database Mirroring, Log Shipping, Replication, Service Broker, Linked Servers, MSDTC, Filestream | **`NÃO SUPORTADO`** | Fora do escopo implementado na `v0.1.1`. |
