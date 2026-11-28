// SPDX-License-Identifier: MIT
/*
 * tdm-video: shows the sender's video stream on the panel using the GPU.
 *
 * GStreamer receives, depacketizes and decodes the RTP stream (slice-threaded
 * libav decoder) into an appsink that keeps only the newest frame. There is
 * no jitterbuffer: on a LAN packets arrive in order, and one would only add
 * delay. The three
 * I420 planes are uploaded as GLES3 textures, converted to RGB by a shader
 * (BT.709 limited range), scaled to the panel's mode and shown with KMS page
 * flips through GBM/EGL. Colour conversion and scaling never touch the CPU.
 *
 * The pointer is not in the video when the sender sends it separately
 * ("TDMC" packets on UDP PORT-3): a thread shows it on the GPU's hardware
 * cursor plane as each packet arrives, independent of the video's latency.
 *
 * Environment (set by tdm from the heartbeat): PORT, CODEC (h264|hevc),
 * W and H (stream size), SENDER.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <gbm.h>
#include <gst/app/gstappsink.h>
#include <gst/gst.h>
#include <gst/video/video.h>
#include <xf86drm.h>
#include <xf86drmMode.h>

static volatile sig_atomic_t quit;

static void on_signal(int sig)
{
	(void)sig;
	quit = 1;
}

/* ---------------------------------------------------------------- display */

struct display {
	int fd;
	drmModeModeInfo mode;
	uint32_t conn_id, crtc_id;
	struct gbm_device *gbm;
	struct gbm_surface *surface;
	EGLDisplay egl;
	EGLContext ctx;
	EGLSurface egl_surface;
	struct gbm_bo *shown;
	int mode_set;
	int flip_pending;
	int async;
};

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

static int kms_init(struct display *d)
{
	d->fd = open_card();
	if (d->fd < 0)
		return -1;
	drmModeRes *res = drmModeGetResources(d->fd);
	drmModeConnector *conn = NULL;
	for (int i = 0; i < res->count_connectors && !conn; i++) {
		drmModeConnector *c = drmModeGetConnector(d->fd, res->connectors[i]);
		if (c && c->connection == DRM_MODE_CONNECTED && c->count_modes)
			conn = c;
		else
			drmModeFreeConnector(c);
	}
	if (!conn)
		return -1;
	d->mode = conn->modes[0];
	for (int m = 0; m < conn->count_modes; m++)
		if (conn->modes[m].type & DRM_MODE_TYPE_PREFERRED) {
			d->mode = conn->modes[m];
			break;
		}
	d->conn_id = conn->connector_id;
	drmModeEncoder *enc = drmModeGetEncoder(d->fd, conn->encoders[0]);
	for (int c = 0; c < res->count_crtcs; c++)
		if (enc->possible_crtcs & (1u << c)) {
			d->crtc_id = res->crtcs[c];
			break;
		}
	drmModeFreeEncoder(enc);
	drmModeFreeConnector(conn);
	drmModeFreeResources(res);
	fprintf(stderr, "tdm-video: %ux%u@%u on connector %u\n", d->mode.hdisplay,
		d->mode.vdisplay, d->mode.vrefresh, d->conn_id);
	return 0;
}

