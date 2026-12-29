#!/usr/bin/env bash
# Gera os pacotes Linux do casSQL: .deb, .rpm (se rpmbuild existir) e .tar.gz portavel.
#
# Uso:
#   install/packaging/build-linux.sh [--version X.Y.Z] [--arch amd64] [--skip-build]
#
# Saida em dist/:
#   cassql_<versao>_<arch>.deb
#   cassql-<versao>-1.<rpmarch>.rpm        (quando rpmbuild esta disponivel)
#   cassql-<versao>-<arch>-linux.tar.gz
#   casstudio_<versao>_<arch>.deb e casstudio-<versao>-1.<rpmarch>.rpm  (so o casStudio)
#   *.sha256

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION=""
ARCH="amd64"
SKIP_BUILD=0
OUT_DIR="${REPO_ROOT}/dist"

while [ $# -gt 0 ]; do
  case "$1" in
    --version)    VERSION="$2"; shift 2 ;;
    --arch)       ARCH="$2"; shift 2 ;;
    --output-dir) OUT_DIR="$2"; shift 2 ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    -h|--help)    sed -n '2,13p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "opcao desconhecida: $1" >&2; exit 2 ;;
  esac
done

if [ -z "${VERSION}" ]; then
  VERSION="$(grep -m1 -E '^version[[:space:]]*=' "${REPO_ROOT}/Cargo.toml" | sed -E 's/.*"([^"]+)".*/\1/')"
fi
[ -n "${VERSION}" ] || { echo "nao foi possivel determinar a versao" >&2; exit 1; }

case "${ARCH}" in
  amd64) RPM_ARCH="x86_64" ;;
  arm64) RPM_ARCH="aarch64" ;;
  *)     RPM_ARCH="${ARCH}" ;;
esac

# O CARGO_TARGET_DIR pode apontar para fora do repo (util no WSL, onde /mnt e lento).
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
RELEASE_DIR="${TARGET_DIR}/release"
BINARIES=(cassql cassql-cli cassql-installer casstudio)

# Auxiliar .NET do CLR: sem o SDK nao ha pacote.
dotnet --list-sdks 2>/dev/null | grep '^10\.' >/dev/null || {
  echo "ERRO: SDK do .NET 10 nao encontrado (auxiliar CLR, tools/cassql-clr). Instale em https://dotnet.microsoft.com/download/dotnet/10.0." >&2
  exit 1
}
CLR_FILES=(cassql-clr.dll cassql-clr.runtimeconfig.json shim/System.Data.dll)

if [ "${SKIP_BUILD}" -eq 0 ]; then
  echo ">> Compilando binarios release..."
  ( cd "${REPO_ROOT}" && cargo build --release --locked \
      -p cassql-server -p cassql-cli -p cassql-installer -p casstudio )
fi

for b in "${BINARIES[@]}"; do
  [ -x "${RELEASE_DIR}/${b}" ] || { echo "binario ausente: ${RELEASE_DIR}/${b}" >&2; exit 1; }
done

STAGE="${OUT_DIR}/stage/cassql-${VERSION}-${ARCH}"
rm -rf "${STAGE}"
mkdir -p "${OUT_DIR}"

# --------------------------------------------------------------------------
# Arvore de arquivos compartilhada por .deb, .rpm e .tar.gz
# --------------------------------------------------------------------------
echo ">> Montando arvore de instalacao..."
mkdir -p "${STAGE}/usr/bin" \
         "${STAGE}/usr/share/applications" \
         "${STAGE}/usr/share/icons/hicolor/scalable/apps" \
         "${STAGE}/usr/share/doc/cassql" \
         "${STAGE}/usr/share/licenses/cassql" \
         "${STAGE}/lib/systemd/system" \
         "${STAGE}/etc/cassql" \
         "${STAGE}/var/lib/cassql" \
         "${STAGE}/var/log/cassql"

for b in "${BINARIES[@]}"; do
  install -m 0755 "${RELEASE_DIR}/${b}" "${STAGE}/usr/bin/${b}"
  strip --strip-unneeded "${STAGE}/usr/bin/${b}" 2>/dev/null || true
done
echo ">> Publicando o auxiliar CLR..."
dotnet publish "${REPO_ROOT}/tools/cassql-clr/cassql-clr.csproj" -c Release --no-self-contained \
  -p:UseAppHost=false -p:DebugType=none -p:DebugSymbols=false "-p:PathMap=${REPO_ROOT}=/cassql" \
  -o "${STAGE}/usr/bin/clr"
chmod -R u=rwX,go=rX "${STAGE}/usr/bin/clr"

