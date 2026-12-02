# Relatório Técnico de Auditoria, Testes e Validação — casSQL

**Data da Auditoria:** 2026-11-30  
**Versão Auditada:** `casSQL v0.1.0` (Rust Edition 2021, Licença MIT)  
**Ambiente de Verificação Principal (2026-11-30):** Windows x64 MSVC (`x86_64-pc-windows-msvc`), `rustc 1.97.1`, `cargo 1.97.1`, `sqlcmd` (Microsoft ODBC 17), OpenSSL, .NET / SMO  
**Ambiente Complementar Anterior (2026-11-24):** macOS Apple Silicon (`aarch64-apple-darwin`), `rustc 1.92.0`, DBeaver `mssql-jdbc-13.2.1`, unixODBC, FreeTDS  
**Escopo:** Auditoria independente de código, segurança, compilação release, lints estritos (`-D warnings` e Clippy `--all-targets`), testes unitários/E2E, smoke tests ao vivo, validação Seção 12 e auditoria integral de **462 comandos T-SQL** (Seção 14).

---

## 1. Sumário Executivo — Evolução do Projeto

Todos os números abaixo foram medidos diretamente no repositório por auditoria independente (`qa-auditor`):

| Métrica | Estado Inicial (`v0`) | Marco Anterior (2026-11-24) | Entrega Auditada (2026-11-30) |
| :--- | :---: | :---: | :---: |
| Membros do Workspace Cargo | 23 (10 stubs) | 23/23 implementados | **23/23 implementados (0 stubs)** |
| Arquivos-fonte Rust (`.rs`) | ~28 arquivos | 63 arquivos `.rs` | **67 arquivos `.rs`** |
| Linhas de código Rust (LOC) | ~2.027 LOC | 73.408 LOC | **107.209 LOC** |
| Testes automatizados (`cargo test --workspace --locked`) | 0 testes | 212 passed | **336 passed, 0 failed, 1 ignored** |
| Warnings de compilação (`RUSTFLAGS="-D warnings"`) | 12 warnings | 0 warnings | **0 warnings** |
| Warnings de `cargo clippy --workspace --all-targets --locked -- -D warnings` | não medido | 127 warnings (pré-hardening) | **0 warnings** |
| Blocos `unsafe` no workspace | — | 4 blocos (2 evitáveis) | **2 blocos (`zeroize_bytes` apenas; 0 em `cassql-exec`)** |
| Dependências externas no `Cargo.toml` raiz | 21 crates | 21 crates | **21 crates (0 novas deps externas; `Cargo.lock`: 174 pacotes)** |
| Arquivos removidos | — | 0 | **0 arquivos removidos** |
| Auditoria T-SQL (462 comandos reais via `sqlcmd`) | — | — | **247 PASS, 76 PARTIAL, 0 FAIL, 131 UNSUPPORTED, 8 DEPRECATED, 0 BLOCKED** |

---

## 2. Resultado Integral da Suíte de Testes e Clippy (`--locked`)

Comandos executados com tratamento estrito de warnings como erro em **2026-11-30**:

```bash
RUSTFLAGS="-D warnings" cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTFLAGS="-D warnings" cargo build --release --workspace --locked
```

- **Testes:** **`336 passed, 0 failed, 1 ignored`** (`report_real_mdf_pages` em `cassql-backup`, ativado sob demanda via `CASSQL_MDF_FIXTURES`), **`0 doc-tests`**, **`0 Rust warnings`** (exit `0`).
- **Clippy (`--all-targets -- -D warnings`):** **`PASS`** (**0 warnings**, exit `0`).
- **Build Release Windows x64 MSVC:** **`PASS`** (**0 warnings Rust**, tempo: `1m 17s`):
  - `target\release\cassql.exe`: **14.755.328 bytes** (~14,1 MiB)
  - `target\release\cassql-cli.exe`: **6.565.888 bytes** (~6,3 MiB)

### 2.1. Contagem Exata por Crate / Alvo de Teste (24 Suítes)

