SUMMARY = "Upstream Linux LTS for Bison"
LICENSE = "GPL-2.0-only"
LIC_FILES_CHKSUM = "file://COPYING;md5=6bc538ed5bd9a7fc9398086aedcd7e46"
inherit kernel
COMPATIBLE_MACHINE = "^astrix-bison$"
SRC_URI = "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${PV}.tar.xz file://defconfig"
SRC_URI[sha256sum] = "081089dfcf125aef67aa940ebb995ff789b646129f5d4b2365e1d5685b29a84e"
S = "${WORKDIR}/linux-${PV}"
