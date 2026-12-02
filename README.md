# casSQL

**Motor de banco de dados relacional nativo em Rust compatível com o ecossistema Microsoft SQL Server.** Implementa o protocolo **MS-TDS 7.4 / 8.0** (TLS 7.4 e **TDS 8.0 Strict**), a linguagem **T-SQL**, armazenamento em páginas de 8 KB com **CRC32**, **WAL ARIES**, **MVCC**, backup/restore **MTF 1.0 (`.bak`)**, **RBAC** e **SQL Agent**. Acompanha o **cas Management Studio** (`casstudio`), ferramenta gráfica no estilo do SSMS, e instaladores nativos para Windows, macOS e Linux.

> **Status:** `v0.1.0`, **Alpha / Beta**. Na auditoria de **2026-11-30**: **336 testes passando**, **0 warnings** de compilação e de Clippy, **247 PASS / 76 PARTIAL / 0 FAIL** em 462 comandos T-SQL. O casSQL já roda fluxos reais com SSMS, DBeaver, `sqlcmd` e outros drivers, mas **ainda não é recomendado para cargas críticas de produção**. Veja as [Limitações Conhecidas](#limitações-conhecidas) e a [Matriz de Compatibilidade](docs/MATRIZ_COMPATIBILIDADE.md).

---

## Sumário

- [O que vem no projeto](#o-que-vem-no-projeto)
- [Downloads (versões de build)](#downloads-versões-de-build)
- [Instalação](#instalação)
- [Como usar](#como-usar)
- [Compilar a partir do código-fonte](#compilar-a-partir-do-código-fonte)
- [Estrutura do repositório](#estrutura-do-repositório)
- [Como melhorar o projeto](#como-melhorar-o-projeto)
- [Publicar uma nova versão no GitHub](#publicar-uma-nova-versão-no-github)
- [Principais recursos](#principais-recursos)
- [Drivers e ferramentas verificados](#drivers-e-ferramentas-verificados)
- [Notas de segurança](#notas-de-segurança)
- [Limitações conhecidas](#limitações-conhecidas)
- [Documentação](#documentação)
- [Licença](#licença)

---

## O que vem no projeto

O workspace Cargo gera **quatro executáveis**:

| Executável | Crate | Função |
| :--- | :--- | :--- |
| `cassql` | `crates/cassql-server` | O servidor de banco de dados (escuta MS-TDS na porta 1433). |
| `cassql-cli` | `tools/cassql-cli` | CLI administrativa: consultas, backup/restore offline, `CHECKDB`, geração de serviço. |
| `cassql-installer` | `install/cassql-installer` | Instala o serviço (systemd, launchd ou WinSW) e define a senha do `sa`. Tem interface gráfica (navegador) e linha de comando. |
| `casstudio` | `casStudio` | **cas Management Studio**: Pesquisador de Objetos, editor T-SQL com IntelliSense, plano de execução, designers, backup/restore, segurança, SQL Agent, Monitor de Atividades. |

Os demais 21 crates em `crates/` são bibliotecas internas do motor (protocolo, parser, executor, armazenamento, WAL, transações, segurança etc.). Veja [Estrutura do repositório](#estrutura-do-repositório).

---

## Downloads (versões de build)

As versões compiladas são publicadas na página de **Releases** do GitHub:

**https://github.com/cas1260/casSQL/releases/latest**

Cada release é gerada automaticamente pelo workflow [`.github/workflows/release.yml`](.github/workflows/release.yml) quando uma tag `v*` é enviada (veja [Publicar uma nova versão](#publicar-uma-nova-versão-no-github)). Arquivos publicados (exemplo para `v0.1.0`):

### Instaladores (recomendado)

| Sistema | Arquivo | Conteúdo |
| :--- | :--- | :--- |
| Windows x64 | `casSQL-0.1.0-x86_64-setup.exe` | Instalador gráfico (servidor, serviço, casStudio e ferramentas) |
| Windows x64 | `casSQL-0.1.0-x86_64.zip` | Pacote portável, sem instalação |
| macOS (Intel + Apple Silicon) | `casSQL-0.1.0-universal.dmg` | `casSQL Setup.app`, `cas Management Studio.app` e os binários |
| macOS (Intel + Apple Silicon) | `casSQL-0.1.0-universal.pkg` | Instalador nativo da Apple (instala em `/usr/local/bin`) |
| Linux Debian/Ubuntu | `cassql_0.1.0_amd64.deb` | Pacote `.deb` com unit systemd e usuário `cassql` |
| Linux Fedora/RHEL/openSUSE | `cassql-0.1.0-1.x86_64.rpm` | Pacote `.rpm` com unit systemd |
| Linux (qualquer distro) | `cassql-0.1.0-amd64-linux.tar.gz` | Pacote portável |

### Binários puros (por alvo de compilação)

| Arquivo | Alvo |
| :--- | :--- |
| `cassql-v0.1.0-x86_64-pc-windows-msvc.zip` | Windows x64 |
| `cassql-v0.1.0-x86_64-unknown-linux-gnu.tar.gz` | Linux x64 (glibc) |
| `cassql-v0.1.0-aarch64-apple-darwin.tar.gz` | macOS Apple Silicon |
| `cassql-v0.1.0-x86_64-apple-darwin.tar.gz` | macOS Intel |

Cada pacote traz `cassql`, `cassql-cli`, `cassql-installer`, `casstudio`, `LICENSE`, `README.md`, `config.example.json` e `.env.example`.

### Verificar a integridade

Toda release traz um `.sha256` por arquivo e o consolidado `SHA256SUMS.txt`:

```bash
# Linux
sha256sum -c SHA256SUMS.txt --ignore-missing
# macOS
shasum -a 256 -c casSQL-0.1.0-universal.dmg.sha256
```

```powershell
# Windows: compare com o conteúdo do .sha256
(Get-FileHash .\casSQL-0.1.0-x86_64-setup.exe -Algorithm SHA256).Hash
Get-Content .\casSQL-0.1.0-x86_64-setup.exe.sha256
```

### Builds locais (`dist/`)

Ao rodar os scripts de empacotamento na sua máquina, os pacotes saem em **`dist/`**, na raiz do repositório. Essa pasta é **ignorada pelo Git** (`.gitignore`): os builds não vão para o código-fonte, só para os Releases do GitHub.

---

## Instalação

A senha do `sa` deve ter **no mínimo 12 caracteres**, com maiúscula, minúscula, dígito e símbolo. Sem senha definida, o servidor não é exposto em rede.

### Windows

1. Baixe e execute `casSQL-<versão>-x86_64-setup.exe`.
2. Escolha o tipo de instalação:
   - **Completa:** servidor, serviço do Windows, casStudio e ferramentas.
   - **Somente ferramentas:** casStudio e linha de comando (para conectar em outro servidor).
   - **Personalizada.**
3. Defina a senha do `sa`, a porta, o endereço de escuta e as pastas de dados e logs.
4. Ao final, o instalador grava a senha, registra o serviço `casSQL` (via [WinSW](https://github.com/winsw/winsw)) e inicia o servidor.

Pasta padrão: `C:\Program Files\casSQL`. A desinstalação remove o serviço mas **preserva a pasta de dados**.

Instalação silenciosa:

```bat
casSQL-0.1.0-x86_64-setup.exe /VERYSILENT /SAPASSWORD="SuaSenhaForte!2026"
casSQL-0.1.0-x86_64-setup.exe /VERYSILENT /GENERATEPASSWORD
casSQL-0.1.0-x86_64-setup.exe /VERYSILENT /SAPASSWORD="..." /PORT=1433 /LISTEN=127.0.0.1 ^
    /DATADIR="D:\casSQL\data" /LOGDIR="D:\casSQL\logs" /DIR="C:\casSQL"

rem Somente casStudio e ferramentas, sem serviço:
casSQL-0.1.0-x86_64-setup.exe /VERYSILENT /TYPE=tools
```

Com `/GENERATEPASSWORD` em modo silencioso, a senha gerada fica em `<destino>\sa-password.txt`. **Guarde-a e apague o arquivo.**

### macOS

**Opção A, `.dmg`:** abra `casSQL-<versão>-universal.dmg`, execute `casSQL Setup.app` (assistente de instalação) e arraste `cas Management Studio.app` para `/Applications`.

**Opção B, `.pkg`:**

```bash
sudo installer -pkg casSQL-0.1.0-universal.pkg -target /
sudo cassql-installer install --generate-password --system-wide
```

O instalador grava o `plist` do launchd e imprime os comandos `launchctl` para você revisar e executar.

> Builds sem assinatura Apple são bloqueados pelo Gatekeeper na primeira abertura. Use **botão direito → Abrir**, ou `xattr -dr com.apple.quarantine "/Applications/cas Management Studio.app"`.

### Linux

**Debian / Ubuntu:**

```bash
sudo apt install ./cassql_0.1.0_amd64.deb
sudo cassql-installer install --generate-password   # ou --sa-password '<senha>'
sudo systemctl enable --now cassql.service
```

**Fedora / RHEL / openSUSE:**

```bash
sudo dnf install ./cassql-0.1.0-1.x86_64.rpm
sudo cassql-installer install --generate-password
sudo systemctl enable --now cassql.service
```

O pacote instala os binários em `/usr/bin`, a unit em `/lib/systemd/system/cassql.service`, cria o usuário `cassql` e as pastas `/var/lib/cassql` e `/var/log/cassql` (permissão `0750`). O serviço **não** inicia sozinho: a senha do `sa` precisa ser definida antes.

Interface gráfica do instalador: `cassql-installer gui`.

### Pacote portável (qualquer sistema)

```bash
tar -xzf cassql-0.1.0-amd64-linux.tar.gz    # ou descompacte o .zip no Windows
cd cassql-0.1.0-amd64-linux
export CASSQL_SA_PASSWORD='MinhaSenhaForte!2026'
./cassql --data-dir ./data --log-dir ./logs
```

### Docker

```bash
cp .env.example .env
# Edite .env e defina uma senha forte em CASSQL_SA_PASSWORD
docker compose up -d --build
docker compose logs -f cassql
```

O `docker-compose.yml` publica a porta apenas em `127.0.0.1:1433`, usa os volumes `cassql_data` e `cassql_logs` e roda o processo com o usuário sem privilégios `cassql`. A imagem contém só `cassql` e `cassql-cli`.

Detalhes do instalador: [`install/README.md`](install/README.md). Operação completa: [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md).

---

## Como usar

### Iniciar o servidor manualmente

```bash
export CASSQL_SA_PASSWORD="MinhaSenhaForte!2026"
export RUST_LOG=info
cassql --data-dir ./data --log-dir ./logs
```

```powershell
$env:CASSQL_SA_PASSWORD = "MinhaSenhaForte!2026"
$env:RUST_LOG = "info"
.\cassql.exe --data-dir .\data --log-dir .\logs
```

| Opção | Padrão | Descrição |
| :--- | :--- | :--- |
| `--config <arquivo.json>` | — | Carrega a configuração de um JSON (validação estrita). Modelo: [`config.example.json`](config.example.json). |
| `--data-dir <pasta>` | `./data` | Catálogo, páginas, WAL e arquivos de segurança. |
| `--log-dir <pasta>` | `./logs` | Logs; o servidor grava `<log_dir>/cassql.log`. |
| `--listen <ip>` | `127.0.0.1` | Interface de rede. |
| `--port <n>` | `1433` | Porta MS-TDS. |
| `--max-connections <n>` | `100` | Conexões simultâneas. |
| `--tls-cert <pem>` / `--tls-key <pem>` | — | Ativa TLS (MS-TDS 7.4 e TDS 8.0 Strict). |
| `--sa-password <senha>` | — | Define a senha do `sa` na inicialização (prefira `CASSQL_SA_PASSWORD`). |
| `--no-auth` | desligado | Desativa a autenticação. **Somente para testes locais isolados.** |

No Windows, a partir do código-fonte, `.\run.ps1` compila e inicia o servidor (exige `CASSQL_SA_PASSWORD`).

### cas Management Studio

```bash
casstudio                                  # abre a janela de conexão
casstudio -S 127.0.0.1,1433 -U sa -d master
casstudio consulta1.sql consulta2.sql      # abre arquivos no editor
```

A interface é servida em `127.0.0.1` e abre em modo aplicativo no navegador Chromium do sistema (Edge no Windows; Chrome, Edge, Chromium ou Brave no macOS e no Linux). Senhas salvas são cifradas com AES-256-GCM. Detalhes: [`casStudio/README.md`](casStudio/README.md).

### `cassql-cli`

```bash
export CASSQL_PASSWORD="MinhaSenhaForte!2026"

# Consulta
cassql-cli query --host 127.0.0.1 --user sa --database master \
  --sql "SELECT @@VERSION AS versao, DB_NAME() AS banco"

# Script .sql
cassql-cli query --host 127.0.0.1 --user sa --file ./meu_script.sql

# TDS 8.0 Strict TLS com validação do certificado
cassql-cli query --host 127.0.0.1 --user sa --tls --ca-cert ./certs/ca.pem --sql "SELECT 1"
```

| Subcomando | Função |
| :--- | :--- |
| `query` | Executa T-SQL num servidor via MS-TDS 7.4 / 8.0. |
| `backup` | Backup offline de um banco para `.bak` (`--compress`, `--key` para AES-256-GCM). |
| `restore` | Restaura um `.bak` numa pasta de dados (`--replace`, `--norecovery`, `--file`). |
| `inspect-backup` / `header-only` / `file-list` / `verify-backup` | Inspeção de arquivos `.bak` (equivalentes a `RESTORE HEADERONLY` / `FILELISTONLY` / `VERIFYONLY`). |
| `checkdb` | `DBCC CHECKDB` offline sobre uma pasta de dados. |
| `service-config` | Gera unit systemd, plist launchd ou XML do WinSW. |

Use `cassql-cli <subcomando> --help` para ver todas as opções.

### Outros clientes

Qualquer cliente SQL Server funciona. Exemplo com `sqlcmd`:

```bash
sqlcmd -S 127.0.0.1,1433 -U sa -P "MinhaSenhaForte!2026" -Q "SELECT @@VERSION"
```

No SSMS, DBeaver ou Azure Data Studio, use servidor `127.0.0.1,1433`, autenticação SQL Server e o login `sa`.

---

## Compilar a partir do código-fonte

**Pré-requisitos:**

- [Rust estável](https://rustup.rs/) (Edition 2021).
- `cmake` e compilador C/C++ (usados pelo `aws-lc-sys`, dependência do `rustls`). No Windows: Visual Studio Build Tools com "Desenvolvimento para desktop com C++".

```bash
git clone https://github.com/cas1260/casSQL.git
cd casSQL

# Os quatro executáveis
cargo build --release --locked -p cassql-server -p cassql-cli -p cassql-installer -p casstudio
```

Os binários saem em `target/release/`.

### Gerar os instaladores localmente

Cada script compila os quatro binários, monta a árvore de instalação e grava os pacotes em `dist/`. Use `--skip-build` / `-SkipBuild` para reaproveitar binários já compilados.

| Sistema | Comando | Requisitos | Saída |
| :--- | :--- | :--- | :--- |
| Windows | `.\install\packaging\build-windows.ps1 -Version 0.1.0` | [Inno Setup 6](https://jrsoftware.org/isdl.php) (`winget install -e JRSoftware.InnoSetup`). Sem ele, gera um self-extractor simples. | `.exe`, `.zip` |
| Linux | `install/packaging/build-linux.sh --version 0.1.0 --arch amd64` | `dpkg-deb`; `rpmbuild` opcional | `.deb`, `.rpm`, `.tar.gz` |
| macOS | `install/packaging/build-macos.sh --version 0.1.0 --arch universal` | Xcode Command Line Tools (`hdiutil`, `pkgbuild`, `lipo`) | `.dmg`, `.pkg` |
| `.dmg` fora do macOS | `install/packaging/build-dmg.sh --payload <pasta-com-binários-darwin>` | `xorriso` | `.dmg` (sem assinatura) |

Detalhes, assinatura e notarização no macOS: [`install/packaging/README.md`](install/packaging/README.md).

---

## Estrutura do repositório

```text
casSQL/
├── crates/                     Bibliotecas do motor (21) + servidor
│   ├── cassql-server/          Binário `cassql` (entrada, CLI, logs)
│   ├── cassql-net/             Servidor TCP/TLS, limites de conexão, timeouts
│   ├── cassql-tds/             Protocolo MS-TDS (PreLogin, Login7, Batch, RPC, tokens)
│   ├── cassql-sql-lexer/       Tokenizador T-SQL (inclui GO)
│   ├── cassql-sql-parser/      AST de DDL/DML/DQL/procedural/backup
│   ├── cassql-sql-bind/        Resolução semântica de nomes e tipos
│   ├── cassql-plan/            Plano lógico/físico e cache de planos
│   ├── cassql-exec/            Executor (Engine, sessões, relacional e procedural)
│   ├── cassql-funcs/           Funções nativas (string, math, data, JSON, XML, PARSE)
│   ├── cassql-types/           SqlValue, SqlType, Decimal38, datas, collations
│   ├── cassql-catalog/         Catálogo multi-database, views sys.* e INFORMATION_SCHEMA
│   ├── cassql-storage/         Páginas 8 KB, Buffer Pool LRU, heap, B-Tree, LOB
│   ├── cassql-wal/             Write-Ahead Log e recuperação ARIES
│   ├── cassql-txn/             Transações, locks, deadlocks, MVCC
│   ├── cassql-auth/            Logins, PBKDF2, RBAC, lockout, auditoria
│   ├── cassql-crypto/          AES-256-GCM, SMK/DMK, chaves, certificados
│   ├── cassql-backup/          Backup/restore MTF 1.0 (.bak)
│   ├── cassql-agent/           SQL Agent (jobs, agendas, alertas, operadores)
│   ├── cassql-admin/           sp_configure, DBCC CHECKDB, sp_help*, sp_who
│   ├── cassql-diag/            DMVs e diagnóstico
│   ├── cassql-platform/        Integração com SO (fsync, systemd, launchd, WinSW)
│   └── cassql-core/            Erros, configuração, IDs, níveis de isolamento
├── tools/cassql-cli/           Binário `cassql-cli`
├── install/
│   ├── cassql-installer/       Binário `cassql-installer` (GUI + CLI)
│   └── packaging/              Scripts de empacotamento (.exe, .dmg, .pkg, .deb, .rpm)
├── casStudio/                  Binário `casstudio` (backend Rust + UI em ui/)
├── docs/                       Arquitetura, compatibilidade, operação, auditoria
├── .github/workflows/          ci.yml (testes) e release.yml (builds e Releases)
├── Dockerfile, docker-compose.yml, .env.example
├── config.example.json         Modelo de configuração do servidor
├── run.ps1                     Compila e inicia o servidor no Windows (desenvolvimento)
└── dist/                       Pacotes gerados localmente (ignorado pelo Git)
```

Arquitetura em camadas e diagrama de dependências: [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md).

---

## Como melhorar o projeto

### Ciclo de desenvolvimento

```bash
cargo build --workspace                       # compila tudo
cargo test --workspace --locked               # testes (o CI usa RUSTFLAGS="-D warnings")
cargo clippy --workspace --locked -- -D warnings
cargo fmt --all
node casStudio/ui/tests/run.mjs               # testes da UI do casStudio (Node.js)
```

O CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) roda Clippy e testes em Windows, macOS e Linux a cada push ou pull request para `main`. Um PR só deve entrar com o CI verde.

Para editar a UI do casStudio sem recompilar, sirva os arquivos direto do disco:

```bash
CASSTUDIO_UI_DIR=casStudio/ui cargo run -p casstudio
```

### Onde mexer

| Quero... | Onde |
| :--- | :--- |
| Suportar uma nova sintaxe T-SQL | `cassql-sql-lexer` (tokens), `cassql-sql-parser` (AST), `cassql-exec` (execução) |
| Adicionar uma função nativa (`FORMAT`, `STRING_AGG`...) | `cassql-funcs` |
| Adicionar uma view `sys.*` ou DMV | `cassql-catalog` / `cassql-diag` |
| Adicionar uma stored procedure de sistema (`sp_*`) | `cassql-admin` (ou `cassql-agent` para `msdb`) |
| Corrigir compatibilidade com um driver ou ferramenta | `cassql-tds` (tokens) e `cassql-net` (sessão) |
| Melhorar armazenamento ou desempenho de I/O | `cassql-storage`, `cassql-wal` |
| Melhorar o Studio | `casStudio/src` (backend) e `casStudio/ui` (interface); donos de cada arquivo em [`casStudio/README.md`](casStudio/README.md) |
| Mudar o instalador ou os pacotes | `install/cassql-installer`, `install/packaging` |

Compare sempre o comportamento com o SQL Server real: mesma saída, mesmos códigos de erro (`Msg`, `Severity`, `State`). A [Matriz de Compatibilidade](docs/MATRIZ_COMPATIBILIDADE.md) mostra o que está `PARTIAL` e é o melhor ponto de partida para contribuições. As [Limitações Conhecidas](#limitações-conhecidas) funcionam como roadmap.

### Contribuir

1. Faça um fork e crie um branch (`feat/minha-melhoria` ou `fix/descricao`).
2. Escreva o teste junto com a mudança.
3. Rode `cargo test`, `cargo clippy` e `cargo fmt`.
4. Registre a mudança no topo do [`CHANGELOG.md`](CHANGELOG.md), numa seção `## [Não publicado]`.
5. Abra o pull request usando o template do repositório.

Convenções completas: [`CONTRIBUTING.md`](CONTRIBUTING.md). Vulnerabilidades: siga [`SECURITY.md`](SECURITY.md) e **não** abra issue pública.

---

## Publicar uma nova versão no GitHub

A release é toda automática a partir de uma tag:

1. Atualize a versão em `Cargo.toml` (`[workspace.package] version = "0.2.0"`) e rode `cargo build` para atualizar o `Cargo.lock`.
2. No [`CHANGELOG.md`](CHANGELOG.md), renomeie `## [Não publicado]` para `## [0.2.0] - AAAA-MM-DD`.
3. Faça o commit e envie para `main`. Espere o CI ficar verde.
4. Crie e envie a tag:

   ```bash
   git tag v0.2.0
   git push origin v0.2.0
   ```

O workflow [`release.yml`](.github/workflows/release.yml) então:

- compila os binários para Windows x64, Linux x64, macOS Intel e macOS Apple Silicon;
- gera os instaladores `.exe`, `.dmg`/`.pkg` (universal), `.deb`, `.rpm` e `.tar.gz` em runners nativos;
- consolida o `SHA256SUMS.txt` e confere todos os hashes;
- publica tudo em **https://github.com/cas1260/casSQL/releases** com notas geradas a partir dos commits.

Tags com hífen (`v0.2.0-beta.1`, `v0.2.0-rc.1`) são publicadas como **pré-release**.

Para assinar os pacotes macOS, cadastre o secret `CASSQL_CODESIGN_ID` (ex.: `Developer ID Application: SUA EMPRESA (TEAMID)`) em **Settings → Secrets and variables → Actions**. Sem ele, os pacotes macOS saem sem assinatura.

---

## Principais recursos

- **Protocolo MS-TDS 7.4 e 8.0 + TLS nativo (`rustls` / `tokio-rustls`):**
  - Framing multi-pacote, `PreLogin`, `Login7`, `SQL Batch`, `RPC` (`sp_executesql`, `sp_prepare`/`sp_execute`/`sp_prepexec`/`sp_unprepare`), `TransactionManager` e `Attention`.
  - **MS-TDS 7.4 com TLS encapsulado** e **TDS 8.0 Strict TLS** (ALPN `tds/8.0`) na mesma porta TCP.
  - Limite de conexões (`max_connections`) com proteção contra Slowloris (30 s no handshake, 600 s de inatividade).
- **Motor T-SQL relacional e procedural:**
  - `SELECT`, `INNER`/`LEFT`/`RIGHT`/`FULL`/`CROSS JOIN`, `APPLY`, subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `GROUP BY`/`HAVING`, `TOP`, `OFFSET ... FETCH`, **window functions**, **CTEs simples e recursivas**, `IS [NOT] DISTINCT FROM`, `PIVOT`/`UNPIVOT`, `FOR JSON PATH` e `FOR XML` (**51/51 PASS em DQL**).
  - DML completo (`INSERT`/`UPDATE`/`DELETE` com `OUTPUT`, `SELECT INTO`, `INSERT EXEC`, `MERGE`, `TRUNCATE TABLE`) e DDL multi-database (`DATABASE`, `SCHEMA`, `ALTER SCHEMA ... TRANSFER`, `TABLE`, `INDEX`, `VIEW`, `PROCEDURE`, `FUNCTION`, `TRIGGER`, `SEQUENCE`, `SYNONYM`, `SERVER ROLE`).
  - Constraints verificadas em runtime (`PRIMARY KEY`, `FOREIGN KEY` com `ON DELETE`/`ON UPDATE` `CASCADE`/`SET NULL`/`SET DEFAULT`/`NO ACTION`, `UNIQUE`, `CHECK`, `DEFAULT`, `NOT NULL`, `IDENTITY`) com os códigos de erro do SQL Server (`2627`, `547`, `515`, `8115`, `8134`, `8631`).
  - Blocos procedurais e cursores (**37/37 PASS**): `DECLARE`, `SET`, `IF`/`ELSE`, `WHILE`, `WAITFOR`, `BEGIN TRY`/`CATCH`, `THROW`, `RAISERROR`, cursores scroll, tabelas temporárias `#tmp`, parâmetros `OUTPUT`, limite de recursão 256.
  - Tipos do SQL Server (`DECIMAL` até precisão 38, `MONEY`, datas e horas, `UNIQUEIDENTIFIER`, `NVARCHAR(MAX)`, collations, lógica de 3 valores), `PARSE`/`TRY_PARSE` com culturas (`pt-BR`, `de-DE`, `en-US`), validação inicial de `json`, `vector(n)` e `VECTOR_DISTANCE`.
  - Mais de **80 views de catálogo** (`sys.*`, `INFORMATION_SCHEMA.*`) e DMVs vivas (`sys.dm_exec_sessions`, `sys.dm_exec_requests`, `sys.dm_exec_connections`, `sys.dm_exec_query_stats`, `sys.dm_tran_locks`).
- **Armazenamento, WAL ARIES e transações ACID:**
  - Páginas de **8 KB** com **CRC32** obrigatório, Buffer Pool **LRU** configurável, overflow **LOB** e índices B-Tree.
  - **WAL** com CRC32, reparo de cauda, `CHECKPOINT` e recuperação **ARIES** (Redo/Undo) de DML e DDL.
  - **6 níveis de isolamento** do SQL Server (incluindo `SNAPSHOT` e `READ_COMMITTED_SNAPSHOT`), 12 modos de lock, escalonamento, detector de deadlocks (erro `1205`) e **MVCC** (erro `3960`).
- **Backup e restore MTF 1.0 (`.bak`):**
  - `BACKUP DATABASE`/`LOG` (`FULL`, `DIFFERENTIAL`, `COPY_ONLY`, `COMPRESSION`, `CHECKSUM`, `INIT`/`NOINIT`) e `RESTORE DATABASE`/`LOG`/`HEADERONLY`/`FILELISTONLY`/`LABELONLY`/`VERIFYONLY` (`FILE`, `MOVE`, `REPLACE`, `RECOVERY`/`NORECOVERY`).
  - Criptografia **AES-256-GCM** de backups pelo `cassql-cli`.
- **Segurança e criptografia:**
  - Senhas com **PBKDF2-HMAC-SHA256** (100.000 iterações, salt aleatório, comparação em tempo constante), política de senha, bloqueio após 5 falhas (300 s) e `RESTRICTED_USER`.
  - **RBAC** (`GRANT`/`DENY`/`REVOKE`, roles fixas e customizadas) e trilha de auditoria JSONL (`security_audit.log`).
  - Hierarquia **SMK → DMK → chaves simétricas / certificados** com AES-256-GCM.
- **SQL Agent, observabilidade e operação:**
  - Agendador compatível com `msdb` (jobs multi-step, agendas, histórico, alertas, operadores, `msdb.dbo.sp_*`).
  - `DBCC CHECKDB`, `sp_configure`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename`, logs estruturados com `RUST_LOG`.
- **Código enxuto e auditável:** workspace Cargo com 25 membros, dependências travadas em `Cargo.lock`, **0 `unsafe` no motor SQL** (os poucos blocos `unsafe` são zeroização de segredos e a anexação de console do casStudio no Windows).

---

## Drivers e ferramentas verificados

| Cliente / driver | Protocolo / pilha | Escopo verificado |
| :--- | :--- | :--- |
| **SSMS 19 / 20 + Microsoft SMO (`172.64.0`)** | `Microsoft.Data.SqlClient 6.0.1` / MS-TDS 7.4 e 8.0 | Conexão, Object Explorer, `Table.Create()`/`Script()`, `View.Create()`, `BACKUP`/`RESTORE` |
| **DBeaver** | `mssql-jdbc` 13.2.1 | **42/42 PASS** nas consultas do plugin `org.jkiss.dbeaver.ext.mssql` |
| **`sqlcmd` (ODBC Driver 17)** | ODBC / MS-TDS 7.4 | Smoke tests + auditoria dos **462 comandos T-SQL** |
| **unixODBC (`isql`)** | `libtdsodbc.so` / MS-TDS 7.4 | Conexão, DDL, DML, `sys.databases` e catálogo |
| **FreeTDS (`tsql`)** | MS-TDS 7.4 | Conexão, consultas de sistema e leitura de dados |
| **`cassql-cli`** | MS-TDS 7.4 / TDS 8.0 Strict TLS | `query`, backup/restore, `checkdb`, `service-config` |
| **cas Management Studio** | MS-TDS 7.4 / 8.0 | Ferramenta oficial do projeto |

---

## Notas de segurança

- **Bind seguro por padrão:** o servidor escuta só em **`127.0.0.1:1433`**.
- **Sem senha padrão em rede:** ao escutar numa interface externa (ex.: `0.0.0.0`) com a senha padrão de bootstrap, o servidor **recusa iniciar**. Defina sempre `CASSQL_SA_PASSWORD` ou use `ALTER LOGIN sa WITH PASSWORD = '...'`.
- **TLS em trânsito:** para acesso fora de `127.0.0.1`, use `--tls-cert` e `--tls-key`.
- **Nunca use `--no-auth`** fora de testes locais isolados.
- Checklist de hardening e reporte de vulnerabilidades: [`SECURITY.md`](SECURITY.md).

---

## Limitações conhecidas

1. **Estágio Alpha / Beta:** não substitui o Microsoft SQL Server em produção crítica. Valide seu workload e mantenha backups.
2. **Escalabilidade:** os índices persistidos em `indexes.json` operam em memória e o catálogo usa um `Mutex` global. Hoje o foco são cargas leves e médias, desenvolvimento, homologação e automação.
3. **`.bak` do Microsoft SQL Server:** o ciclo `BACKUP`/`RESTORE` é validado entre instâncias casSQL. Restaurar `.bak` gerados pelo SQL Server oficial (principalmente streams `MQDA` comprimidos ou criptografados) ainda não é suportado.
4. **`datetime2(7)`:** armazenado em microssegundos; a 7ª casa decimal é truncada.
5. **Fora do escopo da `v0.1.0`:** Always On, Replication, Mirroring, Log Shipping, SQL CLR, Service Broker, Linked Servers, MSDTC, In-Memory OLTP, Columnstore, Full-Text Search, `GEOGRAPHY`/`GEOMETRY`, `HIERARCHYID`, MARS, Bulk Load (`0x07`), autenticação Windows/Kerberos/Entra ID, TDE, Always Encrypted, RLS e Dynamic Data Masking.
6. **Tipos TDS 2025:** `json` e `vector(n)` trafegam como texto no protocolo (sem os tokens binários `0xF4` / `0xF5`).
7. **Serviço no Windows:** `cassql.exe` é um executável de console. O instalador usa o WinSW como wrapper; `sc.exe start` direto no `cassql.exe` falha com erro 1053.

---

## Documentação

| Documento | Conteúdo |
| :--- | :--- |
| [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md) | Camadas, fluxo MS-TDS, storage, WAL ARIES e catálogo dos crates |
| [`docs/MATRIZ_COMPATIBILIDADE.md`](docs/MATRIZ_COMPATIBILIDADE.md) | Compatibilidade T-SQL, drivers, plataformas e placar dos 462 comandos |
| [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md) | Operação, Docker, CLI, serviços, backup/restore e troubleshooting |
| [`docs/RELATORIO_AUDITORIA.md`](docs/RELATORIO_AUDITORIA.md) | Relatório técnico de auditoria |
| [`install/README.md`](install/README.md) | `cassql-installer` (GUI e CLI) e arquivos gerados por SO |
| [`install/packaging/README.md`](install/packaging/README.md) | Geração dos instaladores, assinatura e notarização |
| [`casStudio/README.md`](casStudio/README.md) | cas Management Studio: layout, API HTTP e contrato da UI |
| [`SECURITY.md`](SECURITY.md) | Política de segurança e hardening |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | Como compilar, testar e contribuir |
| [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) | Código de conduta (Contributor Covenant v2.1) |
| [`CHANGELOG.md`](CHANGELOG.md) | Histórico de versões |

---

## Licença

Distribuído sob a **Licença MIT**. Veja [`LICENSE`](LICENSE).

`Copyright (c) 2026 casSQL Team`

---

## Autor

**Cleber Almeida Soares** · [cas1260@gmail.com](mailto:cas1260@gmail.com)
