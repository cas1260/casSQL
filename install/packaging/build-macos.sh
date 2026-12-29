#!/usr/bin/env bash
# Gera os pacotes macOS do casSQL: .dmg (arrastar e soltar) e .pkg (instalador nativo).
#
# Requer macOS (hdiutil e pkgbuild fazem parte do sistema). Nao ha como produzir
# um .dmg valido fora do macOS sem ferramentas de terceiros.
#
# Uso:
#   install/packaging/build-macos.sh [--version X.Y.Z] [--arch arm64|x86_64|universal] [--skip-build]
#
# Saida em dist/:
#   casSQL-<versao>-<arch>.dmg
#   casSQL-<versao>-<arch>.pkg
#   casStudio-<versao>-<arch>.dmg  (so o casStudio)
#   *.sha256

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION=""
ARCH="$(uname -m)"
SKIP_BUILD=0
OUT_DIR="${REPO_ROOT}/dist"
SIGN_ID="${CASSQL_CODESIGN_ID:-}"

while [ $# -gt 0 ]; do
  case "$1" in
    --version)    VERSION="$2"; shift 2 ;;
    --arch)       ARCH="$2"; shift 2 ;;
    --output-dir) OUT_DIR="$2"; shift 2 ;;
    --sign)       SIGN_ID="$2"; shift 2 ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    -h|--help)    sed -n '2,15p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "opcao desconhecida: $1" >&2; exit 2 ;;
  esac
done

[ "$(uname -s)" = "Darwin" ] || {
  cat >&2 <<'EOF'
ERRO: este script precisa rodar no macOS.

hdiutil e pkgbuild sao ferramentas do proprio sistema; nao existe caminho
suportado para gerar um .dmg a partir de Windows ou Linux.

Alternativas:
  - GitHub Actions: o job `package-macos` de .github/workflows/release.yml roda
    em macos-latest e publica o .dmg e o .pkg automaticamente a cada tag v*.
  - Um Mac (ou runner macOS) com o repositorio e o toolchain Rust.
EOF
  exit 1
}

if [ -z "${VERSION}" ]; then
  VERSION="$(grep -m1 -E '^version[[:space:]]*=' "${REPO_ROOT}/Cargo.toml" | sed -E 's/.*"([^"]+)".*/\1/')"
fi
[ -n "${VERSION}" ] || { echo "nao foi possivel determinar a versao" >&2; exit 1; }

BINARIES=(cassql cassql-cli cassql-installer casstudio)
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"

case "${ARCH}" in
  universal) RUST_TARGETS=(aarch64-apple-darwin x86_64-apple-darwin) ;;
  arm64|aarch64) ARCH="arm64"; RUST_TARGETS=(aarch64-apple-darwin) ;;
  x86_64) RUST_TARGETS=(x86_64-apple-darwin) ;;
  *) echo "arquitetura nao suportada: ${ARCH}" >&2; exit 2 ;;
esac

# Auxiliar .NET do CLR: sem o SDK nao ha pacote.
dotnet --list-sdks 2>/dev/null | grep '^10\.' >/dev/null || {
  echo "ERRO: SDK do .NET 10 nao encontrado (auxiliar CLR, tools/cassql-clr). Instale em https://dotnet.microsoft.com/download/dotnet/10.0." >&2
  exit 1
}
CLR_FILES=(cassql-clr.dll cassql-clr.runtimeconfig.json shim/System.Data.dll)

if [ "${SKIP_BUILD}" -eq 0 ]; then
  for t in "${RUST_TARGETS[@]}"; do
    echo ">> Compilando release (${t})..."
    rustup target add "${t}" >/dev/null 2>&1 || true
    ( cd "${REPO_ROOT}" && cargo build --release --locked --target "${t}" \
        -p cassql-server -p cassql-cli -p cassql-installer -p casstudio )
  done
fi

STAGE="${OUT_DIR}/stage/macos-${VERSION}-${ARCH}"
PAYLOAD="${STAGE}/payload"
rm -rf "${STAGE}"
mkdir -p "${PAYLOAD}/usr/local/bin" "${PAYLOAD}/usr/local/share/doc/cassql" "${OUT_DIR}"

echo ">> Montando payload..."
for b in "${BINARIES[@]}"; do
  if [ "${#RUST_TARGETS[@]}" -gt 1 ]; then
    srcs=()
    for t in "${RUST_TARGETS[@]}"; do srcs+=("${TARGET_DIR}/${t}/release/${b}"); done
    lipo -create -output "${PAYLOAD}/usr/local/bin/${b}" "${srcs[@]}"
  else
    src="${TARGET_DIR}/${RUST_TARGETS[0]}/release/${b}"
    [ -x "${src}" ] || { echo "binario ausente: ${src}" >&2; exit 1; }
    cp "${src}" "${PAYLOAD}/usr/local/bin/${b}"
  fi
  chmod 0755 "${PAYLOAD}/usr/local/bin/${b}"
  if [ -n "${SIGN_ID}" ]; then
    codesign --force --options runtime --timestamp \
             --sign "${SIGN_ID}" "${PAYLOAD}/usr/local/bin/${b}"
  fi
