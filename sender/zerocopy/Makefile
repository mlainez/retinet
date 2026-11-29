PKG_CONFIG ?= pkg-config
CFLAGS ?= -O2
PKGS := libpipewire-0.3 libavcodec libavfilter libavutil libva libva-drm egl gbm libdrm
DEPS_CFLAGS := $(shell $(PKG_CONFIG) --cflags $(PKGS))
DEPS_LIBS := $(shell $(PKG_CONFIG) --libs $(PKGS))

tdm-zerocopy: tdm-zerocopy.c
	$(CC) -std=gnu11 -pthread -Wall -Wextra $(CFLAGS) $(DEPS_CFLAGS) $(LDFLAGS) -o $@ $< $(DEPS_LIBS) $(LDLIBS)

clean:
	rm -f tdm-zerocopy

.PHONY: clean
