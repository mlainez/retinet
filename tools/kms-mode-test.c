// SPDX-License-Identifier: MIT
/*
 * kms-mode-test: try a custom display mode on the first connected connector
 * with an atomic commit, optionally limiting the link colour depth ("max bpc").
 *
 *   kms-mode-test [--test-only] [--bpc N] [--hold S] CLOCK_KHZ \
 *                 HDISP HSS HSE HTOT VDISP VSS VSE VTOT [+|-hsync] [+|-vsync]
 *
 * --test-only asks the driver to validate the mode without touching the
 * screen. Otherwise a pattern is shown for --hold seconds (default 20):
 * an 8 px red border on all four edges, coloured corner blocks (top-left red,
 * top-right green, bottom-left blue, bottom-right yellow) and, in the
 * centre, 1 px black/white stripes that look grey unless the panel shows
 * every pixel.
 * Needs DRM master: stop tdm first (tdm-off).
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#include <drm_fourcc.h>
#include <xf86drm.h>
#include <xf86drmMode.h>

static uint32_t prop_id(int fd, uint32_t obj, uint32_t type, const char *name)
{
	drmModeObjectProperties *props = drmModeObjectGetProperties(fd, obj, type);
	uint32_t id = 0;
	for (uint32_t i = 0; props && i < props->count_props && !id; i++) {
		drmModePropertyRes *p = drmModeGetProperty(fd, props->props[i]);
		if (p && !strcmp(p->name, name))
			id = p->prop_id;
		drmModeFreeProperty(p);
	}
	drmModeFreeObjectProperties(props);
	return id;
}

static void fill(uint32_t *px, int pitch, int x0, int y0, int w, int h, uint32_t c)
{
	for (int y = y0; y < y0 + h; y++)
		for (int x = x0; x < x0 + w; x++)
			px[(size_t)y * pitch + x] = c;
}

static void pattern(uint32_t *px, int pitch, int w, int h)
{
	fill(px, pitch, 0, 0, w, h, 0x303030);
	int b = 8, cb = h / 8;
	fill(px, pitch, 0, 0, w, b, 0xff0000);
	fill(px, pitch, 0, h - b, w, b, 0xff0000);
	fill(px, pitch, 0, 0, b, h, 0xff0000);
	fill(px, pitch, w - b, 0, b, h, 0xff0000);
	fill(px, pitch, b, b, cb, cb, 0xff4040);
	fill(px, pitch, w - b - cb, b, cb, cb, 0x40ff40);
	fill(px, pitch, b, h - b - cb, cb, cb, 0x4040ff);
	fill(px, pitch, w - b - cb, h - b - cb, cb, cb, 0xffff40);
	int s = h / 4;
	for (int y = (h - s) / 2; y < (h + s) / 2; y++)
		for (int x = (w - s) / 2; x < (w + s) / 2; x++)
			px[(size_t)y * pitch + x] = (x & 1) ? 0xffffff : 0x000000;
}

int main(int argc, char **argv)
{
	int test_only = 0, bpc = 0, hold = 20, a = 1;
	for (; a < argc && argv[a][0] == '-' && argv[a][1] == '-'; a++) {
		if (!strcmp(argv[a], "--test-only"))
			test_only = 1;
		else if (!strcmp(argv[a], "--bpc") && a + 1 < argc)
			bpc = atoi(argv[++a]);
		else if (!strcmp(argv[a], "--hold") && a + 1 < argc)
			hold = atoi(argv[++a]);
	}
	if (argc - a < 9) {
		fprintf(stderr, "usage: see the comment at the top of kms-mode-test.c\n");
		return 2;
	}
	drmModeModeInfo m = { 0 };
	m.clock = atoi(argv[a]);
	m.hdisplay = atoi(argv[a + 1]);
	m.hsync_start = atoi(argv[a + 2]);
	m.hsync_end = atoi(argv[a + 3]);
	m.htotal = atoi(argv[a + 4]);
	m.vdisplay = atoi(argv[a + 5]);
	m.vsync_start = atoi(argv[a + 6]);
	m.vsync_end = atoi(argv[a + 7]);
	m.vtotal = atoi(argv[a + 8]);
	m.flags |= (argc > a + 9 && argv[a + 9][0] == '-') ? DRM_MODE_FLAG_NHSYNC : DRM_MODE_FLAG_PHSYNC;
	m.flags |= (argc > a + 10 && argv[a + 10][0] == '-') ? DRM_MODE_FLAG_NVSYNC : DRM_MODE_FLAG_PVSYNC;
	m.vrefresh = (int)((double)m.clock * 1000 / ((double)m.htotal * m.vtotal) + 0.5);
	m.type = DRM_MODE_TYPE_USERDEF;
	snprintf(m.name, sizeof(m.name), "%dx%d", m.hdisplay, m.vdisplay);

	int fd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
	if (fd < 0 || drmSetClientCap(fd, DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1) ||
	    drmSetClientCap(fd, DRM_CLIENT_CAP_ATOMIC, 1)) {
		perror("kms-mode-test: open/atomic");
		return 1;
	}
	drmModeRes *res = drmModeGetResources(fd);
	drmModeConnector *conn = NULL;
	for (int i = 0; i < res->count_connectors && !conn; i++) {
		drmModeConnector *c = drmModeGetConnector(fd, res->connectors[i]);
		if (c && c->connection == DRM_MODE_CONNECTED)
			conn = c;
		else
			drmModeFreeConnector(c);
	}
	if (!conn) {
		fprintf(stderr, "kms-mode-test: no connected connector\n");
		return 1;
	}
	drmModeEncoder *enc = drmModeGetEncoder(fd, conn->encoders[0]);
	int ci = 0;
	while (ci < res->count_crtcs && !(enc->possible_crtcs & (1u << ci)))
		ci++;
	uint32_t crtc = res->crtcs[ci];

	drmModePlaneRes *pres = drmModeGetPlaneResources(fd);
	uint32_t plane = 0;
	for (uint32_t i = 0; i < pres->count_planes && !plane; i++) {
		drmModePlane *p = drmModeGetPlane(fd, pres->planes[i]);
		uint32_t type_id = prop_id(fd, p->plane_id, DRM_MODE_OBJECT_PLANE, "type");
		drmModeObjectProperties *pp =
			drmModeObjectGetProperties(fd, p->plane_id, DRM_MODE_OBJECT_PLANE);
		for (uint32_t k = 0; k < pp->count_props; k++)
			if (pp->props[k] == type_id && pp->prop_values[k] == DRM_PLANE_TYPE_PRIMARY &&
			    (p->possible_crtcs & (1u << ci)))
				plane = p->plane_id;
		drmModeFreeObjectProperties(pp);
		drmModeFreePlane(p);
	}

	struct drm_mode_create_dumb cr = { .width = m.hdisplay, .height = m.vdisplay, .bpp = 32 };
	uint32_t fb = 0;
	if (drmIoctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &cr)) {
		perror("kms-mode-test: create dumb");
		return 1;
	}
	uint32_t handles[4] = { cr.handle }, pitches[4] = { cr.pitch }, offsets[4] = { 0 };
	if (drmModeAddFB2(fd, m.hdisplay, m.vdisplay, DRM_FORMAT_XRGB8888, handles, pitches,
			  offsets, &fb, 0)) {
		perror("kms-mode-test: addfb");
		return 1;
	}
	if (!test_only) {
		struct drm_mode_map_dumb mq = { .handle = cr.handle };
		drmIoctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mq);
		uint32_t *px = mmap(NULL, cr.size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, mq.offset);
		pattern(px, cr.pitch / 4, m.hdisplay, m.vdisplay);
	}

	uint32_t blob;
	drmModeCreatePropertyBlob(fd, &m, sizeof(m), &blob);
	drmModeAtomicReq *req = drmModeAtomicAlloc();
	drmModeAtomicAddProperty(req, conn->connector_id,
				 prop_id(fd, conn->connector_id, DRM_MODE_OBJECT_CONNECTOR, "CRTC_ID"), crtc);
	if (bpc) {
		uint32_t id = prop_id(fd, conn->connector_id, DRM_MODE_OBJECT_CONNECTOR, "max bpc");
		if (!id)
			fprintf(stderr, "kms-mode-test: connector has no 'max bpc'\n");
		else
			drmModeAtomicAddProperty(req, conn->connector_id, id, bpc);
	}
	drmModeAtomicAddProperty(req, crtc, prop_id(fd, crtc, DRM_MODE_OBJECT_CRTC, "MODE_ID"), blob);
	drmModeAtomicAddProperty(req, crtc, prop_id(fd, crtc, DRM_MODE_OBJECT_CRTC, "ACTIVE"), 1);
#define PP(n, v) drmModeAtomicAddProperty(req, plane, prop_id(fd, plane, DRM_MODE_OBJECT_PLANE, n), v)
	PP("FB_ID", fb);
	PP("CRTC_ID", crtc);
	PP("SRC_X", 0);
	PP("SRC_Y", 0);
	PP("SRC_W", (uint64_t)m.hdisplay << 16);
	PP("SRC_H", (uint64_t)m.vdisplay << 16);
	PP("CRTC_X", 0);
	PP("CRTC_Y", 0);
	PP("CRTC_W", m.hdisplay);
	PP("CRTC_H", m.vdisplay);

	uint32_t flags = DRM_MODE_ATOMIC_ALLOW_MODESET | (test_only ? DRM_MODE_ATOMIC_TEST_ONLY : 0);
	int r = drmModeAtomicCommit(fd, req, flags, NULL);
	printf("%s %dx%d@%d clock %d kHz max-bpc %d: %s\n", test_only ? "test" : "set",
	       m.hdisplay, m.vdisplay, m.vrefresh, m.clock, bpc, r ? strerror(-r) : "OK");
	if (!r && !test_only)
		sleep(hold);
	return r ? 1 : 0;
}
