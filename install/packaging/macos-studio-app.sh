#!/usr/bin/env bash
# Monta o app bundle do cas Management Studio para macOS.
# Uso: macos-studio-app.sh <destino.app> <binario-casstudio> <versao>
# Usado por build-macos.sh e build-dmg.sh (roda em macOS e em Linux).
set -euo pipefail

APP="$1"
BIN="$2"
VERSION="$3"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

rm -rf "${APP}"
mkdir -p "${APP}/Contents/MacOS" "${APP}/Contents/Resources"
install -m 0755 "${BIN}" "${APP}/Contents/MacOS/casstudio"
install -m 0644 "${REPO_ROOT}/casStudio/ui/favicon.svg" "${APP}/Contents/Resources/casstudio.svg"

# Icone .icns quando as ferramentas do macOS estiverem disponiveis (sips + iconutil).
ICON_KEY=""
if command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1 && command -v qlmanage >/dev/null 2>&1; then
  tmp="$(mktemp -d)"
  qlmanage -t -s 1024 -o "${tmp}" "${REPO_ROOT}/casStudio/ui/favicon.svg" >/dev/null 2>&1 || true
  png="${tmp}/favicon.svg.png"
  if [ -f "${png}" ]; then
    set_dir="${tmp}/casstudio.iconset"
    mkdir -p "${set_dir}"
    for s in 16 32 128 256 512; do
      sips -z "${s}" "${s}" "${png}" --out "${set_dir}/icon_${s}x${s}.png" >/dev/null
      sips -z $((s * 2)) $((s * 2)) "${png}" --out "${set_dir}/icon_${s}x${s}@2x.png" >/dev/null
    done
    iconutil -c icns "${set_dir}" -o "${APP}/Contents/Resources/casstudio.icns"
    ICON_KEY="<key>CFBundleIconFile</key><string>casstudio</string>"
  fi
  rm -rf "${tmp}"
fi

cat > "${APP}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>cas Management Studio</string>
    <key>CFBundleDisplayName</key><string>cas Management Studio</string>
    <key>CFBundleIdentifier</key><string>com.cassql.studio</string>
    <key>CFBundleVersion</key><string>${VERSION}</string>
    <key>CFBundleShortVersionString</key><string>${VERSION}</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleExecutable</key><string>casstudio</string>
    ${ICON_KEY}
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>CFBundleDocumentTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeName</key><string>Script SQL</string>
            <key>CFBundleTypeRole</key><string>Editor</string>
            <key>CFBundleTypeExtensions</key><array><string>sql</string></array>
        </dict>
    </array>
</dict>
</plist>
EOF
