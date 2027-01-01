SUMMARY = "Bison serial maintenance system"
LICENSE = "MIT"
inherit core-image
IMAGE_INSTALL = "packagegroup-core-boot util-linux-lsblk util-linux-blkid e2fsprogs-e2fsck e2fsprogs-mke2fs pciutils ethtool gptfdisk util-linux-blkdiscard util-linux-blockdev"
IMAGE_LINGUAS = ""
IMAGE_FEATURES += "allow-empty-password empty-root-password"
IMAGE_FSTYPES = "wic"
do_image_wic[depends] += "virtual/kernel:do_deploy"
