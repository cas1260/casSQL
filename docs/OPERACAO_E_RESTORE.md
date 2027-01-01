# Guia de Operação, Segurança, Monitoramento e Backup/Restore — casSQL

Este manual cobre a operação do **casSQL** (`0.2.8`): instalação, configuração do servidor, Docker, linha de comando, backup e restauração, monitoramento e resolução de problemas.

A última verificação completa dos comandos, flags, arquivos e comportamentos deste manual, no código-fonte e em testes ao vivo, foi em **2026-11-30**, na `v0.1.0`.

---

## 1. Compilação (Windows x64 MSVC, macOS e Linux)

### 1.1. Pré-requisitos
- **Toolchain Rust estável** (Edition 2021; validado em Windows x64 MSVC com `rustc 1.97.1` / `cargo 1.97.1` e em macOS ARM64 com `rustc 1.92.0`).
- **`cmake` e compilador C/C++** (necessários para compilar o crate `aws-lc-sys` utilizado pelo `rustls`):
  - **Windows:** Visual Studio / Build Tools MSVC (C++) + `cmake`.
  - **macOS:** Xcode Command Line Tools + `cmake`.
  - **Linux (Debian/Ubuntu):** `build-essential` + `cmake`.
- Zero dependências externas de runtime para o servidor (TLS nativo via `rustls` / `tokio-rustls`; compressão via `flate2`; criptografia via `aes-gcm`, `pbkdf2`, `sha2`).

### 1.2. Compilação Nativa (Host Atual)
```bash
# Compilar servidor (cassql) e CLI (cassql-cli) em modo release respeitando Cargo.lock
cargo build --release --locked -p cassql-server -p cassql-cli

# Binários gerados (Linux / macOS):
#   target/release/cassql
#   target/release/cassql-cli
# Binários gerados (Windows x64 MSVC):
#   target\release\cassql.exe
#   target\release\cassql-cli.exe
```

### 1.3. Targets Multiplataforma

| Plataforma / Arquitetura | Target Rust | Comando de Compilação | Status / Observação |
| :--- | :--- | :--- | :--- |
| Windows x64 (Nativo MSVC) | `x86_64-pc-windows-msvc` | `cargo build --release --locked --target x86_64-pc-windows-msvc -p cassql-server -p cassql-cli` | **Validado nativamente** (`cassql.exe` 14,7 MB, `cassql-cli.exe` 6,5 MB, 0 warnings) |
| macOS Apple Silicon (ARM64) | `aarch64-apple-darwin` | `cargo build --release --locked --target aarch64-apple-darwin -p cassql-server -p cassql-cli` | **Validado nativamente** em Macs M1/M2/M3/M4 |
| macOS Intel (x86_64) | `x86_64-apple-darwin` | `cargo build --release --locked --target x86_64-apple-darwin -p cassql-server -p cassql-cli` | Requer `rustup target add x86_64-apple-darwin` (também gerado no workflow `release.yml`) |
| Linux x64 (GNU) | `x86_64-unknown-linux-gnu` | `cargo build --release --locked --target x86_64-unknown-linux-gnu -p cassql-server -p cassql-cli` | Suportado via build nativo, `Dockerfile` multi-stage e CI Ubuntu |

---

## 2. Configuração do Servidor

### 2.1. Arquivo JSON (`ServerConfig`)
O servidor lê configurações opcionais em JSON via `--config <caminho>` (definido em `cassql_core::ServerConfig`). Um modelo pronto e seguro está disponível na raiz do repositório em [`config.example.json`](../config.example.json):

```json
{
  "data_dir": "./data",
  "log_dir": "./logs",
  "listen_addr": "127.0.0.1",
  "port": 1433,
  "max_connections": 100,
  "buffer_pool_pages": 1024,
  "page_size": 8192
}
```

- **Validação estrita:** quando `--config` aponta para um arquivo existente, `ServerConfig::load` valida o JSON de forma estrita e falha imediatamente com `CasError::Invalid` em caso de sintaxe inválida (nunca descarta silenciosamente a configuração do operador).
- **Precedência:** flags passadas por linha de comando sobrescrevem os campos equivalentes do arquivo JSON.
- **Buffer Pool real:** o valor `buffer_pool_pages` (padrão `1024`, mínimo aplicado `16`) é conectado diretamente ao `BufferPool` via `Engine::open_with_buffer_pool`.

### 2.2. Variáveis de Ambiente

Veja o modelo em [`.env.example`](../.env.example):

| Variável | Uso no casSQL |
| :--- | :--- |
| `CASSQL_SA_PASSWORD` | Define a senha forte inicial do login `sa` na primeira inicialização de um novo `data_dir` (quando `security.json` ainda não existe). **Segurança de startup:** se nem `CASSQL_SA_PASSWORD` nem `--sa-password` forem informados e `sa` ainda estiver com a senha padrão de bootstrap, o servidor **recusa iniciar** em endereços não-loopback (como `0.0.0.0`, salvo `--no-auth`) e emite um **aviso alto (`WARN`)** em loopback (`127.0.0.1`). |
| `CASSQL_PASSWORD` | Senha lida automaticamente por `cassql-cli query` quando `--password` não é passado na linha de comando (recomendado para não expor senhas no histórico do shell ou lista de processos). |
| `RUST_LOG` | Controla efetivamente o nível de log do `cassql` (`error`, `warn`, `info`, `debug`, `trace`; padrão `info`). Os logs são emitidos **simultaneamente** em `stderr` e no arquivo `<log_dir>/cassql.log`. |
| `HOME` / `PROGRAMDATA` | Utilizados por `cassql-platform` para resolver diretórios padrão por sistema operacional. |

