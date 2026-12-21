# Política de Segurança — casSQL

A segurança do **casSQL** é tratada como prioridade. Este documento descreve quais versões recebem atualizações de segurança, como reportar vulnerabilidades de forma responsável, os controles implementados na arquitetura e o checklist de hardening recomendado.

---

## Versões Suportadas

| Versão | Status de Suporte de Segurança |
| :--- | :--- |
| `0.2.x` | Suportada (correções aplicadas na branch `main`) |
| `0.1.x` | Suportada (correções aplicadas na branch `main`) |
| `< 0.1.0` | Não suportada |

---

## Como Reportar uma Vulnerabilidade

**Não abra uma issue pública** para falhas de segurança exploráveis (bypass de autenticação, escalação de privilégio, negação de serviço remota, vazamento de chaves/senhas, corrupção de memória ou falhas criptográficas).

Em vez disso, utilize um canal privado:

1. **GitHub Security Advisories (preferencial):** acesse a aba **Security → Advisories → Report a vulnerability** no repositório oficial (<https://github.com/cas1260/casSQL/security/advisories/new>).
2. Caso o recurso de advisories não esteja disponível no espelho utilizado, entre em contato de forma privada com os mantenedores listados no repositório antes de qualquer divulgação pública.

### O que Incluir no Relato

- Descrição clara da vulnerabilidade e do impacto potencial.
- Versão do casSQL (`cassql --version`), sistema operacional e arquitetura.
- Configuração relevante (ex.: TLS ativo ou não, `listen_addr`, flags CLI) **sem expor segredos reais**.
- Passos mínimos reproduzíveis ou prova de conceito (PoC).
- Sugestão de mitigação ou correção (se houver).

### Prazos Alvo de Resposta

- **Confirmação de recebimento:** até 72 horas.
- **Triagem e avaliação de severidade:** até 7 dias corridos.
- **Correção e divulgação coordenada:** definida conforme a severidade (crítica/alta priorizadas para patch imediato).

---

## Resumo da Arquitetura de Segurança

Os controles abaixo estão implementados diretamente no código-fonte do workspace:

- **Autenticação (`cassql-auth`):**
  - Derivação de senhas com **PBKDF2-HMAC-SHA256** (`100.000` iterações), salt aleatório de 16 bytes gerado por `OsRng` e hash de 32 bytes.
  - Comparação em tempo constante (`constant_time_eq`) para mitigação de ataques de temporização (timing attacks).
  - Redação estrutural em implementações `Debug` (`[REDACTED]`) e zeroização de buffers intermediários.
  - Política de complexidade (`PasswordPolicy`, erro SQL `15118`) e bloqueio contra força bruta (**5 falhas consecutivas → lockout de 300 segundos**, erro SQL `18456`).
- **Autorização e Auditoria (`cassql-auth`, `cassql-exec`):**
  - Modelo RBAC compatível com SQL Server (roles fixas de servidor e banco, `GRANT`, `DENY`, `REVOKE`, com precedência de `DENY` sobre `GRANT`).
  - Trilha de auditoria append-only em JSONL (`<data_dir>/security_audit.log`) que exclui estruturalmente senhas e hashes.
- **Criptografia e Chaves (`cassql-crypto`):**
  - Cifra autenticada **AES-256-GCM** (chaves de 256 bits, nonce aleatório de 96 bits via `OsRng`, tag de 128 bits, suporte a AAD e zeroização no `Drop`).
  - Hierarquia **SMK → DMK → Chaves Simétricas / Certificados**, com gravação atômica de `smk.kek` em permissão restrita (`0o600` em sistemas Unix).
  - Criptografia de backups (`BackupCrypto`, cabeçalho autenticado `CSBKENC1` como AAD + PBKDF2-HMAC-SHA256 100k iterações).
- **Transporte e Rede (`cassql-net`, `cassql-tds`):**
  - Suporte nativo a **TLS via `rustls` / `tokio-rustls`** tanto no modo **MS-TDS 7.4** (encapsulado em PreLogin) quanto em **TDS 8.0 Strict TLS** (`0x16`, ALPN `tds/8.0`).
  - Proteções contra DoS: semáforo de `max_connections`, timeouts de handshake (PreLogin/TLS/Login7) e inatividade (anti-Slowloris), limite de remontagem de mensagens TDS (`64 MiB`), limite de pacotes vazios consecutivos (16), limite de saída para `REPLICATE`/`SPACE` (`16 MiB`) e guarda de profundidade de recursão no avaliador de expressões.
- **Segurança de Memória:**
  - Escrito integralmente em Rust seguro, evitando `unwrap()`/`expect()` em caminhos de rede, protocolo, autenticação, criptografia e armazenamento.

---

## Checklist de Hardening para Implantação

Antes de disponibilizar uma instância do casSQL fora de testes descartáveis, verifique todos os itens abaixo:

- [ ] **Manter bind em `127.0.0.1`:** utilize o padrão `listen_addr = "127.0.0.1"` sempre que o acesso remoto não for estritamente necessário. Se precisar expor em rede (`0.0.0.0` ou IP específico), restrinja o acesso via firewall/VPN.
- [ ] **Definir `CASSQL_SA_PASSWORD` forte:** forneça uma senha robusta antes da primeira inicialização. A variável não altera uma pasta já inicializada. Com autenticação habilitada, a senha persistida de bootstrap impede a inicialização em interfaces externas.
- [ ] **Não passar senhas em argumentos de linha de comando:** prefira as variáveis de ambiente `CASSQL_SA_PASSWORD` (servidor) e `CASSQL_PASSWORD` (`cassql-cli`) em vez de `--sa-password` / `--password`, evitando exposição no histórico do shell e na tabela de processos do SO.
- [ ] **Habilitar TLS com certificados válidos:** forneça `--tls-cert <cert.pem>` e `--tls-key <key.pem>` em qualquer ambiente de rede e valide o certificado no cliente (`--ca-cert` no `cassql-cli`, evitando `--trust-server-cert` em produção).
- [ ] **Nunca usar `--no-auth` em produção ou rede compartilhada:** a flag desativa toda a verificação de `LOGIN7` e existe apenas para depuração local isolada.
- [ ] **Aplicar princípio do menor privilégio:** crie logins e usuários dedicados por aplicação com `GRANT` estrito, evitando usar `sa` nas aplicações.
- [ ] **Proteger o diretório de dados (`data_dir`) no sistema de arquivos:** execute o processo com usuário dedicado sem privilégios (ex.: usuário `cassql`) e restrinja leitura/escrita em `casdata/`, `security.json`, `smk.json`, `smk.kek`, `keystore.json` e chaves `.key`/`.pem`.
- [ ] **Criptografar e verificar backups:** use `--key` (AES-256-GCM) ao armazenar `.bak` fora de disco confiável e valide periodicamente com `cassql-cli verify-backup` e `cassql-cli checkdb`.
- [ ] **Monitorar logs e auditoria:** acompanhe `<data_dir>/security_audit.log` e `<log_dir>/cassql.log` (`RUST_LOG=info`) para detectar tentativas repetidas de erro `18456` ou lockouts.
- [ ] **Nunca versionar segredos:** confirme que `.env`, `*.pem`, `*.key`, `security.json`, `smk.kek` e `casdata/` nunca entrem em commits (já protegidos em `.gitignore`).
