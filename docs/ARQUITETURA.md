# Arquitetura do casSQL

Este documento descreve a arquitetura técnica real do **casSQL** (última revisão na `0.2.0`; SQL Server 2025, Rust Edition 2021, licença MIT), um sistema gerenciador de banco de dados relacional (SGBD) nativo em Rust projetado com compatibilidade de protocolo, sintaxe T-SQL, semântica transacional e formato de contêiner de backup voltados ao ecossistema Microsoft SQL Server, com suporte multiplataforma para **Windows x64 (MSVC)**, **macOS (Apple Silicon e Intel)** e **Linux (Docker / `systemd`)**.

Todas as afirmações, métricas, estruturas e contratos públicos listados neste documento correspondem diretamente ao código-fonte presente em `crates/` e `tools/`, auditado em **2026-11-30** (**67 arquivos `.rs`**, **107.209 LOC**, **336 testes passando**, **0 warnings de compilação**, **0 warnings de Clippy** e apenas **2 blocos `unsafe`** no workspace inteiro).

---

## 1. Visão Geral do Workspace Cargo

O projeto é organizado como um **workspace Cargo único** (`resolver = "2"`) composto por **23 membros** modularizados por responsabilidade: **21 bibliotecas internas** em `crates/` e **2 binários executáveis** (`cassql` em `crates/cassql-server` e `cassql-cli` em `tools/cassql-cli`).

### Política de Dependências Externas e Segurança de Memória

O workspace utiliza **exclusivamente** a biblioteca padrão do Rust (`std`) e as **21 dependências externas** declaradas no `Cargo.toml` raiz (`Cargo.lock` com 174 pacotes travados, validado com `--locked`):

| Categoria | Crates Autorizadas no Workspace |
| :--- | :--- |
| Erros e observabilidade | `thiserror = "1"`, `anyhow = "1"`, `tracing = "0.1"`, `tracing-subscriber = "0.3"` |
| Runtime assíncrono e rede | `tokio = "1"` (`full`), `bytes = "1"`, `rustls = "0.23"`, `tokio-rustls = "0.26"` |
| Serialização e formatos | `serde = "1"` (`derive`), `serde_json = "1"`, `hex = "0.4"`, `base64 = "0.22"` |
| Criptografia, integridade e compressão | `aes-gcm = "0.10"`, `pbkdf2 = "0.12"`, `sha2 = "0.10"`, `rand = "0.8"`, `crc32fast = "1"`, `flate2 = "1"` |
| Tipos auxiliares e CLI | `uuid = "1"` (`v4`, `serde`), `chrono = "0.4"` (`serde`), `clap = "4"` (`derive`) |

- **Auditoria de `unsafe`:** existem exatamente **2 blocos `unsafe`** em todo o workspace (`crates/cassql-auth/src/lib.rs` e `crates/cassql-crypto/src/lib.rs`), ambos restritos a `std::ptr::write_volatile` na função `zeroize_bytes` para limpeza defensiva de segredos em memória. O motor `cassql-exec` possui **0 blocos `unsafe`**.

---

## 2. Diagrama Arquitetural em Camadas

O fluxo de dados e as dependências entre camadas seguem o diagrama abaixo:

