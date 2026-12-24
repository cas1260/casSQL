#!/usr/bin/env bash
# Gera o .dmg do casSQL a partir de qualquer Linux (ou WSL), sem macOS.
#
# O `hdiutil` só existe no macOS, então a imagem é montada com `xorriso -hfsplus on`,
# que escreve um sistema de arquivos HFS+ dentro de uma imagem que o Finder monta.
#
# Uso:
#   install/packaging/build-dmg.sh --payload <dir-com-binarios-darwin> [--version X.Y.Z]
#
# O diretório de payload deve conter os quatro binários compilados para macOS:
#   cassql  cassql-cli  cassql-installer  casstudio
#
# Saída em dist/:
#   casSQL-<versão>-<arch>.dmg
#   casSQL-<versão>-<arch>.dmg.sha256
#
# ponytail: a imagem é HFS+ não comprimido (UDRW), não UDZO como a do hdiutil.
# Teto: o arquivo fica maior e não é assinável aqui. Monta e instala igual; para
# release assinado e notarizado, rode build-macos.sh num macOS ou no runner
# `installers / macos-dmg` do workflow.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION=""
ARCH="universal"
PAYLOAD=""
OUT_DIR="${REPO_ROOT}/dist"
XORRISO="${XORRISO:-xorriso}"

while [ $# -gt 0 ]; do
  case "$1" in
    --payload)    PAYLOAD="$2"; shift 2 ;;
    --version)    VERSION="$2"; shift 2 ;;
    --arch)       ARCH="$2"; shift 2 ;;
    --output-dir) OUT_DIR="$2"; shift 2 ;;
    --xorriso)    XORRISO="$2"; shift 2 ;;
    -h|--help)    sed -n '2,20p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "opcao desconhecida: $1" >&2; exit 2 ;;
  esac
done

if [ -z "${VERSION}" ]; then
  VERSION="$(grep -m1 -E '^version[[:space:]]*=' "${REPO_ROOT}/Cargo.toml" | sed -E 's/.*"([^"]+)".*/\1/')"
fi
[ -n "${VERSION}" ] || { echo "nao foi possivel determinar a versao" >&2; exit 1; }

command -v "${XORRISO}" >/dev/null 2>&1 || {
  cat >&2 <<EOF
ERRO: xorriso nao encontrado.

Instale com:
  sudo apt-get install xorriso        # Debian/Ubuntu
  sudo dnf install xorriso            # Fedora

Ou aponte um binario proprio com --xorriso /caminho/para/xorriso.
EOF
  exit 1
}

[ -n "${PAYLOAD}" ] || { echo "informe --payload <dir-com-binarios-darwin>" >&2; exit 2; }
[ -d "${PAYLOAD}" ] || { echo "payload nao e um diretorio: ${PAYLOAD}" >&2; exit 1; }

BINARIES=(cassql cassql-cli cassql-installer casstudio)
for b in "${BINARIES[@]}"; do
  [ -f "${PAYLOAD}/${b}" ] || { echo "binario ausente no payload: ${PAYLOAD}/${b}" >&2; exit 1; }
done

# Recusa binários do sistema errado: um .dmg com ELF dentro instala e falha no Mac.
if command -v file >/dev/null 2>&1; then
  kind="$(file -b "${PAYLOAD}/cassql")"
  case "${kind}" in
    *Mach-O*) ;;
    *) echo "ERRO: '${PAYLOAD}/cassql' nao e um binario Mach-O (macOS):" >&2
       echo "      ${kind}" >&2
       echo "      Compile com --target aarch64-apple-darwin / x86_64-apple-darwin." >&2
       exit 1 ;;
  esac
fi

VOL="casSQL ${VERSION}"
STAGE="${OUT_DIR}/stage/dmg-${VERSION}-${ARCH}"
ROOT="${STAGE}/${VOL}"
rm -rf "${STAGE}"
mkdir -p "${ROOT}" "${OUT_DIR}"

echo ">> Montando o conteudo do .dmg..."
for b in "${BINARIES[@]}"; do
  install -m 0755 "${PAYLOAD}/${b}" "${ROOT}/${b}"
done
install -m 0644 "${REPO_ROOT}/LICENSE" "${ROOT}/LICENSE"
install -m 0644 "${REPO_ROOT}/install/README.md" "${ROOT}/README-installer.md"
install -m 0644 "${REPO_ROOT}/config.example.json" "${ROOT}/config.example.json"

# App bundle: duplo clique abre o casSQL Setup, a mesma interface do Windows.
APP="${ROOT}/casSQL Setup.app"
mkdir -p "${APP}/Contents/MacOS" "${APP}/Contents/Resources"

cat > "${APP}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>casSQL Setup</string>
    <key>CFBundleDisplayName</key><string>casSQL Setup</string>
    <key>CFBundleIdentifier</key><string>com.cassql.setup</string>
    <key>CFBundleVersion</key><string>${VERSION}</string>
    <key>CFBundleShortVersionString</key><string>${VERSION}</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleExecutable</key><string>casSQL Setup</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

# O Setup so precisa do configurador e do servidor (o --binary do servico aponta
# para ele). O casstudio tem app proprio: copia-lo aqui so somava ~8 MB a imagem.
for b in cassql cassql-cli cassql-installer; do
  install -m 0755 "${PAYLOAD}/${b}" "${APP}/Contents/Resources/${b}"
done

cat > "${APP}/Contents/MacOS/casSQL Setup" <<'EOF'
#!/bin/bash
# Lancador do casSQL Setup: roda o cassql-installer embutido no bundle, que serve
# a interface do instalador em 127.0.0.1 e a abre no navegador padrao.
set -u
res="$(cd "$(dirname "$0")/../Resources" && pwd)"
exec "${res}/cassql-installer" gui
EOF
chmod 0755 "${APP}/Contents/MacOS/casSQL Setup"