| # | Crate / Alvo | Testes Passados | Falhas | Ignorados | Warnings |
| :-: | :--- | :---: | :---: | :---: | :---: |
| 1 | `cassql-core` | 6 | 0 | 0 | 0 |
| 2 | `cassql-types` | 14 | 0 | 0 | 0 |
| 3 | `cassql-funcs` | 11 | 0 | 0 | 0 |
| 4 | `cassql-storage` | 18 | 0 | 0 | 0 |
| 5 | `cassql-wal` | 6 | 0 | 0 | 0 |
| 6 | `cassql-txn` | 23 | 0 | 0 | 0 |
| 7 | `cassql-catalog` | 12 | 0 | 0 | 0 |
| 8 | `cassql-sql-lexer` | 15 | 0 | 0 | 0 |
| 9 | `cassql-sql-parser` | 48 | 0 | 0 | 0 |
| 10 | `cassql-sql-bind` | 8 | 0 | 0 | 0 |
| 11 | `cassql-plan` | 8 | 0 | 0 | 0 |
| 12 | `cassql-exec` | 45 | 0 | 0 | 0 |
| 13 | `cassql-tds` | 25 | 0 | 0 | 0 |
| 14 | `cassql-net` | 9 | 0 | 0 | 0 |
| 15 | `cassql-auth` | 12 | 0 | 0 | 0 |
| 16 | `cassql-crypto` | 6 | 0 | 0 | 0 |
| 17 | `cassql-backup` | 23 | 0 | 1 | 0 |
| 18 | `cassql-agent` | 8 | 0 | 0 | 0 |
| 19 | `cassql-admin` | 6 | 0 | 0 | 0 |
| 20 | `cassql-platform` | 6 | 0 | 0 | 0 |
| 21 | `cassql-diag` | 4 | 0 | 0 | 0 |
| 22 | `cassql-server` (unit) | 7 | 0 | 0 | 0 |
| 23 | `cassql-server` (`tests/integration_e2e.rs`) | 6 | 0 | 0 | 0 |
| 24 | `cassql-cli` | 10 | 0 | 0 | 0 |
| | **TOTAL DO WORKSPACE** | **336** | **0** | **1** | **0** |

---

## 3. Smoke Tests Ao Vivo no Binário Release (10/10 PASS)

Executados em **2026-11-30** contra o novo `target\release\cassql.exe` e `target\release\cassql-cli.exe` em porta descartável (`14500`, diretório temporário externo ao repositório, porta `1433` e LocalDB intocados):

| # | Verificação Ao Vivo | Resultado | Evidência |
| :-: | :--- | :---: | :--- |
| 1 | Recusa de startup em `0.0.0.0` com senha padrão de bootstrap `sa` | **PASS** | Processo encerrou com exit não-zero e mensagem explícita exigindo `CASSQL_SA_PASSWORD`. |
| 2 | Bind padrão seguro `127.0.0.1` | **PASS** | Confirmado via `Get-NetTCPConnection` escutando exclusivamente em `127.0.0.1`. |
| 3 | `RUST_LOG=debug` + gravação real em `<log_dir>\cassql.log` | **PASS** | `cassql.log` gravado em disco (3.941 bytes) contendo registros `DEBUG`. |
| 4 | `cassql-cli service-config --os linux` | **PASS** | Gerou unit `systemd` válida (`User=cassql`, `LimitNOFILE=16384`, `EnvironmentFile`). |
| 5 | `cassql-cli service-config --os windows` | **PASS** | Incluiu nota explícita de transparência sobre WinSW/NSSM e Erro 1053 em `sc.exe` puro. |
| 6 | `cassql-cli query` com `CASSQL_PASSWORD` (sem `--password`) + `--file` | **PASS** | Autenticou via variável de ambiente e executou script `.sql` externo. |
| 7 | TLS 8.0 ponta a ponta com `--tls --trust-server-cert` | **PASS** | Handshake TDS 8.0 Strict (ALPN `tds/8.0`) concluído com CA/Leaf OpenSSL (`IP:127.0.0.1,DNS:localhost`). |
| 8 | TLS 8.0 ponta a ponta com `--tls --ca-cert ca.pem` | **PASS** | Validação estrita da cadeia CA aprovada. |
| 9 | TLS 8.0 rejeição de CA não confiável sem flags de confiança | **PASS** | Conexão recusada corretamente quando `--ca-cert` e `--trust-server-cert` foram omitidos. |
| 10 | Conectividade `sqlcmd` (Microsoft ODBC Driver 17) | **PASS** | Executou DDL, DML e `SELECT` limpo contra o novo binário release. |