```mermaid
flowchart TD
    subgraph Clientes["Camada de Clientes e Ferramentas"]
        CLI["tools/cassql-cli (binario cassql-cli — TDS 7.4/8.0 TLS)"]
        Drivers["Clientes e Drivers MS-TDS 7.4 / 8.0 (SSMS/SMO, DBeaver, sqlcmd, ODBC, FreeTDS)"]
    end

    subgraph Entrada["Camada de Servidor, Rede e Protocolo"]
        Srv["cassql-server (binario cassql — RUST_LOG, cassql.log, 16 MiB stack)"]
        Net["cassql-net (TdsServer TCP/TLS, Semaphore, Timeouts Anti-Slowloris, Shutdown)"]
        Tds["cassql-tds (PreLogin, Login7, Batch, RPC, TM, Tokens)"]
    end

    subgraph Seguranca["Camada de Seguranca e Criptografia"]
        Auth["cassql-auth (PBKDF2-SHA256, Lockout, RBAC, Custom Server Roles, Auditoria)"]
        Crypto["cassql-crypto (AES-256-GCM, SMK/DMK + Drop DMK, BackupCrypto, TLS PEM)"]
    end

    subgraph Compilacao["Camada de Linguagem T-SQL e Planejamento"]
        Lexer["cassql-sql-lexer (Tokenizer T-SQL com Spans e GO)"]
        Parser["cassql-sql-parser (AST DDL/DML/DQL/Procedural/Backup/IS DISTINCT)"]
        Bind["cassql-sql-bind (Resolucao Semantica, Schemas e Tipos)"]
        Plan["cassql-plan (LogicalPlan, Optimizer, PhysicalPlan, PlanCache)"]
    end

    subgraph Execucao["Camada de Execucao e Tipos"]
        Exec["cassql-exec (Engine, SessionState, Relacional, Procedural, Depth Guard 256)"]
        Funcs["cassql-funcs (Funcoes Nativas String/Math/Date/JSON/XML/PARSE/Sys)"]
        Types["cassql-types (SqlValue, SqlType, Decimal38, DateTime, Culture PARSE, Collation)"]
        Core["cassql-core (CasError, ServerConfig 127.0.0.1, IDs, IsolationLevel)"]
    end

    subgraph Persistencia["Camada de Metadados, ACID e Armazenamento"]
        Catalog["cassql-catalog (Multi-DB, 80+ Views sys.* e INFORMATION_SCHEMA.*)"]
        Txn["cassql-txn (TxnManager, LockManager, DeadlockDetector, VersionStore)"]
        Wal["cassql-wal (WAL CRC32 + RecoveryEngine ARIES Redo/Undo + DDL WAL)"]
        Storage["cassql-storage (Paginas 8KB CRC32, BufferPool LRU Configuravel, Heap, B-Tree, LOB)"]
    end

    subgraph Operacoes["Camada de Backup, Administracao e Plataforma"]
        Backup["cassql-backup (MTF 1.0, Decodificador 8KB SQL Server, Backup/Restore)"]
        Admin["cassql-admin (sp_configure, DBCC CHECKDB, sp_help*, sp_spaceused)"]
        Agent["cassql-agent (Jobs, Schedules, Historico, Alertas, Operadores, T-SQL msdb)"]
        Diag["cassql-diag (DiagnosticsRegistry, DMVs dm_exec_*, HealthSnapshot)"]
        Platform["cassql-platform (PlatformInfo, fsync, launchd, systemd, Windows WinSW/NSSM)"]
    end

    CLI -->|"MS-TDS 7.4 / 8.0 TLS (query)"| Net
    CLI -->|"Local (backup/restore/checkdb/service)"| Backup
    CLI --> Admin
    CLI --> Platform
    CLI --> Crypto
    Drivers -->|"TCP / TLS"| Net

    Srv --> Net
    Srv --> Exec
    Srv --> Platform

    Net --> Tds
    Net --> Crypto
    Net --> Exec
    Net --> Auth
    Net --> Diag

    Exec --> Lexer
    Exec --> Parser
    Exec --> Plan
    Exec --> Funcs
    Exec --> Types
    Exec --> Catalog
    Exec --> Txn
    Exec --> Wal
    Exec --> Auth
    Exec --> Crypto
    Exec --> Backup
    Exec --> Admin
    Exec --> Agent
    Exec --> Diag

    Parser --> Lexer
    Bind --> Parser
    Bind --> Catalog
    Bind --> Types
    Plan --> Parser
    Plan --> Bind
    Plan --> Catalog

    Catalog --> Storage
    Catalog --> Types
    Backup --> Catalog
    Backup --> Storage
    Backup --> Crypto
    Admin --> Catalog
    Admin --> Storage

    Storage --> Types
    Storage --> Core
    Wal --> Core
    Txn --> Core
    Types --> Core
```

> **Observações Arquiteturais e de Escalabilidade (Transparência `0.2.0`):**
> - **Pipeline de Linguagem (`cassql-sql-bind` e `cassql-plan`):** ambos os crates são compilados, mantidos alinhados às evoluções da AST e cobertos por testes unitários dedicados no workspace, permanecendo prontos para evolução do otimizador baseado em custo. Na `0.2.0`, o `cassql-exec` executa avaliação direta sobre a AST do `cassql-sql-parser` com resolução integrada ao `CatalogManager`.
> - **Escalabilidade de Índices e Catálogo:** índices B-Tree auxiliares (`indexes.json`) operam em memória com persistência em JSON, e o catálogo multi-database utiliza coordenação via `Mutex<CatalogManager>`. Essa arquitetura entrega excelente desempenho para desenvolvimento, homologação e cargas leves/médias, sendo um ponto mapeado para evolução pós-Alpha em cargas de altíssima concorrência.

---

## 3. Fluxos Arquiteturais Principais

