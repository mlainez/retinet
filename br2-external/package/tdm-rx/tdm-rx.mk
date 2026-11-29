################################################################################
#
# tdm-rx
#
################################################################################

TDM_RX_VERSION = 0.1
TDM_RX_SITE = $(BR2_EXTERNAL_TDM_PATH)/../rust
TDM_RX_SITE_METHOD = local
TDM_RX_LICENSE = MIT
TDM_RX_DEPENDENCIES = host-rustc host-pkgconf ffmpeg libdrm mesa3d
# Local build output of the workspace is not part of the source.
TDM_RX_OVERRIDE_SRCDIR_RSYNC_EXCLUSIONS = --exclude target --exclude 'target-*'

# The cargo-package infrastructure vendors crates at download time, which
# does not happen for local sources; cargo fetches the crates pinned in
# Cargo.lock into Buildroot's cargo home instead.
define TDM_RX_BUILD_CMDS
	cd $(@D) && $(TARGET_MAKE_ENV) $(PKG_CARGO_ENV) PKG_CONFIG_ALLOW_CROSS=1 \
		cargo build --release --locked -p tdm-rx --target-dir $(@D)/target
endef

define TDM_RX_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(@D)/target/$(RUSTC_TARGET_NAME)/release/tdm-rx \
		$(TARGET_DIR)/usr/bin/tdm-rx
endef

$(eval $(generic-package))