bash "${REPO_ROOT}/install/packaging/macos-studio-app.sh" \
  "${ROOT}/cas Management Studio.app" "${PAYLOAD}/casstudio" "${VERSION}"

cat > "${ROOT}/Instalar casSQL.command" <<'EOF'
#!/bin/bash
# Alternativa ao app, para quem prefere ver a saida no Terminal. O volume do .dmg
# e somente leitura, entao os binarios vao para uma pasta temporaria antes de rodar.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d /tmp/cassql-setup.XXXXXX)"
trap 'rm -rf "${work}"' EXIT
cp "${here}/cassql-installer" "${here}/cassql" "${here}/cassql-cli" "${work}/"
chmod +x "${work}"/*
echo "Abrindo o casSQL Setup no seu navegador..."
"${work}/cassql-installer" gui
EOF
chmod 0755 "${ROOT}/Instalar casSQL.command"

cat > "${ROOT}/LEIA-ME.txt" <<EOF
casSQL ${VERSION} (${ARCH})

Para instalar, duplo clique em "casSQL Setup.app".

Abre o mesmo assistente grafico do instalador do Windows: define a senha do
login \`sa\`, escolhe a porta e as pastas, e registra o servico launchd.

Alternativas:
  - "Instalar casSQL.command", para ver a saida no Terminal.
  - Linha de comando: copie cassql, cassql-cli e cassql-installer para uma
    pasta no seu PATH e rode
        sudo cassql-installer install --generate-password

O servico launchd NAO e iniciado automaticamente: a senha do login \`sa\`
precisa ser definida antes.

cas Management Studio (administracao e consultas): copie
"cas Management Studio.app" para a pasta Aplicativos.

Esta imagem nao e assinada. Na primeira abertura o macOS pede confirmacao:
clique com o botao direito no app e escolha Abrir.

Documentacao: README-installer.md
EOF

DMG="${OUT_DIR}/casSQL-${VERSION}-${ARCH}.dmg"
rm -f "${DMG}"

echo ">> Gerando ${DMG##*/} com xorriso (HFS+)..."
# No modo `-as mkisofs` o `-hfsplus` e uma flag sem argumento; `-hfsplus on` e a
# sintaxe do modo nativo do xorriso e faz o "on" ser lido como arquivo de origem.
# `-r` preserva permissoes sensatas (os binarios precisam continuar executaveis).
# O -volid precisa seguir ISO 9660 (maiusculas, digitos e _), senao o xorriso
# avisa; o nome bonito do volume vai no -hfsplus-serial-no-op... nao: vai no
# proprio diretorio raiz, que e o que o Finder mostra ao montar.
ISO_ID="CASSQL_$(echo "${VERSION}" | tr '.-' '__' | tr '[:lower:]' '[:upper:]')"
"${XORRISO}" -as mkisofs \
  -volid "${ISO_ID}" \
  -hfsplus \
  -r \
  -o "${DMG}" \
  "${ROOT}" 2>&1 | grep -vE '^xorriso : (UPDATE|NOTE)|^Drive|^Media|^xorriso [0-9]' || true

[ -s "${DMG}" ] || { echo "a imagem nao foi gerada" >&2; exit 1; }

# Verificação: a imagem tem de conter o app e os binários, e ter assinatura HFS+.
echo ">> Verificando a imagem..."
listing="$("${XORRISO}" -indev "${DMG}" -find / -exec echo -- 2>/dev/null \
           | grep -v '^xorriso' || true)"
for expected in "casSQL Setup.app" "cas Management Studio.app" "cassql" "cassql-cli" "cassql-installer" "casstudio" "LEIA-ME.txt"; do
  echo "${listing}" | grep -qF "${expected}" \
    || { echo "ERRO: '${expected}' nao esta na imagem" >&2; exit 1; }
done
# A assinatura HFS+ ('H+' = 0x482B) fica no offset 1024 do volume HFS+ embutido,
# que o xorriso coloca depois da Apple Partition Map (tipicamente em 65536), e nao
# nos primeiros 64 KB da imagem. Varre os primeiros 4 MB em passos de 512 bytes.
hfs_off=""
for off in $(seq 0 512 4194304); do
  sig=$(dd if="${DMG}" bs=1 skip=$((off + 1024)) count=2 2>/dev/null | od -An -tx1 | tr -d ' \n')
  if [ "${sig}" = "482b" ] || [ "${sig}" = "4858" ]; then
    hfs_off="${off}"
    break
  fi
done
if [ -n "${hfs_off}" ]; then
  echo "   volume HFS+ presente (offset ${hfs_off})"
else
  echo "ERRO: a imagem nao contem um volume HFS+; o Finder nao vai montar." >&2
  exit 1
fi

# A Apple Partition Map tem de declarar uma particao Apple_HFS, senao o macOS
# monta a imagem como ISO 9660 e o app bundle perde as permissoes.
if head -c 32768 "${DMG}" | grep -qa 'Apple_HFS'; then
  echo "   Apple Partition Map declara Apple_HFS"
else
  echo "ERRO: a Apple Partition Map nao declara uma particao Apple_HFS." >&2
  exit 1
fi

( cd "${OUT_DIR}" && sha256sum "$(basename "${DMG}")" > "$(basename "${DMG}").sha256" )

echo
echo "Artefato:"
ls -lh "${DMG}" | awk '{printf "  %-46s %s\n", $9, $5}'
cat <<'EOF'

AVISO: imagem nao assinada. No primeiro uso o Gatekeeper pede confirmacao
(botao direito no app, Abrir). Para distribuir assinado e notarizado, rode
install/packaging/build-macos.sh num macOS com CASSQL_CODESIGN_ID definido.
EOF
