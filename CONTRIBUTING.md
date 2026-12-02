# Guia de Contribuição — casSQL

Obrigado pelo interesse em contribuir com o **casSQL**! Este guia explica como configurar o ambiente, navegar pelo workspace Cargo, executar testes/verificações e abrir issues ou Pull Requests de alta qualidade.

Ao participar deste projeto, você concorda em seguir o nosso [Código de Conduta](CODE_OF_CONDUCT.md).

---

## Pré-requisitos

- **Rust estável** (Edition 2021) instalado via [rustup](https://rustup.rs/), com os componentes `clippy` e `rustfmt`:
  ```bash
  rustup component add clippy rustfmt
  ```
- **Ferramentas de compilação C/C++ e `cmake`** (exigidos pela dependência transitiva `aws-lc-sys` do `rustls`):
  - **Linux (Debian/Ubuntu):** `sudo apt-get install build-essential cmake`
  - **macOS:** `xcode-select --install` e `brew install cmake`
  - **Windows:** Visual Studio Build Tools (workload *Desenvolvimento para desktop com C++*) + `cmake`
- **Opcional (para testes de interoperabilidade):** `sqlcmd` (Microsoft ODBC 17/18), Docker, DBeaver ou SSMS.

---

## Estrutura do Workspace (23 Crates)

O projeto utiliza um workspace Cargo único (`resolver = "2"`) organizado em camadas claras:

| Camada | Crates | Responsabilidade |
| :--- | :--- | :--- |
| **Base e Tipos** | `cassql-core`, `cassql-types`, `cassql-funcs` | Erros SQL, `ServerConfig`, IDs, tipos SQL Server (`Decimal38`, datas, collations), funções nativas T-SQL |
| **Persistência e ACID** | `cassql-storage`, `cassql-wal`, `cassql-txn`, `cassql-catalog` | Páginas 8 KB CRC32, Buffer Pool LRU, Heap, B-Tree, LOB, WAL ARIES, 6 níveis de isolamento, MVCC, catálogo multi-DB e views `sys.*` |
| **Linguagem e Execução** | `cassql-sql-lexer`, `cassql-sql-parser`, `cassql-sql-bind`, `cassql-plan`, `cassql-exec` | Lexer, parser T-SQL, binder semântico, planejador/otimizador e motor de execução relacional/procedural |
| **Protocolo e Rede** | `cassql-tds`, `cassql-net` | Protocolo binário MS-TDS 7.1–7.4/8.0 e servidor assíncrono TCP/TLS Tokio |
| **Segurança** | `cassql-auth`, `cassql-crypto` | PBKDF2-SHA256, lockout, RBAC, auditoria JSONL, AES-256-GCM, SMK/DMK, BackupCrypto e TLS PEM |
| **Operações e Plataforma** | `cassql-backup`, `cassql-agent`, `cassql-admin`, `cassql-diag`, `cassql-platform` | Backup/Restore MTF 1.0, SQL Agent (`msdb`), `DBCC CHECKDB`/`sp_*`, DMVs e serviços nativos (`launchd`/`systemd`/Windows) |
| **Binários** | `crates/cassql-server` (`cassql`), `tools/cassql-cli` (`cassql-cli`) | Daemon do servidor de banco de dados e CLI administrativa/cliente TDS |

Consulte [`docs/ARQUITETURA.md`](docs/ARQUITETURA.md) para detalhes completos dos contratos públicos de cada crate.

---

## Como Compilar e Testar

Antes de abrir qualquer Pull Request, valide **todo o workspace** com tratamento estrito de warnings:

```bash
# 1. Suíte completa de testes com warnings tratados como erro
RUSTFLAGS="-D warnings" cargo test --workspace --locked

# 2. Análise estática Clippy sem warnings
cargo clippy --workspace --locked -- -D warnings

# 3. Verificação de formatação (informativo)
cargo fmt --all -- --check

# 4. Build release dos dois binários principais
cargo build --release --locked -p cassql-server -p cassql-cli
```

No Windows (PowerShell):
```powershell
$env:RUSTFLAGS = "-D warnings"
cargo test --workspace --locked
cargo clippy --workspace --locked -- -D warnings
Remove-Item Env:RUSTFLAGS
```

Para rodar testes de um crate específico durante o desenvolvimento:
```bash
cargo test -p cassql-exec --locked
cargo test -p cassql-server --test integration_e2e --locked
```

---

## Convenções de Código e Diretrizes

1. **Política de Dependências Enxutas:** o `Cargo.toml` raiz mantém exatamente **21 dependências externas** auditadas. **Não adicione novas dependências externas** sem discussão prévia em uma issue justificando tecnicamente por que `std` e os crates já presentes não atendem.
2. **Diff Mínimo e Preservação de Contratos:** mantenha alterações focadas no problema da issue; evite reformatações em massa ou renomeações fora do escopo do PR.
3. **Sem `unwrap()` / `expect()` / `panic!()` em Código de Produção:** trate falhas retornando `CasResult<T>` com códigos de erro SQL Server autênticos sempre que aplicável (ex.: `18456`, `2627`, `547`, `515`, `8115`, `8134`, `1205`, `3960`).
4. **Rust Seguro:** evite blocos `unsafe`. Qualquer uso excepcional exige justificativa técnica clara e revisão dedicada.
5. **Testes Reais (Sem Mocks Artificiais):** adicione testes unitários e/ou de integração E2E exercitando os componentes reais (armazenamento em diretório temporário, WAL, TDS TCP/memória, MTF `.bak`) sem mascarar falhas com dados simulados artificiais.
6. **Idioma da Documentação:** documentação voltada a usuários e mantenedores (`README.md`, `docs/*.md`, `CHANGELOG.md`, templates) é mantida em **Português do Brasil**.
7. **Higiene do Repositório:** nunca versione arquivos gerados em runtime (`casdata/`, `*.db`, `*.bak`, `*.log`), certificados (`*.pem`, `*.key`) ou variáveis de ambiente (`.env`).

---

## Fluxo para Pull Requests

1. Faça um fork do repositório e crie uma branch descritiva a partir de `main` (ex.: `fix/pivot-tabela-fisica`, `feat/tsql-string-agg`).
2. Implemente a mudança junto com testes automatizados que comprovem a correção ou o novo recurso (e falhem sem ela).
3. Execute `RUSTFLAGS="-D warnings" cargo test --workspace --locked` e `cargo clippy --workspace --locked -- -D warnings`.
4. Atualize [`CHANGELOG.md`](CHANGELOG.md) ou a documentação pertinente quando houver impacto visível ao usuário.
5. Abra o Pull Request preenchendo o template padrão ([`.github/PULL_REQUEST_TEMPLATE.md`](.github/PULL_REQUEST_TEMPLATE.md)) e vinculando a issue correspondente.

---

## Como Reportar Bugs e Lacunas de Compatibilidade T-SQL

- **Bugs gerais, crashes ou regressões:** abra uma issue usando o modelo [**Relato de Bug**](.github/ISSUE_TEMPLATE/bug_report.md).
- **Divergências T-SQL, views `sys.*`, funções ou drivers:** abra uma issue usando o modelo [**Lacuna de Compatibilidade T-SQL / Driver**](.github/ISSUE_TEMPLATE/tsql_compat.md), incluindo:
  - Script SQL mínimo e autocontido que reproduz o caso;
  - Resultado esperado no Microsoft SQL Server (versão/compat level);
  - Resultado ou número de erro obtido no casSQL;
  - Driver/cliente utilizado (SSMS, DBeaver, `sqlcmd`, `Microsoft.Data.SqlClient`, `cassql-cli`, etc.).
- **Vulnerabilidades de segurança:** **não abra issue pública** — siga o processo privado em [`SECURITY.md`](SECURITY.md).
