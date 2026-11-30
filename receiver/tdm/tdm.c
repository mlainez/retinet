// SPDX-License-Identifier: MIT
/*
 * tdm: target-display-mode supervisor for the iMac receiver.
 *
 * While no sender is present it owns the display and shows a full-screen
 * "No signal" slate with the iMac's IP address. tdm-send emits a heartbeat on
 * UDP port 4999 while streaming; when heartbeats arrive tdm drops DRM master
 * and starts the video receiver (see rx_start()); when they stop
 * for 1.5 s, or the receiver exits, it takes the display back.
 *
 * Every second it broadcasts "TDM-HERE <ip>" to UDP port 4996, idle or
 * streaming, so senders on the LAN can find the iMac and notice when it is
 * gone.
 *
 * AirPlay: while no sender streams, tdm-airplay (UxPlay) runs as a child and
 * the iMac appears in iPhones' Screen Mirroring list. While a client
 * mirrors, $AIRPLAY_STATE exists and tdm hands the display to a second
 * tdm-rx, which reads the forwarded H.264 from a socket tdm bound before the
 * mirroring began, so the first keyframe waits there for it. A sender
 * arriving stops AirPlay; it comes back once the sender is gone.
 *
 * Brightness: a heartbeat ending in " b=<percent>" sets the panel's
 * backlight; the level from boot comes back when the sender is gone.
 *
 * Power button: a press stops the receivers, releases what tdm-share lends
 * the sender and powers the iMac off.
 *
 * Multi-connector panels: connectors carrying a DRM TILE property are placed
 * on one canvas by their tile position, so the 5K iMac's two halves form a
 * single image. Untiled connectors each get their own canvas.
 *
 *   tdm                      run on the console (needs DRM master)
 *   tdm --render out.ppm WxH render the slate to a file and exit
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <linux/input.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <drm_fourcc.h>
#include <xf86drm.h>
#include <xf86drmMode.h>

#include <ft2build.h>
#include FT_FREETYPE_H

#define HEARTBEAT_PORT 4999
#define BEACON_PORT 4996
#define BEACON_MS 1000
#define SIGNAL_LOST_MS 1500
#define RX_RESTART_BACKOFF_MS 2000
#define AIRPLAY_PORT 5200
#define AIRPLAY_STATE "/run/tdm-airplay.mirroring"
#define AIRPLAY_RESTART_MS 5000
#define MAX_OUTPUTS 8
#define MAX_BUTTONS 4

#define FONT_DIR "/usr/share/fonts/dejavu/"

/* ---------------------------------------------------------------- canvas */

struct canvas {
	uint32_t *px;
	int w, h;
	int stride; /* in pixels */
};

static uint32_t rgb(int r, int g, int b)
{
	return (uint32_t)r << 16 | (uint32_t)g << 8 | (uint32_t)b;
}

static uint32_t blend(uint32_t dst, uint32_t src, unsigned a)
{
	unsigned r = ((src >> 16 & 0xff) * a + (dst >> 16 & 0xff) * (255 - a)) / 255;
	unsigned g = ((src >> 8 & 0xff) * a + (dst >> 8 & 0xff) * (255 - a)) / 255;
	unsigned b = ((src & 0xff) * a + (dst & 0xff) * (255 - a)) / 255;
	return r << 16 | g << 8 | b;
}

static void fill_background(struct canvas *c)
{
	/* Vertical gradient, slightly lighter towards the centre. */
	for (int y = 0; y < c->h; y++) {
		double t = (double)y / (c->h - 1);
		double lift = 1.0 - 4.0 * (t - 0.45) * (t - 0.45);
		if (lift < 0)
			lift = 0;
		int r = 14 + (int)(10 * lift);
		int g = 18 + (int)(14 * lift);
		int b = 26 + (int)(20 * lift);
		uint32_t v = rgb(r, g, b);
		uint32_t *row = c->px + (size_t)y * c->stride;
		for (int x = 0; x < c->w; x++)
			row[x] = v;
	}
}

static void fill_rect(struct canvas *c, int x0, int y0, int w, int h, uint32_t color, unsigned a)
{
	for (int y = y0 < 0 ? 0 : y0; y < y0 + h && y < c->h; y++)
		for (int x = x0 < 0 ? 0 : x0; x < x0 + w && x < c->w; x++) {
			uint32_t *p = c->px + (size_t)y * c->stride + x;
			*p = blend(*p, color, a);
		}
}

/* ------------------------------------------------------------------ text */

struct fonts {
	FT_Library lib;
	FT_Face bold, regular, light, mono;
};