install -m 0644 "${REPO_ROOT}/README.md"            "${STAGE}/usr/share/doc/cassql/README.md"
install -m 0644 "${REPO_ROOT}/install/README.md"    "${STAGE}/usr/share/doc/cassql/README-installer.md"
install -m 0644 "${REPO_ROOT}/LICENSE"              "${STAGE}/usr/share/licenses/cassql/LICENSE"
install -m 0644 "${REPO_ROOT}/config.example.json"  "${STAGE}/etc/cassql/config.example.json"
install -m 0644 "${REPO_ROOT}/casStudio/ui/favicon.svg" \
  "${STAGE}/usr/share/icons/hicolor/scalable/apps/casstudio.svg"
cat > "${STAGE}/usr/share/applications/casstudio.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=cas Management Studio
GenericName=SQL Management Studio
Comment=Administracao e consultas do casSQL
Exec=casstudio %F
Icon=casstudio
Terminal=false
Categories=Development;Database;
MimeType=application/sql;text/x-sql;
StartupNotify=true
EOF
chmod 0644 "${STAGE}/usr/share/applications/casstudio.desktop"

# A unit systemd e gerada pelo proprio instalador (fonte de verdade dos caminhos).
# Grava num diretorio temporario e copia so o .service: o cassql.env com a senha
# fica fora do pacote, porque quem instala define a senha do `sa`.
# (o cassql.env com segredo fica de fora do pacote; quem instala define a senha).
TMP_UNIT="$(mktemp -d)"
trap 'rm -rf "${TMP_UNIT}"' EXIT
# O instalador exige que o --binary exista, entao aponta-se para o binario ja
# copiado no staging; os caminhos de build sao reescritos pelos de destino abaixo.
STAGED_BIN="${STAGE}/usr/bin/cassql"
"${RELEASE_DIR}/cassql-installer" install \
  --os linux --json \
  --binary "${STAGED_BIN}" \
  --data-dir "${TMP_UNIT}/data" \
  --log-dir "${TMP_UNIT}/logs" \
  --output-dir "${TMP_UNIT}/out" \
  --sa-password 'PlaceholderGerado!2026' > /dev/null
# Reescreve os caminhos de build pelos definitivos do pacote.
sed -e "s#${STAGED_BIN}#/usr/bin/cassql#g" \
    -e "s#${TMP_UNIT}/data#/var/lib/cassql#g" \
    -e "s#${TMP_UNIT}/logs#/var/log/cassql#g" \
    "${TMP_UNIT}/out/cassql.service" > "${STAGE}/lib/systemd/system/cassql.service"
chmod 0644 "${STAGE}/lib/systemd/system/cassql.service"
grep -q '^ExecStart=/usr/bin/cassql --data-dir /var/lib/cassql' "${STAGE}/lib/systemd/system/cassql.service" \
  || { echo "unit systemd gerada com caminhos inesperados" >&2; exit 1; }

# --------------------------------------------------------------------------
# .tar.gz portavel
# --------------------------------------------------------------------------
TGZ="${OUT_DIR}/cassql-${VERSION}-${ARCH}-linux.tar.gz"
echo ">> Gerando ${TGZ##*/}..."
PORTABLE="${OUT_DIR}/stage/portable/cassql-${VERSION}-${ARCH}"
rm -rf "${PORTABLE}"; mkdir -p "${PORTABLE}"
cp -R "${STAGE}/usr/bin/"* "${PORTABLE}/"
cp "${STAGE}/usr/share/applications/casstudio.desktop" "${PORTABLE}/"
cp "${REPO_ROOT}/LICENSE" "${REPO_ROOT}/config.example.json" "${PORTABLE}/"
cp "${REPO_ROOT}/README.md" "${PORTABLE}/README-casSQL.md"
cp "${REPO_ROOT}/install/README.md" "${PORTABLE}/README-installer.md"
cp "${STAGE}/lib/systemd/system/cassql.service" "${PORTABLE}/cassql.service"
tar -C "$(dirname "${PORTABLE}")" -czf "${TGZ}" "$(basename "${PORTABLE}")"

# --------------------------------------------------------------------------
# .deb
# --------------------------------------------------------------------------
if command -v dpkg-deb >/dev/null 2>&1; then
  echo ">> Gerando .deb..."
  DEB_ROOT="${OUT_DIR}/stage/deb"
  rm -rf "${DEB_ROOT}"
  mkdir -p "${DEB_ROOT}/DEBIAN"
  cp -a "${STAGE}/." "${DEB_ROOT}/"
  rm -rf "${DEB_ROOT}/DEBIAN/.keep"
  INSTALLED_KB="$(du -sk "${DEB_ROOT}" | cut -f1)"

  cat > "${DEB_ROOT}/DEBIAN/control" <<EOF