---

## 4. Validação Ao Vivo das Correções da Seção 12 (11/11 PASS)

Todos os 11 cenários da Seção 12 foram verificados ao vivo no novo binário release em **2026-11-30**:

| # | Recurso / Correção | Resultado | Verificação Comprovada |
| :-: | :--- | :---: | :--- |
| 1 | `PIVOT` direto sobre tabela física | **PASS** | Executado sem exigir subquery derivada. |
| 2 | `UNPIVOT` direto sobre tabela física | **PASS** | Executado diretamente sobre tabela física/qualificada. |
| 3 | `PARSE('1.234,56' AS decimal(10,2) USING 'pt-BR')` | **PASS** | Retornou `1234.56` com separadores de milhar e decimal `pt-BR`. |
| 4 | `PARSE('25/12/2026' AS date USING 'pt-BR')` | **PASS** | Interpretou formato estrito `dd/MM/yyyy` (`2026-12-25`). |
| 5 | `TRY_PARSE` com entrada inválida | **PASS** | Retornou `NULL` sem erro; `PARSE` inválido retorna erro SQL `9819`. |
| 6 | `CAST(datetime AS float)` e inverso `CAST(float AS datetime)` | **PASS** | Conversão bidirecional exata em dias desde `1900-01-01 00:00:00`. |
| 7 | `RESTORE HEADERONLY` — `HasBackupChecksums` | **PASS** | `False` quando `BACKUP` omite `WITH CHECKSUM`; `True` quando especificado. |
| 8 | Banco em `RESTRICTED_USER` | **PASS** | Login sem `sysadmin`/`db_owner` rejeitado com **`Msg 18456, State 38`** (não `4060`). |
| 9 | `@@CONNECTIONS` ao vivo | **PASS** | Incremento verificado ao vivo entre conexões (`22 -> 25`). |
| 10 | `LOGINPROPERTY('<login>', 'IsLocked')` | **PASS** | Refletiu transição real `0 -> 1` após falhas sob `CHECK_POLICY = ON`. |
| 11 | `CREATE / ALTER WITH NAME / DROP SERVER ROLE` | **PASS** | Ciclo completo de server role customizada persistido e validado. |

---

## 5. Auditoria Completa de 462 Comandos T-SQL — Seção 14 (100% de Cobertura)

Em **2026-11-30**, o inventário completo de **462 comandos T-SQL** foi executado em duas fases independentes contra instâncias descartáveis na porta `14500` (verificando o efeito real em cada comando para eliminar falsos `PASS`):

### 5.1. Evolução Fase 1 → Fase 2 (Pós-Correções)

| Status | Fase 1 (Pré-Correções) | Fase 2 (Binário Release Final) | Delta |
| :--- | :---: | :---: | :---: |
| **`PASS`** | 232 (50,22%) | **247 (53,46%)** | **+15** |
| **`PARTIAL`** | 78 (16,88%) | **76 (16,45%)** | **-2** |
| **`FAIL`** | 13 (2,81%) | **0 (0,00%)** | **-13 (100% zerados!)** |
| **`UNSUPPORTED`** | 131 (28,35%) | **131 (28,35%)** | 0 |
| **`DEPRECATED`** | 8 (1,73%) | **8 (1,73%)** | 0 |
| **`BLOCKED`** | 0 (0,00%) | **0 (0,00%)** | 0 |
| **TOTAL** | **462** | **462 (100%)** | — |