static int egl_init(struct display *d)
{
	d->gbm = gbm_create_device(d->fd);
	d->surface = gbm_surface_create(d->gbm, d->mode.hdisplay, d->mode.vdisplay,
					GBM_FORMAT_XRGB8888,
					GBM_BO_USE_SCANOUT | GBM_BO_USE_RENDERING);
	if (!d->surface)
		return -1;
	PFNEGLGETPLATFORMDISPLAYEXTPROC get_display =
		(PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
	d->egl = get_display(EGL_PLATFORM_GBM_KHR, d->gbm, NULL);
	if (!eglInitialize(d->egl, NULL, NULL))
		return -1;
	eglBindAPI(EGL_OPENGL_ES_API);
	EGLint attrs[] = { EGL_SURFACE_TYPE, EGL_WINDOW_BIT, EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
			   EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 0,
			   EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT, EGL_NONE };
	EGLConfig configs[64];
	EGLint n = 0;
	eglChooseConfig(d->egl, attrs, configs, 64, &n);
	EGLConfig config = NULL;
	for (int i = 0; i < n; i++) {
		EGLint id;
		eglGetConfigAttrib(d->egl, configs[i], EGL_NATIVE_VISUAL_ID, &id);
		if (id == GBM_FORMAT_XRGB8888) {
			config = configs[i];
			break;
		}
	}
	if (!config)
		return -1;
	EGLint ctx_attrs[] = { EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE };
	d->ctx = eglCreateContext(d->egl, config, EGL_NO_CONTEXT, ctx_attrs);
	d->egl_surface = eglCreateWindowSurface(d->egl, config, (EGLNativeWindowType)d->surface, NULL);
	if (d->ctx == EGL_NO_CONTEXT || d->egl_surface == EGL_NO_SURFACE)
		return -1;
	eglMakeCurrent(d->egl, d->egl_surface, d->egl_surface, d->ctx);
	eglSwapInterval(d->egl, 0);
	return 0;
}

static void destroy_fb(struct gbm_bo *bo, void *data)
{
	int fd = gbm_device_get_fd(gbm_bo_get_device(bo));
	uint32_t fb = (uint32_t)(uintptr_t)data;
	if (fb)
		drmModeRmFB(fd, fb);
}

static uint32_t bo_fb(struct display *d, struct gbm_bo *bo)
{
	uint32_t fb = (uint32_t)(uintptr_t)gbm_bo_get_user_data(bo);
	if (fb)
		return fb;
	uint32_t handles[4] = { gbm_bo_get_handle(bo).u32 };
	uint32_t pitches[4] = { gbm_bo_get_stride(bo) };
	uint32_t offsets[4] = { 0 };
	if (drmModeAddFB2(d->fd, gbm_bo_get_width(bo), gbm_bo_get_height(bo),
			  GBM_FORMAT_XRGB8888, handles, pitches, offsets, &fb, 0))
		return 0;
	gbm_bo_set_user_data(bo, (void *)(uintptr_t)fb, destroy_fb);
	return fb;
}

static void on_flip(int fd, unsigned seq, unsigned sec, unsigned usec, void *data)
{
	(void)fd, (void)seq, (void)sec, (void)usec;
	((struct display *)data)->flip_pending = 0;
}

static void wait_flip(struct display *d)
{
	drmEventContext ev = { .version = 2, .page_flip_handler = on_flip };
	while (d->flip_pending && !quit) {
		struct pollfd p = { .fd = d->fd, .events = POLLIN };
		if (poll(&p, 1, 100) > 0)
			drmHandleEvent(d->fd, &ev);
	}
}

static void present(struct display *d)
{
	eglSwapBuffers(d->egl, d->egl_surface);
	struct gbm_bo *bo = gbm_surface_lock_front_buffer(d->surface);
	uint32_t fb = bo_fb(d, bo);
	if (!d->mode_set) {
		if (drmModeSetCrtc(d->fd, d->crtc_id, fb, 0, 0, &d->conn_id, 1, &d->mode))
			fprintf(stderr, "tdm-video: SetCrtc: %s\n", strerror(errno));
		__atomic_store_n(&d->mode_set, 1, __ATOMIC_RELEASE);
	} else {
		d->flip_pending = 1;
		/* TDM_TEARING=1: flip immediately instead of at the next vblank,
		 * up to one refresh (16.7 ms) sooner, possibly with a visible tear. */
		uint32_t flags = DRM_MODE_PAGE_FLIP_EVENT | (d->async ? DRM_MODE_PAGE_FLIP_ASYNC : 0);
		if (drmModePageFlip(d->fd, d->crtc_id, fb, flags, d)) {
			fprintf(stderr, "tdm-video: PageFlip: %s\n", strerror(errno));
			d->flip_pending = 0;
		}
		wait_flip(d);
	}
	if (d->shown)
		gbm_surface_release_buffer(d->surface, d->shown);
	d->shown = bo;
}

/* ----------------------------------------------------------------- cursor */

struct cursor_pkt {
	char magic[4]; /* "TDMC" */
	uint8_t visible, has_bitmap;
	uint16_t w, h;
	int16_t hot_x, hot_y;
	int32_t x, y; /* hotspot position in stream pixels */
} __attribute__((packed));

struct cursor {
	struct display *d;
	int sock;
	int stream_w, stream_h;
	uint64_t cw, ch; /* hardware cursor size */
	struct gbm_bo *bo[2];
	int cur; /* bo[] index shown */
	int hot_x, hot_y, has_image, shown;
};

/* Legacy cursor ioctls on the shared DRM fd; they take effect at once and do
 * not wait for the video's page flips. */
static void *cursor_thread(void *data)
{
	struct cursor *c = data;
	struct display *d = c->d;
	static uint8_t buf[65536];
	static uint32_t img[256 * 256];
	while (!quit) {
		struct pollfd p = { .fd = c->sock, .events = POLLIN };
		if (poll(&p, 1, 200) <= 0)
			continue;
		ssize_t n = recv(c->sock, buf, sizeof(buf), MSG_DONTWAIT);
		struct cursor_pkt h;
		if (n < (ssize_t)sizeof(h) || memcmp(buf, "TDMC", 4))
			continue;
		memcpy(&h, buf, sizeof(h));
		if (!__atomic_load_n(&d->mode_set, __ATOMIC_ACQUIRE))
			continue;
		if (h.has_bitmap && h.w <= c->cw && h.h <= c->ch &&
		    n >= (ssize_t)(sizeof(h) + h.w * h.h * 4)) {
			memset(img, 0, c->cw * c->ch * 4);
			for (int y = 0; y < h.h; y++)
				memcpy(img + y * c->cw, buf + sizeof(h) + y * h.w * 4, h.w * 4);
			int next = !c->cur;
			gbm_bo_write(c->bo[next], img, c->cw * c->ch * 4);
			if (!drmModeSetCursor2(d->fd, d->crtc_id, gbm_bo_get_handle(c->bo[next]).u32,
					       c->cw, c->ch, h.hot_x, h.hot_y)) {
				c->cur = next;
				c->hot_x = h.hot_x;
				c->hot_y = h.hot_y;
				c->has_image = c->shown = 1;
			}
		}
		if (!c->has_image)
			continue;
		if (!h.visible) {
			if (c->shown)
				drmModeSetCursor(d->fd, d->crtc_id, 0, 0, 0);
			c->shown = 0;
			continue;
		}
		if (!c->shown) {
			drmModeSetCursor2(d->fd, d->crtc_id, gbm_bo_get_handle(c->bo[c->cur]).u32,
					  c->cw, c->ch, c->hot_x, c->hot_y);
			c->shown = 1;
		}
		int x = (int)((int64_t)h.x * d->mode.hdisplay / c->stream_w) - c->hot_x;
		int y = (int)((int64_t)h.y * d->mode.vdisplay / c->stream_h) - c->hot_y;
		drmModeMoveCursor(d->fd, d->crtc_id, x, y);
	}
	drmModeSetCursor(d->fd, d->crtc_id, 0, 0, 0);
	return NULL;
}

static int cursor_start(struct cursor *c, struct display *d, int port, pthread_t *thread)
{
	c->d = d;
	c->stream_w = getenv("W") ? atoi(getenv("W")) : 0;
	c->stream_h = getenv("H") ? atoi(getenv("H")) : 0;
	if (c->stream_w <= 0 || c->stream_h <= 0) {
		c->stream_w = d->mode.hdisplay;
		c->stream_h = d->mode.vdisplay;
	}
	if (drmGetCap(d->fd, DRM_CAP_CURSOR_WIDTH, &c->cw) || !c->cw)
		c->cw = 64;
	if (drmGetCap(d->fd, DRM_CAP_CURSOR_HEIGHT, &c->ch) || !c->ch)
		c->ch = 64;
	if (c->cw > 256)
		c->cw = 256;
	if (c->ch > 256)
		c->ch = 256;
	for (int i = 0; i < 2; i++) {
		c->bo[i] = gbm_bo_create(d->gbm, c->cw, c->ch, GBM_FORMAT_ARGB8888,
					 GBM_BO_USE_CURSOR | GBM_BO_USE_WRITE);
		if (!c->bo[i])
			return -1;
	}
	c->sock = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
	struct sockaddr_in addr = { .sin_family = AF_INET, .sin_port = htons(port) };
	if (bind(c->sock, (struct sockaddr *)&addr, sizeof(addr)))
		return -1;
	fprintf(stderr, "tdm-video: hardware cursor %llux%llu on UDP %d\n",
		(unsigned long long)c->cw, (unsigned long long)c->ch, port);
	return pthread_create(thread, NULL, cursor_thread, c);
}

/* --------------------------------------------------------------- renderer */

/* One triangle covering the screen; the frame's first row is at the top. */
static const char *vs_src =
	"#version 300 es\n"
	"out vec2 uv;\n"
	"void main() {\n"
	"  vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));\n"
	"  uv = vec2(p.x, 1.0 - p.y);\n"
	"  gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);\n"
	"}\n";

/* BT.709 limited range YCbCr to RGB. */
static const char *fs_src =
	"#version 300 es\n"
	"precision mediump float;\n"
	"in vec2 uv;\n"
	"uniform sampler2D ty, tu, tv;\n"
	"out vec4 color;\n"
	"void main() {\n"
	"  float y = (texture(ty, uv).r - 0.0625) * 1.1644;\n"
	"  float u = texture(tu, uv).r - 0.5;\n"
	"  float v = texture(tv, uv).r - 0.5;\n"
	"  color = vec4(y + 1.7927 * v, y - 0.2132 * u - 0.5329 * v, y + 2.1124 * u, 1.0);\n"
	"}\n";

struct renderer {
	GLuint prog, tex[3];
	int pw[3], ph[3]; /* allocated size of each plane's texture */
};

static GLuint compile(GLenum type, const char *src)
{
	GLuint s = glCreateShader(type);
	glShaderSource(s, 1, &src, NULL);
	glCompileShader(s);
	GLint ok;
	glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
	if (!ok) {
		char log[512];
		glGetShaderInfoLog(s, sizeof(log), NULL, log);
		fprintf(stderr, "tdm-video: shader: %s\n", log);
	}
	return s;
}

static void renderer_init(struct renderer *r)
{
	r->prog = glCreateProgram();
	glAttachShader(r->prog, compile(GL_VERTEX_SHADER, vs_src));
	glAttachShader(r->prog, compile(GL_FRAGMENT_SHADER, fs_src));
	glLinkProgram(r->prog);
	glUseProgram(r->prog);
	glUniform1i(glGetUniformLocation(r->prog, "ty"), 0);
	glUniform1i(glGetUniformLocation(r->prog, "tu"), 1);
	glUniform1i(glGetUniformLocation(r->prog, "tv"), 2);
	glGenTextures(3, r->tex);
	for (int i = 0; i < 3; i++) {
		glActiveTexture(GL_TEXTURE0 + i);
		glBindTexture(GL_TEXTURE_2D, r->tex[i]);
		glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
		glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
		glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
		glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
	}
	glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
	GLuint vao;
	glGenVertexArrays(1, &vao);
	glBindVertexArray(vao);
}

/* Planar YUV with three 8-bit planes: I420 (4:2:0) or Y444 (4:4:4). The
 * shader samples each plane in normalised coordinates, so the chroma planes'
 * size does not matter to it. */
static void renderer_draw(struct renderer *r, struct display *d, GstVideoFrame *f)
{
	for (int i = 0; i < 3; i++) {
		int pw = GST_VIDEO_FRAME_COMP_WIDTH(f, i), ph = GST_VIDEO_FRAME_COMP_HEIGHT(f, i);
		glActiveTexture(GL_TEXTURE0 + i);
		glPixelStorei(GL_UNPACK_ROW_LENGTH, GST_VIDEO_FRAME_PLANE_STRIDE(f, i));
		if (pw != r->pw[i] || ph != r->ph[i]) {
			glTexImage2D(GL_TEXTURE_2D, 0, GL_R8, pw, ph, 0, GL_RED, GL_UNSIGNED_BYTE,
				     GST_VIDEO_FRAME_PLANE_DATA(f, i));
			r->pw[i] = pw;
			r->ph[i] = ph;
		} else {
			glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, pw, ph, GL_RED, GL_UNSIGNED_BYTE,
					GST_VIDEO_FRAME_PLANE_DATA(f, i));
		}
	}
	glViewport(0, 0, d->mode.hdisplay, d->mode.vdisplay);
	glDrawArrays(GL_TRIANGLES, 0, 3);
}

