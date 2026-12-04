# casSQL

[![Release](https://img.shields.io/github/v/release/cas1260/casSQL?label=release)](https://github.com/cas1260/casSQL/releases/latest)
[![CI](https://github.com/cas1260/casSQL/actions/workflows/ci.yml/badge.svg)](https://github.com/cas1260/casSQL/actions/workflows/ci.yml)
[![Licença](https://img.shields.io/github/license/cas1260/casSQL)](LICENSE)

**Banco de dados relacional escrito em Rust que fala o protocolo e a linguagem do Microsoft SQL Server.** SSMS, DBeaver, `sqlcmd` e os drivers ODBC, JDBC e .NET conectam nele sem driver próprio: o casSQL implementa o **MS-TDS 7.4 / 8.0**, o **T-SQL**, armazenamento próprio com **WAL** e **MVCC**, backup em **`.bak`**, **RBAC** e **SQL Agent**. Acompanha o **cas Management Studio** (`casstudio`), ferramenta gráfica no estilo do SSMS, e instaladores para Windows, macOS e Linux.

> **Alpha / Beta.** Serve hoje para desenvolvimento, homologação, automação e cargas leves. **Não use como único lugar de dados que você não pode perder:** há um defeito conhecido de perda de linhas após queda do processo. Leia as [Limitações conhecidas](#limitações-conhecidas) antes de decidir.

---

## Sumário

- [Situação atual](#situação-atual)
- [Início rápido](#início-rápido)
- [O que vem no projeto](#o-que-vem-no-projeto)
- [Downloads](#downloads)
- [Instalação](#instalação)
- [Como usar](#como-usar)
- [Trazer um banco do SQL Server](#trazer-um-banco-do-sql-server)
- [Principais recursos](#principais-recursos)
- [Compatibilidade verificada](#compatibilidade-verificada)
- [Notas de segurança](#notas-de-segurança)
- [Limitações conhecidas](#limitações-conhecidas)
- [Compilar a partir do código-fonte](#compilar-a-partir-do-código-fonte)
- [Estrutura do repositório](#estrutura-do-repositório)
- [Como contribuir](#como-contribuir)
- [Publicar uma nova versão](#publicar-uma-nova-versão)
- [Documentação](#documentação)
- [Licença](#licença)

---

## Situação atual

| | |
| :--- | :--- |
| **Versão publicada** | [`v0.1.1`](https://github.com/cas1260/casSQL/releases/tag/v0.1.1), de 2026-12-04 |
| **Novo na `v0.1.1`** | Serviço nativo do Windows · `datetime2(7)` com precisão de 100 ns · `json` e `vector` binários no TDS · `RESTORE` de `.bak` do Microsoft SQL Server (parcial) · `FOR ATTACH` corrigido. Detalhes no [`CHANGELOG.md`](CHANGELOG.md). |
| **Testes da `v0.1.1`** | 466 passando, 0 falhas, 4 ignorados (dependem de arquivos reais do SQL Server). Clippy com `--all-targets -D warnings` sem avisos. Medido em 2026-12-04, no Windows x64. |
| **Auditoria T-SQL** | 462 comandos: 247 `PASS`, 76 `PARTIAL`, 0 `FAIL`, 131 `UNSUPPORTED`, 8 `DEPRECATED`. Feita em 2026-11-30, na `v0.1.0`, e **não repetida** na `v0.1.1`. Placar completo na [Matriz de Compatibilidade](docs/MATRIZ_COMPATIBILIDADE.md). |

> **Não volte da `v0.1.1` para a `v0.1.0` com os mesmos dados.** O formato em disco de datas e de `vector` mudou, e a `v0.1.0` não recusa o formato novo: ela abre a pasta de dados sem erro e devolve `NULL` no lugar das linhas, e restaura um `.bak` novo sem avisar. No sentido contrário funciona: a `v0.1.1` lê pastas de dados e `.bak` da `v0.1.0` (os valores que ela gravou continuam com 6 casas decimais). Faça backup antes de atualizar.

---

## Início rápido

**1. Suba o servidor** com o [pacote portável](#downloads):

```bash
# Linux
tar -xzf cassql-0.1.1-amd64-linux.tar.gz && cd cassql-0.1.1-amd64
export CASSQL_SA_PASSWORD='MinhaSenhaForte!2026'
./cassql --data-dir ./data --log-dir ./logs
```

```powershell
# Windows, dentro da pasta do .zip descompactado
$env:CASSQL_SA_PASSWORD = 'MinhaSenhaForte!2026'
.\bin\cassql.exe --data-dir .\data --log-dir .\logs
```

**2. Conecte com qualquer cliente SQL Server**, em `127.0.0.1,1433`, login `sa`:

```bash
sqlcmd -S 127.0.0.1,1433 -U sa -P 'MinhaSenhaForte!2026'
```

**3. Rode T-SQL:**

```sql
CREATE DATABASE Loja;
GO
USE Loja;
GO
CREATE TABLE dbo.pedidos (
    id      int IDENTITY PRIMARY KEY,
    cliente nvarchar(40)  NOT NULL,
    valor   decimal(10,2) NOT NULL
);
INSERT dbo.pedidos (cliente, valor) VALUES (N'Ana', 120.50), (N'Bruno', 80), (N'Ana', 39.90);

SELECT cliente, SUM(valor) AS total, RANK() OVER (ORDER BY SUM(valor) DESC) AS posicao
FROM dbo.pedidos GROUP BY cliente ORDER BY posicao;
GO
```

```text
cliente  total   posicao
Ana      160.40  1
Bruno    80.00   2
```

Para os clientes, o servidor se apresenta como SQL Server 2022 (`16.0.1000.6`, nível de compatibilidade 160).

---

## O que vem no projeto

O workspace Cargo gera **quatro executáveis**:

| Executável | Crate | Função |
| :--- | :--- | :--- |
| `cassql` | `crates/cassql-server` | O servidor de banco de dados (escuta MS-TDS na porta 1433). |
| `cassql-cli` | `tools/cassql-cli` | CLI administrativa: consultas, backup/restore offline, `CHECKDB`, geração de serviço. |
| `cassql-installer` | `install/cassql-installer` | Instala o serviço (systemd, launchd ou Windows) e define a senha do `sa`. Tem interface gráfica (navegador) e linha de comando. |
| `casstudio` | `casStudio` | **cas Management Studio**: Pesquisador de Objetos, editor T-SQL com IntelliSense, plano de execução, designers, backup/restore, segurança, SQL Agent, Monitor de Atividades. |

Os outros 21 crates em `crates/` são as bibliotecas do motor. Veja a [Estrutura do repositório](#estrutura-do-repositório).

---

## Downloads

Pacotes da **`v0.1.1`** (todas as versões em [Releases](https://github.com/cas1260/casSQL/releases)):

| Sistema | Arquivo | Conteúdo |
| :--- | :--- | :--- |
| Windows x64 | [`casSQL-0.1.1-x86_64-setup.exe`](https://github.com/cas1260/casSQL/releases/download/v0.1.1/casSQL-0.1.1-x86_64-setup.exe) | Instalador gráfico (servidor, serviço, casStudio e ferramentas) |
| Windows x64 | [`casSQL-0.1.1-x86_64.zip`](https://github.com/cas1260/casSQL/releases/download/v0.1.1/casSQL-0.1.1-x86_64.zip) | Pacote portável, sem instalação (executáveis em `bin\`) |
| macOS (Intel + Apple Silicon) | [`casSQL-0.1.1-universal.dmg`](https://github.com/cas1260/casSQL/releases/download/v0.1.1/casSQL-0.1.1-universal.dmg) | `casSQL Setup.app`, `cas Management Studio.app` e os binários |
| macOS (Intel + Apple Silicon) | [`casSQL-0.1.1-universal.pkg`](https://github.com/cas1260/casSQL/releases/download/v0.1.1/casSQL-0.1.1-universal.pkg) | Instalador nativo da Apple (instala em `/usr/local/bin`) |
| Debian / Ubuntu | [`cassql_0.1.1_amd64.deb`](https://github.com/cas1260/casSQL/releases/download/v0.1.1/cassql_0.1.1_amd64.deb) | Pacote `.deb` com unit systemd e usuário `cassql` |
| Fedora / RHEL / openSUSE | [`cassql-0.1.1-1.x86_64.rpm`](https://github.com/cas1260/casSQL/releases/download/v0.1.1/cassql-0.1.1-1.x86_64.rpm) | Pacote `.rpm` com unit systemd |
| Linux (qualquer distro) | [`cassql-0.1.1-amd64-linux.tar.gz`](https://github.com/cas1260/casSQL/releases/download/v0.1.1/cassql-0.1.1-amd64-linux.tar.gz) | Pacote portável (pasta `cassql-0.1.1-amd64`) |

Os pacotes portáveis trazem `cassql`, `cassql-cli`, `cassql-installer`, `casstudio`, `LICENSE`, `config.example.json` e este README (como `README-casSQL.md`).

Também há binários puros por alvo de compilação: [Windows x64](https://github.com/cas1260/casSQL/releases/download/v0.1.1/cassql-v0.1.1-x86_64-pc-windows-msvc.zip), [Linux x64 (glibc)](https://github.com/cas1260/casSQL/releases/download/v0.1.1/cassql-v0.1.1-x86_64-unknown-linux-gnu.tar.gz) e [macOS Intel](https://github.com/cas1260/casSQL/releases/download/v0.1.1/cassql-v0.1.1-x86_64-apple-darwin.tar.gz). No Mac com chip Apple, use o `.dmg` ou o `.pkg` universal.

**Verificar a integridade.** Toda release traz um `.sha256` por arquivo e o consolidado [`SHA256SUMS.txt`](https://github.com/cas1260/casSQL/releases/download/v0.1.1/SHA256SUMS.txt):

```bash
sha256sum -c SHA256SUMS.txt --ignore-missing                # Linux
shasum -a 256 -c casSQL-0.1.1-universal.dmg.sha256          # macOS
```

```powershell
# Windows: compare com o conteúdo do .sha256
(Get-FileHash .\casSQL-0.1.1-x86_64-setup.exe -Algorithm SHA256).Hash
Get-Content .\casSQL-0.1.1-x86_64-setup.exe.sha256
```

---

## Instalação

O instalador exige uma senha do `sa` com **no mínimo 12 caracteres**, com maiúscula, minúscula, dígito e símbolo. Enquanto a senha do `sa` não for definida, o servidor só aceita escutar em `127.0.0.1`.

### Windows

1. Baixe e execute `casSQL-<versão>-x86_64-setup.exe`.
2. Escolha o tipo de instalação:
   - **Completa:** servidor, serviço do Windows, casStudio e ferramentas.
   - **Somente ferramentas:** casStudio e linha de comando (para conectar em outro servidor).
   - **Personalizada.**
3. Defina a senha do `sa`, a porta, o endereço de escuta e as pastas de dados e logs.
4. Ao final, o instalador grava a senha, registra o serviço `casSQL` (via [WinSW](https://github.com/winsw/winsw)) e inicia o servidor.

Pasta padrão: `C:\Program Files\casSQL`. A desinstalação para e remove o serviço, mas **preserva a pasta de dados**.

Instalação silenciosa:

```bat
casSQL-0.1.1-x86_64-setup.exe /VERYSILENT /SAPASSWORD="SuaSenhaForte!2026"
casSQL-0.1.1-x86_64-setup.exe /VERYSILENT /GENERATEPASSWORD
casSQL-0.1.1-x86_64-setup.exe /VERYSILENT /SAPASSWORD="..." /PORT=1433 /LISTEN=127.0.0.1 ^
    /DATADIR="D:\casSQL\data" /LOGDIR="D:\casSQL\logs" /DIR="C:\casSQL"

rem Somente casStudio e ferramentas, sem serviço:
casSQL-0.1.1-x86_64-setup.exe /VERYSILENT /TYPE=tools
```

Com `/GENERATEPASSWORD` em modo silencioso, a senha gerada fica em `<destino>\sa-password.txt`. **Guarde-a e apague o arquivo.**

> **Serviço sem wrapper.** Desde a `v0.1.1`, o `cassql.exe` implementa o protocolo de serviço do Windows: `sc.exe create` e `sc.exe start` funcionam direto, sem WinSW. Com o `cassql.exe` da `v0.1.0` isso falha com o erro 1053. `cassql-cli service-config --os windows` imprime os comandos `sc.exe` prontos; o passo a passo está em [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md). O instalador continua usando o WinSW.

### macOS

**Opção A, `.dmg`:** abra `casSQL-<versão>-universal.dmg`, execute `casSQL Setup.app` (assistente de instalação) e arraste `cas Management Studio.app` para `/Applications`.

**Opção B, `.pkg`:**

```bash
sudo installer -pkg casSQL-0.1.1-universal.pkg -target /
sudo cassql-installer install --generate-password --system-wide
```

O instalador grava o `plist` do launchd e imprime os comandos `launchctl` para você revisar e executar.

> Builds sem assinatura Apple são bloqueados pelo Gatekeeper na primeira abertura. Use **botão direito → Abrir**, ou `xattr -dr com.apple.quarantine "/Applications/cas Management Studio.app"`.

### Linux

```bash
# Debian / Ubuntu
sudo apt install ./cassql_0.1.1_amd64.deb
# Fedora / RHEL / openSUSE
sudo dnf install ./cassql-0.1.1-1.x86_64.rpm

sudo cassql-installer install --generate-password   # ou --sa-password '<senha>'
sudo systemctl enable --now cassql.service
```

O pacote instala os binários em `/usr/bin`, a unit em `/lib/systemd/system/cassql.service`, cria o usuário `cassql` e as pastas `/var/lib/cassql` e `/var/log/cassql` (permissão `0750`). O serviço **não** inicia sozinho: a senha do `sa` precisa ser definida antes.

Interface gráfica do instalador: `cassql-installer gui`.

### Pacote portável

Sem instalação e sem serviço: descompacte e rode, como no [Início rápido](#início-rápido). A pasta de dados é a que você indicar em `--data-dir`.

### Docker

A imagem é construída a partir do código-fonte:

```bash
git clone https://github.com/cas1260/casSQL.git && cd casSQL
cp .env.example .env
# Edite .env e defina uma senha forte em CASSQL_SA_PASSWORD
docker compose up -d --build
docker compose logs -f cassql
```

O `docker-compose.yml` publica a porta apenas em `127.0.0.1:1433`, usa os volumes `cassql_data` e `cassql_logs` e roda o processo com o usuário sem privilégios `cassql`. A imagem contém só `cassql` e `cassql-cli`.

Detalhes do instalador: [`install/README.md`](install/README.md). Operação completa: [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md).

---

## Como usar

### O servidor

```bash
export CASSQL_SA_PASSWORD='MinhaSenhaForte!2026'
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
| `--config <arquivo.json>` | — | Carrega a configuração de um JSON. Modelo: [`config.example.json`](config.example.json). |
| `--data-dir <pasta>` | `./data` | Catálogo, páginas, WAL e arquivos de segurança. |
| `--log-dir <pasta>` | `./logs` | Logs; o servidor grava `<log_dir>/cassql.log`. |
| `--listen <ip>` | `127.0.0.1` | Interface de rede. |
| `--port <n>` | `1433` | Porta MS-TDS. |
| `--max-connections <n>` | `100` | Conexões simultâneas. |
| `--tls-cert <pem>` / `--tls-key <pem>` | — | Ativa TLS (MS-TDS 7.4 e TDS 8.0 Strict). |
| `--sa-password <senha>` | — | Redefine a senha do `sa` **a cada partida**. |
| `--no-auth` | desligado | Desativa a autenticação. **Somente para testes locais isolados.** |

**A variável `CASSQL_SA_PASSWORD` só vale na primeira inicialização de uma pasta de dados.** Numa pasta que já existe ela não troca a senha: use `ALTER LOGIN sa WITH PASSWORD = '...'`.

No Windows, a partir do código-fonte, `.\run.ps1` compila e inicia o servidor (exige `CASSQL_SA_PASSWORD`).

### cas Management Studio

```bash
casstudio                                  # abre a janela de conexão
casstudio -S 127.0.0.1,1433 -U sa -d master
casstudio consulta1.sql consulta2.sql      # abre arquivos no editor
```

A interface é servida em `127.0.0.1` e abre em modo aplicativo no navegador Chromium do sistema (Edge, Chrome, Chromium ou Brave). Senhas salvas são cifradas com AES-256-GCM. Detalhes: [`casStudio/README.md`](casStudio/README.md).

### `cassql-cli`

```bash
export CASSQL_PASSWORD='MinhaSenhaForte!2026'

cassql-cli query --host 127.0.0.1 --user sa --database master \
  --sql "SELECT @@VERSION AS versao, DB_NAME() AS banco"

cassql-cli query --host 127.0.0.1 --user sa --file ./meu_script.sql

# TDS 8.0 Strict TLS com validação do certificado
cassql-cli query --host 127.0.0.1 --user sa --tls --ca-cert ./certs/ca.pem --sql "SELECT 1"
```

| Subcomando | Função |
| :--- | :--- |
| `query` | Executa T-SQL num servidor via MS-TDS 7.4 / 8.0. |
| `backup` | Backup offline de um banco casSQL para `.bak` (`--compress`, `--key` para AES-256-GCM). |
| `restore` | Restaura um `.bak` **do casSQL** numa pasta de dados (`--replace`, `--norecovery`, `--file`). |
| `inspect-backup` / `header-only` / `file-list` / `verify-backup` | Inspeção de arquivos `.bak` do casSQL e, desde a `v0.1.1`, do Microsoft SQL Server. |
| `checkdb` | `DBCC CHECKDB` offline sobre uma pasta de dados. |
| `service-config` | Gera unit systemd, plist launchd ou os comandos `sc.exe` do serviço Windows (e o XML opcional do WinSW). |

Use `cassql-cli <subcomando> --help` para ver todas as opções.

### Outros clientes

No SSMS, DBeaver ou Azure Data Studio, use servidor `127.0.0.1,1433`, autenticação SQL Server e o login `sa`.

---

## Trazer um banco do SQL Server

**Desde a `v0.1.1`.** Há dois caminhos, e os dois usam o mesmo leitor de páginas do SQL Server.

**A partir de um `.bak`.** No SQL Server de origem, tire um backup completo, sem compressão, com o banco parado:

```sql
BACKUP DATABASE Vendas TO DISK = 'C:\bak\Vendas.bak' WITH INIT, NO_COMPRESSION;
```

No casSQL (o caminho do arquivo é lido pelo servidor, não pelo cliente):

```sql
RESTORE HEADERONLY FROM DISK = 'C:\bak\Vendas.bak';
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas.bak';
RESTORE DATABASE Vendas FROM DISK = 'C:\bak\Vendas.bak' WITH FILE = 2, REPLACE;
```

**A partir dos arquivos de dados** (`.mdf` e `.ndf`):

```sql
CREATE DATABASE Legado ON (FILENAME = 'C:\dados\Legado.mdf'), (FILENAME = 'C:\dados\Legado_2.ndf') FOR ATTACH;
```

O `.ldf` nunca é lido. Anexe arquivos de um banco desanexado ou de um servidor parado normalmente.

| É importado | Não é importado |
| :--- | :--- |
| Tabelas com o schema original, colunas e linhas | Índices, chaves primárias e estrangeiras, `DEFAULT`, `CHECK` |
| `IDENTITY`: semente, incremento e último valor | Views, procedures, functions e triggers |
| Valores fora da linha: `text`/`ntext`/`image`, tipos `(max)`, row-overflow | Tabelas com compressão `ROW` ou `PAGE` |
| Arquivos de dados secundários e tabelas particionadas | Colunas `sql_variant`, `hierarchyid`, sparse e computadas não persistidas |

A mensagem do comando lista cada tabela ou coluna ignorada e cada tabela cuja contagem de linhas difere da registrada no catálogo de origem. Recrie índices, constraints e módulos com um script gerado na origem.

**O que é recusado, com mensagem própria:**

- Backups **comprimidos** (padrão em muitas instalações), diferenciais, de log, de arquivo/filegroup e em stripe (vários arquivos).
- Backups tirados **com transações em andamento**: o log contido no backup não é reaplicado. `WITH CONTINUE_AFTER_ERROR` importa as páginas como estão, e linhas de transações não confirmadas podem aparecer.
- `NORECOVERY`, `STANDBY` e `RESTORE LOG` sobre backup da Microsoft.
- Página de tabela com checksum inválido: a operação aborta com o erro 824. `RESTORE VERIFYONLY` confere todas as páginas do backup.

**O que foi conferido:** valores comparados um a um com exportações do SQL Server 2019 (15.0.4382) e 2025 (17.0.4025); contagem de linhas nas amostras `AdventureWorksLT` de 2012 a 2022. **O que não foi:** backups criptografados (sem amostra) e bancos maiores que 160 MB.

Outras observações:

- Com `REPLACE`, o banco existente só é trocado depois que o novo foi importado por inteiro.
- `char`/`varchar`/`text` com collation fora da code page 1252 viram `nchar`/`nvarchar`/`ntext`. Fora do Windows, só 1252 e UTF-8 são decodificadas: os demais valores não ASCII entram como `NULL` e são contados na mensagem.
- `xml` no formato binário do SQL Server entra como bytes, não como texto.
- `cassql-cli restore` **não** restaura `.bak` da Microsoft; use o comando `RESTORE DATABASE` num servidor em execução.
- **Não use o `FOR ATTACH` da `v0.1.0`.** Ele existe, mas devolve dados errados sem avisar: colunas trocadas ou `NULL` em tabelas cuja chave clustered não é a primeira coluna, só uma partição das tabelas particionadas, linhas inválidas de tabelas comprimidas e `NULL` nos valores fora da linha.

Guia completo: [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md), seção 6.5.

---

## Principais recursos

- **Protocolo MS-TDS 7.4 e 8.0 com TLS nativo (`rustls`):**
  - `PreLogin`, `Login7`, `SQL Batch`, `RPC` (`sp_executesql`, `sp_prepare`/`sp_execute`/`sp_prepexec`/`sp_unprepare`), `TransactionManager` e `Attention`.
  - MS-TDS 7.4 com TLS encapsulado e **TDS 8.0 Strict** (ALPN `tds/8.0`) na mesma porta.
  - Limite de conexões e proteção contra Slowloris (30 s no handshake, 600 s de inatividade).
  - Desde a `v0.1.1`, os tipos `json` e `vector(n)` do SQL Server 2025 trafegam em binário (`0xF4` / `0xF5`) para clientes que negociam o recurso; os demais continuam recebendo texto.
- **T-SQL relacional e procedural:**
  - `SELECT` com joins, `APPLY`, subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `GROUP BY`/`HAVING`, `TOP`, `OFFSET ... FETCH`, **window functions**, **CTEs recursivas**, `PIVOT`/`UNPIVOT`, `FOR JSON PATH` e `FOR XML`.
  - DML completo (`INSERT`/`UPDATE`/`DELETE` com `OUTPUT`, `SELECT INTO`, `INSERT EXEC`, `MERGE`, `TRUNCATE`) e DDL multi-database (`DATABASE`, `SCHEMA`, `TABLE`, `INDEX`, `VIEW`, `PROCEDURE`, `FUNCTION`, `TRIGGER`, `SEQUENCE`, `SYNONYM`, `SERVER ROLE`).
  - Constraints verificadas em runtime (`PRIMARY KEY`, `FOREIGN KEY` com ações `ON DELETE`/`ON UPDATE`, `UNIQUE`, `CHECK`, `DEFAULT`, `NOT NULL`, `IDENTITY`) com os códigos de erro do SQL Server (`2627`, `547`, `515`, `8115`, `8134`).
  - Blocos procedurais e cursores: `DECLARE`, `IF`/`ELSE`, `WHILE`, `WAITFOR`, `BEGIN TRY`/`CATCH`, `THROW`, `RAISERROR`, tabelas temporárias `#tmp`, parâmetros `OUTPUT`, aninhamento de módulos até 32 níveis (erro 217), como no SQL Server.
  - Tipos do SQL Server: `DECIMAL` até precisão 38, `MONEY`, `UNIQUEIDENTIFIER`, `NVARCHAR(MAX)`, collations, lógica de 3 valores, `PARSE`/`TRY_PARSE` com culturas, `json`, `vector(n)` (float32) e `VECTOR_DISTANCE`.
  - Desde a `v0.1.1`, `datetime2(7)`, `time(7)` e `datetimeoffset(7)` guardam os 100 ns do SQL Server (a `v0.1.0` trunca em microssegundos).
  - Mais de 170 views de sistema consultáveis (`sys.*` e `INFORMATION_SCHEMA.*`) e DMVs como `sys.dm_exec_sessions`, `sys.dm_exec_requests` e `sys.dm_tran_locks`.
- **Armazenamento, WAL e transações:**
  - Páginas de **8 KB** com **CRC32**, Buffer Pool **LRU** configurável, overflow **LOB** e índices B-Tree.
  - **WAL** com CRC32, reparo de cauda, `CHECKPOINT` e recuperação **ARIES** (Redo/Undo). A recuperação tem um defeito conhecido: veja [Problemas conhecidos](#problemas-conhecidos).
  - Os níveis de isolamento do SQL Server, incluindo `SNAPSHOT` e `READ_COMMITTED_SNAPSHOT`, 12 modos de lock, detector de deadlocks (erro `1205`) e **MVCC** (erro `3960`).
- **Backup e restore em `.bak` (MTF 1.0):**
  - `BACKUP DATABASE`/`LOG` (`FULL`, `DIFFERENTIAL`, `COPY_ONLY`, `COMPRESSION`, `CHECKSUM`, `INIT`/`NOINIT`) e `RESTORE DATABASE`/`LOG`/`HEADERONLY`/`FILELISTONLY`/`LABELONLY`/`VERIFYONLY` (`FILE`, `MOVE`, `REPLACE`, `RECOVERY`/`NORECOVERY`).
  - Criptografia **AES-256-GCM** de backups pelo `cassql-cli`.
  - Desde a `v0.1.1`: leitura de `.bak` e `.mdf` do Microsoft SQL Server. Veja [Trazer um banco do SQL Server](#trazer-um-banco-do-sql-server).
- **Segurança:**
  - Senhas com **PBKDF2-HMAC-SHA256** (100.000 iterações, salt aleatório, comparação em tempo constante) e bloqueio após 5 falhas de login (300 s).
  - **RBAC** (`GRANT`/`DENY`/`REVOKE`, roles fixas e customizadas) e trilha de auditoria JSONL (`security_audit.log`).
  - Hierarquia **SMK → DMK → chaves simétricas / certificados** com AES-256-GCM.
- **Operação:**
  - **SQL Agent** compatível com `msdb` (jobs multi-step, agendas, histórico, alertas, operadores).
  - `DBCC CHECKDB`, `sp_configure`, `sp_who`/`sp_who2`, `sp_help*`, `sp_spaceused`, `sp_rename` e logs estruturados com `RUST_LOG`.
  - Desde a `v0.1.1`, `cassql.exe` roda como serviço nativo do Windows.
- **Código auditável:** workspace Cargo com 25 membros e dependências travadas em `Cargo.lock`. Há 9 usos de `unsafe` no workspace, todos em chamadas ao sistema operacional (serviço do Windows, code pages do Windows, console do casStudio) ou na zeroização de segredos; nenhum no parser, no executor, no armazenamento, no WAL ou nas transações.

---

## Compatibilidade verificada

| Cliente / driver | Pilha | O que foi verificado | Quando |
| :--- | :--- | :--- | :--- |
| **SSMS 19 / 20 + Microsoft SMO (`172.64.0`)** | `Microsoft.Data.SqlClient 6.0.1` | Conexão, Object Explorer, `Table.Create()`/`Script()`, `View.Create()`, `BACKUP`/`RESTORE` | Auditoria de 2026-11 |
| **DBeaver** | `mssql-jdbc` 13.2.1 | 42/42 nas consultas do plugin `org.jkiss.dbeaver.ext.mssql` | Auditoria de 2026-11 |
| **`sqlcmd` (ODBC Driver 17)** | ODBC / MS-TDS 7.4 | Auditoria dos 462 comandos T-SQL; na `v0.1.1`, os testes ao vivo de `RESTORE`, `FOR ATTACH` e dos tipos novos | 2026-11 e 2026-12 |
| **`Microsoft.Data.SqlClient 8.0.0`** | .NET / MS-TDS 7.4 | `json` e `vector` binários: metadados e valores idênticos aos de um SQL Server 2025 real | 2026-12, `v0.1.1` |
| **unixODBC (`isql`)** e **FreeTDS (`tsql`)** | `libtdsodbc.so` / MS-TDS 7.4 | Conexão, DDL, DML e consultas de catálogo | Auditoria de 2026-11 |
| **`cassql-cli`** e **cas Management Studio** | MS-TDS 7.4 / 8.0 Strict | Ferramentas do próprio projeto, cobertas pelos testes do workspace | A cada mudança |

Ainda **não testado** com os tipos `json` e `vector` binários: ODBC Driver 18, JDBC, sessões TDS 8.0 Strict e bulk copy. Elementos `float16` em `vector` não são suportados.

---

## Notas de segurança

- **Bind seguro por padrão:** o servidor escuta só em **`127.0.0.1:1433`**.
- **Sem senha padrão em rede:** enquanto o `sa` estiver com a senha de bootstrap, o servidor **recusa iniciar** numa interface externa (ex.: `0.0.0.0`).
- **Defina a senha do `sa` antes da primeira inicialização.** `CASSQL_SA_PASSWORD` não troca a senha de uma pasta de dados que já existe. Nesse caso, com a variável definida, o servidor também pula a verificação acima e não avisa que a senha de bootstrap continua valendo. Depois de subir, confirme com um login.
- **A política de 12 caracteres é do instalador.** O servidor não impõe esse mínimo em `--sa-password`: a escolha de uma senha forte é sua.
- **TLS em trânsito:** para acesso fora de `127.0.0.1`, use `--tls-cert` e `--tls-key`.
- **Nunca use `--no-auth`** fora de testes locais isolados.
- Checklist de hardening e reporte de vulnerabilidades: [`SECURITY.md`](SECURITY.md).

---

## Limitações conhecidas

1. **Estágio Alpha / Beta:** não substitui o Microsoft SQL Server em produção crítica. Valide seu workload e mantenha backups fora do casSQL.
2. **Escalabilidade:** os índices persistidos em `indexes.json` operam em memória e o catálogo usa um `Mutex` global. O foco hoje são cargas leves e médias.
3. **`.bak` do Microsoft SQL Server (suporte parcial, desde a `v0.1.1`):** só backups completos, em um arquivo, sem compressão nem criptografia; importa tabelas, colunas, linhas e `IDENTITY`, e nada mais. Lista completa em [Trazer um banco do SQL Server](#trazer-um-banco-do-sql-server). Na `v0.1.0` não há suporte.
4. **Fora do escopo:** Always On, Replication, Mirroring, Log Shipping, SQL CLR, Service Broker, Linked Servers, MSDTC, In-Memory OLTP, Columnstore, Full-Text Search, `GEOGRAPHY`/`GEOMETRY`, `HIERARCHYID`, MARS, Bulk Load (`0x07`), autenticação Windows/Kerberos/Entra ID, TDE, Always Encrypted, RLS e Dynamic Data Masking.

### Problemas conhecidos

Defeitos reproduzidos e ainda sem correção. Os três primeiros existem na `v0.1.0` e na `v0.1.1`.

- **Perda de linhas confirmadas após queda do processo.** Reproduz quando o processo morre com uma transação aberta que fez `UPDATE` aumentando o tamanho das linhas, e o volume alterado por ela passa do buffer pool. Com a configuração padrão (1024 páginas, 8 MB), uma transação aberta de 12 MB bastou: depois da recuperação faltavam até 46 das 200 linhas, já confirmadas, que o `UPDATE` tinha tocado. Com `buffer_pool_pages: 16`, uma transação pequena já causa a perda. A `v0.1.1` é um pouco mais sensível que a `v0.1.0`: num dos testes em que a `v0.1.0` não perdeu nada, a `v0.1.1` perdeu 6 linhas. Não houve perda com transação aberta pequena no pool padrão, nem com `ROLLBACK` normal. Até a correção: mantenha as transações de escrita pequenas, não reduza o buffer pool e não trate a recuperação automática como sua única proteção.
- **`UNION ALL` de literais com tamanhos diferentes.** `SELECT 'ab' UNION ALL SELECT 'abcdef'` faz o `sqlcmd` abortar com "Error reading column data". Funciona quando o primeiro ramo é o mais largo ou tem `CAST` explícito (`CAST('ab' AS varchar(10))`).
- **`SET NOCOUNT ON` não suprime a contagem de um `SELECT`.** O `sqlcmd` continua mostrando `(n rows affected)`, o que o SQL Server não faz.
- **Metadados:** `sp_describe_first_result_set` não existe (erro 2812) e `DATALENGTH` devolve `bigint` onde o SQL Server devolve `int`.

O que está `PARTIAL` ou `UNSUPPORTED` comando a comando fica na [Matriz de Compatibilidade](docs/MATRIZ_COMPATIBILIDADE.md).

---

## Compilar a partir do código-fonte

**Pré-requisitos:**

- [Rust estável](https://rustup.rs/) (Edition 2021).
- `cmake` e compilador C/C++ (usados pelo `aws-lc-sys`, dependência do `rustls`). No Windows: Visual Studio Build Tools com "Desenvolvimento para desktop com C++".

```bash
git clone https://github.com/cas1260/casSQL.git
cd casSQL
cargo build --release --locked -p cassql-server -p cassql-cli -p cassql-installer -p casstudio
```

Os binários saem em `target/release/`.

### Gerar os instaladores localmente

Cada script compila os quatro binários, monta a árvore de instalação e grava os pacotes em `dist/` (pasta ignorada pelo Git). Use `--skip-build` / `-SkipBuild` para reaproveitar binários já compilados.

| Sistema | Comando | Requisitos | Saída |
| :--- | :--- | :--- | :--- |
| Windows | `.\install\packaging\build-windows.ps1 -Version 0.1.1` | [Inno Setup 6](https://jrsoftware.org/isdl.php) (`winget install -e JRSoftware.InnoSetup`). Sem ele, gera um self-extractor simples. | `.exe`, `.zip` |
| Linux | `install/packaging/build-linux.sh --version 0.1.1 --arch amd64` | `dpkg-deb`; `rpmbuild` opcional | `.deb`, `.rpm`, `.tar.gz` |
| macOS | `install/packaging/build-macos.sh --version 0.1.1 --arch universal` | Xcode Command Line Tools (`hdiutil`, `pkgbuild`, `lipo`) | `.dmg`, `.pkg` |
| `.dmg` fora do macOS | `install/packaging/build-dmg.sh --payload <pasta-com-binários-darwin>` | `xorriso` | `.dmg` (sem assinatura) |

Detalhes, assinatura e notarização no macOS: [`install/packaging/README.md`](install/packaging/README.md).

---

## Estrutura do repositório

Uma consulta atravessa o motor nesta ordem:

```text
cliente (SSMS, sqlcmd, driver)
   │  TCP / TLS
   ▼
cassql-net ──► cassql-tds ──► cassql-exec ──► cassql-sql-lexer / cassql-sql-parser
 conexões       pacotes e       sessões e        │
 e limites      tokens TDS      execução         ├─► cassql-plan, cassql-funcs
                                                 ├─► cassql-catalog ──► cassql-storage (páginas de 8 KB)
                                                 ├─► cassql-txn (locks, MVCC) e cassql-wal (durabilidade)
                                                 └─► cassql-auth, cassql-backup, cassql-agent, cassql-admin
```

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
│   ├── cassql-types/           SqlValue, SqlType, Decimal38, datas, json, vector, collations
│   ├── cassql-catalog/         Catálogo multi-database, views sys.* e INFORMATION_SCHEMA
│   ├── cassql-storage/         Páginas 8 KB, Buffer Pool LRU, heap, B-Tree, LOB
│   ├── cassql-wal/             Write-Ahead Log e recuperação ARIES
│   ├── cassql-txn/             Transações, locks, deadlocks, MVCC
│   ├── cassql-auth/            Logins, PBKDF2, RBAC, lockout, auditoria
│   ├── cassql-crypto/          AES-256-GCM, SMK/DMK, chaves, certificados
│   ├── cassql-backup/          .bak do casSQL (MTF 1.0) e leitor de .bak e .mdf do SQL Server
│   ├── cassql-agent/           SQL Agent (jobs, agendas, alertas, operadores)
│   ├── cassql-admin/           sp_configure, DBCC CHECKDB, sp_help*, sp_who
│   ├── cassql-diag/            DMVs e diagnóstico
│   ├── cassql-platform/        Integração com SO (fsync, systemd, launchd, serviço Windows)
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

Arquitetura em camadas: [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md).

---

## Como contribuir

### Ciclo de desenvolvimento

```bash
cargo build --workspace
cargo test --workspace --locked                               # o CI usa RUSTFLAGS="-D warnings"
cargo clippy --workspace --all-targets --locked -- -D warnings
node casStudio/ui/tests/run.mjs                               # testes da UI do casStudio (Node.js)
```

O CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) roda Clippy e testes em Windows, macOS e Linux a cada push ou pull request para `main`.

- **Teste instável no macOS.** `granular_lock_manager_parallel_independent_rows` (`cassql-txn`) mede tempo de relógio e falhou no runner macOS do CI em 2026-12-02, com Linux e Windows passando. Se só ele falhar no seu PR, rode de novo antes de procurar a causa na sua mudança.
- **`rustfmt` ainda não é obrigatório.** A maior parte dos arquivos diverge do formato e o CI só informa. Não rode `cargo fmt --all` junto com uma mudança de código: o diff vira ruído.
- **Quatro testes ficam ignorados** porque dependem de arquivos reais do SQL Server, que não estão no repositório. Eles leem as pastas indicadas em `CASSQL_BAK_FIXTURES` (backups) e `CASSQL_MDF_FIXTURES` (arquivos de dados):

  ```bash
  CASSQL_BAK_FIXTURES=/caminho/dos/bak cargo test -p cassql-backup --test ms_bak_fixtures -- --ignored
  ```

- **Para editar a UI do casStudio sem recompilar**, sirva os arquivos direto do disco: `CASSTUDIO_UI_DIR=casStudio/ui cargo run -p casstudio`.

### Onde mexer

| Quero... | Onde |
| :--- | :--- |
| Suportar uma nova sintaxe T-SQL | `cassql-sql-lexer` (tokens), `cassql-sql-parser` (AST), `cassql-exec` (execução) |
| Adicionar uma função nativa (`FORMAT`, `STRING_AGG`...) | `cassql-funcs` |
| Adicionar uma view `sys.*` ou DMV | `cassql-catalog` / `cassql-diag` |
| Adicionar uma stored procedure de sistema (`sp_*`) | `cassql-admin` (ou `cassql-agent` para `msdb`) |
| Corrigir compatibilidade com um driver ou ferramenta | `cassql-tds` (tokens) e `cassql-net` (sessão) |
| Melhorar armazenamento ou desempenho de I/O | `cassql-storage`, `cassql-wal` |
| Ler mais coisas de um `.bak` ou `.mdf` do SQL Server | `cassql-backup` (`msbak.rs`, `mdf_reader.rs`) e `cassql-exec` (`attach.rs`) |
| Melhorar o Studio | `casStudio/src` (backend) e `casStudio/ui` (interface); donos de cada arquivo em [`casStudio/README.md`](casStudio/README.md) |
| Mudar o instalador ou os pacotes | `install/cassql-installer`, `install/packaging` |

Compare sempre o comportamento com o SQL Server real: mesma saída, mesmos códigos de erro (`Msg`, `Severity`, `State`). Os melhores pontos de partida são os [Problemas conhecidos](#problemas-conhecidos) e o que está `PARTIAL` na [Matriz de Compatibilidade](docs/MATRIZ_COMPATIBILIDADE.md).

### Enviar a mudança

1. Faça um fork e crie um branch (`feat/minha-melhoria` ou `fix/descricao`).
2. Escreva o teste junto com a mudança.
3. Rode `cargo test` e `cargo clippy` como acima.
4. Registre a mudança no topo do [`CHANGELOG.md`](CHANGELOG.md), na seção `## [Não lançado]`.
5. Abra o pull request usando o template do repositório.

Convenções completas: [`CONTRIBUTING.md`](CONTRIBUTING.md). Vulnerabilidades: siga [`SECURITY.md`](SECURITY.md) e **não** abra issue pública.

---

## Publicar uma nova versão

A release sai de uma tag:

1. Atualize a versão em `Cargo.toml` (`[workspace.package] version = "0.2.0"`) e rode `cargo build` para atualizar o `Cargo.lock`.
2. No [`CHANGELOG.md`](CHANGELOG.md), renomeie `## [Não lançado]` para `## [0.2.0] - AAAA-MM-DD`.
3. Neste README, atualize a [Situação atual](#situação-atual), os links de [Downloads](#downloads) e tire as marcas de "não lançado".
4. Faça o commit e envie para `main`. Espere o CI ficar verde.
5. Crie e envie a tag:

   ```bash
   git tag v0.2.0
   git push origin v0.2.0
   ```

O workflow [`release.yml`](.github/workflows/release.yml) então:

- compila os binários para Windows x64, Linux x64, macOS Intel e macOS Apple Silicon;
- gera os instaladores `.exe`, `.dmg`/`.pkg` (universal), `.deb`, `.rpm` e `.tar.gz` em runners nativos;
- consolida o `SHA256SUMS.txt` e confere todos os hashes;
- publica tudo em **https://github.com/cas1260/casSQL/releases** com notas geradas a partir dos commits.

O passo de publicação depende de **todos** os builds: se um alvo falhar, nada é publicado automaticamente. Foi o que aconteceu na `v0.1.0`, em que o alvo Apple Silicon não conseguiu um runner.

Tags com hífen (`v0.2.0-beta.1`, `v0.2.0-rc.1`) são publicadas como **pré-release**.

Para assinar os pacotes macOS, cadastre o secret `CASSQL_CODESIGN_ID` (ex.: `Developer ID Application: SUA EMPRESA (TEAMID)`) em **Settings → Secrets and variables → Actions**. Sem ele, os pacotes macOS saem sem assinatura.

---

## Documentação

| Documento | Conteúdo |
| :--- | :--- |
| [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md) | Camadas, fluxo MS-TDS, storage, WAL ARIES e catálogo dos crates |
| [`docs/MATRIZ_COMPATIBILIDADE.md`](docs/MATRIZ_COMPATIBILIDADE.md) | Compatibilidade T-SQL, drivers, plataformas e placar dos 462 comandos |
| [`docs/OPERACAO_E_RESTORE.md`](docs/OPERACAO_E_RESTORE.md) | Operação, Docker, CLI, serviços, backup/restore e troubleshooting |
| [`docs/RELATORIO_AUDITORIA.md`](docs/RELATORIO_AUDITORIA.md) | Relatório técnico da auditoria de 2026-11 |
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