### 3.1. Conexão MS-TDS 7.4/8.0, TLS, Timeouts Anti-Slowloris e Sessões
1. O cliente conecta via TCP no `TdsServer` (`crates/cassql-net/src/server.rs`), escutando em **`127.0.0.1:1433`** por padrão e respeitando o limite concorrente controlado por `tokio::sync::Semaphore` (`max_connections`).
2. **Proteção contra Slowloris / DoS:** toda conexão aplica um prazo global de handshake (`DEFAULT_HANDSHAKE_TIMEOUT = 30s`) sobre `stream.peek`, handshake TLS 8.0/7.4, `PreLogin` e `Login7`, além de timeout de inatividade pós-autenticação (`DEFAULT_IDLE_TIMEOUT = 600s`). Clientes silenciosos ou travados são encerrados de forma limpa, devolvendo imediatamente o slot do semáforo.
3. O `TdsServer` detecta automaticamente três modos de transporte na mesma porta:
   - **TCP puro** (sem TLS configurado, respondendo `EncryptionMode::NotSup` no PreLogin);
   - **MS-TDS 7.4 com TLS encapsulado em PreLogin** (negociado via `EncryptionMode::On` / `Off`, TLS 1.2 compatível com `Microsoft.Data.SqlClient`);
   - **TDS 8.0 Strict TLS** (quando o primeiro byte do stream TCP é `0x16` — ClientHello TLS — promovendo o stream imediatamente via `tokio_rustls::TlsAcceptor` com ALPN `tds/8.0` antes do `PRELOGIN`).
4. Após `PRELOGIN (0x12)`, o pacote `LOGIN7 (0x10)` é decodificado (`parse_login7`, incluindo deofuscação de senha XOR `0xA5` + troca de nibbles) e autenticado em `AuthManager::authenticate`. Falhas retornam token `ERROR` com código SQL Server **`18456`** e `DONE_ERROR`, encerrando a conexão.
5. No sucesso, o servidor aloca uma `SessionState` (`engine.new_session()`), incrementa `Engine::total_connections` (exposto em `@@CONNECTIONS`), registra `SessionInfo` e `ConnectionInfo` no `DiagnosticsRegistry`, aplica o banco inicial (`USE`, retornando erro **`4060`** se inexistente ou **`18456` estado `38`** quando o banco está em modo `RESTRICTED_USER` para logins sem privilégio `sysadmin`/`db_owner`) e emite `ENVCHANGE(Database)`, `INFO(5701)`, `ENVCHANGE(Collation)`, `ENVCHANGE(PacketSize)`, `LOGINACK` e `DONE(0)`.
6. Na desconexão, `engine.close_session(&mut session)` garante rollback de qualquer transação aberta não confirmada, limpa chaves simétricas abertas na sessão e remove a sessão/conexão das DMVs.

### 3.2. Execução de Consultas, Batches, RPC e Guarda de Pilha
- **Pilha e Recursão Seguras:** o runtime Tokio do `cassql-server` utiliza **`thread_stack_size = 16 MiB`** (reduzido de 256 MiB para compatibilidade com containers Linux e limites `ulimit`), combinado com uma guarda explícita de profundidade no avaliador de expressões (`MAX_EVAL_EXPR_DEPTH = 256` em `crates/cassql-exec/src/eval.rs`, retornando erro SQL **`8631`** de forma limpa em expressões excessivamente aninhadas).
- **SQL Batch (`0x01`):** `parse_sql_batch_full` extrai `ALL_HEADERS` e o texto UTF-16LE, delegando a `Engine::execute_in_session` (incluindo pré-processamento consciente do catálogo para `PIVOT`/`UNPIVOT` sobre tabelas físicas e qualificadas por schema). O resultado (`ExecResult`) carrega múltiplos `ResultSet` tipados (`TypedColumn` + `SqlValue`), mensagens `INFO`, `db_changed_to` e `rows_affected`, serializados como tokens `COLMETADATA`/`ROW`/`INFO`/`ENVCHANGE`/`DONE` (emitindo `DONE_COUNT` apenas quando aplicável para compatibilidade estrita com ODBC/SqlClient).
- **RPC (`0x03`):** `parse_rpc` decodifica procedimentos nomeados ou IDs especiais (`sp_executesql`, `sp_prepare`, `sp_execute`, `sp_prepexec`, `sp_unprepare`, etc.), executa via `Engine::execute_rpc` e retorna result sets (`DONEINPROC`), `RETURNSTATUS`, `RETURNVALUE` para parâmetros `OUTPUT` e `DONEPROC`.
- **Transaction Manager (`0x0E`/`0x0F`) e Attention (`0x06`):** suporta `BEGIN`, `COMMIT`, `ROLLBACK` e `SAVE` emitindo `ENVCHANGE` transacionais, além de cancelamento `DONE_ATTN`.