Package: cassql
Version: ${VERSION}
Section: database
Priority: optional
Architecture: ${ARCH}
Maintainer: casSQL Team <cassql@example.invalid>
Installed-Size: ${INSTALLED_KB}
Depends: libc6 (>= 2.39), adduser
Suggests: dotnet-runtime-10.0
Replaces: casstudio
Recommends: chromium | chromium-browser | google-chrome-stable | microsoft-edge-stable, xdg-utils
Homepage: https://github.com/cassql/casSQL
Description: Motor de banco de dados relacional compativel com SQL Server
 casSQL implementa MS-TDS 7.4/8.0, T-SQL, armazenamento em paginas de 8 KB
 com CRC32, WAL ARIES, MVCC, backup/restore MTF 1.0 e RBAC.
 .
 Inclui o servidor (cassql), a CLI administrativa (cassql-cli), o
 instalador de servico (cassql-installer) e o cas Management Studio (casstudio).
EOF

  cat > "${DEB_ROOT}/DEBIAN/conffiles" <<'EOF'
/etc/cassql/config.example.json
EOF

  cat > "${DEB_ROOT}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ]; then
    if ! getent group cassql >/dev/null; then
        addgroup --system cassql
    fi
    if ! getent passwd cassql >/dev/null; then
        adduser --system --ingroup cassql --home /var/lib/cassql \
                --no-create-home --shell /usr/sbin/nologin cassql
    fi
    chown -R cassql:cassql /var/lib/cassql /var/log/cassql
    chmod 0750 /var/lib/cassql /var/log/cassql
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload || true
    fi
    command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q /usr/share/applications || true
    # Atualizacao ($2 = versao anterior): dados, senha e unit ficam como estao; so
    # reinicia o servico, se estava rodando, para carregar o binario novo.
    if [ -n "$2" ]; then
        if [ -d /run/systemd/system ]; then
            systemctl try-restart cassql.service || true
        fi
        echo "casSQL atualizado de $2. Dados e senha do sa mantidos."
        exit 0
    fi
    cat <<'MSG'

casSQL instalado. O servico NAO foi iniciado: defina primeiro a senha do `sa`.
Ferramenta grafica: cas Management Studio (menu de aplicativos ou `casstudio`).

  sudo cassql-installer install --generate-password   # ou --sa-password '<senha>'
  sudo systemctl enable --now cassql.service

Interface grafica do instalador:  cassql-installer gui

MSG
fi
exit 0
EOF

  cat > "${DEB_ROOT}/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] && [ -d /run/systemd/system ]; then
    systemctl disable --now cassql.service >/dev/null 2>&1 || true
fi
exit 0
EOF

  cat > "${DEB_ROOT}/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
fi
# purge nao apaga /var/lib/cassql: os dados do usuario sao preservados de proposito.
if [ "$1" = "purge" ]; then
    rm -f /etc/cassql/cassql.env
    echo "Dados preservados em /var/lib/cassql (remova manualmente se desejar)."
fi
exit 0
EOF

  chmod 0755 "${DEB_ROOT}/DEBIAN/postinst" "${DEB_ROOT}/DEBIAN/prerm" "${DEB_ROOT}/DEBIAN/postrm"
  find "${DEB_ROOT}" -type d -exec chmod 0755 {} +
  chmod 0750 "${DEB_ROOT}/var/lib/cassql" "${DEB_ROOT}/var/log/cassql"

  DEB="${OUT_DIR}/cassql_${VERSION}_${ARCH}.deb"
  dpkg-deb --root-owner-group --build "${DEB_ROOT}" "${DEB}" >/dev/null
  echo "   ${DEB##*/}"
else
  echo ">> dpkg-deb ausente; .deb ignorado."
fi

# --------------------------------------------------------------------------
# .rpm (opcional)
# --------------------------------------------------------------------------
if command -v rpmbuild >/dev/null 2>&1; then
  echo ">> Gerando .rpm..."
  RPM_TOP="${OUT_DIR}/stage/rpm"
  rm -rf "${RPM_TOP}"
  mkdir -p "${RPM_TOP}"/{BUILD,RPMS,SOURCES,SPECS,BUILDROOT}
  cat > "${RPM_TOP}/SPECS/cassql.spec" <<EOF
Name:           cassql
Version:        ${VERSION}
Release:        1
Summary:        Motor de banco de dados relacional compativel com SQL Server
License:        MIT
URL:            https://github.com/cassql/casSQL
BuildArch:      ${RPM_ARCH}
Requires:       glibc, shadow-utils, systemd
Suggests:       dotnet-runtime-10.0
Obsoletes:      casstudio <= ${VERSION}
%global __strip /bin/true
%global debug_package %{nil}

