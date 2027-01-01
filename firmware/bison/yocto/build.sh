#!/bin/bash
# Build on a Linux filesystem, not in the simulator checkout.
set -eo pipefail
dest=$(realpath -m "$1")
layer=$(realpath "$(dirname "$0")/meta-bison")
cache=${BISON_YOCTO_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/astrix-fw/yocto}
mkdir -p "$cache" "$(dirname "$dest")"
poky=$cache/poky
rev=f16cffd030d21d12dd57bb95cfc310bda41f8a1f
if [[ ! -d $poky/.git ]]; then
    git clone --branch yocto-5.0.13 --depth 1 https://github.com/yoctoproject/poky.git "$poky"
fi
[[ $(git -C "$poky" rev-parse HEAD) == "$rev" ]] || { echo "Expected Poky yocto-5.0.13 ($rev)" >&2; exit 1; }
# Optionally use a host-side Yocto buildtools installation. This is not
# linked into Bison and is unnecessary on a natively supported Linux host.
sdk=${YOCTO_BUILDTOOLS_ENV:-$cache/tools/environment-setup-$(uname -m)-pokysdk-linux}
if [[ -f $sdk ]]; then set +e; source "$sdk" || exit 1; set -e; fi
if [[ -d $cache/hosttools ]]; then export PATH="$cache/hosttools:$PATH"; fi
set +e
source "$poky/oe-init-build-env" "$cache/build" >/dev/null || exit 1
set -e
cat >conf/bblayers.conf <<CONF
LCONF_VERSION = "7"
BBPATH = "\${TOPDIR}"
BBFILES ?= ""
BBLAYERS = "$poky/meta $layer"
CONF
cat >conf/auto.conf <<CONF
MACHINE = "astrix-bison"
DISTRO = "nodistro"
PACKAGE_CLASSES = "package_ipk"
DL_DIR = "${BISON_DL_DIR:-$cache/downloads}"
SSTATE_DIR = "${BISON_SSTATE_DIR:-$cache/sstate}"
BB_NUMBER_THREADS = "${BISON_JOBS:-6}"
PARALLEL_MAKE = "-j${BISON_JOBS:-6}"
INHERIT += "rm_work"
BB_GIT_SHALLOW = "1"
PREMIRRORS:prepend = "git://.*/.* https://downloads.yoctoproject.org/mirror/sources/ \n https?://.*/.* https://downloads.yoctoproject.org/mirror/sources/ \n"
CONF
bitbake bison-maintenance
image=tmp*/deploy/images/astrix-bison/bison-maintenance-astrix-bison.rootfs.wic
tmp=$(mktemp "$(dirname "$dest")/.bison-emmc.XXXXXX")
trap 'rm -f "$tmp"' EXIT
cp --sparse=always $image "$tmp"
[[ $(stat -c %s "$tmp") -le 536870912 ]]
truncate -s 512M "$tmp"
sgdisk -e "$tmp" >/dev/null
mv "$tmp" "$dest"
