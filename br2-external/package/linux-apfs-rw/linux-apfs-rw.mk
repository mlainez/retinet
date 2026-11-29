################################################################################
#
# linux-apfs-rw
#
################################################################################

LINUX_APFS_RW_VERSION = 0.3.22
LINUX_APFS_RW_SITE = $(call github,linux-apfs,linux-apfs-rw,v$(LINUX_APFS_RW_VERSION))
LINUX_APFS_RW_LICENSE = GPL-2.0
LINUX_APFS_RW_LICENSE_FILES = LICENSE

# version.h comes from the project's own Makefile, which the kernel-module
# infrastructure bypasses.
define LINUX_APFS_RW_GENERATE_VERSION
	cd $(@D) && ./genver.sh
endef
LINUX_APFS_RW_PRE_BUILD_HOOKS += LINUX_APFS_RW_GENERATE_VERSION

$(eval $(kernel-module))
$(eval $(generic-package))