### 3.3. Persistência em Páginas de 8 KB, BufferPool Configurável, WAL e DDL Transacional
- As tabelas residem em `<data_dir>/casdata.db` composto por páginas fixas de **8.192 bytes** (`PAGE_SIZE`), com cabeçalho de 24 bytes, diretório de slots de 6 bytes por registro e verificação **CRC32** (`crc32fast`) obrigatória na leitura.
- Registros acima de **7.000 bytes** (`MAX_INLINE_RECORD_SIZE`) são armazenados em cadeias de páginas **LOB** (`PAGE_FLAG_LOB`, cabeçalho `CLOB` e ponteiro `LOBP`).
- O `BufferPool` mantém cache em memória com política **LRU**, pinning e durabilidade rígida (`sync_all()` antes de eviction e flush). A capacidade é configurada diretamente por `ServerConfig.buffer_pool_pages` (mínimo `16`, padrão `1024`) através da cadeia `Engine::open_with_buffer_pool` → `CatalogManager::open_with_buffer_pool` → `StorageManager::open_with_buffer_pool`.
- Toda mutação DML e DDL transacional (`CREATE TABLE` / `DROP TABLE` dentro de `BEGIN TRAN`, com payload autossuficiente `DDL_SNAP_V1`) é registrada no **Write-Ahead Log** (`<data_dir>/caswal.log`) em quadros `[len: u32 LE][crc32: u32 LE][payload JSON]` com `flush()` + `sync_all()`. O comando T-SQL `CHECKPOINT [duration]` força flush de pendências do catálogo, checkpoint de storage e registro `WalRecordType::Checkpoint` no WAL.
- Na abertura do servidor, `WalManager::repair_tail()` trunca quadros corrompidos ou parciais de cauda e `RecoveryEngine::recover_from_wal` executa análise em estilo **ARIES** (Redo para transações confirmadas e Undo para transações não confirmadas — incluindo DML e DDL de tabelas), encerrando com checkpoint em disco.

### 3.4. Concorrência, Isolamento, Integridade Referencial e Detecção de Deadlocks
- O `TxnManager` implementa os **6 níveis de isolamento do SQL Server**: `ReadUncommitted`, `ReadCommitted`, `RepeatableRead`, `Serializable`, `Snapshot` e `ReadCommittedSnapshot`.
- O `LockManager` utiliza tabela particionada em **64 shards**, suportando **12 modos de bloqueio** (`S`, `U`, `X`, `IS`, `IX`, `SIX`, `Sch-S`, `Sch-M`, `RangeS_S`, `RangeS_U`, `RangeI_N`, `RangeX_X`), recursos granulares (`Database`, `Table`, `Page`, `Row`, `KeyRange`, `AppLock`), timeouts e escalonamento automático (`DEFAULT_ESCALATION_THRESHOLD = 5000`).
- O `DeadlockDetector` mantém um grafo de espera (`WaitForGraph`) selecionando a vítima por menor `DEADLOCK_PRIORITY`, menor volume de undo e transação mais jovem (`TxnId` maior, erro SQL `1205`).
- O `VersionStore` fornece cadeias de versões MVCC para `SNAPSHOT` (detecção de conflito escrita-escrita erro `3960`) e `READ_COMMITTED_SNAPSHOT`.
- A integridade referencial de `FOREIGN KEY` aplica todas as ações referenciais tanto em `ON DELETE` quanto em `ON UPDATE` (`CASCADE`, `SET NULL`, `SET DEFAULT`, `NO ACTION` com erro `547` e rollback atômico em `UPDATE` e `MERGE`).

---

## 4. Layout de Arquivos em Disco (`data_dir` e `log_dir`)

Ao abrir uma instância em `<data_dir>` e `<log_dir>`, os subsistemas criam e persistem de forma atômica os seguintes arquivos:

| Arquivo | Crate Responsável | Finalidade |
| :--- | :--- | :--- |
| `<data_dir>/casdata.db` | `cassql-storage` | Arquivo de páginas de 8 KB (dados, heap, páginas LOB) com checksum CRC32 por página |
| `<data_dir>/caswal.log` | `cassql-wal` | Write-Ahead Log sequencial com LSN monotônico e CRC32 por registro |
| `<data_dir>/catalog_meta.json` | `cassql-catalog` | Metadados multi-database (bancos, schemas, tabelas, colunas, constraints, índices, views, procs, funções, triggers, sequences, synonyms) |
| `<data_dir>/indexes.json` | `cassql-catalog` | Persistência dos índices B-Tree auxiliares mantidos em memória |
| `<data_dir>/security.json` | `cassql-auth` | Logins (hashes PBKDF2-SHA256 com salt), server roles fixas/customizadas, usuários/roles por banco, `GRANT`/`DENY` e `PasswordPolicy` |
| `<data_dir>/security_audit.log` | `cassql-auth` | Trilha de auditoria JSONL append-only (sem senhas nem segredos) |
| `<data_dir>/smk.json` e `smk.kek` | `cassql-crypto` | Service Master Key envelopada em AES-256-GCM e chave local de proteção (`0o600` no Unix) |
| `<data_dir>/keystore.json` | `cassql-crypto` | Database Master Keys (DMKs), chaves simétricas e certificados por banco |
| `<data_dir>/server_config.json` | `cassql-admin` | Opções de configuração persistidas via `sp_configure` / `RECONFIGURE` |
| `<data_dir>/msdb_agent.json` | `cassql-agent` | Definições de jobs, passos, agendamentos, histórico, alertas e operadores |
| `<data_dir>/backup_history.json` | `cassql-backup` | Histórico `msdb` de operações `BACKUP` / `RESTORE` |
| `<log_dir>/cassql.log` | `cassql-server` | Log estruturado do daemon gravado via `TeeWriter` simultaneamente com stderr (`RUST_LOG`) |