static FT_Face load_face(FT_Library lib, const char *name)
{
	FT_Face face;
	char path[256];
	snprintf(path, sizeof(path), "%s%s", FONT_DIR, name);
	if (FT_New_Face(lib, path, 0, &face)) {
		/* Development hosts keep DejaVu elsewhere. */
		snprintf(path, sizeof(path), "/usr/share/fonts/truetype/dejavu/%s", name);
		if (FT_New_Face(lib, path, 0, &face)) {
			fprintf(stderr, "tdm: cannot load font %s\n", name);
			return NULL;
		}
	}
	return face;
}

static int fonts_init(struct fonts *f)
{
	if (FT_Init_FreeType(&f->lib))
		return -1;
	f->bold = load_face(f->lib, "DejaVuSans-Bold.ttf");
	f->regular = load_face(f->lib, "DejaVuSans.ttf");
	f->light = load_face(f->lib, "DejaVuSans-ExtraLight.ttf");
	f->mono = load_face(f->lib, "DejaVuSansMono.ttf");
	if (!f->light)
		f->light = f->regular;
	if (!f->mono)
		f->mono = f->regular;
	return f->bold && f->regular ? 0 : -1;
}

/* Width in pixels of UTF-8 text (ASCII plus the few symbols used here). */
static int text_width(FT_Face face, int size, const char *s)
{
	int w = 0;
	FT_Set_Pixel_Sizes(face, 0, size);
	for (const unsigned char *p = (const unsigned char *)s; *p;) {
		uint32_t cp = *p++;
		if (cp >= 0xc0) {
			int extra = cp >= 0xf0 ? 3 : cp >= 0xe0 ? 2 : 1;
			cp &= 0x3f >> extra;
			while (extra-- && *p)
				cp = cp << 6 | (*p++ & 0x3f);
		}
		if (!FT_Load_Char(face, cp, FT_LOAD_DEFAULT))
			w += face->glyph->advance.x >> 6;
	}
	return w;
}

static void draw_text(struct canvas *c, FT_Face face, int size, int x, int baseline,
		      uint32_t color, const char *s)
{
	FT_Set_Pixel_Sizes(face, 0, size);
	for (const unsigned char *p = (const unsigned char *)s; *p;) {
		uint32_t cp = *p++;
		if (cp >= 0xc0) {
			int extra = cp >= 0xf0 ? 3 : cp >= 0xe0 ? 2 : 1;
			cp &= 0x3f >> extra;
			while (extra-- && *p)
				cp = cp << 6 | (*p++ & 0x3f);
		}
		if (FT_Load_Char(face, cp, FT_LOAD_RENDER))
			continue;
		FT_GlyphSlot g = face->glyph;
		int gx = x + g->bitmap_left, gy = baseline - g->bitmap_top;
		for (unsigned row = 0; row < g->bitmap.rows; row++) {
			int y = gy + (int)row;
			if (y < 0 || y >= c->h)
				continue;
			const uint8_t *src = g->bitmap.buffer + row * g->bitmap.pitch;
			uint32_t *dst = c->px + (size_t)y * c->stride;
			for (unsigned col = 0; col < g->bitmap.width; col++) {
				int xx = gx + (int)col;
				if (xx >= 0 && xx < c->w && src[col])
					dst[xx] = blend(dst[xx], color, src[col]);
			}
		}
		x += g->advance.x >> 6;
	}
}

static void draw_centered(struct canvas *c, FT_Face face, int size, int baseline,
			  uint32_t color, const char *s)
{
	draw_text(c, face, size, (c->w - text_width(face, size, s)) / 2, baseline, color, s);
}

/* ----------------------------------------------------------------- slate */

static void render_slate(struct canvas *c, struct fonts *f, const char *ip)
{
	int u = c->h < c->w * 9 / 16 ? c->h : c->w * 9 / 16; /* layout unit */
	uint32_t white = rgb(0xf2, 0xf4, 0xf7);
	uint32_t accent = rgb(0x5a, 0xc8, 0xfa);
	uint32_t muted = rgb(0x8a, 0x96, 0xa8);

	fill_background(c);

	/* A monitor outline with a slashed "no input" mark. */
	int mw = u * 16 / 100, mh = u * 10 / 100, t = u / 200 + 1;
	int mx = (c->w - mw) / 2, my = c->h * 26 / 100;
	fill_rect(c, mx, my, mw, t, muted, 200);
	fill_rect(c, mx, my + mh - t, mw, t, muted, 200);
	fill_rect(c, mx, my, t, mh, muted, 200);
	fill_rect(c, mx + mw - t, my, t, mh, muted, 200);
	fill_rect(c, mx + mw / 2 - t * 3, my + mh, t * 6, mh / 5, muted, 200);
	fill_rect(c, mx + mw / 2 - mw / 6, my + mh + mh / 5, mw / 3, t, muted, 200);
	for (int i = 0; i < mh * 6 / 10; i++) {
		int cx = mx + mw / 2 - mh * 3 / 10 + i, cy = my + mh * 2 / 10 + i;
		fill_rect(c, cx - t / 2, cy - t / 2, t + 1, t + 1, accent, 230);
	}

	int title = u * 8 / 100, ipsz = u * 6 / 100, line = u * 22 / 1000;
	int y = my + mh + mh / 5 + title * 2;
	draw_centered(c, f->bold, title, y, white, "No signal");

	y += ipsz * 2;
	if (ip && *ip)
		draw_centered(c, f->light, ipsz, y, accent, ip);
	else
		draw_centered(c, f->light, ipsz, y, muted, "Waiting for network…");

	y += line * 4;
	if (ip && *ip) {
		const char *pre = "On your Linux computer, turn on ", *tile = "iMac Display",
			   *post = " in Quick Settings";
		int w1 = text_width(f->regular, line, pre);
		int w2 = text_width(f->bold, line, tile);
		int w3 = text_width(f->regular, line, post);
		int x = (c->w - w1 - w2 - w3) / 2;
		draw_text(c, f->regular, line, x, y, muted, pre);
		draw_text(c, f->bold, line, x + w1, y, white, tile);
		draw_text(c, f->regular, line, x + w1 + w2, y, muted, post);
		draw_centered(c, f->regular, line, y + line * 2, muted,
			      "or mirror an iPhone, iPad or Mac with AirPlay Screen Mirroring");
	} else {
		draw_centered(c, f->regular, line, y, muted,
			      "Connect an Ethernet cable to this iMac");
	}
}

