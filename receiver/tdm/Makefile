PKG_CONFIG ?= pkg-config
CFLAGS ?= -O2
PREFIX ?= /usr
# Kept apart from CFLAGS/LDLIBS, which build systems pass on the command line.
TDM_CFLAGS := $(shell $(PKG_CONFIG) --cflags libdrm freetype2)
TDM_LIBS := $(shell $(PKG_CONFIG) --libs libdrm freetype2)

all: tdm

tdm: tdm.c
	$(CC) -std=c11 -Wall -Wextra $(CFLAGS) $(TDM_CFLAGS) $(LDFLAGS) -o $@ $< $(TDM_LIBS) $(LDLIBS)

install: all
	install -D -m 0755 tdm $(DESTDIR)$(PREFIX)/bin/tdm

clean:
	rm -f tdm

.PHONY: all install clean
