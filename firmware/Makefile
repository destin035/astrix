# Build the factory firmware package independently of the host simulator.
SHELL := /bin/bash
ROOT := $(abspath ..)
OUT := $(ROOT)/target/firmware/bison
ASTRIX ?= $(ROOT)/target/release/astrix
CACHE ?= $(if $(XDG_CACHE_HOME),$(XDG_CACHE_HOME),$(HOME)/.cache)/astrix-fw
EDK2 ?= $(CACHE)/edk2
EDK2_TAG := edk2-stable202505
EDK2_REV := 6951dfe7d59d144a3a980bd7eda699db2d8554ac
JOBS ?= $(shell nproc)
TARGET := riscv64imac-unknown-none-elf
PKG := $(ROOT)/astrix.fw
BOOTROM := $(OUT)/bootrom.bin
FSBL := $(OUT)/fsbl.bin
DTB := $(OUT)/bison.dtb
UEFI := $(OUT)/uefi.fd
EMMC := $(OUT)/emmc.img
OPENSBI := bison/opensbi/fw_dynamic.bin

.PHONY: all bison bootrom fsbl dtb uefi emmc
all bison: $(PKG)
bootrom: $(BOOTROM)
fsbl: $(FSBL)
dtb: $(DTB)
uefi: $(UEFI)
emmc: $(EMMC)

$(EMMC): $(shell find bison/yocto -type f) | $(OUT)
	bash bison/yocto/build.sh "$@"

$(OUT):
	mkdir -p "$@"

$(BOOTROM) $(FSBL): $(OUT)/%.bin: bison/%/src/main.rs bison/%/Cargo.toml bison/%/rom.ld bison/boot.rs bison/link.rs ../src/hardware/bison/layout.rs | $(OUT)
	CARGO_TARGET_DIR="$(OUT)/rust" cargo build --release --target $(TARGET) --manifest-path bison/$*/Cargo.toml
	riscv64-linux-gnu-objcopy -O binary "$(OUT)/rust/$(TARGET)/release/bison-$*" "$@"

$(DTB): bison/bison.dts | $(OUT)
	dtc -I dts -O dtb -o "$@" "$<"

EDK_MODULES := BaseTools/Source/C/BrotliCompress/brotli MdePkg/Library/BaseFdtLib/libfdt MdePkg/Library/MipiSysTLib/mipisyst MdeModulePkg/Library/BrotliCustomDecompressLib/brotli MdeModulePkg/Universal/RegularExpressionDxe/oniguruma CryptoPkg/Library/MbedTlsLib/mbedtls CryptoPkg/Library/OpensslLib/openssl
$(UEFI): $(shell find bison/edk2 -type f) Makefile | $(OUT)
	@set -eo pipefail; mkdir -p "$(dir $(EDK2))"; \
	[[ -d "$(EDK2)" ]] || git clone --branch $(EDK2_TAG) --depth 1 https://github.com/tianocore/edk2.git "$(EDK2)"; \
	cd "$(EDK2)"; [[ $$(git rev-parse HEAD) = "$(EDK2_REV)" ]] || { echo "Expected EDK II $(EDK2_TAG) in $(EDK2)" >&2; exit 1; }; \
	git submodule update --init --depth 1 --jobs $(JOBS) $(EDK_MODULES); \
	$(MAKE) -C BaseTools/Source/C -j$(JOBS) CC='gcc -std=gnu17'; \
	export SOURCE_DATE_EPOCH=$$(git log -1 --format=%ct) WORKSPACE="$$PWD" PACKAGES_PATH="$$PWD:$(CURDIR)/bison/edk2" GCC5_RISCV64_PREFIX=riscv64-linux-gnu-; \
	source edksetup.sh; unset MAKEFLAGS MFLAGS MAKEOVERRIDES; build -a RISCV64 -t GCC5 -b RELEASE -p BisonPkg/Bison.dsc -n $(JOBS); \
	cp Build/Bison/RELEASE_GCC5/FV/BISON_CODE.fd "$@"

$(ASTRIX): $(shell find ../src -name '*.rs') ../Cargo.toml ../Cargo.lock
	cd "$(ROOT)" && cargo build --release

$(PKG): $(BOOTROM) $(FSBL) $(OPENSBI) $(UEFI) $(DTB) $(EMMC) $(ASTRIX)
	@set -e; d=$$(mktemp -d "$(ROOT)/.astrix-fw-XXXXXX"); trap 'rm -r "$$d"' EXIT; \
	"$(ASTRIX)" firmware create "$$d/astrix.fw" bison.bootrom="$(BOOTROM)" bison.fsbl="$(FSBL)" bison.opensbi="$(OPENSBI)" bison.uefi="$(UEFI)" bison.dtb="$(DTB)" bison.emmc="$(EMMC)"; \
	mv "$$d/astrix.fw" "$@"

# Maintainer-only rebuild of the checked-in generic FW_DYNAMIC image.
.PHONY: rebuild-opensbi
rebuild-opensbi:
	@set -e; mkdir -p "$(CACHE)"; src="$(CACHE)/opensbi"; \
	[[ -d "$$src" ]] || git clone --branch v1.6 --depth 1 https://github.com/riscv-software-src/opensbi.git "$$src"; \
	[[ $$(git -C "$$src" rev-parse HEAD) = bd613dd92113f683052acfb23d9dc8ba60029e0a ]]; \
	$(MAKE) -C "$$src" O="$(CACHE)/bison-opensbi" -j$(JOBS) PLATFORM=generic CROSS_COMPILE=riscv64-linux-gnu- \
	PLATFORM_RISCV_ISA=rv64imac_zicsr_zifencei PLATFORM_RISCV_ABI=lp64 FW_TEXT_START=0x80000000 \
	FW_DYNAMIC=y FW_JUMP=n FW_PAYLOAD=n; \
	cp "$(CACHE)/bison-opensbi/platform/generic/firmware/fw_dynamic.bin" "$(OPENSBI)"