/* A one-line message on the background, e.g. while powering off. */
static void render_message(struct canvas *c, struct fonts *f, const char *msg)
{
	int u = c->h < c->w * 9 / 16 ? c->h : c->w * 9 / 16;
	fill_background(c);
	draw_centered(c, f->bold, u * 6 / 100, c->h / 2, rgb(0xf2, 0xf4, 0xf7), msg);
}

static int write_ppm(const char *path, struct canvas *c)
{
	FILE *fp = fopen(path, "wb");
	if (!fp)
		return -1;
	fprintf(fp, "P6\n%d %d\n255\n", c->w, c->h);
	for (int y = 0; y < c->h; y++)
		for (int x = 0; x < c->w; x++) {
			uint32_t v = c->px[(size_t)y * c->stride + x];
			unsigned char rgbv[3] = { v >> 16 & 0xff, v >> 8 & 0xff, v & 0xff };
			fwrite(rgbv, 1, 3, fp);
		}
	return fclose(fp);
}

/* ------------------------------------------------------------------- net */

static void current_ip(char *out, size_t len)
{
	struct ifaddrs *ifa, *i;
	out[0] = '\0';
	if (getifaddrs(&ifa))
		return;
	for (int pass = 0; pass < 2 && !out[0]; pass++)
		for (i = ifa; i; i = i->ifa_next) {
			if (!i->ifa_addr || i->ifa_addr->sa_family != AF_INET)
				continue;
			if (i->ifa_flags & IFF_LOOPBACK)
				continue;
			/* Prefer eth0, then any other interface. */
			if (pass == 0 && strcmp(i->ifa_name, "eth0"))
				continue;
			inet_ntop(AF_INET, &((struct sockaddr_in *)i->ifa_addr)->sin_addr, out, len);
			break;
		}
	freeifaddrs(ifa);
}

static int heartbeat_socket(void)
{
	int fd = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
	struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(HEARTBEAT_PORT) };
	int on = 1;
	if (fd < 0 || bind(fd, (struct sockaddr *)&a, sizeof(a))) {
		perror("tdm: heartbeat socket");
		return -1;
	}
	setsockopt(fd, SOL_SOCKET, SO_BROADCAST, &on, sizeof(on));
	return fd;
}

static void send_beacon(int fd, const char *ip)
{
	char msg[64];
	int n = snprintf(msg, sizeof(msg), "TDM-HERE %s", ip);
	struct sockaddr_in to = { .sin_family = AF_INET, .sin_port = htons(BEACON_PORT),
				  .sin_addr.s_addr = htonl(INADDR_BROADCAST) };
	sendto(fd, msg, n, 0, (struct sockaddr *)&to, sizeof(to));
}

/* Stream settings announced by the last heartbeat: "TDM1 WxH@FPS CODEC TILES",
 * and its source address. */
static int hb_w, hb_h, hb_tiles, hb_bright = -1;
static char hb_codec[16];
static char hb_sender[INET_ADDRSTRLEN];

