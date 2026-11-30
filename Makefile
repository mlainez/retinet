BUILDROOT_VERSION := 2026.02.3
BUILDROOT_URL     := https://buildroot.org/downloads/buildroot-$(BUILDROOT_VERSION).tar.xz

TOP      := $(CURDIR)
BR       := $(TOP)/buildroot
EXT      := $(TOP)/br2-external
DL       := $(TOP)/dl
DEFCONFIG := $(EXT)/configs/tdm_imac5k_defconfig
DEBUG_FRAGMENT := $(EXT)/board/imac5k/debug.fragment

BR_MAKE = $(MAKE) -C $(BR) BR2_EXTERNAL=$(EXT) BR2_DL_DIR=$(DL)

.PHONY: all release debug release-config debug-config clean help

all: debug

help:
	@echo "make release   build output/release/images/retinet-imac.img"
	@echo "make debug     build output/debug/images/retinet-imac.img (adds SSH as root without a password, modetest, ffmpeg)"
	@echo "Write to a stick: sudo dd if=output/<variant>/images/retinet-imac.img of=/dev/sdX bs=4M conv=fsync"

$(BR)/Makefile:
	mkdir -p $(DL) $(BR)
	[ -f $(DL)/buildroot-$(BUILDROOT_VERSION).tar.xz ] || curl -sSfL -o $(DL)/buildroot-$(BUILDROOT_VERSION).tar.xz $(BUILDROOT_URL)
	tar -xJf $(DL)/buildroot-$(BUILDROOT_VERSION).tar.xz -C $(BR) --strip-components=1

release-config: $(BR)/Makefile
	$(BR_MAKE) O=$(TOP)/output/release tdm_imac5k_defconfig

debug-config: $(BR)/Makefile
	mkdir -p $(TOP)/output/debug
	cd $(BR) && support/kconfig/merge_config.sh -m -O $(TOP)/output/debug $(DEFCONFIG) $(DEBUG_FRAGMENT)
	$(BR_MAKE) O=$(TOP)/output/debug olddefconfig

release: release-config
	$(BR_MAKE) O=$(TOP)/output/release

debug: debug-config
	$(BR_MAKE) O=$(TOP)/output/debug

clean:
	rm -rf $(TOP)/output