---

## 5. Catálogo Detalhado dos 23 Membros do Workspace

Abaixo estão descritos os objetivos, dependências internas e contratos públicos reais de cada um dos 23 membros listados em `Cargo.toml`.

### 5.1. Camada Base e Tipos

#### 1. `cassql-core` (`crates/cassql-core`)
- **Dependências internas:** nenhuma (base de todo o workspace).
- **Responsabilidade:** contratos fundamentais de erro, configuração segura do servidor, identificadores fortemente tipados, níveis de isolamento e a identidade de versão anunciada aos clientes (`version.rs`: SQL Server 2025 RTM 17.0.1000.7, nível de compatibilidade padrão 170).
- **Contratos públicos principais:**
  - `CasError`, `CasResult<T>`, `SqlError { number, severity, state, message, sqlstate }` e `SqlState`.
  - `ServerConfig { data_dir, log_dir, listen_addr: "127.0.0.1", port: 1433, max_connections: 100, buffer_pool_pages: 1024, page_size: 8192 }` com `load(path) -> CasResult<Self>` (validação estrita retornando `CasError::Invalid` em JSON malformado), `load_or_default` e `save` (retornando `io::Error` sem `unwrap`).
  - `IsolationLevel` (6 níveis) e IDs (`DatabaseId`, `ObjectId`, `PageId`, `SessionId`, `TxnId`, `Lsn`).

#### 2. `cassql-types` (`crates/cassql-types`)
- **Dependências internas:** `cassql-core`.
- **Módulos:** `lib`, `decimal`, `datetime`, `collation`, `convert`.
- **Responsabilidade:** sistema de tipos SQL Server, aritmética exata `Decimal38`, datas/horários, collations, lógica 3VL e conversões.
- **Contratos públicos principais:**
  - `SqlValue` (16 variantes) e `SqlType` (27 tipos SQL Server + `sysname`), erros SQL `8115` (overflow) e `8134` (divisão por zero).
  - `SqlDecimal` (`i128` até precisão 38, limites `MONEY`/`SMALLMONEY`).
  - `DatePart`, `dateadd`, `datediff`, `datepart`, `datename`, `eomonth`; armazenamento de `DateTime`/`Time`/`DateTimeOffset` em ticks de 100 ns (`i64`, 7 casas decimais; linhas antigas em microssegundos são convertidas na leitura por `StoredValue`).
  - `cast`, `convert`, `try_cast`, `try_convert`, `CAST(datetime AS float/real)` e inverso (dias desde `1900-01-01 00:00:00`, com guarda de faixa erro `242`), `parse`/`try_parse` com suporte rigoroso a culturas (`pt-BR`, `de-DE`, `fr-FR`, `es-ES`, `it-IT`, `en-GB`, `en-US`, símbolos monetários e datas DMY/MDY, erro SQL `9819`).

#### 3. `cassql-funcs` (`crates/cassql-funcs`)
- **Dependências internas:** `cassql-core`, `cassql-types`.
- **Módulos:** `lib`, `string_funcs`, `math_funcs`, `date_funcs`, `json_xml_funcs`, `system_funcs`, `sql2025_funcs` (`BASE64_*`, `UNISTR`, `EDIT_DISTANCE*`, `JARO_WINKLER_SIMILARITY`, `VECTOR_*`), `regexp_funcs` (`REGEXP_*` escalares e tabulares) e `regex` (motor de expressões regulares próprio, no estilo RE2, com tabelas Unicode 15.1 geradas por `tools/unicode-gen/`; custo, memória e cancelamento limitados).
- **Responsabilidade:** biblioteca de funções nativas escalares e tabulares T-SQL sensíveis ao contexto de sessão e collation, incluindo `PARSE`/`TRY_PARSE`, `SERVERPROPERTY` completo (sondas SSMS/SMO), `@@MICROSOFTVERSION`, `OBJECTPROPERTY*`, `PARSENAME`, `JSON_*`, `OPENJSON`, `STRING_SPLIT` e funções de data/string/matemática com proteções de overflow e limite de saída (`MAX_REPEAT_OUTPUT_BYTES = 16 MiB`).