/* True when at least one valid heartbeat was read; *from gets its source. */
static int drain_heartbeats(int fd, char *from, size_t len)
{
	char buf[64];
	int seen = 0;
	ssize_t n;
	struct sockaddr_in src;
	socklen_t slen = sizeof(src);
	while ((n = recvfrom(fd, buf, sizeof(buf) - 1, 0, (struct sockaddr *)&src, &slen)) > 0) {
		if (n >= 4 && !memcmp(buf, "TDM1", 4)) {
			int w, h, fps, tiles = 4;
			char codec[16];
			buf[n] = '\0';
			seen = 1;
			inet_ntop(AF_INET, &src.sin_addr, from, len);
			inet_ntop(AF_INET, &src.sin_addr, hb_sender, sizeof(hb_sender));
			if (sscanf(buf, "TDM1 %dx%d@%d %15s %d", &w, &h, &fps, codec, &tiles) >= 4) {
				hb_w = w;
				hb_h = h;
				hb_tiles = tiles;
				strcpy(hb_codec, codec);
			}
			const char *b = strstr(buf, " b=");
			hb_bright = b ? atoi(b + 3) : -1;
		}
		slen = sizeof(src);
	}
	return seen;
}

/* Peripheral sharing with the sender (USB/IP, NBD, audio): tdm-share. */
static void share(const char *action, const char *ip)
{
	pid_t pid = fork();
	if (pid == 0) {
		execlp("tdm-share", "tdm-share", action, ip, (char *)NULL);
		_exit(127);
	}
	if (pid > 0)
		waitpid(pid, NULL, 0);
}

/* ------------------------------------------------------------- backlight */

static char bl_dir[300];
static int bl_max, bl_boot = -1, bl_now = -1;

static int read_int(const char *dir, const char *name)
{
	char path[340];
	int v = -1;
	snprintf(path, sizeof(path), "%s/%s", dir, name);
	FILE *f = fopen(path, "r");
	if (f) {
		if (fscanf(f, "%d", &v) != 1)
			v = -1;
		fclose(f);
	}
	return v;
}

/* The panel's backlight: of /sys/class/backlight, a "raw" (GPU) device
 * first, then "platform", then "firmware" (ACPI; the only one on the
 * iMac15,1). */
static void backlight_init(void)
{
	static const char *const order[] = { "raw", "platform", "firmware" };
	int best = 3;
	DIR *dir = opendir("/sys/class/backlight");
	struct dirent *e;
	while (dir && (e = readdir(dir))) {
		char d[300], path[340], type[16] = "";
		if (e->d_name[0] == '.')
			continue;
		snprintf(d, sizeof(d), "/sys/class/backlight/%s", e->d_name);
		snprintf(path, sizeof(path), "%s/type", d);
		FILE *f = fopen(path, "r");
		if (f) {
			if (!fgets(type, sizeof(type), f))
				type[0] = '\0';
			fclose(f);
		}
		type[strcspn(type, "\n")] = '\0';
		for (int i = 0; i < best; i++)
			if (!strcmp(type, order[i])) {
				best = i;
				strcpy(bl_dir, d);
			}
	}
	if (dir)
		closedir(dir);
	if (!bl_dir[0])
		return;
	bl_max = read_int(bl_dir, "max_brightness");
	bl_boot = read_int(bl_dir, "brightness");
	if (bl_max <= 0 || bl_boot < 0)
		bl_dir[0] = '\0';
	else
		fprintf(stderr, "tdm: backlight %s, %d of %d\n", bl_dir, bl_boot, bl_max);
}

static void backlight_write(int v)
{
	char path[340];
	if (!bl_dir[0] || v == bl_now)
		return;
	snprintf(path, sizeof(path), "%s/brightness", bl_dir);
	FILE *f = fopen(path, "w");
	if (f) {
		fprintf(f, "%d\n", v);
		if (fclose(f) == 0)
			bl_now = v;
	}
}

/* percent < 0: the level from boot. Never 0: the panel would go dark. */
static void backlight_set(int percent)
{
	if (!bl_dir[0])
		return;
	if (percent < 0) {
		if (bl_now >= 0)
			backlight_write(bl_boot);
		bl_now = -1;
		return;
	}
	if (percent > 100)
		percent = 100;
	int v = (percent * bl_max + 50) / 100;
	backlight_write(v < 1 ? 1 : v);
}

/* ------------------------------------------------------------------- kms */

struct output {
	uint32_t conn_id, crtc_id, fb_id, handle;
	drmModeModeInfo mode;
	uint32_t *map;
	size_t size;
	int pitch;
	int tiled, group, h_loc, v_loc, tile_w, tile_h;
	int canvas; /* index into canvases */
	int cx, cy; /* position on its canvas */
};

struct display {
	int fd;
	struct output out[MAX_OUTPUTS];
	int n;
	struct canvas canv[MAX_OUTPUTS];
	int ncanv;
};

