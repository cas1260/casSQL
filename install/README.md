# casSQL Installer

Instala o **serviço** do casSQL (Windows, macOS e Linux) e configura a **senha do login `sa`**.
Duas interfaces no mesmo binário: gráfica (navegador) e linha de comando.

```bash
cargo build --release --locked -p cassql-installer
```

O binário sai em `target/release/cassql-installer[.exe]`.

Para gerar os pacotes distribuíveis (`.exe`, `.dmg`, `.pkg`, `.deb`, `.rpm`, `.zip`,
`.tar.gz`), veja [`packaging/README.md`](packaging/README.md).

Todos os pacotes incluem o **cas Management Studio** (`casstudio`, pasta `casStudio/`), a
ferramenta gráfica de administração e consultas: componente "cas Management Studio" no
instalador do Windows (atalho no menu Iniciar, opcional na área de trabalho e associação de
`.sql`), `cas Management Studio.app` no `.dmg`, e `casstudio` + `casstudio.desktop` no
`.deb`/`.rpm`/`.tar.gz`.

Quem só quer a ferramenta, para conectar a um servidor em outra máquina, tem um instalador próprio, sem servidor nem
serviço: `casStudio-<versão>-x86_64-setup.exe`, `casStudio-<versão>-universal.dmg`, `casstudio_<versão>_amd64.deb` e
`casstudio-<versão>-1.x86_64.rpm` (desde a `0.2.5`).

Antes de atualizar, pare o servidor e faça backup da pasta de dados. Se usar o cluster Raft, atualize todos os nós antes de usar comandos novos. A entrada de um servidor existente usa o binário `cassql`, com a origem parada. Veja [Entrada de um servidor casSQL existente](../README.md#entrada-de-um-servidor-cassql-existente).

---

## Interface gráfica

```bash
cassql-installer gui          # abre o navegador automaticamente
cassql-installer gui --no-open  # apenas imprime a URL
```

Sobe uma página local em `127.0.0.1` numa porta efêmera, protegida por um token de sessão
aleatório (`OsRng`) presente na URL. Requisições de fora do loopback recebem `403`, assim como
requisições sem o token. O formulário detecta o SO atual, preenche os caminhos padrão, mede a
força da senha, exige confirmação e tem o botão **Simular**, que mostra o que seria feito sem
gravar nada.

## Linha de comando

```bash
# Instala no SO atual usando os caminhos padrão da plataforma
cassql-installer install --sa-password 'MinhaSenhaForte!2026'

# Senha forte gerada pelo instalador (exibida uma única vez ao final)
cassql-installer install --generate-password

# Alvo e caminhos explícitos
cassql-installer install \
  --os linux \
  --binary /usr/local/bin/cassql \
  --data-dir /var/lib/cassql \
  --log-dir /var/log/cassql \
  --output-dir /etc/cassql \
  --port 1433 \
  --system-wide

# Apenas mostrar o plano, sem gravar nada
cassql-installer install --dry-run --sa-password '...'

# Saída estruturada para scripts
cassql-installer install --json --generate-password

# Comandos de remoção do serviço
cassql-installer uninstall --os linux
```

A senha do `sa` vem, nesta ordem: `--sa-password`, `--generate-password`,
a variável `CASSQL_SA_PASSWORD`, ou o prompt interativo. Sem terminal interativo e sem nenhuma
das opções, o comando falha em vez de instalar com senha padrão.

> O prompt interativo **não oculta** os caracteres digitados. Para digitação sem exibição em
> tela, use `--generate-password`, `CASSQL_SA_PASSWORD` ou a interface gráfica.

### Política da senha do `sa`

Mínimo 12 caracteres, com maiúscula, minúscula, dígito e símbolo. Validada antes de qualquer
gravação em disco (`cassql_auth::PasswordPolicy`).

---

## O que é gerado por SO

| SO | Arquivos em `--output-dir` | Mecanismo |
| :--- | :--- | :--- |
| **Linux** | `cassql.service`, `cassql.env`, `config.json` | `systemd` (`systemctl enable --now`) |
| **macOS** | `com.cassql.server.plist`, `config.json` | `launchd` (LaunchAgent, ou LaunchDaemon com `--system-wide`) |
| **Windows** | `cassql-service.xml`, `config.json` | Serviço nativo (`sc.exe create` / `sc.exe start`); XML opcional para WinSW/NSSM |

A senha é gravada em `<data-dir>/security.json` (PBKDF2-HMAC-SHA256, 100.000 iterações).

No Linux a senha também vai para `cassql.env` com permissão `0600`, lido pela diretiva
`EnvironmentFile=-/etc/cassql/cassql.env` da unit.

O instalador **não executa** os comandos privilegiados: ele grava os arquivos e imprime os
comandos para você revisar e rodar com `sudo` / como administrador.

> **Windows:** `cassql.exe` é um serviço nativo do Windows (implementa o protocolo do
> SCM), então `sc.exe create` + `sc.exe start` funcionam sem wrapper. O
> `cassql-service.xml` continua sendo gerado para quem prefere WinSW ou NSSM.

---

## Verificação

```bash
cargo test -p cassql-installer
```

Os testes cobrem a política de senha, a gravação dos arquivos de serviço nos três SOs, a
conversão de caminhos relativos em absolutos, a validação das entradas da GUI e o token de sessão.