/* ------------------------------------------------------- keyframe requests */

/* The sender only sends keyframes on request ("TDM-KEY" to its UDP PORT-2):
 * asked for at start and whenever nothing has been decoded for a second. */
struct keyreq {
	int fd;
	struct sockaddr_in to;
	gint64 last_sent;
};

static void keyreq_init(struct keyreq *k, const char *sender, int port)
{
	k->fd = -1;
	if (!sender || !*sender)
		return;
	k->fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
	k->to.sin_family = AF_INET;
	k->to.sin_port = htons(port);
	inet_pton(AF_INET, sender, &k->to.sin_addr);
}

static void keyreq_send(struct keyreq *k)
{
	if (k->fd < 0)
		return;
	sendto(k->fd, "TDM-KEY", 7, 0, (struct sockaddr *)&k->to, sizeof(k->to));
	k->last_sent = g_get_monotonic_time();
}

/* ------------------------------------------------------------------ main */

static volatile unsigned decoded;

static GstPadProbeReturn count_decoded(GstPad *pad, GstPadProbeInfo *info, gpointer data)
{
	(void)pad, (void)info, (void)data;
	__atomic_add_fetch(&decoded, 1, __ATOMIC_RELAXED);
	return GST_PAD_PROBE_OK;
}

int main(int argc, char **argv)
{
	gst_init(&argc, &argv);
	signal(SIGTERM, on_signal);
	signal(SIGINT, on_signal);

	const char *port = getenv("PORT") ? getenv("PORT") : "5000";
	const char *codec = getenv("CODEC") ? getenv("CODEC") : "h264";
	int hevc = !strcmp(codec, "hevc");
	char desc[1024];
	snprintf(desc, sizeof(desc),
		 "udpsrc port=%s buffer-size=16777216 caps=\"application/x-rtp,media=video,"
		 "clock-rate=90000,encoding-name=%s,payload=96\" ! "
		 "%s ! %s ! queue max-size-buffers=8 ! "
		 "%s max-threads=4 thread-type=slice ! video/x-raw,format=(string){I420,Y444} ! "
		 "appsink name=sink max-buffers=1 drop=true sync=false",
		 port, hevc ? "H265" : "H264", hevc ? "rtph265depay" : "rtph264depay",
		 hevc ? "h265parse" : "h264parse", hevc ? "avdec_h265" : "avdec_h264");
	GError *err = NULL;
	GstElement *pipe = gst_parse_launch(desc, &err);
	if (!pipe || err) {
		fprintf(stderr, "tdm-video: %s\n", err ? err->message : "pipeline failed");
		return 1;
	}
	GstElement *sink_elem = gst_bin_get_by_name(GST_BIN(pipe), "sink");
	if (!sink_elem) {
		fprintf(stderr, "tdm-video: no appsink (GStreamer app plugin missing?)\n");
		return 1;
	}
	GstAppSink *sink = GST_APP_SINK(sink_elem);

	struct display d = { 0 };
	struct renderer r = { 0 };
	if (kms_init(&d) || egl_init(&d)) {
		fprintf(stderr, "tdm-video: display setup failed\n");
		return 1;
	}
	uint64_t cap = 0;
	if (getenv("TDM_TEARING") && !strcmp(getenv("TDM_TEARING"), "1")) {
		d.async = !drmGetCap(d.fd, DRM_CAP_ASYNC_PAGE_FLIP, &cap) && cap;
		fprintf(stderr, "tdm-video: immediate flips %s\n",
			d.async ? "on" : "not supported by the driver");
	}
	renderer_init(&r);
	struct cursor cursor = { 0 };
	pthread_t cursor_tid;
	int cursor_on = !cursor_start(&cursor, &d, atoi(port) - 3, &cursor_tid);
	if (!cursor_on)
		fprintf(stderr, "tdm-video: no hardware cursor\n");
	gst_element_set_state(pipe, GST_STATE_PLAYING);

	GstBus *bus = gst_element_get_bus(pipe);
	unsigned frames = 0;
	gint64 t0 = g_get_monotonic_time();
	/* Decoded frames reaching the appsink (shown or replaced by a newer one). */
	gst_pad_add_probe(gst_element_get_static_pad(sink_elem, "sink"), GST_PAD_PROBE_TYPE_BUFFER,
			  count_decoded, NULL, NULL);
	double lat_sum = 0;
	unsigned lat_n = 0;

	struct keyreq key;
	keyreq_init(&key, getenv("SENDER"), atoi(port) - 2);
	keyreq_send(&key);
	unsigned seen_decoded = 0;
	gint64 last_progress = g_get_monotonic_time();
	while (!quit) {
		GstMessage *msg = gst_bus_pop_filtered(bus, GST_MESSAGE_ERROR);
		if (msg) {
			GError *e;
			gst_message_parse_error(msg, &e, NULL);
			fprintf(stderr, "tdm-video: %s\n", e->message);
			break;
		}
		gint64 now = g_get_monotonic_time();
		unsigned dec = __atomic_load_n(&decoded, __ATOMIC_RELAXED);
		if (dec != seen_decoded) {
			seen_decoded = dec;
			last_progress = now;
		} else if (now - last_progress > 1000000 && now - key.last_sent > 500000) {
			keyreq_send(&key);
		}
		GstSample *s = gst_app_sink_try_pull_sample(sink, 100 * GST_MSECOND);
		if (!s)
			continue;
		GstVideoInfo info;
		GstVideoFrame f;
		GstBuffer *buf = gst_sample_get_buffer(s);
		if (gst_video_info_from_caps(&info, gst_sample_get_caps(s)) &&
		    gst_video_frame_map(&f, &info, buf, GST_MAP_READ)) {
			renderer_draw(&r, &d, &f);
			gst_video_frame_unmap(&f);
			present(&d);
			frames++;
			/* The buffer's timestamp is its first packet's arrival (udpsrc
			 * timestamps live; no jitterbuffer re-times it), in pipeline
			 * running time. */
			GstClock *clock = gst_element_get_clock(pipe);
			if (clock && GST_BUFFER_PTS_IS_VALID(buf)) {
				GstClockTime now = gst_clock_get_time(clock) -
						   gst_element_get_base_time(pipe);
				lat_sum += (double)GST_CLOCK_DIFF(GST_BUFFER_PTS(buf), now) / GST_MSECOND;
				lat_n++;
			}
			if (clock)
				gst_object_unref(clock);
		}
		gst_sample_unref(s);
		gint64 t = g_get_monotonic_time();
		if (t - t0 >= 5000000) {
			double secs = (t - t0) / 1e6;
			fprintf(stderr, "tdm-video: %.1f fps decoded, %.1f fps shown, "
				"arrival to display %.0f ms\n",
				decoded / secs, frames / secs, lat_n ? lat_sum / lat_n : -1.0);
			frames = 0;
			decoded = 0;
			lat_sum = 0;
			lat_n = 0;
			t0 = t;
		}
	}
	quit = 1;
	if (cursor_on)
		pthread_join(cursor_tid, NULL);
	gst_element_set_state(pipe, GST_STATE_NULL);
	return 0;
}