done
echo ">> Publicando o auxiliar CLR..."
dotnet publish "${REPO_ROOT}/tools/cassql-clr/cassql-clr.csproj" -c Release --no-self-contained \
  -p:UseAppHost=false -p:DebugType=none -p:DebugSymbols=false "-p:PathMap=${REPO_ROOT}=/cassql" \
  -o "${PAYLOAD}/usr/local/bin/clr"
chmod -R u=rwX,go=rX "${PAYLOAD}/usr/local/bin/clr"

cp "${REPO_ROOT}/README.md"           "${PAYLOAD}/usr/local/share/doc/cassql/README.md"
cp "${REPO_ROOT}/install/README.md"   "${PAYLOAD}/usr/local/share/doc/cassql/README-installer.md"
cp "${REPO_ROOT}/LICENSE"             "${PAYLOAD}/usr/local/share/doc/cassql/LICENSE"
cp "${REPO_ROOT}/config.example.json" "${PAYLOAD}/usr/local/share/doc/cassql/config.example.json"

# --------------------------------------------------------------------------
# .pkg (instalador nativo)
# --------------------------------------------------------------------------
echo ">> Gerando .pkg..."
SCRIPTS="${STAGE}/scripts"
mkdir -p "${SCRIPTS}"
cat > "${SCRIPTS}/postinstall" <<'EOF'
#!/bin/sh
set -e
cat <<'MSG'

casSQL instalado em /usr/local/bin.

Defina a senha do `sa` e registre o servico launchd:
  sudo cassql-installer install --generate-password

Interface grafica do instalador:
  cassql-installer gui

MSG
exit 0
EOF
chmod 0755 "${SCRIPTS}/postinstall"

PKG="${OUT_DIR}/casSQL-${VERSION}-${ARCH}.pkg"
pkgbuild --root "${PAYLOAD}" \
         --scripts "${SCRIPTS}" \
         --identifier com.cassql.server \
         --version "${VERSION}" \
         --install-location / \
         ${SIGN_ID:+--sign "${SIGN_ID}"} \
         "${PKG}"

# --------------------------------------------------------------------------
# .dmg (arrastar e soltar)
# --------------------------------------------------------------------------
echo ">> Gerando .dmg..."
DMG_ROOT="${STAGE}/dmg/casSQL ${VERSION}"
rm -rf "${STAGE}/dmg"
mkdir -p "${DMG_ROOT}"
cp -R "${PAYLOAD}/usr/local/bin/"* "${DMG_ROOT}/"
cp "${PKG}" "${DMG_ROOT}/casSQL-${VERSION}.pkg"
cp "${REPO_ROOT}/LICENSE" "${DMG_ROOT}/LICENSE"
cp "${REPO_ROOT}/install/README.md" "${DMG_ROOT}/README-installer.md"

cat > "${DMG_ROOT}/Instalar casSQL.command" <<'EOF'
#!/bin/bash
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
exec "${here}/casSQL Setup.app/Contents/MacOS/casSQL Setup"
EOF
chmod 0755 "${DMG_ROOT}/Instalar casSQL.command"

# App bundle: duplo clique abre o Setup sem janela de Terminal visivel.
APP="${DMG_ROOT}/casSQL Setup.app"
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
    <key>LSUIElement</key><false/>
</dict>
</plist>
EOF

# Os binarios ficam dentro do bundle: assim o app funciona copiado para /Applications.
cp "${PAYLOAD}/usr/local/bin/cassql-installer" \
   "${PAYLOAD}/usr/local/bin/cassql" \
   "${PAYLOAD}/usr/local/bin/cassql-cli" "${APP}/Contents/Resources/"
chmod 0755 "${APP}/Contents/Resources/"*
cp -R "${PAYLOAD}/usr/local/bin/clr" "${APP}/Contents/Resources/"

cat > "${APP}/Contents/MacOS/casSQL Setup" <<'EOF'
#!/bin/bash
# Lancador do casSQL Setup. Roda o cassql-installer embutido no bundle, que serve
# a interface do instalador em 127.0.0.1 e a abre no navegador padrao.
set -u
res="$(cd "$(dirname "$0")/../Resources" && pwd)"
exec "${res}/cassql-installer" gui
EOF
chmod 0755 "${APP}/Contents/MacOS/casSQL Setup"

if [ -n "${SIGN_ID}" ]; then
  codesign --force --deep --options runtime --timestamp \
           --sign "${SIGN_ID}" "${APP}"
fi

# cas Management Studio: app proprio, para arrastar para /Applications.
"${REPO_ROOT}/install/packaging/macos-studio-app.sh" \
  "${DMG_ROOT}/cas Management Studio.app" "${PAYLOAD}/usr/local/bin/casstudio" "${VERSION}"
ln -s /Applications "${DMG_ROOT}/Applications"
if [ -n "${SIGN_ID}" ]; then
  codesign --force --deep --options runtime --timestamp \
           --sign "${SIGN_ID}" "${DMG_ROOT}/cas Management Studio.app"
fi

