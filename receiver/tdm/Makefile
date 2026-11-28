PKG_CONFIG ?= pkg-config
CFLAGS ?= -O2
PREFIX ?= /usr
# Kept apart from CFLAGS/LDLIBS, which build systems pass on the command line.
DEPS_CFLAGS := $(shell $(PKG_CONFIG) --cflags libdrm freetype2)
DEPS_LIBS := $(shell $(PKG_CONFIG) --libs libdrm freetype2)

tdm: tdm.c
	$(CC) -std=c11 -Wall -Wextra $(CFLAGS) $(DEPS_CFLAGS) $(LDFLAGS) -o $@ $< $(DEPS_LIBS) $(LDLIBS)

install: tdm
	install -D -m 0755 tdm $(DESTDIR)$(PREFIX)/bin/tdm

clean:
	rm -f tdm

.PHONY: install clean
