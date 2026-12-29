#!/usr/bin/env bash
# Pacotes Linux so do cas Management Studio (.deb e .rpm), sem servidor nem servico.
# Uso: linux-studio-pkg.sh <arvore-do-pacote-completo> <versao> <arch-deb> <arch-rpm> <saida>
# Usado por build-linux.sh, que gera as somas de verificacao.
#
# O pacote cassql tambem traz /usr/bin/casstudio, com Replaces (.deb) e Obsoletes (.rpm)
# para este. Aqui nao se declara Conflicts: o apt poderia resolver removendo o servidor.
set -euo pipefail

SRC="$1"
VERSION="$2"
ARCH="$3"
RPM_ARCH="$4"
OUT_DIR="$5"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

ROOT="${OUT_DIR}/stage/studio/root"
rm -rf "${OUT_DIR}/stage/studio"
mkdir -p "${ROOT}"
( cd "${SRC}" && cp -p --parents usr/bin/casstudio usr/share/applications/casstudio.desktop \
    usr/share/icons/hicolor/scalable/apps/casstudio.svg "${ROOT}/" )
install -D -m 0644 "${REPO_ROOT}/LICENSE" "${ROOT}/usr/share/doc/casstudio/LICENSE"
find "${ROOT}" -type d -exec chmod 0755 {} +

if command -v dpkg-deb >/dev/null 2>&1; then
  DEB_ROOT="${OUT_DIR}/stage/studio/deb"
  cp -a "${ROOT}" "${DEB_ROOT}"
  mkdir -m 0755 "${DEB_ROOT}/DEBIAN"
  cat > "${DEB_ROOT}/DEBIAN/control" <<EOF
Package: casstudio
Version: ${VERSION}
Section: database
Priority: optional
Architecture: ${ARCH}
Maintainer: casSQL Team <cassql@example.invalid>
Installed-Size: $(du -sk "${ROOT}" | cut -f1)
Depends: libc6 (>= 2.39)
Recommends: chromium | chromium-browser | google-chrome-stable | microsoft-edge-stable, xdg-utils
Homepage: https://github.com/cas1260/casSQL
Description: cas Management Studio, administracao e consultas do casSQL
 Ferramenta grafica para conectar a servidores casSQL e SQL Server.
 Nao inclui o servidor; o pacote cassql traz os dois.
EOF
  DEB="${OUT_DIR}/casstudio_${VERSION}_${ARCH}.deb"
  dpkg-deb --root-owner-group --build "${DEB_ROOT}" "${DEB}" >/dev/null
  echo "   ${DEB##*/}"
else
  echo ">> dpkg-deb ausente; .deb do casStudio ignorado."
fi

if command -v rpmbuild >/dev/null 2>&1; then
  TOP="${OUT_DIR}/stage/studio/rpm"
  mkdir -p "${TOP}"/{BUILD,RPMS,SOURCES,SPECS,BUILDROOT}
  cat > "${TOP}/SPECS/casstudio.spec" <<EOF
Name:           casstudio
Version:        ${VERSION}
Release:        1
Summary:        cas Management Studio, administracao e consultas do casSQL
License:        MIT
URL:            https://github.com/cas1260/casSQL
BuildArch:      ${RPM_ARCH}
Requires:       glibc
%global __strip /bin/true
%global debug_package %{nil}

%description
Ferramenta grafica para conectar a servidores casSQL e SQL Server.
Nao inclui o servidor; o pacote cassql traz os dois.

%install
cp -a "${ROOT}/." %{buildroot}/

%files
/usr/bin/casstudio
/usr/share/applications/casstudio.desktop
/usr/share/icons/hicolor/scalable/apps/casstudio.svg
%dir /usr/share/doc/casstudio
%doc /usr/share/doc/casstudio/LICENSE
EOF
  rpmbuild --define "_topdir ${TOP}" -bb "${TOP}/SPECS/casstudio.spec" >/dev/null 2>&1 \
    || { echo "rpmbuild do casStudio falhou" >&2; exit 1; }
  find "${TOP}/RPMS" -name '*.rpm' -exec cp {} "${OUT_DIR}/" \; -printf '   %f\n'
else
  echo ">> rpmbuild ausente; .rpm do casStudio ignorado."
fi
