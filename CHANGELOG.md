# Changelog

Todas as alterações relevantes do **casSQL** serão documentadas neste arquivo.

O formato segue [Keep a Changelog](https://keepachangelog.com/pt-BR/1.1.0/) e o projeto adota [Versionamento Semântico](https://semver.org/lang/pt-BR/).

---

## [0.1.0] - 2026-11-30

Primeira versão pública (**Alpha / Beta**) do **casSQL**, motor de banco de dados relacional nativo em Rust compatível com protocolo MS-TDS e T-SQL do Microsoft SQL Server.

**Métricas Verificadas da Release (2026-11-30):** 23 crates (67 arquivos `.rs`, **107.209 LOC**), **336 testes passando** (0 falhas, 1 ignorado), **0 warnings de compilação (`RUSTFLAGS="-D warnings"`)**, **0 warnings de Clippy (`--all-targets -- -D warnings`)**, apenas **2 blocos `unsafe`** no workspace (ambos `write_volatile` para zeroização; 0 em `cassql-exec`), **21 dependências externas** travadas em `Cargo.lock` e **247 PASS / 76 PARTIAL / 0 FAIL** na auditoria real de 462 comandos T-SQL.

### Adicionado

- **Workspace Modular (23 Crates, 21 Dependências Externas):**
  - 21 bibliotecas internas (`cassql-core`, `cassql-types`, `cassql-funcs`, `cassql-storage`, `cassql-wal`, `cassql-txn`, `cassql-catalog`, `cassql-sql-lexer`, `cassql-sql-parser`, `cassql-sql-bind`, `cassql-plan`, `cassql-exec`, `cassql-tds`, `cassql-net`, `cassql-auth`, `cassql-crypto`, `cassql-backup`, `cassql-agent`, `cassql-admin`, `cassql-platform`, `cassql-diag`) e 2 binários executáveis (`cassql` e `cassql-cli`).
- **Protocolo MS-TDS 7.4 / 8.0 e Rede (`cassql-tds`, `cassql-net`):**
  - Framing multi-pacote, `PreLogin`, `Login7` (ofuscação de senha XOR `0xA5` + troca de nibbles), `SQL Batch`, `RPC` (`sp_executesql`, `sp_prepare`/`sp_execute`/`sp_prepexec`/`sp_unprepare`), `TransactionManager` e `Attention`.
  - Suporte nativo a **TLS via `rustls` / `tokio-rustls`**: MS-TDS 7.4 PreLogin-encapsulated TLS e **TDS 8.0 Strict TLS** (ALPN `tds/8.0`, detecção automática pelo byte `0x16` na mesma porta TCP).
  - Compatibilidade validada ao vivo com **5 pilhas clientes externas**: **SSMS 19 / 20 + Microsoft SMO (`172.64.0`) + `Microsoft.Data.SqlClient` (`6.0.1`)**, **DBeaver (`mssql-jdbc` 13.2.1 — 42/42 PASS)**, **`sqlcmd` / ODBC Driver 17** (462 comandos T-SQL), **unixODBC (`isql`)** e **FreeTDS (`tsql`)**.
- **Motor T-SQL, Tipos e Catálogos (`cassql-sql-*`, `cassql-types`, `cassql-funcs`, `cassql-exec`, `cassql-catalog`):**
  - DQL (**51/51 PASS** na auditoria): `SELECT`, joins, `APPLY`, subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `GROUP BY`/`HAVING`, `TOP`, `OFFSET ... FETCH`, Window Functions, CTEs simples e recursivas, **`IS [NOT] DISTINCT FROM`** (semântica estrita 2VL), **`PIVOT`/`UNPIVOT`** sobre tabelas físicas e subqueries, `FOR JSON PATH` e `FOR XML`.
  - DML e DDL multi-database: `INSERT`/`UPDATE`/`DELETE` com `OUTPUT`, `SELECT INTO`, `INSERT EXEC`, `MERGE`, `TRUNCATE`, `DATABASE`, `SCHEMA`, **`ALTER SCHEMA ... TRANSFER`**, `TABLE`, `INDEX`, `VIEW`, `PROCEDURE`, `FUNCTION`, `TRIGGER`, `SEQUENCE`, `SYNONYM`, **`CREATE`/`ALTER WITH NAME`/`DROP SERVER ROLE`** e `sp_rename` atômico sem corrida concorrente.
  - Integridade referencial completa em `FOREIGN KEY`: ações **`ON DELETE`** e **`ON UPDATE` (`CASCADE`, `SET NULL`, `SET DEFAULT`, `NO ACTION`)** com rollback atômico em `UPDATE` e `MERGE`.
  - Runtime procedural e cursores (**37/37 PASS**): `DECLARE`, `SET`, **`SET TEXTSIZE`/`@@TEXTSIZE`**, `IF`/`ELSE`, `WHILE`, `WAITFOR`, `BEGIN TRY`/`CATCH`, `THROW`, `RAISERROR`, cursores scroll, tabelas temporárias `#tmp`, parâmetros `OUTPUT`.
  - Sistema de tipos SQL Server (`Decimal` até precisão 38, `MONEY`, datas/horários, collations, 3VL, **`CAST(datetime AS float/real)`** bidirecional, **`PARSE`/`TRY_PARSE` com suporte a culturas** `pt-BR`/`de-DE`/`en-US`/etc.) e validação inicial de `json`, `vector(n)` e `VECTOR_DISTANCE`.
  - Mais de 80 views de catálogo `sys.*` / `INFORMATION_SCHEMA.*`, DMVs vivas (`sys.dm_exec_*`, `sys.dm_tran_locks`), **`@@CONNECTIONS`** ao vivo e **`LOGINPROPERTY(..., 'IsLocked')`**.
- **Armazenamento, WAL ARIES e Concorrência ACID (`cassql-storage`, `cassql-wal`, `cassql-txn`):**
  - Páginas fixas de 8 KB com checksum CRC32 obrigatório, Buffer Pool LRU configurável (`ServerConfig.buffer_pool_pages` conectado via `Engine::open_with_buffer_pool`), overflow LOB (> 7.000 B) e índices B-Tree.
  - WAL sequencial com CRC32, reparo de cauda (`repair_tail`), comando **`CHECKPOINT [duration]`** e recuperação ARIES cobrindo DML e **DDL transacional** (`CREATE TABLE`/`DROP TABLE`).
  - 6 níveis de isolamento do SQL Server, 12 modos de lock, escalonamento, detector de deadlocks (`1205`) e MVCC (`3960`).
- **Backup e Restore MTF 1.0 (`cassql-backup`):**
  - Leitor/escritor binário MTF 1.0 (`.bak`) para `BACKUP DATABASE`/`BACKUP LOG` e `RESTORE DATABASE`/`LOG`/`HEADERONLY`/`FILELISTONLY`/`LABELONLY`/`VERIFYONLY` com `COMPRESSION` (gzip), `CHECKSUM`/`NO_CHECKSUM` padrão SQL Server (refletido fielmente em `HasBackupChecksums`), `INIT`/`NOINIT`, `MOVE`, `REPLACE`, `NORECOVERY`/`RECOVERY` e criptografia AES-256-GCM (`BackupCrypto`).
  - Decodificador binário de páginas SQL Server de 8 KB (`sql_page.rs`) validado contra páginas reais de `.mdf` de sistema.
- **Administração, SQL Agent, CLI e Plataforma (`cassql-admin`, `cassql-agent`, `cassql-platform`, `cassql-cli`):**
  - SQL Agent (`msdb`) com jobs multi-step, agendas, histórico, alertas, operadores e despacho T-SQL `msdb.dbo.sp_*`.
  - `DBCC CHECKDB`, `sp_configure`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename`, `sp_getapplock`/`sp_releaseapplock`.
  - `ServerConfig::load` com validação estrita de JSON, suporte real a `RUST_LOG` e gravação simultânea de logs em stderr e `<log_dir>/cassql.log`.
  - Suporte nativo a serviço **Linux `systemd`** (`SystemdServiceSpec` + `cassql-cli service-config --os linux`) e nota transparente sobre wrapper WinSW/NSSM no Windows (`--os windows`).
  - `cassql-cli query` aprimorado com `CASSQL_PASSWORD` (sem exigir `--password` na linha de comando), `--file <PATH>` (UTF-8 com/sem BOM) e **TDS 8.0 Strict TLS** (`--tls`, `--ca-cert`, `--trust-server-cert`).
- **Distribuição, Containers e Governança Open-Source:**
  - `LICENSE` (MIT), `README.md`, `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `CHANGELOG.md`, `config.example.json` e `.env.example`.
  - `Dockerfile` multi-stage (usuário não-root `cassql`) e `docker-compose.yml` com bind `127.0.0.1:1433:1433` e exigência explícita de `CASSQL_SA_PASSWORD`.
  - Workflows GitHub Actions (`.github/workflows/ci.yml` em Linux/macOS/Windows e `.github/workflows/release.yml` com artefatos e checksums SHA-256) e templates de Issue/PR em Português do Brasil.
  - Metadados completos (`license`, `authors`, `description`, `readme`, `keywords`, `categories`) nos manifestos Cargo dos 23 pacotes.

### Segurança

- Alterado o endereço de escuta padrão (`ServerConfig::default().listen_addr`) de `0.0.0.0` para `127.0.0.1`.
- Endurecido o bootstrap de `sa`: o servidor recusa iniciar em interfaces não-loopback utilizando a senha padrão de bootstrap, exigindo `CASSQL_SA_PASSWORD` (ou alteração explícita) e emitindo aviso alto em loopback.
- Removida credencial fixa `123456` e bind `0.0.0.0` do script `run.ps1`, passando a exigir `$env:CASSQL_SA_PASSWORD` e escutar em `127.0.0.1` por padrão.
- Adicionados timeouts de handshake (30 s para `peek`/TLS/PreLogin/Login7) e inatividade (600 s) em `cassql-net` contra ataques Slowloris.
- Adicionada guarda de profundidade de recursão (`MAX_EVAL_EXPR_DEPTH = 256`, erro SQL `8631`) em `cassql-exec/src/eval.rs` e reduzida a reserva de pilha das threads Tokio de 256 MiB para 16 MiB.
- Removidos os 2 blocos `unsafe` evitáveis de `cassql-exec/src/sec.rs` (0 `unsafe` no motor SQL).
- Corrigido acesso a bancos `RESTRICTED_USER` para retornar erro autêntico **`18456` (State 38)** a logins não autorizados.
- Implementados **`DROP MASTER KEY`** (com checagem de dependências DMK em `KeyHierarchy::drop_database_master_key`) e **`CLOSE ALL SYMMETRIC KEYS`**.
- Ativadas regras completas em `.gitignore` para impedir versionamento acidental de dados em runtime (`casdata/`, `*.db`, `*.bak`), chaves/segredos (`security.json`, `smk.kek`, `.env`, `*.pem`, `*.key`) e logs locais.
- Autenticação PBKDF2-HMAC-SHA256 (100k iterações, salt 16 B `OsRng`, comparação em tempo constante), lockout (5 tentativas / 300 s), hierarquia SMK/DMK em AES-256-GCM e auditoria JSONL sem vazamento de credenciais.

### Limitações Conhecidas

- Estágio **Alpha / Beta**: não recomendado ainda para cargas críticas de produção.
- Restauração ponta a ponta de arquivos `.bak` oficiais gerados externamente pelo Microsoft SQL Server (streams `MQDA` comprimidos/criptografados e reconstrução de `sys.sysschobjs`) permanece fora do escopo validado na `v0.1.0`.
- `datetime2(7)` armazena internamente em microssegundos (6 casas decimais; a 7ª casa de 100 ns é truncada na leitura e emitida como `0`).
- Escalabilidade de índices em memória (`indexes.json`) e coordenação global do catálogo por `Mutex`.
- Recursos Enterprise não implementados na `v0.1.0`: Always On Availability Groups, Replication, Mirroring, Log Shipping automático, SQL CLR, Service Broker, Linked Servers, MSDTC, In-Memory OLTP, Columnstore físico, Full-Text Search, tipos espaciais (`GEOGRAPHY`/`GEOMETRY`), `HIERARCHYID`, MARS, BulkLoadBCP, Kerberos/SSPI/Entra ID, TDE transparente de páginas, Always Encrypted, RLS/DDM e tokens wire nativos `JSONTYPE 0xF4`/`VECTORTYPE 0xF5`.
- No Windows, `cassql.exe` é binário de console e requer wrapper (WinSW/NSSM) para execução como Serviço Windows.
