PKG_CONFIG ?= pkg-config
CFLAGS ?= -O2
PREFIX ?= /usr
# Kept apart from CFLAGS/LDLIBS, which build systems pass on the command line.
TDM_CFLAGS := $(shell $(PKG_CONFIG) --cflags libdrm freetype2)
TDM_LIBS := $(shell $(PKG_CONFIG) --libs libdrm freetype2)
VIDEO_PKGS := gstreamer-app-1.0 gstreamer-video-1.0 egl glesv2 gbm libdrm
VIDEO_CFLAGS := $(shell $(PKG_CONFIG) --cflags $(VIDEO_PKGS))
VIDEO_LIBS := $(shell $(PKG_CONFIG) --libs $(VIDEO_PKGS))

all: tdm tdm-video

tdm: tdm.c
	$(CC) -std=c11 -Wall -Wextra $(CFLAGS) $(TDM_CFLAGS) $(LDFLAGS) -o $@ $< $(TDM_LIBS) $(LDLIBS)

tdm-video: tdm-video.c
	$(CC) -std=gnu11 -pthread -Wall -Wextra $(CFLAGS) $(VIDEO_CFLAGS) $(LDFLAGS) -o $@ $< $(VIDEO_LIBS) $(LDLIBS)

install: all
	install -D -m 0755 tdm $(DESTDIR)$(PREFIX)/bin/tdm
	install -D -m 0755 tdm-video $(DESTDIR)$(PREFIX)/bin/tdm-video

clean:
	rm -f tdm tdm-video

.PHONY: all install clean