static void read_tile(int fd, drmModeConnector *conn, struct output *o)
{
	drmModeObjectProperties *props =
		drmModeObjectGetProperties(fd, conn->connector_id, DRM_MODE_OBJECT_CONNECTOR);
	if (!props)
		return;
	for (uint32_t i = 0; i < props->count_props; i++) {
		drmModePropertyRes *p = drmModeGetProperty(fd, props->props[i]);
		if (!p)
			continue;
		if (!strcmp(p->name, "TILE") && props->prop_values[i]) {
			drmModePropertyBlobRes *b = drmModeGetPropertyBlob(fd, props->prop_values[i]);
			int g, fl, nh, nv;
			if (b && sscanf(b->data, "%d:%d:%d:%d:%d:%d:%d:%d", &g, &fl, &nh, &nv,
					&o->h_loc, &o->v_loc, &o->tile_w, &o->tile_h) == 8) {
				o->tiled = 1;
				o->group = g;
			}
			drmModeFreePropertyBlob(b);
		}
		drmModeFreeProperty(p);
	}
	drmModeFreeObjectProperties(props);
}

static int pick_crtc(int fd, drmModeRes *res, drmModeConnector *conn, uint32_t used)
{
	for (int e = 0; e < conn->count_encoders; e++) {
		drmModeEncoder *enc = drmModeGetEncoder(fd, conn->encoders[e]);
		if (!enc)
			continue;
		for (int c = 0; c < res->count_crtcs; c++)
			if (enc->possible_crtcs & (1u << c) && !(used & (1u << c))) {
				drmModeFreeEncoder(enc);
				return c;
			}
		drmModeFreeEncoder(enc);
	}
	return -1;
}

static int create_fb(int fd, struct output *o)
{
	struct drm_mode_create_dumb cr = {
		.width = o->mode.hdisplay, .height = o->mode.vdisplay, .bpp = 32,
	};
	if (drmIoctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &cr))
		return -1;
	o->handle = cr.handle;
	o->pitch = cr.pitch;
	o->size = cr.size;
	uint32_t handles[4] = { cr.handle }, pitches[4] = { cr.pitch }, offsets[4] = { 0 };
	if (drmModeAddFB2(fd, cr.width, cr.height, DRM_FORMAT_XRGB8888, handles, pitches,
			  offsets, &o->fb_id, 0))
		return -1;
	struct drm_mode_map_dumb mreq = { .handle = cr.handle };
	if (drmIoctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mreq))
		return -1;
	o->map = mmap(NULL, cr.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, mreq.offset);
	return o->map == MAP_FAILED ? -1 : 0;
}

static int open_card(void)
{
	char path[32];
	for (int i = 0; i < 4; i++) {
		snprintf(path, sizeof(path), "/dev/dri/card%d", i);
		int fd = open(path, O_RDWR | O_CLOEXEC);
		if (fd < 0)
			continue;
		drmModeRes *res = drmModeGetResources(fd);
		int ok = res && res->count_connectors > 0;
		drmModeFreeResources(res);
		if (ok)
			return fd;
		close(fd);
	}
	return -1;
}

/* Lay outputs on canvases: tiles of one group share a canvas sized to the
 * bounding box of the connected tiles; every other output has its own. */
static void layout(struct display *d)
{
	for (int i = 0; i < d->n; i++) {
		struct output *o = &d->out[i];
		o->canvas = -1;
		if (o->tiled)
			for (int j = 0; j < i; j++)
				if (d->out[j].tiled && d->out[j].group == o->group)
					o->canvas = d->out[j].canvas;
		if (o->canvas < 0)
			o->canvas = d->ncanv++;
	}
	for (int c = 0; c < d->ncanv; c++) {
		int x0 = 1 << 30, y0 = 1 << 30, x1 = 0, y1 = 0;
		for (int i = 0; i < d->n; i++) {
			struct output *o = &d->out[i];
			if (o->canvas != c)
				continue;
			int x = o->tiled ? o->h_loc * o->tile_w : 0;
			int y = o->tiled ? o->v_loc * o->tile_h : 0;
			o->cx = x;
			o->cy = y;
			if (x < x0) x0 = x;
			if (y < y0) y0 = y;
			if (x + o->mode.hdisplay > x1) x1 = x + o->mode.hdisplay;
			if (y + o->mode.vdisplay > y1) y1 = y + o->mode.vdisplay;
		}
		for (int i = 0; i < d->n; i++)
			if (d->out[i].canvas == c) {
				d->out[i].cx -= x0;
				d->out[i].cy -= y0;
			}
		d->canv[c].w = x1 - x0;
		d->canv[c].h = y1 - y0;
		d->canv[c].stride = d->canv[c].w;
		d->canv[c].px = calloc((size_t)d->canv[c].w * d->canv[c].h, 4);
	}
}

