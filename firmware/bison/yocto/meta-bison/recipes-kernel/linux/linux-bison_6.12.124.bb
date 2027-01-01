SUMMARY = "Upstream Linux LTS for Bison"
LICENSE = "GPL-2.0-only"
LIC_FILES_CHKSUM = "file://COPYING;md5=6bc538ed5bd9a7fc9398086aedcd7e46"
inherit kernel
COMPATIBLE_MACHINE = "^astrix-bison$"
SRC_URI = "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${PV}.tar.xz file://defconfig"
SRC_URI[sha256sum] = "9340ed5ac6412fe91d735c62b09b202cd74bc6e430b5eabbfd3fd931fc707174"
S = "${WORKDIR}/linux-${PV}"