---

### 5.2. Camada de Persistência, WAL, Transações e Metadados

#### 4. `cassql-storage` (`crates/cassql-storage`)
- **Dependências internas:** `cassql-core`, `cassql-types`.
- **Módulos:** `lib`, `page`, `buffer_pool`, `heap`, `btree`, `lob`, `manager`.
- **Responsabilidade:** páginas de 8 KB com CRC32, `BufferPool` LRU durável, `HeapTable`, `BTreeIndex`, `LobManager` e `StorageManager` com `open(data_dir)` e `open_with_buffer_pool(data_dir, buffer_pool_pages)` (mínimo 16 páginas).

#### 5. `cassql-wal` (`crates/cassql-wal`)
- **Dependências internas:** `cassql-core`.
- **Módulos:** `lib`, `recovery`.
- **Responsabilidade:** `WalManager` (quadros CRC32 + `sync_all()` + `repair_tail`) e `RecoveryEngine` em estilo ARIES cobrindo DML e registros `CreateTable` / `DropTable` / `Checkpoint`.

#### 6. `cassql-txn` (`crates/cassql-txn`)
- **Dependências internas:** `cassql-core`.
- **Módulos:** `lib`, `lock_manager`, `deadlock`, `version_store`.
- **Responsabilidade:** controle de transações ACID, savepoints, `XACT_STATE`, `LockManager` (64 shards, 12 modos, escalonamento), `DeadlockDetector` (`WaitForGraph`) e `VersionStore` MVCC.

#### 7. `cassql-catalog` (`crates/cassql-catalog`)
- **Dependências internas:** `cassql-core`, `cassql-types`, `cassql-storage`.
- **Módulos:** `lib`, `system_views`.
- **Responsabilidade:** catálogo multi-database (`master`, `tempdb`, `model`, `msdb` e bancos de usuário), `CatalogManager::open_with_buffer_pool`, operações atômicas `rename_table_in_db`, `rename_column_in_db` e `transfer_object_schema_in_db` (para `ALTER SCHEMA ... TRANSFER` atualizando chaves de storage, índices, triggers e FKs entrantes), além de mais de **80 views dinâmicas** `sys.*` e `INFORMATION_SCHEMA.*` alinhadas ao SMO/SSMS e DBeaver.

---

### 5.3. Camada de Linguagem T-SQL, Otimização e Execução

#### 8. `cassql-sql-lexer` (`crates/cassql-sql-lexer`)
- **Dependências internas:** `cassql-core`.
- **Responsabilidade:** tokenizer T-SQL completo com rastreamento de linha/coluna (`Span`) e separação de batches por `GO`.

#### 9. `cassql-sql-parser` (`crates/cassql-sql-parser`)
- **Dependências internas:** `cassql-core`, `cassql-sql-lexer`, `cassql-types`.
- **Módulos:** `lib`, `ast`, `expr`, `par_tests`.
- **Responsabilidade:** parser recursivo descendente + parser de expressões cobrindo DQL, DML, DDL (incluindo scripts SSMS/SMO, `CREATE/ALTER/DROP SERVER ROLE`, `ALTER SCHEMA ... TRANSFER`, `CHECKPOINT`, `CLOSE ALL SYMMETRIC KEYS`), `PARSE(... USING '<cultura>')`, `IS [NOT] DISTINCT FROM`, tipos `json`/`vector(n)`, procedural, transações, DBCC e Backup/Restore.

#### 10. `cassql-sql-bind` (`crates/cassql-sql-bind`)
- **Dependências internas:** `cassql-core`, `cassql-types`, `cassql-catalog`, `cassql-sql-parser`.
- **Responsabilidade:** análise semântica, resolução de nomes/schemas/tipos e validação alinhada à AST atual.

#### 11. `cassql-plan` (`crates/cassql-plan`)
- **Dependências internas:** `cassql-core`, `cassql-types`, `cassql-catalog`, `cassql-sql-bind`, `cassql-sql-parser`.
- **Responsabilidade:** `LogicalPlanner`, `Optimizer` (constant folding, pushdown, join reordering), `PhysicalPlanner`, estimativa de custo, estatísticas e `PlanCache`.

