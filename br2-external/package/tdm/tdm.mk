################################################################################
#
# tdm
#
################################################################################

TDM_VERSION = 0.1
TDM_SITE = $(BR2_EXTERNAL_TDM_PATH)/../rust
TDM_SITE_METHOD = local
TDM_LICENSE = MIT
TDM_DEPENDENCIES = host-rustc
# Local build output of the workspace is not part of the source.
TDM_OVERRIDE_SRCDIR_RSYNC_EXCLUSIONS = --exclude target --exclude 'target-*'

# As for tdm-rx: cargo fetches the crates pinned in Cargo.lock.
define TDM_BUILD_CMDS
	cd $(@D) && $(TARGET_MAKE_ENV) $(PKG_CARGO_ENV) \
		cargo build --release --locked -p tdm --target-dir $(@D)/target
endef

define TDM_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(@D)/target/$(RUSTC_TARGET_NAME)/release/tdm \
		$(TARGET_DIR)/usr/bin/tdm
endef

$(eval $(generic-package))
