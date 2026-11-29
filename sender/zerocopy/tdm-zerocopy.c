// SPDX-License-Identifier: MIT
/*
 * tdm-zerocopy: zero-copy screen encoder for tdm-send --encoder vaapi.
 *
 * GNOME's virtual monitor (PipeWire node from Mutter's RecordVirtual) is
 * received as DMA-BUFs in GPU memory; only modifiers the GPU's EGL driver can
 * import are offered. Each buffer is mapped into VA-API (FFmpeg DRM PRIME ->
 * VAAPI), converted to NV12 by the GPU (scale_vaapi) and encoded as low-delay
 * H.264 or HEVC (no B-frames, one reference, async depth 1). The bitstream is
 * packetized as RTP (RFC 6184 / 7798, payload type 96) and sent over UDP. No
 * frame is ever copied by the CPU.
 *
 * Encoding runs on its own thread, so the PipeWire thread is never blocked by
 * it. The last converted frame is re-encoded when the screen is idle for
 * 100 ms and when the receiver asks for a keyframe ("TDM-KEY" on UDP
 * --key-port).
 *
 * The pointer is not part of the picture: GNOME delivers it as cursor
 * metadata, often in buffers without a new picture, and it is forwarded at
 * once to the receiver's hardware cursor (UDP --cursor-port, see
 * send_cursor()).
 *
 * tdm-zerocopy --node N --to IP [--port 5000] [--key-port 4998]
 *              [--cursor-port 4997] [--fps 60] [--qp 20] [--codec h264|hevc]
 *              [--size 3840x2160] [--device auto|/dev/dri/renderDN] [--stats]
 * tdm-zerocopy --probe [--codec h264|hevc] [--device ...]
 * tdm-zerocopy --list
 *
 * --device auto (the default) picks a GPU whose VA-API driver encodes the
 * codec, preferring one with connected screens (where GNOME composes the
 * desktop, so its buffers need not cross GPUs), then the boot GPU. --probe
 * prints the chosen render node and exits with 0, or with 4 when no GPU can
 * encode (NVIDIA's proprietary driver has no VA-API encoder, for example).
 * --list prints one tab-separated line per render node: path, H.264 and
 * HEVC encode (0/1), connected screens, boot GPU (0/1), VA driver
 * description (empty when no VA driver loads).
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <getopt.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <drm_fourcc.h>
#include <gbm.h>

#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>
#include <spa/buffer/meta.h>
#include <spa/param/buffers.h>
#include <spa/pod/builder.h>

#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/opt.h>
#include <dirent.h>
#include <va/va.h>
#include <va/va_drm.h>

#define MAX_MODS 64
#define RTP_MTU 1400
#define IDLE_REPEAT_US 100000
#define CURSOR_MAX 64 /* the receiver's GPU (DCE 6) has 64x64 hardware cursors */
#define CURSOR_RESEND_US 500000
#define CURSOR_META_SIZE(w, h) \
	(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + (w) * (h) * 4)

/* Cursor packet, little-endian, followed by w*h ARGB8888 (premultiplied)
 * pixels when has_bitmap is set. x, y is the pointer's hotspot position in
 * stream pixels. */
struct cursor_pkt {
	char magic[4]; /* "TDMC" */
	uint8_t visible, has_bitmap;
	uint16_t w, h;
	int16_t hot_x, hot_y;
	int32_t x, y;
} __attribute__((packed));

struct options {
	uint32_t node;
	const char *to, *device, *codec;
	int port, key_port, cursor_port, fps, qp, width, height, stats;
};

struct cursor {
	int sock;
	struct sockaddr_in dst;
	int x, y, visible, w, h, hot_x, hot_y;
	int sent; /* a packet has been sent */
	unsigned st_meta, st_valid, st_bitmaps, st_pkts, st_format;
	int64_t bitmap_sent_us;
	uint8_t pixels[CURSOR_MAX * CURSOR_MAX * 4];
};

struct app {
	struct options opt;
	struct pw_thread_loop *loop;
	struct pw_stream *stream;
	struct spa_hook stream_listener;
	struct spa_video_info_raw format;
	uint64_t mods[MAX_MODS];
	int n_mods;

	AVBufferRef *drm_dev, *va_dev, *drm_frames, *va_frames;
	AVFilterGraph *graph;
	AVFilterContext *src, *sink;
	AVCodecContext *enc;
	int ready;

	/* Hand-over from the PipeWire thread to the encoder thread. */
	pthread_t enc_thread;
	pthread_mutex_t lock;
	pthread_cond_t cond;
	AVFrame *pending;
	int64_t pending_t;

	/* Encoder thread only. */
	AVFrame *last; /* last converted NV12 frame, re-encoded when idle */
	int64_t last_send_us;
	int force_key;

	struct cursor cur; /* PipeWire thread only */

	int sock, key_sock;
	struct sockaddr_in dst;
	uint16_t seq;
	uint32_t ssrc;

	unsigned st_in, st_out, st_empty;
	double st_lat_ms, st_map_ms, st_vpp_ms, st_enc_ms, st_send_ms, st_recv_ms, st_rtp_ms;
	uint64_t st_bytes;
	int64_t st_t0;
};

static volatile sig_atomic_t quit;
static void on_signal(int s) { (void)s; quit = 1; }

static int64_t now_us(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return ts.tv_sec * 1000000LL + ts.tv_nsec / 1000;
}

/* --------------------------------------------------------- GPU choice */