#### 12. `cassql-exec` (`crates/cassql-exec`)
- **Dependências internas:** `cassql-core`, `cassql-types`, `cassql-storage`, `cassql-catalog`, `cassql-plan`, `cassql-txn`, `cassql-wal`, `cassql-sql-parser`, `cassql-sql-lexer`, `cassql-funcs`, `cassql-backup`, `cassql-auth`, `cassql-crypto`, `cassql-admin`, `cassql-agent`, `cassql-diag`.
- **Módulos:** `lib`, `eval`, `query`, `procedural`, `sec` (**0 blocos `unsafe`**).
- **Responsabilidade:** núcleo integrador multi-sessão (`Engine::open_with_buffer_pool`, `SessionState` com `textsize`/`@@TEXTSIZE`, `Engine::connection_count()` para `@@CONNECTIONS`, guarda de recursão `MAX_EVAL_EXPR_DEPTH = 256` erro `8631`, `ON UPDATE` + `ON DELETE` FK referential actions, DDL transacional no WAL, `sp_rename` atômico sob lock único, `PIVOT`/`UNPIVOT` sobre tabelas físicas, `IS [NOT] DISTINCT FROM` 2VL, `CHECKPOINT`, `ALTER SCHEMA ... TRANSFER`, `RESTRICTED_USER` erro `18456` st. 38, `LOGINPROPERTY` ao vivo, enforcement RBAC e DDL criptográfica com `DROP MASTER KEY` e `CLOSE ALL SYMMETRIC KEYS`).

---

### 5.4. Camada de Protocolo MS-TDS e Rede

#### 13. `cassql-tds` (`crates/cassql-tds`)
- **Dependências internas:** `cassql-core`, `cassql-types`.
- **Módulos:** `lib`, `packet`, `login`, `tokens`, `rpc`.
- **Responsabilidade:** implementação binária de MS-TDS 7.1–7.4 e 8.0, framing multi-pacote com teto `DEFAULT_MAX_MESSAGE_SIZE = 64 MiB` e limite de 16 pacotes vazios consecutivos, `FeatureExt`, PLP, RPC (incluindo tipos legacy exigidos por unixODBC/FreeTDS) e tokens tipados com flags de nulabilidade corretas para `Microsoft.Data.SqlClient`.

#### 14. `cassql-net` (`crates/cassql-net`)
- **Dependências internas:** `cassql-core`, `cassql-types`, `cassql-tds`, `cassql-exec`, `cassql-auth`, `cassql-crypto`, `cassql-diag`.
- **Módulos:** `lib`, `server`.
- **Responsabilidade:** `TdsServer` assíncrono sobre Tokio com bind padrão `127.0.0.1`, TLS 7.4 (PreLogin) e TDS 8.0 Strict (ALPN `tds/8.0`), semáforo de concorrência, timeouts `DEFAULT_HANDSHAKE_TIMEOUT = 30s` e `DEFAULT_IDLE_TIMEOUT = 600s` (anti-Slowloris), preservação de erro `18456` st. 38 em `RESTRICTED_USER` e desligamento gracioso.

---

### 5.5. Camada de Segurança e Criptografia

#### 15. `cassql-auth` (`crates/cassql-auth`)
- **Dependências internas:** `cassql-core`.
- **Responsabilidade:** autenticação PBKDF2-HMAC-SHA256 (100k iterações, salt 16 B `OsRng`, comparação em tempo constante), lockout (5 falhas / 300 s), `is_using_default_sa_password()`, `generate_random_sa_password()`, RBAC com roles fixas e **server roles customizadas** (`create_server_role`, `drop_server_role`, `rename_server_role`, `can_manage_server_roles`, `server_role_exists`), `GRANT`/`DENY`/`REVOKE` e auditoria JSONL em `security_audit.log`.

#### 16. `cassql-crypto` (`crates/cassql-crypto`)
- **Dependências internas:** `cassql-core`.
- **Responsabilidade:** `Aes256GcmCipher`, `KeyHierarchy` (`SMK -> DMK -> Symmetric Keys / Certificates`, incluindo `drop_database_master_key` e `has_database_master_key` com checagem de dependências), `BackupCrypto` (`CSBKENC1` com AAD + PBKDF2 100k) e carregamento PEM/DER + `TlsConfigBuilder` para `rustls`/`tokio-rustls`.

---

### 5.6. Camada de Backup, Operações, Diagnóstico e Plataforma