Os **13 `FAIL` genuínos** identificados na Fase 1 (`ON UPDATE CASCADE`, `ON UPDATE SET NULL`, `ON UPDATE SET DEFAULT`, `ON UPDATE NO ACTION`, `ALTER SCHEMA ... TRANSFER`, `SET TEXTSIZE` / `@@TEXTSIZE`, `CHECKPOINT`, `DROP MASTER KEY`, `CLOSE ALL SYMMETRIC KEYS`, `CREATE SERVER ROLE`, `DROP SERVER ROLE`, `IS DISTINCT FROM`, `IS NOT DISTINCT FROM`), além de `PIVOT`/`UNPIVOT` em tabelas físicas, foram integralmente corrigidos e revalidados como **`PASS`** na Fase 2.

### 5.2. Placar Final por Categoria (462 Comandos)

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

## 6. Demonstração Ponta a Ponta (Testes A – J) e Drivers Reais

| Teste | Escopo | Status | Evidência Real |
| :---: | :--- | :---: | :--- |
| **A** | Handshake MS-TDS e Autenticação (`PreLogin` → `Login7`) | **PASS** | `e2e_test_a_tds_auth_and_handshake`: ofuscação de senha, `LOGINACK`, `ENVCHANGE`, `INFO(5701)` e rejeição `18456`. |
| **B** | Conexão e execução via drivers externos oficiais | **PASS** *(5 drivers)* / **PARCIAL** *(sem instância licenciada SQL Server para diff)* | Validados ao vivo: **SSMS 19/20 + SMO `172.64.0` + `Microsoft.Data.SqlClient 6.0.1`**, **DBeaver `mssql-jdbc-13.2.1`** (42/42 PASS), **`sqlcmd`/ODBC 17** (462 comandos), **unixODBC** e **FreeTDS**. |
| **C** | Backup nativo `.bak` MTF 1.0 com compressão e checksum | **PASS** | `e2e_test_c_h_backup_and_restore_mtf_roundtrip` + verificação `HasBackupChecksums` exata. |
| **D** | DQL/DML/DDL, Constraints, Índices e Views de Sistema via TDS TCP | **PASS** | `e2e_test_d_f_dql_dml_ddl_constraints_indexes_and_system_views` + `ON UPDATE *` e `ALTER SCHEMA TRANSFER`. |
| **E** | Stored Procedures, Triggers, `TRY`/`CATCH` e TDS `RPC (0x03)` | **PASS** | `e2e_test_e_stored_procedures_triggers_try_catch_and_tds_rpc`. |
| **F** | Consultas analíticas, catálogos de sistema e `DBCC CHECKDB` | **PASS** | CTEs recursivas, Window Functions, `FOR JSON PATH`, 80+ views `sys.*` e `DBCC CHECKDB`. |
| **G** | Persistência completa após restart do servidor | **PASS** | `e2e_test_g_restart_persistence`: logins, tabelas, índices, procs e triggers preservados. |
| **H** | Restauração ponta a ponta de `.bak` em diretório limpo | **PASS** *(casSQL MTF)* / **BLOQUEADO** *(`.bak` oficial externo)* | Round-trip completo `casSQL <-> casSQL` aprovado; restauração de `.bak` externo oficial Microsoft SQL Server permanece bloqueada por ausência de amostra oficial e suporte a `MQDA` proprietário. |
| **I** | Clientes reais (.NET `SqlClient`/SMO, JDBC DBeaver, ODBC `sqlcmd`/unixODBC, FreeTDS) | **PASS** | 5 pilhas clientes externas validadas ponta a ponta contra o servidor real. |
| **J** | Concorrência TCP, Rollback/Savepoint ACID e Crash Recovery WAL (DML + DDL) | **PASS** | `e2e_test_j_concurrency_acid_rollback_savepoint_and_crash_recovery` + `test_transactional_ddl_wal_crash_recovery_create_and_drop_table`. |

---

## 7. Auditoria de Segurança, Hardening e Remediações