#define EXIT_NO_ENCODER 4

static int va_has_encoder(VADisplay dpy, VAProfile profile)
{
	int n = vaMaxNumEntrypoints(dpy), ok = 0;
	VAEntrypoint *eps = calloc(n > 0 ? n : 1, sizeof(*eps));
	if (vaQueryConfigEntrypoints(dpy, profile, eps, &n) == VA_STATUS_SUCCESS)
		for (int i = 0; i < n; i++)
			ok |= eps[i] == VAEntrypointEncSlice || eps[i] == VAEntrypointEncSliceLP;
	free(eps);
	return ok;
}

/* Encoders of a render node's VA-API driver (bit 0 H.264, bit 1 HEVC), and
 * its description in vendor (may be NULL). -1 if no VA driver loads. */
static int va_encoders(const char *path, char *vendor, size_t len)
{
	if (vendor && len)
		vendor[0] = '\0';
	int fd = open(path, O_RDWR | O_CLOEXEC);
	if (fd < 0)
		return -1;
	int caps = -1, major, minor;
	VADisplay dpy = vaGetDisplayDRM(fd);
	if (dpy) {
		vaSetErrorCallback(dpy, NULL, NULL);
		vaSetInfoCallback(dpy, NULL, NULL);
	}
	if (dpy && vaInitialize(dpy, &major, &minor) == VA_STATUS_SUCCESS) {
		caps = va_has_encoder(dpy, VAProfileH264High) |
		       va_has_encoder(dpy, VAProfileHEVCMain) << 1;
		const char *v = vaQueryVendorString(dpy);
		if (vendor && v)
			snprintf(vendor, len, "%s", v);
		vaTerminate(dpy);
	}
	close(fd);
	return caps;
}

/* True if the render node's VA-API driver has an encoder for the codec. */
static int va_can_encode(const char *path, int hevc)
{
	int caps = va_encoders(path, NULL, 0);
	return caps > 0 && caps & (hevc ? 2 : 1);
}

/* Connected outputs and boot_vga of the GPU behind a render node. */
static void gpu_info(const char *node, int *connected, int *boot_vga)
{
	char path[PATH_MAX];
	*connected = *boot_vga = 0;
	snprintf(path, sizeof(path), "/sys/class/drm/%s/device/boot_vga", node);
	FILE *f = fopen(path, "r");
	if (f) {
		*boot_vga = fgetc(f) == '1';
		fclose(f);
	}
	snprintf(path, sizeof(path), "/sys/class/drm/%s/device/drm", node);
	DIR *d = opendir(path), *c;
	struct dirent *e, *o;
	while (d && (e = readdir(d))) {
		if (strncmp(e->d_name, "card", 4))
			continue;
		char cp[PATH_MAX + 300];
		snprintf(cp, sizeof(cp), "%s/%s", path, e->d_name);
		if (!(c = opendir(cp)))
			continue;
		while ((o = readdir(c))) {
			char sp[PATH_MAX + 600], st[16] = "";
			if (strncmp(o->d_name, e->d_name, strlen(e->d_name)) || o->d_name[strlen(e->d_name)] != '-')
				continue;
			snprintf(sp, sizeof(sp), "%s/%s/status", cp, o->d_name);
			FILE *s = fopen(sp, "r");
			if (s) {
				if (fgets(st, sizeof(st), s) && !strncmp(st, "connected", 9))
					(*connected)++;
				fclose(s);
			}
		}
		closedir(c);
	}
	if (d)
		closedir(d);
}

static void list_devices(void)
{
	for (int n = 128; n < 192; n++) {
		char node[16], path[32], vendor[256];
		snprintf(node, sizeof(node), "renderD%d", n);
		snprintf(path, sizeof(path), "/dev/dri/%s", node);
		if (access(path, F_OK))
			continue;
		int caps = va_encoders(path, vendor, sizeof(vendor)), connected, boot_vga;
		gpu_info(node, &connected, &boot_vga);
		for (char *c = vendor; *c; c++)
			if (*c == '\t' || *c == '\n')
				*c = ' ';
		printf("%s\t%d\t%d\t%d\t%d\t%s\n", path, caps > 0 && caps & 1, caps > 0 && caps & 2,
		       connected, boot_vga, vendor);
	}
}

/* Best encoding render node into out, or 0 if none can encode the codec. */
static int pick_device(int hevc, char *out, size_t len)
{
	int best = -1;
	for (int n = 128; n < 192; n++) {
		char node[16], path[32];
		snprintf(node, sizeof(node), "renderD%d", n);
		snprintf(path, sizeof(path), "/dev/dri/%s", node);
		if (access(path, R_OK | W_OK) || !va_can_encode(path, hevc))
			continue;
		int connected, boot_vga;
		gpu_info(node, &connected, &boot_vga);
		int score = (connected > 0) * 2 + boot_vga;
		fprintf(stderr, "tdm-zerocopy: %s can encode (%d screens%s)\n", path, connected,
			boot_vga ? ", boot GPU" : "");
		if (score > best) {
			best = score;
			snprintf(out, len, "%s", path);
		}
	}
	return best >= 0;
}

/* ------------------------------------------------------------ modifiers */

/* Modifiers the GPU can import for XRGB8888, as its EGL driver reports them;
 * Mutter allocates its buffers with one of these. */
