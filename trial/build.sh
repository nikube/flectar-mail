#!/bin/bash
# Packages with the old and the new recommendations around the released program.
set -eu; mkdir -p out target/release
if [ "$1" = rpm ]; then
  dnf -yq install rpm-build python3 cpio curl binutils git-core fontconfig libX11 libX11-xcb libXcursor libXi libwayland-client libxkbcommon libxkbcommon-x11 gzip xz findutils tar dbus-libs glib2 desktop-file-utils appstream libappstream-glib >/dev/null 2>&1
  (cd /tmp && rpm2cpio "$OLDPWD/released.rpm" | cpio -idm --quiet); cp /tmp/usr/bin/flectar-mail target/release/
  for k in new old; do [ $k = old ] && cp trial/old.spec.in resources/rpm/flectar-mail.spec.in
    FLECTAR_SKIP_BUILD=1 bash scripts/build-rpm.sh > /tmp/log 2>&1 || { tail -20 /tmp/log; exit 1; }
    cp target/rpm/flectar-mail.rpm out/$k.rpm; echo "== $k"; rpm -qp --recommends out/$k.rpm; done
else
  apt-get -qq update; apt-get -qqy install dpkg-dev python3 curl binutils libfontconfig1 libdbus-1-3 libglib2.0-0t64 >/dev/null 2>&1
  dpkg-deb -x released.deb /tmp/d; cp /tmp/d/usr/bin/flectar-mail target/release/
  for k in new old; do [ $k = old ] && cp trial/old.control.in resources/debian/control.in
    rm -rf target/deb; mkdir -p target/deb/debian
    FLECTAR_SKIP_BUILD=1 bash scripts/build-deb.sh > /tmp/log 2>&1 || { tail -20 /tmp/log; exit 1; }
    cp target/deb/*.deb out/$k.deb; echo "== $k"; dpkg-deb -f out/$k.deb Recommends; done
fi