static int display_init(struct display *d)
{
	memset(d, 0, sizeof(*d));
	d->fd = open_card();
	if (d->fd < 0) {
		fprintf(stderr, "tdm: no DRM device with connectors\n");
		return -1;
	}
	drmModeRes *res = drmModeGetResources(d->fd);
	uint32_t used = 0;
	for (int i = 0; i < res->count_connectors && d->n < MAX_OUTPUTS; i++) {
		drmModeConnector *conn = drmModeGetConnector(d->fd, res->connectors[i]);
		if (!conn)
			continue;
		if (conn->connection != DRM_MODE_CONNECTED || conn->count_modes == 0) {
			drmModeFreeConnector(conn);
			continue;
		}
		struct output *o = &d->out[d->n];
		o->mode = conn->modes[0];
		for (int m = 0; m < conn->count_modes; m++)
			if (conn->modes[m].type & DRM_MODE_TYPE_PREFERRED) {
				o->mode = conn->modes[m];
				break;
			}
		int c = pick_crtc(d->fd, res, conn, used);
		if (c < 0) {
			drmModeFreeConnector(conn);
			continue;
		}
		used |= 1u << c;
		o->crtc_id = res->crtcs[c];
		o->conn_id = conn->connector_id;
		read_tile(d->fd, conn, o);
		drmModeFreeConnector(conn);
		if (create_fb(d->fd, o)) {
			fprintf(stderr, "tdm: framebuffer for connector %u failed\n", o->conn_id);
			continue;
		}
		fprintf(stderr, "tdm: connector %u %ux%u crtc %u%s\n", o->conn_id,
			o->mode.hdisplay, o->mode.vdisplay, o->crtc_id,
			o->tiled ? " (tiled)" : "");
		d->n++;
	}
	drmModeFreeResources(res);
	if (!d->n)
		return -1;
	layout(d);
	return 0;
}

/* The slate for ip, or msg instead when msg is set. */
static void display_show(struct display *d, struct fonts *f, const char *ip, const char *msg)
{
	for (int c = 0; c < d->ncanv; c++) {
		if (msg)
			render_message(&d->canv[c], f, msg);
		else
			render_slate(&d->canv[c], f, ip);
	}
	for (int i = 0; i < d->n; i++) {
		struct output *o = &d->out[i];
		struct canvas *cv = &d->canv[o->canvas];
		for (int y = 0; y < o->mode.vdisplay; y++)
			memcpy((uint8_t *)o->map + (size_t)y * o->pitch,
			       cv->px + (size_t)(o->cy + y) * cv->stride + o->cx,
			       (size_t)o->mode.hdisplay * 4);
		if (drmModeSetCrtc(d->fd, o->crtc_id, o->fb_id, 0, 0, &o->conn_id, 1, &o->mode))
			fprintf(stderr, "tdm: SetCrtc %u: %s\n", o->crtc_id, strerror(errno));
	}
}

/* ------------------------------------------------------------- receiver */

static pid_t rx_pid, air_pid;

/* Receiver command for a sender: $TDM_RX, else the first line of
 * /etc/tdm-rx, else tdm-rx. With video_fd >= 0, tdm-rx for AirPlay, reading
 * H.264 RTP from that socket. */
static pid_t rx_start(int video_fd)
{
	static char line[512];
	const char *cmd = getenv("TDM_RX");
	if (video_fd >= 0) {
		cmd = "exec tdm-rx";
	} else if (!cmd || !*cmd) {
		FILE *fp = fopen("/etc/tdm-rx", "r");
		cmd = "exec tdm-rx";
		if (fp) {
			if (fgets(line, sizeof(line), fp) && line[0] != '\n') {
				line[strcspn(line, "\n")] = '\0';
				cmd = line;
			}
			fclose(fp);
		}
	}
	pid_t pid = fork();
	if (pid == 0) {
		char num[16];
		setsid();
		if (video_fd >= 0) {
			if (video_fd == 3)
				fcntl(3, F_SETFD, 0);
			else
				dup2(video_fd, 3);
			setenv("VIDEO_FD", "3", 1);
			setenv("CODEC", "h264", 1);
			execl("/bin/sh", "sh", "-c", cmd, (char *)NULL);
			_exit(127);
		}
		/* The sender's settings; /etc/tdm-rx may still override them. */
		if (hb_w > 0 && hb_h > 0) {
			snprintf(num, sizeof(num), "%d", hb_w);
			setenv("W", num, 1);
			snprintf(num, sizeof(num), "%d", hb_h);
			setenv("H", num, 1);
		}
		if (hb_codec[0])
			setenv("CODEC", hb_codec, 1);
		if (hb_tiles > 0) {
			snprintf(num, sizeof(num), "%d", hb_tiles);
			setenv("TILES", num, 1);
		}
		if (hb_sender[0])
			setenv("SENDER", hb_sender, 1);
		execl("/bin/sh", "sh", "-c", cmd, (char *)NULL);
		_exit(127);
	}
	return pid;
}

static void rx_stop(pid_t pid)
{
	if (pid <= 0)
		return;
	kill(-pid, SIGTERM);
	for (int i = 0; i < 20; i++) {
		if (waitpid(pid, NULL, WNOHANG) == pid)
			return;
		usleep(100000);
	}
	kill(-pid, SIGKILL);
	waitpid(pid, NULL, 0);
}