static int query_modifiers(const char *device, uint64_t *mods, int max)
{
	int fd = open(device, O_RDWR | O_CLOEXEC);
	if (fd < 0)
		return 0;
	struct gbm_device *gbm = gbm_create_device(fd);
	PFNEGLGETPLATFORMDISPLAYEXTPROC get_display =
		(PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
	PFNEGLQUERYDMABUFMODIFIERSEXTPROC query =
		(PFNEGLQUERYDMABUFMODIFIERSEXTPROC)eglGetProcAddress("eglQueryDmaBufModifiersEXT");
	EGLDisplay dpy = get_display ? get_display(EGL_PLATFORM_GBM_KHR, gbm, NULL) : EGL_NO_DISPLAY;
	int n = 0;
	if (dpy != EGL_NO_DISPLAY && eglInitialize(dpy, NULL, NULL) && query) {
		EGLuint64KHR all[MAX_MODS];
		EGLBoolean external[MAX_MODS];
		EGLint count = 0;
		query(dpy, DRM_FORMAT_XRGB8888, MAX_MODS, all, external, &count);
		/* Tiled layouts first: with LINEAR offered first, Mutter picks it,
		 * and a linear 4K buffer is much slower for the GPU to read. */
		for (int pass = 0; pass < 2; pass++)
			for (int i = 0; i < count && n < max; i++)
				if (!external[i] && (all[i] == DRM_FORMAT_MOD_LINEAR) == pass)
					mods[n++] = all[i];
		eglTerminate(dpy);
	}
	gbm_device_destroy(gbm);
	close(fd);
	return n;
}

/* ------------------------------------------------------------------ RTP */

static void rtp_send(struct app *a, const uint8_t *payload, size_t len, const uint8_t *hdr,
		     size_t hlen, uint32_t ts, int marker)
{
	uint8_t pkt[RTP_MTU + 64];
	pkt[0] = 0x80;
	pkt[1] = (marker ? 0x80 : 0) | 96;
	pkt[2] = a->seq >> 8;
	pkt[3] = a->seq & 0xff;
	a->seq++;
	pkt[4] = ts >> 24;
	pkt[5] = ts >> 16;
	pkt[6] = ts >> 8;
	pkt[7] = ts;
	pkt[8] = a->ssrc >> 24;
	pkt[9] = a->ssrc >> 16;
	pkt[10] = a->ssrc >> 8;
	pkt[11] = a->ssrc;
	memcpy(pkt + 12, hdr, hlen);
	memcpy(pkt + 12 + hlen, payload, len);
	sendto(a->sock, pkt, 12 + hlen + len, 0, (struct sockaddr *)&a->dst, sizeof(a->dst));
}

/* One NAL unit: a single packet if it fits, otherwise fragmentation units
 * (FU-A for H.264, FU for HEVC). */
static void rtp_nal(struct app *a, const uint8_t *nal, size_t len, uint32_t ts, int last)
{
	int hevc = !strcmp(a->opt.codec, "hevc");
	size_t room = RTP_MTU - 12 - (hevc ? 3 : 2);
	if (len <= RTP_MTU - 12) {
		rtp_send(a, nal, len, NULL, 0, ts, last);
		return;
	}
	uint8_t hdr[3];
	size_t nh = hevc ? 2 : 1, hl = hevc ? 3 : 2;
	const uint8_t *p = nal + nh;
	size_t left = len - nh;
	int first = 1;
	while (left) {
		size_t chunk = left < room ? left : room;
		int end = chunk == left;
		if (hevc) {
			uint8_t type = (nal[0] >> 1) & 0x3f;
			hdr[0] = (nal[0] & 0x81) | (49 << 1);
			hdr[1] = nal[1];
			hdr[2] = (first ? 0x80 : 0) | (end ? 0x40 : 0) | type;
		} else {
			hdr[0] = (nal[0] & 0xe0) | 28;
			hdr[1] = (first ? 0x80 : 0) | (end ? 0x40 : 0) | (nal[0] & 0x1f);
		}
		rtp_send(a, p, chunk, hdr, hl, ts, last && end);
		p += chunk;
		left -= chunk;
		first = 0;
	}
}

/* Splits an Annex B access unit into NAL units. */
static void rtp_packet(struct app *a, const AVPacket *pkt)
{
	uint32_t ts = (uint32_t)(pkt->pts * 9 / 100); /* us -> 90 kHz */
	const uint8_t *d = pkt->data, *end = d + pkt->size, *nal = NULL;
	for (const uint8_t *p = d; p + 3 <= end;) {
		if (p[0] == 0 && p[1] == 0 && p[2] == 1) {
			if (nal) {
				const uint8_t *e = p;
				while (e > nal && e[-1] == 0)
					e--;
				rtp_nal(a, nal, e - nal, ts, 0);
			}
			p += 3;
			nal = p;
		} else {
			p++;
		}
	}
	if (nal)
		rtp_nal(a, nal, end - nal, ts, 1);
}

/* -------------------------------------------------------------- encoder */

static int encode(struct app *a, AVFrame *nv12, int64_t t_in)
{
	AVFrame *f = av_frame_clone(nv12);
	f->pts = now_us();
	if (a->force_key) {
		f->pict_type = AV_PICTURE_TYPE_I;
		a->force_key = 0;
	} else {
		f->pict_type = AV_PICTURE_TYPE_NONE;
	}
	int64_t t0 = now_us();
	int r = avcodec_send_frame(a->enc, f);
	av_frame_free(&f);
	if (r < 0)
		return r;
	int64_t t1 = now_us();
	a->st_send_ms += (t1 - t0) / 1000.0;
	AVPacket *pkt = av_packet_alloc();
	for (;;) {
		int64_t tr = now_us();
		if (avcodec_receive_packet(a->enc, pkt) != 0)
			break;
		int64_t tp = now_us();
		a->st_recv_ms += (tp - tr) / 1000.0;
		rtp_packet(a, pkt);
		a->st_rtp_ms += (now_us() - tp) / 1000.0;
		a->st_bytes += pkt->size;
		a->st_out++;
		a->st_lat_ms += (now_us() - t_in) / 1000.0;
		av_packet_unref(pkt);
	}
	av_packet_free(&pkt);
	a->last_send_us = now_us();
	return 0;
}

static int setup_codec(struct app *a, int w, int h)
{
	char args[256];
	a->graph = avfilter_graph_alloc();
	snprintf(args, sizeof(args), "video_size=%dx%d:pix_fmt=%d:time_base=1/1000000", w, h,
		 AV_PIX_FMT_VAAPI);
	if (avfilter_graph_create_filter(&a->src, avfilter_get_by_name("buffer"), "in", args, NULL,
					 a->graph) < 0)
		return -1;
	AVBufferSrcParameters *par = av_buffersrc_parameters_alloc();
	par->hw_frames_ctx = av_buffer_ref(a->va_frames);
	av_buffersrc_parameters_set(a->src, par);
	av_free(par);
	if (avfilter_graph_create_filter(&a->sink, avfilter_get_by_name("buffersink"), "out", NULL,
					 NULL, a->graph) < 0)
		return -1;
	AVFilterContext *scale;
	/* BT.709 limited range, what the receiver decodes; VA's default is
	 * BT.601, which shifts the colours. */
	if (avfilter_graph_create_filter(&scale, avfilter_get_by_name("scale_vaapi"), "scale",
					 "format=nv12:out_color_matrix=bt709:out_range=1", NULL,
					 a->graph) < 0)
		return -1;
	scale->hw_device_ctx = av_buffer_ref(a->va_dev);
	if (avfilter_link(a->src, 0, scale, 0) || avfilter_link(scale, 0, a->sink, 0) ||
	    avfilter_graph_config(a->graph, NULL) < 0)
		return -1;

	const char *name = !strcmp(a->opt.codec, "hevc") ? "hevc_vaapi" : "h264_vaapi";
	const AVCodec *codec = avcodec_find_encoder_by_name(name);
	a->enc = avcodec_alloc_context3(codec);
	a->enc->width = w;
	a->enc->height = h;
	a->enc->time_base = (AVRational){ 1, 1000000 };
	a->enc->framerate = (AVRational){ a->opt.fps, 1 };
	a->enc->pix_fmt = AV_PIX_FMT_VAAPI;
	a->enc->hw_frames_ctx = av_buffer_ref(av_buffersink_get_hw_frames_ctx(a->sink));
	a->enc->max_b_frames = 0;
	a->enc->refs = 1;
	/* Horizontal bands the receiver decodes in parallel (slice threads);
	 * its 4 cores cannot decode a single-slice 4K frame in time. */
	a->enc->slices = 8;
	a->enc->gop_size = a->opt.fps * 20;
	a->enc->flags |= AV_CODEC_FLAG_LOW_DELAY;
	a->enc->colorspace = AVCOL_SPC_BT709;
	a->enc->color_primaries = AVCOL_PRI_BT709;
	a->enc->color_trc = AVCOL_TRC_BT709;
	a->enc->color_range = AVCOL_RANGE_MPEG;
	AVDictionary *o = NULL;
	av_dict_set(&o, "rc_mode", "CQP", 0);
	av_dict_set_int(&o, "qp", a->opt.qp, 0);
	av_dict_set(&o, "async_depth", "1", 0);
	av_dict_set(&o, "aud", "0", 0);
	if (!strcmp(name, "h264_vaapi"))
		av_dict_set(&o, "profile", "high", 0);
	int r = avcodec_open2(a->enc, codec, &o);
	av_dict_free(&o);
	if (r < 0) {
		fprintf(stderr, "tdm-zerocopy: cannot open %s: %s\n", name, av_err2str(r));
		return -1;
	}
	fprintf(stderr, "tdm-zerocopy: %s %dx%d@%d qp %d, zero-copy from DMA-BUF\n", name, w, h,
		a->opt.fps, a->opt.qp);
	return 0;
}

static int setup_hw(struct app *a, int w, int h)
{
	if (av_hwdevice_ctx_create(&a->drm_dev, AV_HWDEVICE_TYPE_DRM, a->opt.device, NULL, 0) < 0 ||
	    av_hwdevice_ctx_create_derived(&a->va_dev, AV_HWDEVICE_TYPE_VAAPI, a->drm_dev, 0) < 0)
		return -1;
	a->drm_frames = av_hwframe_ctx_alloc(a->drm_dev);
	AVHWFramesContext *fc = (AVHWFramesContext *)a->drm_frames->data;
	fc->format = AV_PIX_FMT_DRM_PRIME;
	fc->sw_format = a->format.format == SPA_VIDEO_FORMAT_BGRA ? AV_PIX_FMT_BGRA : AV_PIX_FMT_BGR0;
	fc->width = w;
	fc->height = h;
	if (av_hwframe_ctx_init(a->drm_frames) < 0 ||
	    av_hwframe_ctx_create_derived(&a->va_frames, AV_PIX_FMT_VAAPI, a->va_dev, a->drm_frames,
					  AV_HWFRAME_MAP_READ) < 0)
		return -1;
	return setup_codec(a, w, h);
}

/* ---------------------------------------------------------------- cursor */

static void send_cursor(struct cursor *c, int with_bitmap)
{
	uint8_t pkt[sizeof(struct cursor_pkt) + sizeof(c->pixels)];
	struct cursor_pkt h = { .magic = "TDMC", .visible = c->visible, .w = c->w, .h = c->h,
				.hot_x = c->hot_x, .hot_y = c->hot_y, .x = c->x, .y = c->y };
	size_t len = sizeof(h);
	if (with_bitmap && c->w && c->h) {
		h.has_bitmap = 1;
		memcpy(pkt + len, c->pixels, c->w * c->h * 4);
		len += c->w * c->h * 4;
		c->bitmap_sent_us = now_us();
	}
	memcpy(pkt, &h, sizeof(h));
	sendto(c->sock, pkt, len, 0, (struct sockaddr *)&c->dst, sizeof(c->dst));
	c->st_pkts++;
	c->sent = 1;
}

/* Converts GNOME's cursor sprite to ARGB8888, shrinking it by an integer box
 * filter if it exceeds CURSOR_MAX. Returns 0 if the format is unknown. */
static int store_bitmap(struct cursor *c, const struct spa_meta_cursor *mc,
			const struct spa_meta_bitmap *bm)
{
	int ri, gi, bi, ai; /* byte index of each channel in a source pixel */
	switch (bm->format) {
	case SPA_VIDEO_FORMAT_RGBA: ri = 0, gi = 1, bi = 2, ai = 3; break;
	case SPA_VIDEO_FORMAT_BGRA: ri = 2, gi = 1, bi = 0, ai = 3; break;
	case SPA_VIDEO_FORMAT_ARGB: ri = 1, gi = 2, bi = 3, ai = 0; break;
	case SPA_VIDEO_FORMAT_ABGR: ri = 3, gi = 2, bi = 1, ai = 0; break;
	default: return 0;
	}
	int w = bm->size.width, h = bm->size.height;
	int k = 1;
	while (w / k > CURSOR_MAX || h / k > CURSOR_MAX)
		k++;
	const uint8_t *src = SPA_PTROFF(bm, bm->offset, const uint8_t);
	c->w = w / k;
	c->h = h / k;
	c->hot_x = mc->hotspot.x / k;
	c->hot_y = mc->hotspot.y / k;
	for (int y = 0; y < c->h; y++)
		for (int x = 0; x < c->w; x++) {
			unsigned sum[4] = { 0 };
			for (int dy = 0; dy < k; dy++)
				for (int dx = 0; dx < k; dx++) {
					const uint8_t *p = src + (y * k + dy) * bm->stride +
							   (x * k + dx) * 4;
					sum[0] += p[bi], sum[1] += p[gi], sum[2] += p[ri], sum[3] += p[ai];
				}
			uint8_t *o = c->pixels + (y * c->w + x) * 4;
			for (int i = 0; i < 4; i++)
				o[i] = sum[i] / (k * k);
		}
	return 1;
}

/* GNOME attaches cursor metadata to buffers: an invalid id when the pointer
 * is outside this monitor, a bitmap only when the sprite changes, an empty
 * bitmap when it is hidden. */
static void handle_cursor(struct app *a, struct spa_buffer *sb)
{
	struct cursor *c = &a->cur;
	struct spa_meta_cursor *mc = spa_buffer_find_meta_data(sb, SPA_META_Cursor, sizeof(*mc));
	if (!mc)
		return;
	int new_bitmap = 0;
	int valid = spa_meta_cursor_is_valid(mc);
	c->st_meta++;
	c->st_valid += valid;
	if (valid && mc->bitmap_offset) {
		const struct spa_meta_bitmap *bm =
			SPA_PTROFF(mc, mc->bitmap_offset, const struct spa_meta_bitmap);
		if (!bm->size.width || !bm->size.height)
			c->w = c->h = 0;
		else
			new_bitmap = store_bitmap(c, mc, bm);
		c->st_bitmaps++;
		c->st_format = bm->format;
	}
	int visible = valid && c->w && c->h;
	int x = valid ? mc->position.x : c->x, y = valid ? mc->position.y : c->y;
	if (!new_bitmap && c->sent && visible == c->visible && x == c->x && y == c->y)
		return;
	c->visible = visible;
	c->x = x;
	c->y = y;
	send_cursor(c, new_bitmap);
}

/* ------------------------------------------------------------- PipeWire */

static void noop_free(void *opaque, uint8_t *data) { (void)opaque, (void)data; }

static void on_process(void *data)
{
	struct app *a = data;
	struct pw_buffer *b = pw_stream_dequeue_buffer(a->stream);
	if (!b)
		return;
	struct spa_buffer *sb = b->buffer;
	int64_t t_in = now_us();
	handle_cursor(a, sb);
	if (!a->ready || sb->datas[0].type != SPA_DATA_DmaBuf || !sb->datas[0].chunk->size) {
		if (a->ready && !sb->datas[0].chunk->size)
			a->st_empty++; /* cursor-only update without a new picture */
		pw_stream_queue_buffer(a->stream, b);
		return;
	}
	a->st_in++;

	AVDRMFrameDescriptor desc = { 0 };
	desc.nb_objects = sb->n_datas;
	desc.nb_layers = 1;
	desc.layers[0].format = a->format.format == SPA_VIDEO_FORMAT_BGRA ? DRM_FORMAT_ARGB8888
									   : DRM_FORMAT_XRGB8888;
	desc.layers[0].nb_planes = sb->n_datas;
	for (uint32_t i = 0; i < sb->n_datas; i++) {
		desc.objects[i].fd = sb->datas[i].fd;
		desc.objects[i].size = sb->datas[i].maxsize + sb->datas[i].mapoffset;
		desc.objects[i].format_modifier = a->format.modifier;
		desc.layers[0].planes[i].object_index = i;
		desc.layers[0].planes[i].offset = sb->datas[i].chunk->offset;
		desc.layers[0].planes[i].pitch = sb->datas[i].chunk->stride;
	}
	AVFrame *drm = av_frame_alloc(), *va = av_frame_alloc(), *nv12 = av_frame_alloc();
	drm->format = AV_PIX_FMT_DRM_PRIME;
	drm->width = a->format.size.width;
	drm->height = a->format.size.height;
	drm->data[0] = (uint8_t *)&desc;
	drm->buf[0] = av_buffer_create((uint8_t *)&desc, sizeof(desc), noop_free, NULL, 0);
	drm->hw_frames_ctx = av_buffer_ref(a->drm_frames);
	va->format = AV_PIX_FMT_VAAPI;
	va->hw_frames_ctx = av_buffer_ref(a->va_frames);
	int r = av_hwframe_map(va, drm, AV_HWFRAME_MAP_READ);
	int64_t t_map = now_us();
	a->st_map_ms += (t_map - t_in) / 1000.0;
	if (r >= 0) {
		va->pts = t_in;
		r = av_buffersrc_add_frame(a->src, va);
		if (r >= 0)
			r = av_buffersink_get_frame(a->sink, nv12);
	}
	av_frame_free(&va);
	av_frame_free(&drm);
	/* The GPU conversion has finished reading the DMA-BUF once the converted
	 * surface is synced; only then is the buffer handed back to GNOME. */
	if (r >= 0) {
		AVHWDeviceContext *dc = (AVHWDeviceContext *)a->va_dev->data;
		VADisplay dpy = ((AVVAAPIDeviceContext *)dc->hwctx)->display;
		vaSyncSurface(dpy, (VASurfaceID)(uintptr_t)nv12->data[3]);
	}
	pw_stream_queue_buffer(a->stream, b);
	int64_t t_vpp = now_us();
	a->st_vpp_ms += (t_vpp - t_map) / 1000.0;
	if (r < 0) {
		fprintf(stderr, "tdm-zerocopy: frame import failed: %s\n", av_err2str(r));
		av_frame_free(&nv12);
		return;
	}
	/* Only the newest frame waits for the encoder; an older one still
	 * waiting is dropped. */
	pthread_mutex_lock(&a->lock);
	av_frame_free(&a->pending);
	a->pending = nv12;
	a->pending_t = t_in;
	pthread_cond_signal(&a->cond);
	pthread_mutex_unlock(&a->lock);
}

static void on_param_changed(void *data, uint32_t id, const struct spa_pod *param)
{
	struct app *a = data;
	if (!param || id != SPA_PARAM_Format)
		return;
	if (spa_format_video_raw_parse(param, &a->format) < 0)
		return;
	fprintf(stderr, "tdm-zerocopy: GNOME sends %ux%u format %u modifier 0x%" PRIx64 "\n",
		a->format.size.width, a->format.size.height, a->format.format, a->format.modifier);

	uint8_t buf[1024];
	struct spa_pod_builder bld = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
	const struct spa_pod *params[3];
	params[0] = spa_pod_builder_add_object(&bld, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
		SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(1 << SPA_DATA_DmaBuf));
	params[1] = spa_pod_builder_add_object(&bld, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
		SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
		SPA_PARAM_META_size, SPA_POD_Int(sizeof(struct spa_meta_header)));
	params[2] = spa_pod_builder_add_object(&bld, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
		SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
		SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(CURSOR_META_SIZE(64, 64),
			CURSOR_META_SIZE(1, 1), CURSOR_META_SIZE(1024, 1024)));
	pw_stream_update_params(a->stream, params, 3);

	if (!a->ready && !setup_hw(a, a->format.size.width, a->format.size.height))
		a->ready = 1;
	else if (!a->ready)
		fprintf(stderr, "tdm-zerocopy: VA-API setup failed\n");
}

static void on_state(void *data, enum pw_stream_state old, enum pw_stream_state state,
		     const char *error)
{
	(void)data, (void)old;
	fprintf(stderr, "tdm-zerocopy: stream %s%s%s\n", pw_stream_state_as_string(state),
		error ? ": " : "", error ? error : "");
	if (state == PW_STREAM_STATE_ERROR)
		quit = 1;
}

static const struct pw_stream_events stream_events = {
	PW_VERSION_STREAM_EVENTS,
	.state_changed = on_state,
	.param_changed = on_param_changed,
	.process = on_process,
};

static const struct spa_pod *enum_format(struct app *a, struct spa_pod_builder *b,
					 enum spa_video_format fmt)
{
	struct spa_pod_frame f, c;
	spa_pod_builder_push_object(b, &f, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat);
	spa_pod_builder_add(b, SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
			    SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
			    SPA_FORMAT_VIDEO_format, SPA_POD_Id(fmt), 0);
	spa_pod_builder_prop(b, SPA_FORMAT_VIDEO_modifier,
			     SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE);
	spa_pod_builder_push_choice(b, &c, SPA_CHOICE_Enum, 0);
	spa_pod_builder_long(b, a->mods[0]);
	for (int i = 0; i < a->n_mods; i++)
		spa_pod_builder_long(b, a->mods[i]);
	spa_pod_builder_pop(b, &c);
	spa_pod_builder_add(b,
		SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(
			&SPA_RECTANGLE(a->opt.width, a->opt.height), &SPA_RECTANGLE(1, 1),
			&SPA_RECTANGLE(8192, 8192)),
		SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(
			&SPA_FRACTION(a->opt.fps, 1), &SPA_FRACTION(0, 1), &SPA_FRACTION(1000, 1)),
		0);
	return spa_pod_builder_pop(b, &f);
}

/* Re-sends the cursor sprite now and then, for a receiver that started late
 * or lost the packet; on the PipeWire loop, which owns the cursor state. */
static void on_timer(void *data, uint64_t expirations)
{
	(void)expirations;
	struct cursor *c = &((struct app *)data)->cur;
	if (c->sent && now_us() - c->bitmap_sent_us >= CURSOR_RESEND_US)
		send_cursor(c, 1);
}

static void print_stats(struct app *a, int64_t t)
{
	double s = (t - a->st_t0) / 1e6;
	fprintf(stderr, "stats: %.1f fps from GNOME, %.1f fps encoded, "
		"capture-to-send %.1f ms (import %.1f, convert %.1f, encode+send %.1f), "
		"%.1f cursor-only/s\n"
		"       per packet: send_frame %.1f ms, receive_packet %.1f ms, rtp %.1f ms, "
		"%.0f KB/frame\n",
		a->st_in / s, a->st_out / s, a->st_out ? a->st_lat_ms / a->st_out : 0,
		a->st_in ? a->st_map_ms / a->st_in : 0, a->st_in ? a->st_vpp_ms / a->st_in : 0,
		a->st_out ? a->st_enc_ms / a->st_out : 0, a->st_empty / s,
		a->st_out ? a->st_send_ms / a->st_out : 0, a->st_out ? a->st_recv_ms / a->st_out : 0,
		a->st_out ? a->st_rtp_ms / a->st_out : 0,
		a->st_out ? a->st_bytes / 1024.0 / a->st_out : 0);
	struct cursor *c = &a->cur;
	fprintf(stderr, "       cursor: %u meta, %u valid, %u bitmaps (format %u, %dx%d), "
		"%u packets, visible %d at %d,%d\n", c->st_meta, c->st_valid, c->st_bitmaps,
		c->st_format, c->w, c->h, c->st_pkts, c->visible, c->x, c->y);
	c->st_meta = c->st_valid = c->st_bitmaps = c->st_pkts = 0;
	a->st_in = a->st_out = a->st_empty = 0;
	a->st_bytes = 0;
	a->st_lat_ms = a->st_map_ms = a->st_vpp_ms = a->st_enc_ms = 0;
	a->st_send_ms = a->st_recv_ms = a->st_rtp_ms = 0;
	a->st_t0 = t;
}

/* Encodes new frames as they arrive, idle repeats, keyframe requests. */
static void *encoder_thread(void *data)
{
	struct app *a = data;
	char buf[64];
	pthread_mutex_lock(&a->lock);
	while (!quit) {
		if (!a->pending) {
			struct timespec ts;
			clock_gettime(CLOCK_MONOTONIC, &ts);
			ts.tv_nsec += 20 * 1000000;
			if (ts.tv_nsec >= 1000000000)
				ts.tv_sec++, ts.tv_nsec -= 1000000000;
			pthread_cond_timedwait(&a->cond, &a->lock, &ts);
		}
		AVFrame *f = a->pending;
		int64_t t_in = a->pending_t;
		a->pending = NULL;
		pthread_mutex_unlock(&a->lock);

		while (recv(a->key_sock, buf, sizeof(buf), MSG_DONTWAIT) > 0)
			if (!memcmp(buf, "TDM-KEY", 7))
				a->force_key = 1;
		int64_t t = now_us();
		if (f) {
			av_frame_free(&a->last);
			a->last = f;
			encode(a, f, t_in);
		} else if (a->last && (a->force_key || t - a->last_send_us >= IDLE_REPEAT_US)) {
			encode(a, a->last, t);
		}
		a->st_enc_ms += (now_us() - t) / 1000.0;
		if (a->opt.stats && t - a->st_t0 >= 5000000)
			print_stats(a, t);
		pthread_mutex_lock(&a->lock);
	}
	pthread_mutex_unlock(&a->lock);
	return NULL;
}

/* ----------------------------------------------------------------- main */

int main(int argc, char **argv)
{
	struct app a = { .opt = { .device = "auto", .codec = "h264", .port = 5000,
				  .key_port = 4998, .cursor_port = 4997, .fps = 60, .qp = 20, .width = 3840,
				  .height = 2160 } };
	static const struct option lo[] = {
		{ "node", 1, 0, 'n' }, { "to", 1, 0, 't' }, { "port", 1, 0, 'p' },
		{ "key-port", 1, 0, 'k' }, { "cursor-port", 1, 0, 'C' }, { "fps", 1, 0, 'f' }, { "qp", 1, 0, 'q' },
		{ "codec", 1, 0, 'c' }, { "size", 1, 0, 's' }, { "device", 1, 0, 'd' },
		{ "stats", 0, 0, 'S' }, { "probe", 0, 0, 'P' }, { "list", 0, 0, 'L' }, { 0 }
	};
	int probe = 0;
	for (int c; (c = getopt_long(argc, argv, "", lo, NULL)) != -1;) {
		switch (c) {
		case 'n': a.opt.node = atoi(optarg); break;
		case 't': a.opt.to = optarg; break;
		case 'p': a.opt.port = atoi(optarg); break;
		case 'k': a.opt.key_port = atoi(optarg); break;
		case 'C': a.opt.cursor_port = atoi(optarg); break;
		case 'f': a.opt.fps = atoi(optarg); break;
		case 'q': a.opt.qp = atoi(optarg); break;
		case 'c': a.opt.codec = optarg; break;
		case 's': sscanf(optarg, "%dx%d", &a.opt.width, &a.opt.height); break;
		case 'd': a.opt.device = optarg; break;
		case 'S': a.opt.stats = 1; break;
		case 'P': probe = 1; break;
		case 'L': list_devices(); return 0;
		default: return 2;
		}
	}
	int hevc = !strcmp(a.opt.codec, "hevc");
	static char picked[64];
	if (!strcmp(a.opt.device, "auto")) {
		if (!pick_device(hevc, picked, sizeof(picked))) {
			fprintf(stderr, "tdm-zerocopy: no GPU with a VA-API %s encoder\n", a.opt.codec);
			return EXIT_NO_ENCODER;
		}
		a.opt.device = picked;
	} else if (!va_can_encode(a.opt.device, hevc)) {
		fprintf(stderr, "tdm-zerocopy: %s has no VA-API %s encoder\n", a.opt.device,
			a.opt.codec);
		return EXIT_NO_ENCODER;
	}
	if (probe) {
		printf("%s\n", a.opt.device);
		return 0;
	}
	fprintf(stderr, "tdm-zerocopy: encoding on %s\n", a.opt.device);
	if (!a.opt.node || !a.opt.to) {
		fprintf(stderr, "usage: tdm-zerocopy --node N --to IP [options]\n");
		return 2;
	}
	signal(SIGINT, on_signal);
	signal(SIGTERM, on_signal);

	a.n_mods = query_modifiers(a.opt.device, a.mods, MAX_MODS);
	if (!a.n_mods) {
		fprintf(stderr, "tdm-zerocopy: no DMA-BUF modifiers from %s\n", a.opt.device);
		return 1;
	}
	a.sock = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
	int sndbuf = 8 << 20;
	setsockopt(a.sock, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf));
	a.dst.sin_family = AF_INET;
	a.dst.sin_port = htons(a.opt.port);
	inet_pton(AF_INET, a.opt.to, &a.dst.sin_addr);
	a.key_sock = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
	struct sockaddr_in kaddr = { .sin_family = AF_INET, .sin_port = htons(a.opt.key_port) };
	bind(a.key_sock, (struct sockaddr *)&kaddr, sizeof(kaddr));
	a.cur.sock = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
	a.cur.dst = a.dst;
	a.cur.dst.sin_port = htons(a.opt.cursor_port);
	a.ssrc = (uint32_t)now_us() ^ (uint32_t)getpid();
	pthread_mutex_init(&a.lock, NULL);
	pthread_condattr_t ca;
	pthread_condattr_init(&ca);
	pthread_condattr_setclock(&ca, CLOCK_MONOTONIC);
	pthread_cond_init(&a.cond, &ca);
	pthread_create(&a.enc_thread, NULL, encoder_thread, &a);
	a.st_t0 = now_us();

	pw_init(&argc, &argv);
	a.loop = pw_thread_loop_new("tdm-zerocopy", NULL);
	pw_thread_loop_lock(a.loop);
	a.stream = pw_stream_new_simple(
		pw_thread_loop_get_loop(a.loop), "tdm-zerocopy",
		pw_properties_new(PW_KEY_MEDIA_TYPE, "Video", PW_KEY_MEDIA_CATEGORY, "Capture",
				  PW_KEY_MEDIA_ROLE, "Screen", NULL),
		&stream_events, &a);
	uint8_t buf[4096];
	struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
	const struct spa_pod *params[2] = { enum_format(&a, &b, SPA_VIDEO_FORMAT_BGRx),
					    enum_format(&a, &b, SPA_VIDEO_FORMAT_BGRA) };
	pw_stream_connect(a.stream, PW_DIRECTION_INPUT, a.opt.node,
			  PW_STREAM_FLAG_AUTOCONNECT, params, 2);
	struct spa_source *timer = pw_loop_add_timer(pw_thread_loop_get_loop(a.loop), on_timer, &a);
	struct timespec iv = { 0, 100 * 1000000 };
	pw_loop_update_timer(pw_thread_loop_get_loop(a.loop), timer, &iv, &iv, false);
	pw_thread_loop_start(a.loop);
	pw_thread_loop_unlock(a.loop);

	while (!quit)
		pause();

	pw_thread_loop_lock(a.loop);
	pw_stream_destroy(a.stream);
	pw_thread_loop_unlock(a.loop);
	pw_thread_loop_stop(a.loop);
	pthread_mutex_lock(&a.lock);
	pthread_cond_signal(&a.cond);
	pthread_mutex_unlock(&a.lock);
	pthread_join(a.enc_thread, NULL);
	return 0;
}