%description
casSQL implementa MS-TDS 7.4/8.0, T-SQL, WAL ARIES, MVCC, backup/restore
MTF 1.0 e RBAC. Inclui servidor, CLI administrativa e instalador de servico.

%install
cp -a ${STAGE}/. %{buildroot}/

%files
/usr/bin/cassql
/usr/bin/cassql-cli
/usr/bin/cassql-installer
/usr/bin/casstudio
/usr/bin/clr
/usr/share/applications/casstudio.desktop
/usr/share/icons/hicolor/scalable/apps/casstudio.svg
/lib/systemd/system/cassql.service
%dir /etc/cassql
%config(noreplace) /etc/cassql/config.example.json
%doc /usr/share/doc/cassql/README.md
%doc /usr/share/doc/cassql/README-installer.md
%license /usr/share/licenses/cassql/LICENSE
%attr(0750,cassql,cassql) %dir /var/lib/cassql
%attr(0750,cassql,cassql) %dir /var/log/cassql

%pre
getent group cassql >/dev/null || groupadd --system cassql
getent passwd cassql >/dev/null || useradd --system -g cassql -d /var/lib/cassql \
    -s /sbin/nologin cassql
exit 0

%post
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
fi
cat <<'MSG'

casSQL instalado. Defina a senha do \`sa\` antes de iniciar o servico:
  sudo cassql-installer install --generate-password
  sudo systemctl enable --now cassql.service

MSG

%preun
# \$1 = 0 na remocao; na atualizacao o servico fica ligado.
if [ "\$1" -eq 0 ] && [ -d /run/systemd/system ]; then
    systemctl disable --now cassql.service >/dev/null 2>&1 || true
fi
exit 0

%postun
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
    if [ "\$1" -ge 1 ]; then
        systemctl try-restart cassql.service || true
    fi
fi
exit 0
EOF
  rpmbuild --define "_topdir ${RPM_TOP}" -bb "${RPM_TOP}/SPECS/cassql.spec" >/dev/null
  find "${RPM_TOP}/RPMS" -name '*.rpm' -exec cp {} "${OUT_DIR}/" \;
  find "${OUT_DIR}" -maxdepth 1 -name "cassql-${VERSION}-1.*.rpm" -printf '   %f\n'
else
  echo ">> rpmbuild ausente; .rpm ignorado (o .deb e o .tar.gz cobrem a maioria das distros)."
fi

# --------------------------------------------------------------------------
# Nenhum pacote sai sem o auxiliar CLR
# --------------------------------------------------------------------------
conferir_clr() { # $1 = pacote, $2 = lista de arquivos dele
  local f
  for f in "${CLR_FILES[@]}"; do
    grep -F "clr/${f}" <<<"$2" >/dev/null || { echo "${1##*/} sem clr/${f}" >&2; exit 1; }
  done
}
LISTA="$(tar -tzf "${TGZ}")"
conferir_clr "${TGZ}" "${LISTA}"
if command -v dpkg-deb >/dev/null 2>&1; then
  LISTA="$(dpkg-deb -c "${DEB}")"
  conferir_clr "${DEB}" "${LISTA}"
fi
if command -v rpmbuild >/dev/null 2>&1; then
  for f in "${OUT_DIR}/cassql-${VERSION}-1.${RPM_ARCH}.rpm"; do
    LISTA="$(rpm -qlp "${f}")"
    conferir_clr "${f}" "${LISTA}"
  done
fi

# --------------------------------------------------------------------------
# So o casStudio
# --------------------------------------------------------------------------
echo ">> Gerando os pacotes do casStudio..."
bash "${REPO_ROOT}/install/packaging/linux-studio-pkg.sh" "${STAGE}" "${VERSION}" "${ARCH}" "${RPM_ARCH}" "${OUT_DIR}"

# --------------------------------------------------------------------------
# Somas de verificacao
# --------------------------------------------------------------------------
( cd "${OUT_DIR}"
  for f in cassql-${VERSION}-${ARCH}-linux.tar.gz cassql_${VERSION}_${ARCH}.deb cassql-${VERSION}-1.*.rpm \
           casstudio_${VERSION}_${ARCH}.deb casstudio-${VERSION}-1.*.rpm; do
    [ -f "${f}" ] || continue
    sha256sum "${f}" > "${f}.sha256"
  done )

echo
echo "Artefatos em ${OUT_DIR}:"
find "${OUT_DIR}" -maxdepth 1 -type f \( -name "cassql*${VERSION}*" -o -name "casstudio*${VERSION}*" \) -printf '  %-46f %10s bytes\n' | sort