/* --------------------------------------------------------------- airplay */

static int airplay_socket(void)
{
	int fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
	struct sockaddr_in a = { .sin_family = AF_INET, .sin_port = htons(AIRPLAY_PORT),
				 .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	int size = 16 << 20;
	if (fd < 0)
		return -1;
	setsockopt(fd, SOL_SOCKET, SO_RCVBUFFORCE, &size, sizeof(size));
	if (bind(fd, (struct sockaddr *)&a, sizeof(a))) {
		close(fd);
		return -1;
	}
	return fd;
}

/* Discards what reached the AirPlay socket outside a mirroring session. */
static void drain(int fd)
{
	char buf[2048];
	while (fd >= 0 && recv(fd, buf, sizeof(buf), MSG_DONTWAIT) >= 0)
		;
}

static pid_t airplay_start(void)
{
	pid_t pid = fork();
	if (pid == 0) {
		char port[8];
		setsid();
		snprintf(port, sizeof(port), "%d", AIRPLAY_PORT);
		setenv("TDM_AIRPLAY_PORT", port, 1);
		setenv("UXPLAY_MIRROR_STATE", AIRPLAY_STATE, 1);
		execlp("tdm-airplay", "tdm-airplay", (char *)NULL);
		_exit(127);
	}
	return pid;
}

static void airplay_stop(void)
{
	rx_stop(air_pid);
	air_pid = 0;
	unlink(AIRPLAY_STATE);
}

static void on_exit_signal(int sig)
{
	(void)sig;
	rx_stop(rx_pid);
	airplay_stop();
	_exit(0);
}

static long long now_ms(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return ts.tv_sec * 1000LL + ts.tv_nsec / 1000000;
}

/* ---------------------------------------------------------- power button */

/* The ACPI power buttons' input devices (the iMac has two: PNP0C0C and
 * LNXPWRBN; either may report the press). */
static int power_buttons(int *fds)
{
	int n = 0;
	for (int i = 0; i < 32 && n < MAX_BUTTONS; i++) {
		char path[32], name[64] = "";
		snprintf(path, sizeof(path), "/dev/input/event%d", i);
		int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
		if (fd < 0)
			continue;
		if (ioctl(fd, EVIOCGNAME(sizeof(name) - 1), name) >= 0 && strstr(name, "Power Button")) {
			fds[n++] = fd;
			fprintf(stderr, "tdm: power button %s\n", path);
		} else {
			close(fd);
		}
	}
	return n;
}

static int power_pressed(int fd)
{
	struct input_event ev;
	int pressed = 0;
	while (read(fd, &ev, sizeof(ev)) == (ssize_t)sizeof(ev))
		if (ev.type == EV_KEY && ev.code == KEY_POWER && ev.value == 1)
			pressed = 1;
	return pressed;
}

/* ------------------------------------------------------------------ main */

int main(int argc, char **argv)
{
	struct fonts f;
	if (fonts_init(&f)) {
		fprintf(stderr, "tdm: fonts missing\n");
		return 1;
	}

	if (argc == 4 && !strcmp(argv[1], "--render")) {
		struct canvas c;
		if (sscanf(argv[3], "%dx%d", &c.w, &c.h) != 2)
			return 2;
		c.stride = c.w;
		c.px = calloc((size_t)c.w * c.h, 4);
		const char *ip = getenv("TDM_IP");
		render_slate(&c, &f, ip ? ip : "10.42.0.1");
		return write_ppm(argv[2], &c) ? 1 : 0;
	}

	/* tdm-off creates this file to free the display for manual tests. */
	while (access("/run/tdm.off", F_OK) == 0)
		sleep(1);

	struct display d;
	if (display_init(&d)) {
		sleep(2); /* init respawns tdm; avoid a busy loop */
		return 1;
	}
	int hb = heartbeat_socket();
	if (hb < 0)
		return 1;

	signal(SIGTERM, on_exit_signal);
	signal(SIGINT, on_exit_signal);

	char ip[INET_ADDRSTRLEN] = "", shown[INET_ADDRSTRLEN] = "-";
	char sender[INET_ADDRSTRLEN] = "", shared_with[INET_ADDRSTRLEN] = "";
	long long last_hb = 0, rx_stopped_at = -RX_RESTART_BACKOFF_MS, last_beacon = 0;
	long long air_stopped_at = -AIRPLAY_RESTART_MS;
	enum { IDLE, SENDER, AIRPLAY } live = IDLE;

	backlight_init();
	int buttons[MAX_BUTTONS];
	int nbuttons = power_buttons(buttons);
	int air = airplay_socket();
	int air_off = air < 0; /* AirPlay disabled, not installed or no socket */
	if (air < 0)
		perror("tdm: AirPlay socket");
	unlink(AIRPLAY_STATE);

	share("stop", NULL);

	for (;;) {
		struct pollfd pfd[1 + MAX_BUTTONS] = { { .fd = hb, .events = POLLIN } };
		for (int i = 0; i < nbuttons; i++)
			pfd[1 + i] = (struct pollfd){ .fd = buttons[i], .events = POLLIN };
		poll(pfd, 1 + nbuttons, live || air_pid ? 250 : 1000);
		struct pollfd p = pfd[0];
		int power = 0;
		for (int i = 0; i < nbuttons; i++)
			if (pfd[1 + i].revents & POLLIN && power_pressed(buttons[i]))
				power = 1;
		if (power) {
			fprintf(stderr, "tdm: power button, powering off\n");
			rx_stop(rx_pid);
			airplay_stop();
			drmSetMaster(d.fd);
			display_show(&d, &f, NULL, "Shutting down…");
			backlight_set(-1);
			share("stop", NULL);
			if (system("poweroff") != 0)
				fprintf(stderr, "tdm: poweroff failed\n");
			for (;;)
				pause(); /* init stops everything */
		}
		long long t = now_ms();
		if (p.revents & POLLIN && drain_heartbeats(hb, sender, sizeof(sender)))
			last_hb = t;
		int signal_present = last_hb && t - last_hb < SIGNAL_LOST_MS;

		if (t - last_beacon >= BEACON_MS) {
			current_ip(ip, sizeof(ip));
			if (ip[0])
				send_beacon(hb, ip);
			last_beacon = t;
		}

		backlight_set(signal_present ? hb_bright : -1);

		if (signal_present && strcmp(shared_with, sender)) {
			share("start", sender);
			strcpy(shared_with, sender);
		} else if (!signal_present && shared_with[0]) {
			share("stop", NULL);
			shared_with[0] = '\0';
		}

		/* A sender takes the display from AirPlay. */
		if (signal_present && air_pid) {
			fprintf(stderr, "tdm: sender present, stopping AirPlay\n");
			if (live == AIRPLAY) {
				rx_stop(rx_pid);
				rx_pid = 0;
				live = IDLE;
				drmSetMaster(d.fd);
			}
			airplay_stop();
			air_stopped_at = t;
		}
		int status;
		if (air_pid && waitpid(air_pid, &status, WNOHANG) == air_pid) {
			air_pid = 0;
			air_stopped_at = t;
			unlink(AIRPLAY_STATE);
			/* 0: AIRPLAY=no; 127: not installed. */
			if (WIFEXITED(status) && (WEXITSTATUS(status) == 0 || WEXITSTATUS(status) == 127))
				air_off = 1;
			fprintf(stderr, "tdm: tdm-airplay exited (%d)%s\n",
				WIFEXITED(status) ? WEXITSTATUS(status) : -1,
				air_off ? ", AirPlay off" : "");
		}
		int mirroring = air_pid && access(AIRPLAY_STATE, F_OK) == 0;

		if (live) {
			int exited = waitpid(rx_pid, NULL, WNOHANG) == rx_pid;
			int over = live == SENDER ? !signal_present : !mirroring;
			if (over || exited) {
				const char *why = "AirPlay mirroring ended";
				if (exited)
					why = "receiver exited";
				else if (live == SENDER)
					why = "signal lost";
				fprintf(stderr, "tdm: %s, back to the slate\n", why);
				if (!exited)
					rx_stop(rx_pid);
				rx_pid = 0;
				live = IDLE;
				rx_stopped_at = t;
				drmSetMaster(d.fd);
				shown[0] = '-';
				shown[1] = '\0';
			}
		} else if (signal_present && t - rx_stopped_at >= RX_RESTART_BACKOFF_MS) {
			fprintf(stderr, "tdm: signal, starting receiver\n");
			drmDropMaster(d.fd);
			rx_pid = rx_start(-1);
			live = SENDER;
			continue;
		} else if (mirroring && t - rx_stopped_at >= RX_RESTART_BACKOFF_MS) {
			fprintf(stderr, "tdm: AirPlay mirroring, starting receiver\n");
			drmDropMaster(d.fd);
			rx_pid = rx_start(air);
			live = AIRPLAY;
			continue;
		}

		if (!live && !mirroring)
			drain(air);
		if (!live && !signal_present && !air_pid && !air_off &&
		    t - air_stopped_at >= AIRPLAY_RESTART_MS)
			air_pid = airplay_start();

		if (!live && access("/run/tdm.off", F_OK) == 0) {
			fprintf(stderr, "tdm: disabled by /run/tdm.off\n");
			airplay_stop();
			share("stop", NULL);
			return 0;
		}

		if (!live) {
			current_ip(ip, sizeof(ip));
			if (strcmp(ip, shown)) {
				display_show(&d, &f, ip, NULL);
				strcpy(shown, ip);
			}
		}
	}
}
