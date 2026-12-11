#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Builds vfs_seafile.so inside a Samba source tree.
#
# Usage: build.sh SAMBA_SOURCE_DIR [OUT_DIR]
#
# The source tree must be the same Samba version as the smbd that loads
# the module (the VFS interface changes between versions). On Debian and
# Ubuntu: apt-get build-dep samba && apt-get source samba.
set -eu
src=$1
out=${2:-.}
here=$(cd "$(dirname "$0")" && pwd)

cp "$here/vfs_seafile.c" "$src/source3/modules/vfs_seafile.c"
if ! grep -q "vfs_seafile" "$src/source3/modules/wscript_build"; then
	cat >> "$src/source3/modules/wscript_build" <<'W'

bld.SAMBA3_MODULE('vfs_seafile',
                  subsystem='vfs',
                  source='vfs_seafile.c',
                  deps='samba-util tevent-util',
                  init_function='',
                  internal_module=bld.SAMBA3_IS_STATIC_MODULE('vfs_seafile'),
                  enabled=bld.SAMBA3_IS_ENABLED_MODULE('vfs_seafile'))
W
fi
cd "$src"
# The private libraries carry the vendor in their symbol versions
# (SAMBA_4.19.5_UBUNTU_SAMBA4), so set the same vendor as the package.
vendor=${SAMBA_VENDOR:-$(dpkg-vendor --query Vendor 2>/dev/null || true)}
if [ -n "$vendor" ] && grep -q '^SAMBA_VERSION_VENDOR_SUFFIX=$' VERSION; then
	sed -i "s/^SAMBA_VERSION_VENDOR_SUFFIX=\$/SAMBA_VERSION_VENDOR_SUFFIX=$vendor/" VERSION
	rm -rf bin
fi
if [ ! -f bin/c4che/default_cache.py ]; then
	# Same layout as the Debian/Ubuntu package, so the module finds the
	# private libraries of the installed smbd.
	multiarch=$(dpkg-architecture -qDEB_HOST_MULTIARCH 2>/dev/null || echo x86_64-linux-gnu)
	./configure \
		--prefix=/usr --enable-fhs --sysconfdir=/etc --localstatedir=/var \
		--libdir=/usr/lib/$multiarch \
		--with-privatelibdir=/usr/lib/$multiarch/samba \
		--with-modulesdir=/usr/lib/$multiarch/samba \
		--without-ad-dc --without-json \
		--disable-cups --disable-iprint --without-systemd \
		--with-shared-modules=vfs_seafile
fi
PYTHONHASHSEED=1 buildtools/bin/waf build --targets=vfs_seafile
mkdir -p "$out"
cp bin/default/source3/modules/libvfs_module_seafile.so "$out/vfs_seafile.so"
echo "built $out/vfs_seafile.so"