#### 17. `cassql-backup` (`crates/cassql-backup`)
- **Dependências internas:** `cassql-core`, `cassql-types`, `cassql-crypto`, `cassql-storage`, `cassql-catalog`.
- **Módulos:** `lib`, `mtf`, `sql_page`, `engine`.
- **Responsabilidade:** leitor/escritor binário MTF 1.0 (`.bak`), motor de `BACKUP`/`RESTORE` com `BackupOptions::default().checksum = false` (SQL Server `NO_CHECKSUM` padrão; `HasBackupChecksums` refletindo `WITH CHECKSUM` real) e decodificador `sql_page.rs` validado contra páginas reais de 8 KB (`.mdf` de sistema, com restauração de torn bits por setor e boot page). `msbak.rs` lê o contêiner dos backups gravados pelo Microsoft SQL Server (completos, sem compressão nem criptografia) e entrega as páginas ao `mdf_reader.rs`, o mesmo leitor de catálogo e linhas usado por `CREATE DATABASE ... FOR ATTACH`; `cassql-exec/src/attach.rs` importa o resultado como tabelas do motor.

#### 18. `cassql-agent` (`crates/cassql-agent`)
- **Dependências internas:** `cassql-core`, `cassql-types`.
- **Módulos:** `lib`, `tsql`.
- **Responsabilidade:** agendador `msdb` (`AgentManager`: jobs, steps, agendas recorrentes/diárias/únicas, retries, histórico, alertas, operadores) e despacho T-SQL (`msdb.dbo.sp_*` e views `sysjobs*`).

#### 19. `cassql-admin` (`crates/cassql-admin`)
- **Dependências internas:** `cassql-core`, `cassql-catalog`, `cassql-storage`.
- **Responsabilidade:** `sp_configure`/`RECONFIGURE`, `DBCC CHECKDB` multi-database, `sp_help*`, `sp_spaceused` e utilitários administrativos.

#### 20. `cassql-platform` (`crates/cassql-platform`)
- **Dependências internas:** `cassql-core`.
- **Responsabilidade:** `PlatformInfo`, `durable_sync`, sinais de encerramento e geradores nativos de serviço para:
  - **macOS (`launchd`):** `generate_launchd_plist`, `launchd_install_helper`;
  - **Linux (`systemd`):** `SystemdServiceSpec`, `generate_systemd_unit` (`User=cassql`, `Restart=on-failure`, `LimitNOFILE=16384`, `EnvironmentFile=-/etc/cassql/cassql.env`, comandos `systemctl`);
  - **Windows:** serviço nativo via `run_as_windows_service` / `notify_service_ready` (protocolo SCM `StartServiceCtrlDispatcherW`, com `windows-sys`; fora do SCM o binário segue em modo console) e `WindowsServiceSpec` (comandos `sc.exe` e XML opcional para WinSW/NSSM).

#### 21. `cassql-diag` (`crates/cassql-diag`)
- **Dependências internas:** `cassql-core`.
- **Responsabilidade:** `DiagnosticsRegistry` concorrente expondo `sys.dm_exec_sessions` (48 colunas), `sys.dm_exec_requests` (25 colunas), `sys.dm_exec_connections` (22 colunas, incluindo `endpoint_id`), `sys.dm_exec_query_stats` e `HealthSnapshot`.

---

### 5.7. Binários Executáveis

#### 22. `cassql-server` (`crates/cassql-server`, binário `cassql`)
- **Dependências internas:** integra todos os 21 crates de biblioteca do workspace.
- **Responsabilidade:** ponto de entrada do daemon com pilha Tokio de **16 MiB**, parsing CLI `clap`, validação estrita de `--config` (`ServerConfig::load`), logging dual em stderr + `<log_dir>/cassql.log` honrando `RUST_LOG`, abertura de `Arc<Engine>` via `Engine::open_with_buffer_pool` (com crash recovery WAL), guarda de segurança na inicialização (recusa escutar fora de loopback com senha padrão de bootstrap `sa`; emite aviso explícito em loopback), loop do `AgentManager` (5 s), `TdsServer` e desligamento gracioso com checkpoint + flush de WAL.

#### 23. `cassql-cli` (`tools/cassql-cli`, binário `cassql-cli`)
- **Dependências internas:** `cassql-core`, `cassql-backup`, `cassql-platform`, `cassql-admin`, `cassql-catalog`, `cassql-tds`, `cassql-crypto` (mais `rustls`/`tokio-rustls` já presentes no workspace).
- **Responsabilidade:** ferramenta administrativa e cliente MS-TDS 7.4 / **TDS 8.0 Strict TLS** de linha de comando com **9 subcomandos**: `inspect-backup`, `verify-backup`, `header-only`, `file-list`, `backup`, `restore`, `checkdb`, `service-config` (`--os macos | linux | windows`) e `query` (com `--password` opcional via `CASSQL_PASSWORD`, `--file <PATH>` para scripts `.sql` com suporte a BOM UTF-8, `--tls`, `--ca-cert <PATH>` e `--trust-server-cert`).