cat > "${DMG_ROOT}/LEIA-ME.txt" <<EOF
casSQL ${VERSION} (${ARCH})

Tres formas de instalar:

1. casSQL Setup.app (recomendado)
   Duplo clique em "casSQL Setup.app". Abre o mesmo assistente grafico do
   instalador do Windows: define a senha do login \`sa\`, escolhe a porta e as
   pastas e mostra os comandos para registrar o servico launchd.
   Execute os comandos antes de ejetar a imagem.

2. Instalador nativo da Apple
   Abra casSQL-${VERSION}.pkg e siga o assistente. Os binarios vao para
   /usr/local/bin. Depois defina a senha do \`sa\` e registre o servico:

       sudo cassql-installer install --generate-password

3. Linha de comando
   Copie cassql, cassql-cli, cassql-installer, casstudio e a pasta clr para uma pasta no seu PATH.

O servico launchd NAO e iniciado automaticamente: a senha do login \`sa\`
precisa ser definida antes.

cas Management Studio (ferramenta grafica de administracao e consultas):
arraste "cas Management Studio.app" para a pasta Applications.

Documentacao: README-installer.md
EOF

DMG="${OUT_DIR}/casSQL-${VERSION}-${ARCH}.dmg"
rm -f "${DMG}"
hdiutil create -volname "casSQL ${VERSION}" \
               -srcfolder "${DMG_ROOT}" \
               -fs HFS+ -format UDZO -imagekey zlib-level=9 \
               -quiet "${DMG}"
if [ -n "${SIGN_ID}" ]; then
  codesign --force --sign "${SIGN_ID}" "${DMG}"
fi

# So o casStudio: o mesmo app, ja assinado, para arrastar para Applications.
echo ">> Gerando o .dmg do casStudio..."
STUDIO_ROOT="${STAGE}/studio"
rm -rf "${STUDIO_ROOT}"
mkdir -p "${STUDIO_ROOT}"
cp -R "${DMG_ROOT}/cas Management Studio.app" "${STUDIO_ROOT}/"
cp "${REPO_ROOT}/LICENSE" "${STUDIO_ROOT}/LICENSE"
ln -s /Applications "${STUDIO_ROOT}/Applications"
STUDIO_DMG="${OUT_DIR}/casStudio-${VERSION}-${ARCH}.dmg"
rm -f "${STUDIO_DMG}"
hdiutil create -volname "casStudio ${VERSION}" \
               -srcfolder "${STUDIO_ROOT}" \
               -fs HFS+ -format UDZO -imagekey zlib-level=9 \
               -quiet "${STUDIO_DMG}"
if [ -n "${SIGN_ID}" ]; then
  codesign --force --sign "${SIGN_ID}" "${STUDIO_DMG}"
fi

echo
echo "Dica: para gerar o .dmg fora do macOS use install/packaging/build-dmg.sh,"
echo "que monta a imagem com xorriso (HFS+) a partir dos binarios Darwin."

echo ">> Verificando artefatos..."
hdiutil verify "${DMG}" >/dev/null
hdiutil verify "${STUDIO_DMG}" >/dev/null
pkgutil --check-signature "${PKG}" >/dev/null 2>&1 || true
pkgutil --payload-files "${PKG}" | grep -q 'usr/local/bin/cassql$' \
  || { echo "payload do .pkg sem /usr/local/bin/cassql" >&2; exit 1; }

LISTA="$(pkgutil --payload-files "${PKG}")"
for f in "${CLR_FILES[@]}"; do
  grep -F "usr/local/bin/clr/${f}" <<<"${LISTA}" >/dev/null \
    || { echo "payload do .pkg sem /usr/local/bin/clr/${f}" >&2; exit 1; }
  [ -f "${DMG_ROOT}/clr/${f}" ] && [ -f "${APP}/Contents/Resources/clr/${f}" ] \
    || { echo ".dmg sem clr/${f}" >&2; exit 1; }
done

( cd "${OUT_DIR}"
  for f in "casSQL-${VERSION}-${ARCH}.dmg" "casSQL-${VERSION}-${ARCH}.pkg" "casStudio-${VERSION}-${ARCH}.dmg"; do
    shasum -a 256 "${f}" > "${f}.sha256"
  done )

echo
echo "Artefatos em ${OUT_DIR}:"
ls -lh "${OUT_DIR}" | grep -E "cas(SQL|Studio)-${VERSION}-${ARCH}\.(dmg|pkg)" || true
if [ -z "${SIGN_ID}" ]; then
  cat <<'EOF'

AVISO: artefatos NAO assinados. O Gatekeeper vai bloquear na primeira abertura.
Para distribuir, assine e notarize:
  export CASSQL_CODESIGN_ID="Developer ID Application: SUA EMPRESA (TEAMID)"
  install/packaging/build-macos.sh --skip-build
  xcrun notarytool submit dist/casSQL-<versao>-<arch>.dmg \
      --apple-id <email> --team-id <TEAMID> --password <app-specific> --wait
  xcrun stapler staple dist/casSQL-<versao>-<arch>.dmg
EOF
fi
