################################################################################
#
# tdm
#
################################################################################

TDM_VERSION = 0.1
TDM_SITE = $(BR2_EXTERNAL_TDM_PATH)/../receiver/tdm
TDM_SITE_METHOD = local
TDM_LICENSE = MIT
TDM_DEPENDENCIES = libdrm freetype gstreamer1 gst1-plugins-base mesa3d host-pkgconf

define TDM_BUILD_CMDS
	$(TARGET_MAKE_ENV) $(MAKE) -C $(@D) $(TARGET_CONFIGURE_OPTS) \
		PKG_CONFIG="$(PKG_CONFIG_HOST_BINARY)"
endef

define TDM_INSTALL_TARGET_CMDS
	$(TARGET_MAKE_ENV) $(MAKE) -C $(@D) DESTDIR=$(TARGET_DIR) install
endef

$(eval $(generic-package))