### 2.3. Diretórios Padrão por Sistema Operacional (`PlatformInfo`)

| Sistema Operacional | Escopo | `data_dir` | `log_dir` | `config_dir` |
| :--- | :--- | :--- | :--- | :--- |
| Linux | Sistema (`systemd`) | `/var/lib/cassql` | `/var/log/cassql` | `/etc/cassql` |
| macOS | Usuário (`LaunchAgent`) | `~/Library/Application Support/casSQL/data` | `~/Library/Logs/casSQL` | `~/Library/Application Support/casSQL/config` |
| macOS | Sistema (`LaunchDaemon`) | `/Library/Application Support/casSQL/data` | `/Library/Logs/casSQL` | `/Library/Application Support/casSQL/config` |
| Windows | Sistema | `C:\ProgramData\casSQL\data` | `C:\ProgramData\casSQL\logs` | `C:\ProgramData\casSQL\config` |

### 2.4. Configuração de TLS (PEM)
O suporte a TLS é habilitado fornecendo **ambas** as flags `--tls-cert <cert.pem>` e `--tls-key <key.pem>` ao servidor `cassql`:
- **Certificados aceitos:** cadeia X.509 em blocos `-----BEGIN CERTIFICATE-----` (carregados por `cassql_crypto::load_certs_from_file`).
- **Chaves privadas aceitas:** blocos PEM `PRIVATE KEY` (PKCS#8), `RSA PRIVATE KEY` (PKCS#1) ou `EC PRIVATE KEY` (SEC1).
- **Modos suportados na mesma porta (`cassql-net`):**
  - **TDS 8.0 Strict TLS:** handshake TLS imediato com ALPN `tds/8.0` quando o primeiro byte do stream TCP é `0x16` (`ClientHello`).
  - **MS-TDS 7.4 PreLogin-encapsulated TLS:** negociação via pacote `PRELOGIN (0x12)` com `EncryptionMode::On`/`Off` (TLS 1.2 compatível com `Microsoft.Data.SqlClient`).
- Caso apenas uma das flags (`--tls-cert` ou `--tls-key`) seja fornecida, o servidor recusa iniciar com erro explícito (`Invalid`).

---

## 3. Inicialização e Ciclo de Vida do Servidor (`cassql`)

### 3.1. Flags do Binário `cassql`

```bash
cassql [OPÇÕES]
```

| Flag | Tipo | Descrição |
| :--- | :--- | :--- |
| `--config <PATH>` | Caminho | Arquivo JSON no formato `ServerConfig` (validado estritamente). |
| `--data-dir <PATH>` | Caminho | Diretório de dados (`casdata.db`, `caswal.log`, `catalog_meta.json`, `security.json`, etc.). |
| `--log-dir <PATH>` | Caminho | Diretório de logs onde o servidor grava `<log_dir>/cassql.log` e o Agent, `<log_dir>/cassql-agent.log`. `sp_cycle_errorlog` e `sp_cycle_agent_errorlog` arquivam o atual em `.1`; ficam até `.6`. |
| `--listen <ADDR>` | String | Endereço de interface TCP (padrão seguro: **`127.0.0.1`**). |
| `--listen-local-ips` | Booleano | Abre a porta também nos IPv4 privados da máquina, para `localhost` nos drivers do Windows, e recusa os outros computadores (padrão: desligado; no JSON de `--config`: `listen_local_ips`). |
| `--port <U16>` | Inteiro | Porta TCP MS-TDS (padrão: `1433`). |
| `--max-connections <USIZE>` | Inteiro | Limite máximo de conexões simultâneas controladas por semáforo (padrão: `100`). |
| `--tls-cert <PATH>` | Caminho | Cadeia de certificados TLS em PEM. |
| `--tls-key <PATH>` | Caminho | Chave privada TLS em PEM. |
| `--sa-password <STRING>` | String | Define/atualiza a senha do login `sa` na inicialização (prefira `CASSQL_SA_PASSWORD` em produção). |
| `--no-auth` | Booleano | Desativa autenticação no `LOGIN7` (**somente desenvolvimento/testes locais isolados**; autenticação vem **ativada por padrão**). |
| `--bootstrap-raft` | Booleano | Inicia um nó com pasta vazia ao criar um grupo. Omita ao reabrir o nó. |
| `--check-convert-from <PASTA>` | Caminho | Confere uma cópia temporária da origem parada e lista os impedimentos para entrar no cluster. Não altera a origem. |
| `--convert-from <PASTA>` | Caminho | Converte a origem parada no primeiro nó Raft. Exige um destino vazio e separado, configurado com o menor ID do grupo. |

### 3.2. Exemplos de Inicialização Recomendada

**Linux / macOS:**
```bash
export CASSQL_SA_PASSWORD="MinhaSenhaForte!2026"
export RUST_LOG=info

./target/release/cassql \
  --data-dir ./casdata \
  --log-dir ./caslogs \
  --listen 127.0.0.1 \
  --port 1433 \
  --max-connections 200 \
  --tls-cert ./certs/server.crt.pem \
  --tls-key ./certs/server.key.pem
```

**Windows (PowerShell — script `run.ps1`):**
```powershell
$env:CASSQL_SA_PASSWORD = "MinhaSenhaForte!2026"
$env:RUST_LOG = "info"

# Compila em release e inicia em 127.0.0.1:1433 por padrão (exige CASSQL_SA_PASSWORD)
.\run.ps1

# Parâmetros opcionais:
.\run.ps1 -Listen 127.0.0.1 -Port 1433 -DataDir ".\casdata"
```

### 3.3. Execução via Docker e Docker Compose

A imagem pronta é [`webfinan/cassql`](https://hub.docker.com/r/webfinan/cassql), gerada pelo [`Dockerfile`](../Dockerfile) (`rust:bookworm` → `debian:bookworm-slim`, usuário sem privilégios `cassql`, com `cassql` e `cassql-cli` em `/usr/local/bin/`). O [`docker-compose.yml`](../docker-compose.yml) a usa. O passo a passo, com atualização, backup e TLS, está em "Docker", no [`README.md`](../README.md#docker).

```bash
# .env: CASSQL_SA_PASSWORD='UmaSenhaForteSua'
docker compose up -d
docker compose logs -f cassql
```

- A porta `1433` fica só em `127.0.0.1` por padrão. `CASSQL_BIND` e `CASSQL_PORT`, no `.env`, mudam o endereço e a porta.
- O Compose exige `CASSQL_SA_PASSWORD`, e o servidor recusa subir no contêiner sem ela.
- A checagem de saúde confere, a cada 30 s, se a porta aceita conexão.
- Os dados e logs são preservados nos volumes nomeados `cassql_data` (`/var/lib/cassql`) e `cassql_logs` (`/var/log/cassql`).

### 3.4. Sequência de Startup e Desligamento Gracioso
- **Startup:**
  1. Resolve configuração (`ServerConfig::load` + flags CLI) e cria `data_dir` e `log_dir`.
  2. Inicializa logging estruturado (`RUST_LOG`) gravando em `stderr` e em `<log_dir>/cassql.log` via `TeeWriter` thread-safe.
  3. Abre `Engine::open_with_buffer_pool(data_dir, buffer_pool_pages)`: executa `WalManager::repair_tail()` e `RecoveryEngine::recover_from_wal` (análise ARIES + Redo/Undo de DML e DDL de tabelas + checkpoint).
  4. Aplica `--sa-password` (se informado) e executa a guarda de segurança de bootstrap (bloqueia bind não-loopback com senha padrão).
  5. Inicia o agendador `AgentManager` (a cada 5 s) e o listener `TdsServer` (com timeouts de 30 s de handshake e 600 s de idle).
- **Desligamento gracioso (`Ctrl+C` ou `SIGTERM`):**
  1. Sinaliza parada do accept loop do `TdsServer` e do `AgentManager`.
  2. Drena conexões ativas (timeout 2 s) e faz rollback de transações abertas desconectadas.
  3. Executa `cat.storage().checkpoint()`, grava `WalRecordType::Checkpoint` e chama `wal.flush()` (`sync_all()`).

---

### 3.5. Atualizar ou trazer um servidor para o cluster Raft

**Atualização:** faça backup das pastas de dados com os nós parados e atualize todos. O cluster continua com os comandos da 0.2.6 até você executar `EXEC cassql_enable_raft_v4`, na porta `rw`, com `CONTROL SERVER`. Depois disso, voltar à 0.2.6 exige restaurar o backup de todos os nós.

**Conversão:** pare o servidor standalone de origem e mantenha uma cópia de segurança. Rode `cassql --check-convert-from ORIGEM`. O comando informa o espaço necessário no volume temporário e lista os impedimentos encontrados, como módulos com comando recusado no cluster ou com SQL dinâmico montado em variável, colunas computadas, C#, Ledger, logins incompatíveis e Repositório de Consultas ativo. Os demais procedures, views, gatilhos e funções são levados. A origem não é alterada.

Se a conferência passar, configure em `NO1.json` o nó de menor ID, com um `data_dir` vazio e separado da origem. Rode `cassql --config NO1.json --convert-from ORIGEM`. Use o mesmo segredo Raft em todos os nós. Inicie o primeiro nó sem `--bootstrap-raft` e os demais vazios, com `--bootstrap-raft`. A conversão preserva o `sa` e as permissões. Os nós vazios recebem a imagem. A conversão e a cópia aos outros nós foram testadas com 5 GiB no Windows.

**Espaço e recuperação:** a captura exige espaço livre de cerca de duas vezes os dados. A recepção também precisa de espaço para criar uma nova geração do motor. A cópia de uma imagem acima de 1 GiB pode ser retomada e é conferida por SHA-256. O nó remove sozinho as cópias antigas do motor e guarda a auditoria delas em `retired-audit-*`, que pode conter hashes de senha. Veja a [operação do cluster](../README.md#cluster-raft-experimental).

## 4. Referência Completa do `cassql-cli`

O binário `cassql-cli` implementa **9 subcomandos** (8 administrativos locais + 1 cliente MS-TDS 7.4 / TDS 8.0 Strict TLS).

### 4.1. `inspect-backup`, `verify-backup`, `header-only` e `file-list`
```bash
cassql-cli inspect-backup /caminho/para/banco.bak
cassql-cli verify-backup  /caminho/para/banco.bak --file 1 [--key "MinhaChave!2026"]
cassql-cli header-only    /caminho/para/banco.bak
cassql-cli file-list      /caminho/para/banco.bak --file 1
```

### 4.2. `backup` e `restore`
```bash
# Backup local MTF 1.0 (cassql-cli habilita checksum automaticamente)
cassql-cli backup \
  --data-dir ./casdata \
  --db AppDB \
  --output ./backups/AppDB.bak \
  --compress \
  [--noinit] \
  [--key "MinhaChaveSecreta!2026"]

# Restauração local MTF 1.0
cassql-cli restore ./backups/AppDB.bak \
  --target-dir ./casdata_restored \
  --db AppDB \
  --replace \
  --file 1 \
  [--norecovery] \
  [--key "MinhaChaveSecreta!2026"]
```
*(A opção `--key` aceita passphrase UTF-8 ou bytes hexadecimais prefixados com `0x` ou `hex:`.)*

### 4.3. `checkdb`
Executa `DBCC CHECKDB` offline/local sobre um `data_dir` (retorna código de saída `1` se `is_clean == false`):
```bash
cassql-cli checkdb --data-dir ./casdata --db AppDB
```

### 4.4. `service-config` (`macos`, `linux` e `windows`)
Gera manifestos e comandos de instalação de serviço nativo:
```bash
# Linux (systemd)
cassql-cli service-config \
  --binary /usr/local/bin/cassql \
  --data-dir /var/lib/cassql \
  --log-dir /var/log/cassql \
  --port 1433 \
  --os linux

# macOS (LaunchDaemon de sistema)
cassql-cli service-config \
  --binary /usr/local/bin/cassql \
  --data-dir "/Library/Application Support/casSQL/data" \
  --log-dir "/Library/Logs/casSQL" \
  --port 1433 \
  --os macos \
  --system-daemon

# Windows (especificação XML/JSON pronta para WinSW/NSSM)
cassql-cli service-config \
  --binary "C:\Program Files\casSQL\cassql.exe" \
  --data-dir "C:\ProgramData\casSQL\data" \
  --log-dir "C:\ProgramData\casSQL\logs" \
  --port 1433 \
  --os windows
```

### 4.5. `query` (MS-TDS 7.4 e TDS 8.0 Strict TLS)
Conecta-se a uma instância casSQL (ou SQL Server compatível) via TCP ou **TDS 8.0 Strict TLS** (`ALPN = tds/8.0`), aceitando senha via `CASSQL_PASSWORD` (ou `--password`) e SQL via `--sql` ou `--file <caminho.sql>`:

```bash
export CASSQL_PASSWORD="MinhaSenhaForte!2026"

# 1. Consulta inline sobre TCP local
cassql-cli query \
  --host 127.0.0.1 \
  --port 1433 \
  --user sa \
  --database master \
  --sql "SELECT @@VERSION AS versao, DB_NAME() AS banco"

# 2. Execução de arquivo .sql (suporta UTF-8 com ou sem BOM)
cassql-cli query \
  --host 127.0.0.1 \
  --user sa \
  --file ./scripts/migracao.sql

# 3. Conexão segura via TDS 8.0 Strict TLS validando CA (recomendado em produção)
cassql-cli query \
  --host 127.0.0.1 \
  --port 1433 \
  --user sa \
  --tls \
  --ca-cert ./certs/ca.pem \
  --sql "SELECT 1 AS tls_ok"

# 4. Conexão TLS em ambiente local de testes com certificado autoassinado
cassql-cli query \
  --host 127.0.0.1 \
  --user sa \
  --tls \
  --trust-server-cert \
  --sql "SELECT 1 AS tls_dev"
```

---

## 5. Instalação Nativa como Serviço

### 5.1. Linux (`systemd`)

O `cassql-platform` gera uma unit completa (`cassql.service`) com `User=cassql`, `Restart=on-failure`, `LimitNOFILE=16384` e `EnvironmentFile=-/etc/cassql/cassql.env`:

```bash
# 1. Criar usuário dedicado e diretórios
sudo useradd --system --home-dir /var/lib/cassql --shell /usr/sbin/nologin cassql
sudo mkdir -p /var/lib/cassql /var/log/cassql /etc/cassql
sudo chown -R cassql:cassql /var/lib/cassql /var/log/cassql

# 2. Definir segredos com permissão restrita
echo 'CASSQL_SA_PASSWORD=MinhaSenhaForte!2026' | sudo tee /etc/cassql/cassql.env >/dev/null
echo 'RUST_LOG=info' | sudo tee -a /etc/cassql/cassql.env >/dev/null
sudo chmod 600 /etc/cassql/cassql.env
sudo chown cassql:cassql /etc/cassql/cassql.env

# 3. Gerar e instalar a unit usando o campo `unit_file` retornado por service-config
cassql-cli service-config \
  --binary /usr/local/bin/cassql \
  --data-dir /var/lib/cassql \
  --log-dir /var/log/cassql \
  --port 1433 \
  --os linux

# Após salvar o conteúdo de `unit_file` em /etc/systemd/system/cassql.service:
sudo systemctl daemon-reload
sudo systemctl enable --now cassql
sudo systemctl status cassql
```

### 5.2. macOS (`launchd`)

1. Gere o plano com `cassql-cli service-config --os macos` (adicione `--system-daemon` para serviço de sistema).
2. Salve o conteúdo do campo `plist` em `~/Library/LaunchAgents/com.cassql.server.plist` (usuário) ou `/Library/LaunchDaemons/com.cassql.server.plist` (sistema).
3. Instale e ative:

```bash
sudo mkdir -p "/Library/Application Support/casSQL/data" "/Library/Logs/casSQL"
sudo launchctl bootstrap system "/Library/LaunchDaemons/com.cassql.server.plist"
sudo launchctl enable system/com.cassql.server
```

### 5.3. Windows (serviço nativo)

`cassql.exe` implementa o protocolo do Windows Service Control Manager (`StartServiceCtrlDispatcher`): o mesmo executável roda no console e como serviço, sem wrapper.

1. Execute `cassql-cli service-config --os windows` e rode, como administrador, os campos `sc_create_command`, `sc_description_command`, `sc_failure_command` e `sc_start_command`.
2. Configure antes a senha do `sa` no `security.json` em `C:\ProgramData\casSQL\data` (o `cassql-installer` faz isso). O `sc.exe` não define variáveis de ambiente do serviço.
3. `sc.exe stop casSQL` encerra com checkpoint e flush do WAL; `sc.exe delete casSQL` remove o serviço.

O campo `xml_config` continua disponível para quem prefere **WinSW** ou **NSSM** (logs e variáveis de ambiente como `CASSQL_SA_PASSWORD` geridos pelo wrapper).

---

## 6. Guia de Backup e Restore (`.bak` / MTF 1.0)

### 6.1. Formato do Contêiner MTF 1.0 no casSQL
- Blocos descritores alinhados a 1.024 bytes (`TAPE`, `SSET`, `VOLB`, `SFMB`, `ESET`, `EOTM`) com cabeçalho comum de 52 bytes protegido por checksum XOR-16.
- Nos backups gerados pelo casSQL (`BackupSourceFormat::CasSqlMtf`, vendor `0xCA55`), cada backup set contém os streams `CSMD` (catálogo `DatabaseSnapshot`), `CSPG` (dados com compressão gzip e/ou criptografia AES-256-GCM opcionais) e `CSCK` (checksums CRC32 quando `WITH CHECKSUM` está ativo).
- **Padrão de Checksum (`NO_CHECKSUM` vs. `WITH CHECKSUM`):** alinhado ao Microsoft SQL Server, em T-SQL `BACKUP DATABASE` sem `WITH CHECKSUM` grava `HasBackupChecksums = False` no `RESTORE HEADERONLY` (`BackupOptions::default().checksum = false`). Informe explicitamente `WITH CHECKSUM` (recomendado) para ativar verificação completa (`HasBackupChecksums = True`). O subcomando `cassql-cli backup` habilita checksum por padrão.

### 6.2. Comandos T-SQL de Backup e Inspeção
```sql
-- Backup completo com compressão, checksum e sobrescrita (INIT)
BACKUP DATABASE AppDB
TO DISK = '/backups/AppDB.bak'
WITH COMPRESSION, CHECKSUM, INIT,
     NAME = 'AppDB-Full',
     DESCRIPTION = 'Backup completo diário';

-- Backup diferencial anexado ao mesmo arquivo .bak (NOINIT -> FILE = 2)
BACKUP DATABASE AppDB
TO DISK = '/backups/AppDB.bak'
WITH DIFFERENTIAL, COMPRESSION, CHECKSUM, NOINIT,
     NAME = 'AppDB-Diff';

-- Backup de log de transações
BACKUP LOG AppDB
TO DISK = '/backups/AppDB_log.bak'
WITH CHECKSUM, INIT;

-- Inspeção e verificação
RESTORE LABELONLY    FROM DISK = '/backups/AppDB.bak';
RESTORE HEADERONLY   FROM DISK = '/backups/AppDB.bak';
RESTORE FILELISTONLY FROM DISK = '/backups/AppDB.bak' WITH FILE = 1;
RESTORE VERIFYONLY   FROM DISK = '/backups/AppDB.bak' WITH FILE = 1;
```

### 6.3. Restauração (`REPLACE`, `MOVE` e Cadeia `NORECOVERY -> RECOVERY`)
```sql
-- Restauração sobrescrevendo banco existente
RESTORE DATABASE AppDB
FROM DISK = '/backups/AppDB.bak'
WITH FILE = 1, REPLACE, CHECKSUM, RECOVERY;

-- Cadeia Full + Differential + Log
RESTORE DATABASE AppDB FROM DISK = '/backups/AppDB.bak' WITH FILE = 1, REPLACE, NORECOVERY;
RESTORE DATABASE AppDB FROM DISK = '/backups/AppDB.bak' WITH FILE = 2, NORECOVERY;
RESTORE LOG      AppDB FROM DISK = '/backups/AppDB_log.bak' WITH RECOVERY;
```

### 6.4. Escopo Validado vs. Limitação Atual para `.bak` Externos do SQL Server

| Cenário | Status Atual | Detalhamento |
| :--- | :--- | :--- |
| Ciclo completo `casSQL <-> casSQL` (`Full`, `Differential`, `Log`, `CopyOnly`, `NOINIT`/`FILE = n`, `COMPRESSION`, `CHECKSUM`/`NO_CHECKSUM`, AES-256-GCM, `MOVE`, `REPLACE`, `NORECOVERY` → `RECOVERY`) | **Validado nativamente** | Coberto por 23 testes em `cassql-backup`, `integration_e2e`, `cassql-cli` e auditoria T-SQL. |
| Decodificador `sql_page.rs` de páginas SQL Server de 8 KB | **Validado contra `.mdf` de sistema** | Validado em páginas reais (`master`/`model`/`msdb` com restauração de torn bits e boot page) via teste `#[ignore]` `report_real_mdf_pages`. |
| `RESTORE DATABASE` de `.bak` gravado pelo Microsoft SQL Server | **Parcial** | SQL Server 2016, 2019, 2022 e 2025: completo e diferencial, em um ou mais arquivos, com MS_XPRESS ou sem compressão, inclusive com o banco em uso. Sem ZSTD, criptografia nem TDE. Veja 6.5. |

### 6.5. Restaurando um `.bak` do Microsoft SQL Server

```sql
-- No SQL Server de origem: o banco pode estar em uso
BACKUP DATABASE Vendas TO DISK = 'C:\bak\Vendas.bak' WITH INIT, COMPRESSION, CHECKSUM;

-- No casSQL
RESTORE HEADERONLY FROM DISK = 'C:\bak\Vendas.bak';
RESTORE VERIFYONLY FROM DISK = 'C:\bak\Vendas.bak';
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas.bak';                 -- banco novo
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas.bak' WITH FILE = 2, REPLACE;

-- Backup em vários arquivos: todos os arquivos do conjunto, em qualquer ordem
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas_1.bak', DISK = 'C:\bak\Vendas_2.bak';

-- Completo e diferencial
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas_full.bak' WITH NORECOVERY;
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas_dif.bak' WITH RECOVERY;
```

> **Bancos restaurados com a `0.2.7` ou anterior:** um backup feito com o banco em uso podia entrar com a contagem de linhas errada, sem aviso. Refaça esses `RESTORE` com a `0.2.8`.

- **O que é importado:** tabelas (com o esquema), inclusive com compressão `ROW` e `PAGE`, colunas, linhas, `IDENTITY`, chaves primárias e estrangeiras, `UNIQUE`, `DEFAULT`, `CHECK`, índices, views, procedures, funções, gatilhos, sequences, sinônimos e tipos. Entram também os valores fora da linha (`text`/`ntext`/`image`, tipos `(max)`, row-overflow), os arquivos de dados secundários e as tabelas particionadas, com uma partição só.
- **O que não é importado:** tabelas em memória e com índice columnstore clusterizado; índices columnstore, XML, espaciais e de views; módulos com T-SQL que o casSQL não aceita ou criados `WITH ENCRYPTION`; usuários, papéis, permissões e propriedades estendidas. A mensagem do `RESTORE` lista o que ficou de fora, com nome e motivo. Leia essa mensagem antes de usar o banco.
- **Conversões:** `geography`, `geometry`, `hierarchyid` e `vector` entram como binário; `sql_variant` mantém os valores, mas alguns mudam de tipo; coluna esparsa perde a propriedade `SPARSE`; tabela temporal vira tabela comum; coluna com máscara de dados entra **sem a máscara**; `char`/`varchar`/`text` com collation fora da code page 1252 viram `nchar`/`nvarchar`/`ntext` (fora do Windows, só 1252 e UTF-8 são decodificadas: os demais valores não ASCII entram como `NULL` e são contados na mensagem); `xml` no formato binário do SQL Server entra como bytes, não como texto.
- **Módulos:** os criados com `ANSI_NULLS` ou `QUOTED_IDENTIFIER` em `OFF` entram só com um aviso. O casSQL não tem essas opções por módulo.
- **Vários arquivos de dados e filegroups:** tabelas espalhadas em vários `.ndf`, em filegroups diferentes, particionadas entre filegroups, com LOB (`TEXTIMAGE_ON`) em outro filegroup, e filegroup somente leitura dentro do backup completo são importados. No casSQL, tudo fica em `PRIMARY`.
- **Backup parcial (`READ_WRITE_FILEGROUPS`):** importado como um completo. A tabela de um filegroup que não está no backup (o somente leitura deixado de fora) não é criada vazia: é ignorada com a nota `table X not imported (it is in filegroup FG, which is not in this backup)`.
- **Banco de origem em uso:** o log contido no backup é aplicado. Transação confirmada durante o backup entra, e a não confirmada fica de fora.
- **Tabelas em memória:** as tabelas em disco do banco são importadas, e as tabelas em memória ficam de fora, com aviso pelo nome. Se o backup tem log de tabela em memória, ele é recusado com 3013. É o caso de `WideWorldImporters-Full` e `AdventureWorks2016_EXT`, da Microsoft. `WITH CONTINUE_AFTER_ERROR` importa as páginas como estão, **sem aplicar o log, e pode trazer dados inconsistentes**. FILESTREAM não foi testado.
- **Diferencial:** só `WITH RECOVERY`, sobre o completo restaurado `WITH NORECOVERY`. Entre os dois comandos o banco fica em `RESTORING`, inclusive depois de reiniciar, e responde 927. O casSQL guarda só a referência aos arquivos do completo: não mova, altere nem apague esses arquivos antes do segundo comando. Com `REPLACE`, o banco existente fica sem acesso até lá.
- **Recusados:** backup com compressão ZSTD, criptografado (`WITH ENCRYPTION`) ou de banco com TDE; banco com tabelas Ledger; backup de log e de arquivo ou filegroup (`FILEGROUP =`); conjunto com arquivo faltando (3132) ou de outro backup; diferencial de outra base (3136) ou sem um completo à espera (3117 ou 3118).
- **Fora do alcance:** `RESTORE LOG`, `STANDBY` e `STOPAT` não se aplicam a backups da Microsoft. O cluster Raft não restaura esses backups. `MOVE` é aceito, mas não tem efeito: o casSQL não cria os arquivos `.mdf`/`.ldf`.
- **`REPLACE`:** o banco existente só é substituído depois que o novo foi importado por inteiro; se o `RESTORE` falhar, o banco anterior fica como estava.
- **Queda do servidor:** se ele cair no meio do `RESTORE`, o banco incompleto é removido na abertura seguinte, e o banco antigo continua como estava. Testado com queda do processo, não com corte de energia.
- **Integridade:** página danificada ou arquivo cortado interrompe o `RESTORE`. `RESTORE VERIFYONLY` confere o backup sem importar.
- **Índices:** são montados depois dos dados, com uma gravação só no fim. O tempo do `RESTORE` não cresce mais por causa dos outros bancos do servidor.
- **Versões conferidas:** 368 backups feitos com o banco em uso, no SQL Server 2016, 2019, 2022 e 2025, com e sem compressão, iguais à origem. Conjuntos de 2 e 3 arquivos, iguais ao arquivo único. Diferencial com o banco em uso, igual à origem. O maior banco usado tem cerca de 545 MB. De 2012, 2014 e 2017, só a contagem de linhas das amostras `AdventureWorksLT`.

### 6.6. Anexando arquivos do SQL Server (`FOR ATTACH`)

- Anexe arquivos de um banco desanexado ou de um servidor parado normalmente. Os que dependem do log são recusados com 1813.
- Arquivo incompleto é recusado com 5172, e banco com TDE, com 33111.
- Copie o `.mdf` e todos os `.ndf` juntos. Arquivos de momentos diferentes são recusados com 5173 quando a diferença é detectada. Um `.ndf` mais velho em que só linhas mudaram ainda pode ser aceito, com dados desatualizados.
- Na `0.2.7` e nas anteriores, um `.mdf` incompleto podia entrar com zero tabelas. Confira os bancos anexados com essas versões.

---

## 7. Segurança, Monitoramento e Administração

- **Segurança:** autenticação PBKDF2-HMAC-SHA256 (100.000 iterações, salt 16 B `OsRng`, comparação em tempo constante), lockout (5 falhas → 300 s), RBAC (`GRANT`/`DENY`/`REVOKE`, roles fixas + `CREATE`/`ALTER WITH NAME`/`DROP SERVER ROLE`), hierarquia `SMK -> DMK -> Symmetric Keys/Certificates` com AES-256-GCM (`DROP MASTER KEY`, `CLOSE ALL SYMMETRIC KEYS`), auditoria JSONL (`<data_dir>/security_audit.log`). Veja o checklist completo em [`SECURITY.md`](../SECURITY.md).
- **DMVs vivas:** `sys.dm_exec_sessions`, `sys.dm_exec_requests`, `sys.dm_exec_connections`, `sys.dm_exec_query_stats`, `sys.dm_tran_locks`.
- **Manutenção:** `DBCC CHECKDB` (online e via `cassql-cli checkdb`), `CHECKPOINT`, `sp_configure` + `RECONFIGURE`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename`.

---

### 7.1. Repositório de Consultas (Query Store)

Vem desligado. Para ligar num banco: `ALTER DATABASE [banco] SET QUERY_STORE = ON;`. O modo `AUTO` só guarda a consulta depois de 30 execuções em 24 horas; use `QUERY_CAPTURE_MODE = ALL` para guardar todas.

Os dados ficam em `<data_dir>/query_store`, um arquivo por banco, fora do catálogo, do WAL e do backup. Com o servidor parado, a pasta pode ser apagada: perde-se só o histórico e as opções. Arquivo ilegível deixa o recurso em `ERROR`, com aviso no log, e o banco abre normalmente.

## 8. Troubleshooting

| Sintoma / Código de Erro | Causa Provável | Ação Corretiva |
| :--- | :--- | :--- |
| `localhost` esgota o prazo no Windows, mas `127.0.0.1` conecta | Os drivers nativos procuram `localhost` nos IPs de rede da máquina, e o servidor só escuta em `127.0.0.1`. | Use `127.0.0.1,<porta>` ou ligue `--listen-local-ips`. Com a opção ligada, o `cassql.log` diz em que IP a porta abriu ou por que não abriu. |
| Servidor recusa iniciar em `0.0.0.0` (ou interface não-loopback) | Tentativa de expor rede utilizando a senha padrão de bootstrap do login `sa`. | Defina uma senha forte em `CASSQL_SA_PASSWORD`, altere a senha via `ALTER LOGIN sa WITH PASSWORD = '...'` ou mantenha `--listen 127.0.0.1`. |
| Erro `CasError::Invalid` ao usar `--config` | Arquivo JSON de configuração malformado ou com campos inválidos. | Valide a sintaxe JSON comparando com `config.example.json`. |
| Erro `1053` ao iniciar serviço Windows via `sc.exe start` | Binário anterior ao suporte nativo a SCM, ou o servidor falhou antes de abrir a porta (senha padrão do `sa` em interface externa, diretório de dados sem permissão). | Atualize o `cassql.exe` e consulte `<log_dir>\cassql.log`. |
| `Msg 18456` (State 1 ou State 38) | Senha incorreta, conta bloqueada por lockout (5 falhas / 300 s) ou banco em modo `RESTRICTED_USER` (State 38) para login sem `sysadmin`/`db_owner`. | Consulte `<data_dir>/security_audit.log`, verifique `LOGINPROPERTY('<login>', 'IsLocked')` ou ajuste permissões/estado do banco. |
| `Msg 4060`: Cannot open database | Banco inicial informado na conexão não existe ou está indisponível. | Conecte-se em `master` e consulte `SELECT name, state_desc FROM sys.databases`. |
| `Msg 15118`: Password validation failed | Senha não atende à `PasswordPolicy` ativa. | Utilize senha com 8+ caracteres combinando maiúsculas, minúsculas, dígitos e símbolos. |
| `Msg 1205` / `Msg 3960` / `Msg 3930` | Deadlock (`1205`), conflito de snapshot (`3960`) ou transação não comitável (`3930`). | Execute `ROLLBACK TRANSACTION` e reexecute a transação na aplicação. |
| `Msg 8631`: Recursion depth limit exceeded | Expressão T-SQL ultrapassou o limite de segurança de profundidade (256 níveis). | Simplifique a expressão aninhada ou divida-a em variáveis/CTEs. |
| `CRC32 mismatch` ou falha de descriptografia no `.bak` | Arquivo corrompido/truncado ou `--key` ausente/incorreta. | Valide com `cassql-cli verify-backup` e confirme a chave exata (`0x...` para hex). |
| `both tls_cert_path and tls_key_path must be specified` | Apenas uma das flags TLS foi informada. | Informe ambos os arquivos PEM válidos ou omita ambos em loopback local. |
| `Address already in use` | Outra instância já ocupa a porta `1433`. | Altere `--port` ou encerre o processo conflitante. |
| Raft: 40510 ao usar um comando do formato novo | Um nó não confirmou suporte, ou a preparação não terminou a tempo. | Siga a mensagem. Confira a versão e a conexão dos nós. Se a mensagem disser que nada foi gravado e pedir para repetir, reenvie o comando. |
| Raft: 40510 pedindo `cassql_enable_raft_v4` | O cluster veio da 0.2.6 e o T-SQL ampliado ainda não foi ativado. | Atualize todos os nós, faça backup e execute `EXEC cassql_enable_raft_v4` com `CONTROL SERVER`. |
| Grupo de disponibilidade: 1222 no failover | Havia transação aberta no fim da espera. Nada mudou. | Encerre as transações e repita. |
| Grupo de disponibilidade: 41131 | A troca pode ter começado, mas a nova primária não se confirmou no prazo. | Confira o painel Always On antes de repetir. |
| Grupo de disponibilidade: 976, 978 ou 979 ao abrir um banco | A regra de leitura do nó recusou a conexão. | Conecte pelo ouvinte ou use `ApplicationIntent=ReadOnly`, conforme a [regra de leitura](../README.md#grupo-de-disponibilidade). |
| Raft: falta a primeira imagem local após uma queda | O nó já tinha aplicado entradas, mas ainda não publicou a primeira imagem de recuperação. | Preserve a pasta. Use o procedimento de reposição do [cluster Raft](../README.md#cluster-raft-experimental) com um nó íntegro. |
| Raft: o log ou o painel diz que o nó voltou vazio com o mesmo ID | O nó perdeu um log que o líder já havia confirmado. | Siga [Repor um nó perdido](../README.md#repor-um-nó-perdido). Não use `--bootstrap-raft` com o ID antigo. |