Além dos **11 achados de Code Review** remediados em 2026-11-24 (fatiamento UTF-8 em `datetime.rs` e `json_xml_funcs.rs`, overflow em `dateadd`/`math_funcs`/`rpc.rs`/`mtf.rs`, limites anti-OOM de 16 MiB em `REPLICATE`/`SPACE` e 64 MiB em `read_packet_async`, durabilidade `sync_all()` no `BufferPool` e `BackupCrypto` PBKDF2 100k + escrita atômica), a auditoria de prontidão comunitária (**2026-11-30**) aplicou e validou os seguintes controles:

1. **Defaults seguros de rede e credenciais:** `ServerConfig::default().listen_addr` alterado para `127.0.0.1`; `cassql` recusa iniciar fora de loopback usando senha padrão de bootstrap; removida credencial fixa `123456` e `0.0.0.0` de `run.ps1`.
2. **Proteção anti-Slowloris (`cassql-net`):** timeouts de **30 s** no handshake (`peek`, TLS, PreLogin, Login7) e **600 s** de inatividade pós-autenticação com liberação garantida do semáforo (com teste unitário dedicado).
3. **Estabilidade de memória e pilha:** pilha Tokio reduzida de 256 MiB para **16 MiB** combinada com guarda de profundidade de recursão (`MAX_EVAL_EXPR_DEPTH = 256`, erro SQL `8631`) em `cassql-exec/src/eval.rs`.
4. **Zero `unsafe` no motor SQL:** eliminados os 2 blocos `unsafe` (`*const Query`) de `crates/cassql-exec/src/sec.rs`; restam apenas os 2 `write_volatile` defensivos de `zeroize_bytes` em `cassql-auth` e `cassql-crypto`.
5. **Observabilidade e configuração reais:** `RUST_LOG` efetivamente honrado, logs persistidos em `<log_dir>/cassql.log`, `ServerConfig::load` com erro explícito em JSON malformado e `buffer_pool_pages` efetivamente conectado ao `BufferPool`.
6. **Higiene e governança open-source:** `.gitignore` endurecido (protegendo `casdata/`, `*.db`, `*.bak`, `security.json`, `smk.kek`, `.env`, `*.pem`, `*.key`), `LICENSE` (MIT), `README.md`, `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `CHANGELOG.md`, `Dockerfile` (usuário não-root `cassql`), `docker-compose.yml` e pipelines GitHub Actions (`ci.yml` e `release.yml`).

---

## 8. Limitações Abertas Transparentemente Registradas

1. **Restauração de `.bak` externos oficiais do Microsoft SQL Server (`B2/B3`):** o decodificador de páginas 8 KB foi validado em `.mdf` de sistema, mas restauração completa de `.bak` oficiais externos com streams `MQDA` comprimidos/criptografados e reconstrução de `sys.sysschobjs` permanece fora do escopo da `v0.1.0`.
2. **Precisão de `datetime2(7)`:** o armazenamento interno `SqlValue::DateTime(i64)` opera em microssegundos (6 dígitos fracionários); a 7ª casa decimal (100 ns) é truncada na leitura e emitida como `0` para preservar contratos binários de storage, backup e TDS.
3. **Tipos wire TDS 2025:** `json` e `vector(n)` são validados no motor, mas trafegados atualmente como fallback textual (sem tokens nativos `JSONTYPE 0xF4` / `VECTORTYPE 0xF5`).
4. **Escalabilidade em grandes volumes:** `indexes.json` é carregado em memória e o catálogo utiliza `Mutex` global; indicado hoje como release **Alpha / Beta** (não recomendado para produção crítica).
5. **Recursos Enterprise fora da `v0.1.0`:** Always On Availability Groups, Replication, Mirroring, Log Shipping automático, SQL CLR, Service Broker, Linked Servers, MSDTC, In-Memory OLTP, Columnstore físico, Full-Text Search, Spatial (`GEOGRAPHY`/`GEOMETRY`), `HIERARCHYID`, MARS, BulkLoadBCP, SSPI/Kerberos/Entra ID, TDE transparente de páginas, Always Encrypted, RLS/DDM e SCM nativo do Windows (usar WinSW/NSSM).
