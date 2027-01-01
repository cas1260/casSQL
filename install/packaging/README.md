# Empacotamento do casSQL

Scripts que transformam os binários compilados em instaladores distribuíveis.
Saída sempre em `dist/` (ignorado pelo Git), com um `.sha256` por artefato.

Cada script compila `cassql`, `cassql-cli`, `cassql-installer` e `casstudio` (cas Management Studio), monta a árvore de
instalação e gera os pacotes. Use `--skip-build` / `-SkipBuild` para reaproveitar
binários já compilados.

---

## Windows

```powershell
.\install\packaging\build-windows.ps1
.\install\packaging\build-windows.ps1 -Version 0.2.8 -SkipBuild
```

| Artefato | Conteúdo |
| :--- | :--- |
| `casSQL-<versão>-x86_64-setup.exe` | Instalador gráfico |
| `casSQL-<versão>-x86_64.zip` | Pacote portável |
| `casStudio-<versão>-x86_64-setup.exe` | Instalador só do cas Management Studio (exige o Inno Setup) |

### Instalador gráfico (Inno Setup)

Com o **Inno Setup 6** presente, o script gera o instalador gráfico completo. Instale com
`winget install -e JRSoftware.InnoSetup`, `choco install innosetup`, ou baixe de
[jrsoftware.org](https://jrsoftware.org/isdl.php).

O visual segue o Windows 11 (Fluent): janela de 940×660 centralizada, faixa clara no topo
com o logo, barra lateral com as seis etapas (número, círculo de acento na atual, visto nas
concluídas), cartão branco de conteúdo, divisores de 1 px, Segoe UI e o azul de acento
`#0067C0`. O texto é em português com acentos.

Esse visual vive em `windows/modern-ui.iss`, incluído dentro da seção `[Code]` de
`cassql.iss`. Ele reestiliza o `WizardForm` do Inno por cima do estilo clássico. Os bitmaps
são gerados por `windows/New-ModernAssets.ps1` e embutidos com `dontcopy`.

O `.iss` é gravado em **UTF-8 com BOM**: sem o BOM o Inno lê o arquivo como ANSI e
"Licença" vira "LicenÃ§a". O `build-windows.ps1` grava o BOM explicitamente, do mesmo jeito
no PowerShell 5.1 e no 7.

O wizard tem: seleção de componentes, página de senha do `sa` com medidor de força e
confirmação, página de rede (porta, endereço de escuta, pastas de dados e logs), opção de
`PATH` e de regra de firewall, atalhos no menu Iniciar e entrada em "Adicionar ou remover
programas".

**cas Management Studio:** o componente `studio` instala o `casstudio.exe` com ícone próprio
(`studio.ico`), atalho no menu Iniciar, atalho opcional na área de trabalho e, opcionalmente,
a associação de arquivos `.sql`. Ele vem marcado nos tipos *Completa* e *Somente
ferramentas*, e a página final oferece abri-lo.

Ao concluir, ele grava a senha do `sa`, registra o serviço do Windows com o
[WinSW](https://github.com/winsw/winsw) e inicia o servidor. A desinstalação para e remove
o serviço, mas **preserva a pasta de dados**.

**Pastas de dados e de logs:** por padrão ficam dentro da pasta de instalação (`<destino>\data`
e `<destino>\logs`) e acompanham a pasta escolhida; o usuário pode trocá-las na página de
rede. Em modo silencioso, `/DATADIR` e `/LOGDIR` têm o mesmo padrão.

**Atualização:** se o casSQL já estiver instalado (mesmo `AppId`, pasta existente), o
assistente mostra só a tela "Atualizar o casSQL" e a conclusão. Não pergunta pasta,
componentes, senha, porta nem pastas de dados. Ele para o serviço, troca os programas e inicia
o serviço de novo. Os bancos de dados, os logs, a senha do `sa`, o `cassql-service.xml` e o
`config.json` não são tocados. Em modo silencioso a atualização não exige `/SAPASSWORD`.
Instalar uma versão mais antiga por cima de uma mais nova é recusado. Se a instalação for
cancelada ou falhar depois de parar o serviço, ele é iniciado de novo.

**Proteção do serviço:** o nome do serviço do Windows (`casSQL`) é único na máquina. Se já
existir um serviço `casSQL` registrado por **outra** pasta, o instalador recusa antes de
copiar qualquer arquivo (código de saída 7) em vez de sobrescrevê-lo, e a desinstalação só
remove o serviço que pertence à própria pasta (e tira a pasta `bin` do `PATH`).

Build de teste lado a lado com uma instalação real (outro serviço, outro `AppId`):

```
ISCC /DMyServiceName=casSQLTest /DMyAppName=casSQLTest ^
     /DMyAppId=5B7D0E21-9A3C-4F1E-8D2B-7E6F00000042 dist\stage\cassql.iss
```

Instalação silenciosa. Com o serviço, a senha é obrigatória; sem ela o instalador aborta
antes de copiar arquivos (código 7):

```
setup.exe /VERYSILENT /SAPASSWORD="SuaSenhaForte!2026"
setup.exe /VERYSILENT /GENERATEPASSWORD
setup.exe /VERYSILENT /SAPASSWORD="..." /PORT=1433 /LISTEN=127.0.0.1 ^
          /DATADIR="E:\dados\casSQL" /LOGDIR="E:\logs\casSQL"

rem Aceitar também "localhost" nos drivers do Windows (desmarcado por padrão):
setup.exe /VERYSILENT /SAPASSWORD="..." /MERGETASKS="localips"

rem Atualizar uma instalação existente (sem senha; nada muda além dos programas):
setup.exe /VERYSILENT

rem Só o cas Management Studio e as ferramentas, sem serviço nem senha:
setup.exe /VERYSILENT /TYPE=tools
```

Com `/GENERATEPASSWORD` em modo silencioso, a senha gerada fica em
`<destino>\sa-password.txt`, legível só por SYSTEM e Administradores. Guarde-a e apague o arquivo.

**Pasta de instalação (`/DIR`):** prefira o padrão, em `Program Files`. Fora dele o instalador só aceita uma
pasta nova na raiz de um disco (como `C:\casSQL`) e retira dela a escrita de usuários comuns, porque o serviço
roda como LocalSystem. As pastas de dados e de logs novas ficam restritas a SYSTEM e Administradores; uma pasta
que já tenha outros arquivos mantém as permissões, e o servidor avisa no log se usuários comuns tiverem acesso.

**Idioma:** o instalador pergunta português ou inglês e grava a escolha em `<destino>\bin\language.txt` (`pt-BR` ou `en`), lido
pelo `casstudio.exe` e pelo `cassql-installer.exe`. No só do casStudio, o arquivo fica em `<destino>\language.txt`. Em modo
silencioso, use `/LANG=english` ou `/LANG=brazilianportuguese`. Texto novo nas telas do instalador completo entra com
`Tx('português', 'inglês')`, no código, ou em `[CustomMessages]`.

O `cassql-service.exe` é o WinSW, baixado por `windows\Get-WinSW.ps1` e aceito só se o
SHA256 bater com o valor fixado no script. `cassql.exe` já é um serviço nativo do Windows
(`sc.exe start` funciona direto); o instalador ainda usa o wrapper para registrar o serviço.

### Instalador só do casStudio

Feito de `windows/casstudio.iss.template`, na mesma rodada do completo e com o mesmo `casstudio.exe`. Não instala
servidor, serviço nem linha de comando, e não pede senha nem porta. Pergunta se é para todos os usuários ou só para o
atual (sem administrador). Tem `AppId` próprio: atualizar ou desinstalar um não mexe no outro. Se já houver na área de
trabalho um atalho "cas Management Studio", ele fica como está.

```
casStudio-setup.exe /VERYSILENT                para todos os usuários
casStudio-setup.exe /VERYSILENT /CURRENTUSER   só para o usuário atual
casStudio-setup.exe /VERYSILENT /MERGETASKS="sqlassoc"   abre arquivos .sql com ele
```

### Fallback sem Inno Setup

Sem o Inno Setup, o script gera um self-extractor compilado com o `csc.exe` do .NET
Framework (presente em qualquer Windows). Não tem wizard nem entrada em "Adicionar ou
remover programas", e não gera o instalador só do casStudio. Não serve para publicar:

```
casSQL-setup.exe                 instalação interativa
casSQL-setup.exe /S              silenciosa
casSQL-setup.exe /D=C:\caminho   diretório de destino
casSQL-setup.exe /EXTRACT=C:\x   apenas extrai
```

## Linux

```bash
install/packaging/build-linux.sh
install/packaging/build-linux.sh --version 0.2.8 --arch amd64 --skip-build
```

| Artefato | Requer |
| :--- | :--- |
| `cassql_<versão>_<arch>.deb` | `dpkg-deb` |
| `cassql-<versão>-1.<arch>.rpm` | `rpmbuild` (opcional) |
| `cassql-<versão>-<arch>-linux.tar.gz` | — |
| `casstudio_<versão>_<arch>.deb` (só o casStudio) | `dpkg-deb` |
| `casstudio-<versão>-1.<arch>.rpm` (só o casStudio) | `rpmbuild` (opcional) |

O `.deb` instala em `/usr/bin`, grava a unit em `/lib/systemd/system/cassql.service`,
cria o usuário de sistema `cassql` e deixa `/var/lib/cassql` e `/var/log/cassql` com
permissão `0750`. O serviço **não** é iniciado: a senha do `sa` precisa ser definida antes.

Os pacotes `casstudio` são montados por `linux-studio-pkg.sh`, sem servidor nem serviço. O pacote `cassql` já traz o
casStudio e assume o lugar do avulso (`Replaces` no `.deb`, `Obsoletes` no `.rpm`). No Fedora, instalar o avulso com o
completo presente é recusado, e nada muda.

A unit systemd é gerada pelo próprio `cassql-installer`, então os caminhos do pacote e
os do instalador não divergem.

> No WSL, use `--output-dir` apontando para o sistema de arquivos ext4
> (`--output-dir ~/cassql-dist`): o `dpkg-deb` não aplica modos de arquivo em `/mnt`.

## macOS

```bash
install/packaging/build-macos.sh --arch universal
```

| Artefato | Conteúdo |
| :--- | :--- |
| `casSQL-<versão>-<arch>.dmg` | `casSQL Setup.app`, os binários, o `.pkg` e o `.command` |
| `casSQL-<versão>-<arch>.pkg` | Instalador nativo (payload em `/usr/local`) |
| `casStudio-<versão>-<arch>.dmg` | Só o `cas Management Studio.app`, para arrastar para Applications |

O `casSQL Setup.app` dentro do `.dmg` abre **o mesmo assistente retrô** do Windows: a
interface é servida pelo `cassql-installer gui` em `127.0.0.1` e renderizada no navegador,
com a mesma tela azul, barra lateral preta e caixa de diálogo cinza. Os três binários ficam
em `Contents/Resources`, então o app funciona copiado para `/Applications`.

O `.pkg` nativo continua disponível como alternativa, mas a Apple fixa a estrutura do seu
assistente: ele não aceita esse layout.

### Gerar o `.dmg` fora do macOS

`hdiutil` só existe no macOS. Para produzir a imagem a partir de Linux ou WSL:

```bash
sudo apt-get install xorriso
install/packaging/build-dmg.sh --payload <dir-com-binarios-darwin>
```

O diretório de payload precisa conter `cassql`, `cassql-cli`, `cassql-installer` e `casstudio`
compilados para macOS (`--target aarch64-apple-darwin` ou `x86_64-apple-darwin`). O script
recusa binários de outro sistema: um `.dmg` com ELF dentro monta e falha no Mac.

A imagem é montada com `xorriso -hfsplus`, que escreve um volume HFS+ dentro de uma Apple
Partition Map. Ao final o script confere a assinatura HFS+ (`0x482B`) e a partição
`Apple_HFS`, e aborta se faltar alguma.

Diferenças em relação ao `hdiutil`: a imagem é HFS+ não comprimido, então fica maior, e não
é assinada. Monta e instala igual. Para release assinado e notarizado, use
`build-macos.sh` num macOS ou o job `installers / macos-dmg` do workflow.

`--arch universal` usa `lipo` para produzir binários arm64 + x86_64 num só arquivo.

Precisa rodar **no macOS**: `hdiutil` e `pkgbuild` são ferramentas do sistema e não há
caminho suportado para gerar um `.dmg` a partir de Windows ou Linux. O job
`installers / macos-dmg` do workflow de release cobre isso num runner `macos-latest`.

Para distribuir fora da sua máquina, assine e notarize:

```bash
export CASSQL_CODESIGN_ID="Developer ID Application: SUA EMPRESA (TEAMID)"
install/packaging/build-macos.sh --skip-build
xcrun notarytool submit dist/casSQL-<versão>-universal.dmg \
    --apple-id <email> --team-id <TEAMID> --password <app-specific> --wait
xcrun stapler staple dist/casSQL-<versão>-universal.dmg
```

Sem assinatura, o Gatekeeper bloqueia na primeira abertura.

---

## Release automatizado

`git push` de uma tag `v*` dispara `.github/workflows/release.yml`, que roda os três
scripts em runners nativos (`windows-latest`, `macos-latest`, `ubuntu-latest`) e publica
tudo num GitHub Release com o `SHA256SUMS.txt` consolidado.

Para assinar os artefatos macOS no CI, defina o secret `CASSQL_CODESIGN_ID`.

## Verificação

```bash
sha256sum -c dist/cassql_0.2.8_amd64.deb.sha256   # Linux / macOS (shasum -a 256 -c)
```

```powershell
(Get-FileHash dist\casSQL-0.2.8-x86_64-setup.exe -Algorithm SHA256).Hash
Get-Content dist\casSQL-0.2.8-x86_64-setup.exe.sha256
```
