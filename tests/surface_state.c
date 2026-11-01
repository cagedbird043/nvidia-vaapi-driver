// Surface picture-location transitions: whichever of decode, vaPutImage, VideoProc output or an
// exported write happened last is the picture every reader (vaGetImage, VideoProc, encode) sees.
//
//   surface_state DEVICE
//
// Pictures are flat colours: a decoded H.264 frame (libx264 in process, decoded through the VA
// hwaccel onto a pool surface), a vaPutImage upload, a VideoProc copy of an uploaded surface, or a
// write through the EGL-rendered export. Each case prints "ok NAME" or "FAIL NAME ..." and the
// program exits 1 if any case failed.
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <gbm.h>
#include <fcntl.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/opt.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <va/va.h>
#include <va/va_drmcommon.h>
#include <va/va_drm.h>
#include <va/va_vpp.h>

#define W 256
#define H 128

struct yuv {
    int y, u, v;
};
static const struct yuv DECODED = {60, 200, 90}, PUT = {180, 80, 160}, PROCESSED = {120, 40, 220},
                        WRITTEN = {100, 150, 50};

static VADisplay dpy;
static AVBufferRef *device;
static AVPacket *stream;
static int failed;
static char case_detail[96];
static char fail_reason[256];

#define CHECK(call)                                                                                \
    do {                                                                                           \
        VAStatus s_ = (call);                                                                      \
        if (s_ != VA_STATUS_SUCCESS) {                                                             \
            snprintf(fail_reason, sizeof fail_reason, "%s: %s", #call, vaErrorStr(s_));            \
            return -1;                                                                             \
        }                                                                                          \
    } while (0)
#define TRY(expr)                                                                                  \
    do {                                                                                           \
        if ((expr) < 0)                                                                            \
            return -1;                                                                             \
    } while (0)

static void die(const char *what)
{
    fprintf(stderr, "%s\n", what);
    exit(2);
}

// One intra H.264 frame of the DECODED colour.
static AVPacket *encode_stream(void)
{
    const AVCodec *codec = avcodec_find_encoder_by_name("libx264");
    if (!codec)
        die("libx264 missing");
    AVCodecContext *c = avcodec_alloc_context3(codec);
    c->width = W;
    c->height = H;
    c->pix_fmt = AV_PIX_FMT_YUV420P;
    c->time_base = (AVRational){1, 30};
    c->gop_size = 1;
    av_opt_set(c->priv_data, "preset", "ultrafast", 0);
    av_opt_set(c->priv_data, "qp", "10", 0); // qp 0 would be lossless High 4:4:4
    if (avcodec_open2(c, codec, NULL) < 0)
        die("libx264 open");
    AVFrame *f = av_frame_alloc();
    f->format = c->pix_fmt;
    f->width = W;
    f->height = H;
    av_frame_get_buffer(f, 0);
    memset(f->data[0], DECODED.y, (size_t)f->linesize[0] * H);
    memset(f->data[1], DECODED.u, (size_t)f->linesize[1] * H / 2);
    memset(f->data[2], DECODED.v, (size_t)f->linesize[2] * H / 2);
    AVPacket *p = av_packet_alloc();
    if (avcodec_send_frame(c, f) < 0 || avcodec_send_frame(c, NULL) < 0 || avcodec_receive_packet(c, p) < 0)
        die("libx264 encode");
    av_frame_free(&f);
    avcodec_free_context(&c);
    return p;
}

static enum AVPixelFormat pick_vaapi(AVCodecContext *c, const enum AVPixelFormat *formats)
{
    (void)c;
    for (; *formats != AV_PIX_FMT_NONE; formats++)
        if (*formats == AV_PIX_FMT_VAAPI)
            return *formats;
    return AV_PIX_FMT_NONE;
}

// Decodes the stream onto a pool surface; the decoder and frame keep it alive.
struct decoded {
    AVCodecContext *c;
    AVFrame *f;
    VASurfaceID s;
};
static int decode(struct decoded *d)
{
    d->c = avcodec_alloc_context3(avcodec_find_decoder(AV_CODEC_ID_H264));
    d->c->hw_device_ctx = av_buffer_ref(device);
    d->c->get_format = pick_vaapi;
    d->f = av_frame_alloc();
    if (avcodec_open2(d->c, NULL, NULL) < 0 || avcodec_send_packet(d->c, stream) < 0 || avcodec_send_packet(d->c, NULL) < 0
        || avcodec_receive_frame(d->c, d->f) < 0 || d->f->format != AV_PIX_FMT_VAAPI) {
        snprintf(fail_reason, sizeof fail_reason, "hardware decode");
        return -1;
    }
    d->s = (VASurfaceID)(uintptr_t)d->f->data[3];
    return 0;
}
static void release(struct decoded *d)
{
    av_frame_free(&d->f);
    avcodec_free_context(&d->c);
}
// Decodes the stream again; the pool has to hand back the same surface for the case to mean anything.
static int redecode(struct decoded *d)
{
    av_frame_unref(d->f);
    avcodec_flush_buffers(d->c);
    if (avcodec_send_packet(d->c, stream) < 0 || avcodec_send_packet(d->c, NULL) < 0 || avcodec_receive_frame(d->c, d->f) < 0) {
        snprintf(fail_reason, sizeof fail_reason, "second decode");
        return -1;
    }
    if ((VASurfaceID)(uintptr_t)d->f->data[3] != d->s) {
        snprintf(fail_reason, sizeof fail_reason, "second decode landed on another surface");
        return -1;
    }
    return 0;
}

static int fresh(VASurfaceID *s)
{
    CHECK(vaCreateSurfaces(dpy, VA_RT_FORMAT_YUV420, W, H, s, 1, NULL, 0));
    return 0;
}

static int put(VASurfaceID s, struct yuv c)
{
    VAImageFormat format = {.fourcc = VA_FOURCC_NV12, .byte_order = VA_LSB_FIRST, .bits_per_pixel = 12};
    VAImage image;
    CHECK(vaCreateImage(dpy, &format, W, H, &image));
    unsigned char *p;
    CHECK(vaMapBuffer(dpy, image.buf, (void **)&p));
    for (int y = 0; y < H; y++)
        memset(p + image.offsets[0] + (size_t)y * image.pitches[0], c.y, W);
    for (int y = 0; y < H / 2; y++)
        for (int x = 0; x < W / 2; x++) {
            p[image.offsets[1] + (size_t)y * image.pitches[1] + 2 * x] = c.u;
            p[image.offsets[1] + (size_t)y * image.pitches[1] + 2 * x + 1] = c.v;
        }
    CHECK(vaUnmapBuffer(dpy, image.buf));
    VAStatus status = vaPutImage(dpy, s, image.image_id, 0, 0, W, H, 0, 0, W, H);
    vaDestroyImage(dpy, image.image_id);
    CHECK(status);
    return 0;
}

// VideoProc copy of `src` into `dst`.
static int process(VADisplay va, VASurfaceID src, VASurfaceID dst)
{
    VAConfigID config;
    VAContextID context;
    VABufferID buffer;
    CHECK(vaCreateConfig(va, VAProfileNone, VAEntrypointVideoProc, NULL, 0, &config));
    CHECK(vaCreateContext(va, config, W, H, VA_PROGRESSIVE, &dst, 1, &context));
    VAProcPipelineParameterBuffer pipe = {.surface = src, .output_background_color = 0xff000000};
    CHECK(vaCreateBuffer(va, context, VAProcPipelineParameterBufferType, sizeof pipe, 1, &pipe, &buffer));
    CHECK(vaBeginPicture(va, context, dst));
    CHECK(vaRenderPicture(va, context, &buffer, 1));
    CHECK(vaEndPicture(va, context));
    CHECK(vaSyncSurface(va, dst));
    CHECK(vaDestroyBuffer(va, buffer));
    vaDestroyContext(va, context);
    vaDestroyConfig(va, config);
    return 0;
}

static int processed_colour(VASurfaceID dst)
{
    VASurfaceID src;
    TRY(fresh(&src));
    TRY(put(src, PROCESSED));
    int r = process(dpy, src, dst);
    vaDestroySurfaces(dpy, &src, 1);
    return r;
}

static int means(VAImage *image, double m[3])
{
    unsigned char *p;
    CHECK(vaMapBuffer(dpy, image->buf, (void **)&p));
    double sum[3] = {0};
    for (int y = 0; y < H; y++)
        for (int x = 0; x < W; x++)
            sum[0] += p[image->offsets[0] + (size_t)y * image->pitches[0] + x];
    for (int y = 0; y < H / 2; y++)
        for (int x = 0; x < W / 2; x++) {
            sum[1] += p[image->offsets[1] + (size_t)y * image->pitches[1] + 2 * x];
            sum[2] += p[image->offsets[1] + (size_t)y * image->pitches[1] + 2 * x + 1];
        }
    CHECK(vaUnmapBuffer(dpy, image->buf));
    m[0] = sum[0] / (W * H);
    m[1] = sum[1] / (W * H / 4);
    m[2] = sum[2] / (W * H / 4);
    return 0;
}

static int compare(const char *how, double m[3], struct yuv want)
{
    if (abs((int)(m[0] + 0.5) - want.y) > 2 || abs((int)(m[1] + 0.5) - want.u) > 2 || abs((int)(m[2] + 0.5) - want.v) > 2) {
        snprintf(fail_reason, sizeof fail_reason, "%s reads %.0f/%.0f/%.0f, want %d/%d/%d", how, m[0], m[1], m[2], want.y,
                 want.u, want.v);
        return -1;
    }
    return 0;
}

// Every reader sees `want`: vaGetImage, vaDeriveImage, and a VideoProc copy (the path encode takes).
static int expect(VASurfaceID s, struct yuv want)
{
    VAImageFormat format = {.fourcc = VA_FOURCC_NV12, .byte_order = VA_LSB_FIRST, .bits_per_pixel = 12};
    VAImage image;
    double m[3];
    CHECK(vaSyncSurface(dpy, s));
    CHECK(vaCreateImage(dpy, &format, W, H, &image));
    VAStatus status = vaGetImage(dpy, s, 0, 0, W, H, image.image_id);
    int r = status == VA_STATUS_SUCCESS ? means(&image, m) : -1;
    vaDestroyImage(dpy, image.image_id);
    CHECK(status);
    TRY(r);
    TRY(compare("vaGetImage", m, want));

    status = vaDeriveImage(dpy, s, &image);
    if (status == VA_STATUS_SUCCESS) {
        r = means(&image, m);
        vaDestroyImage(dpy, image.image_id);
        TRY(r);
        TRY(compare("vaDeriveImage", m, want));
    } else if (status != VA_STATUS_ERROR_OPERATION_FAILED && status != VA_STATUS_ERROR_UNIMPLEMENTED) CHECK(status);

    VASurfaceID copy;
    TRY(fresh(&copy));
    r = process(dpy, s, copy);
    if (r == 0) {
        CHECK(vaCreateImage(dpy, &format, W, H, &image));
        status = vaGetImage(dpy, copy, 0, 0, W, H, image.image_id);
        r = status == VA_STATUS_SUCCESS ? means(&image, m) : -1;
        vaDestroyImage(dpy, image.image_id);
        CHECK(status);
    }
    vaDestroySurfaces(dpy, &copy, 1);
    TRY(r);
    return compare("VideoProc", m, want);
}

// ---- export and EGL write --------------------------------------------------------------------

static EGLDisplay egl;
static PFNGLEGLIMAGETARGETTEXTURE2DOESPROC image_texture;
static GLuint rgb_program;

static int export_surface(VASurfaceID s, uint32_t flags, VADRMPRIMESurfaceDescriptor *desc)
{
    CHECK(vaExportSurfaceHandle(dpy, s, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2, flags | VA_EXPORT_SURFACE_SEPARATE_LAYERS, desc));
    return 0;
}
static void close_export(VADRMPRIMESurfaceDescriptor *desc)
{
    for (unsigned i = 0; i < desc->num_objects; i++)
        close(desc->objects[i].fd);
}

// Clears both exported layers to `c` and waits for GL to finish.
static int write_export(VADRMPRIMESurfaceDescriptor *desc, struct yuv c)
{
    VADRMPRIMESurfaceDescriptor separate;
    if (desc->fourcc == VA_FOURCC_NV12 && desc->num_layers == 1 && desc->layers[0].num_planes == 2) {
        separate = *desc;
        separate.num_layers = 2;
        for (unsigned p = 0; p < 2; p++) {
            separate.layers[p].drm_format = p ? VA_FOURCC('R','G','8','8') : VA_FOURCC('R','8',' ',' ');
            separate.layers[p].num_planes = 1;
            separate.layers[p].object_index[0] = desc->layers[0].object_index[p];
            separate.layers[p].offset[0] = desc->layers[0].offset[p];
            separate.layers[p].pitch[0] = desc->layers[0].pitch[p];
        }
        desc = &separate;
    }
    for (unsigned l = 0; l < desc->num_layers; l++) {
        int w = l ? W / 2 : W, h = l ? H / 2 : H;
        int object = desc->layers[l].object_index[0];
        EGLAttrib attrs[] = {EGL_WIDTH, w, EGL_HEIGHT, h, EGL_LINUX_DRM_FOURCC_EXT, desc->layers[l].drm_format,
                             EGL_DMA_BUF_PLANE0_FD_EXT, desc->objects[object].fd,
                             EGL_DMA_BUF_PLANE0_OFFSET_EXT, desc->layers[l].offset[0],
                             EGL_DMA_BUF_PLANE0_PITCH_EXT, desc->layers[l].pitch[0],
                             EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, (uint32_t)desc->objects[object].drm_format_modifier,
                             EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, (uint32_t)(desc->objects[object].drm_format_modifier >> 32),
                             EGL_NONE};
        EGLImage image = eglCreateImage(egl, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
        if (image == EGL_NO_IMAGE) {
            snprintf(fail_reason, sizeof fail_reason, "eglCreateImage layer %u: %#x", l, eglGetError());
            return -1;
        }
        GLuint texture, framebuffer;
        glGenTextures(1, &texture);
        glBindTexture(GL_TEXTURE_2D, texture);
        image_texture(GL_TEXTURE_2D, image);
        glGenFramebuffers(1, &framebuffer);
        glBindFramebuffer(GL_FRAMEBUFFER, framebuffer);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, texture, 0);
        if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) {
            snprintf(fail_reason, sizeof fail_reason, "layer %u is not renderable", l);
            return -1;
        }
        glViewport(0, 0, w, h);
        if (l) glClearColor(c.u / 255.0f, c.v / 255.0f, 0, 1);
        else glClearColor(c.y / 255.0f, 0, 0, 1);
        glClear(GL_COLOR_BUFFER_BIT);
        glFinish();
        glDeleteFramebuffers(1, &framebuffer);
        glDeleteTextures(1, &texture);
        eglDestroyImage(egl, image);
    }
    return 0;
}

static void egl_init(const char *path)
{
    int fd = open(path, O_RDWR);
    if (fd < 0)
        die("open device");
    PFNEGLGETPLATFORMDISPLAYEXTPROC platform = (void *)eglGetProcAddress("eglGetPlatformDisplayEXT");
    egl = platform(EGL_PLATFORM_GBM_KHR, gbm_create_device(fd), NULL);
    if (!eglInitialize(egl, NULL, NULL))
        die("eglInitialize");
    eglBindAPI(EGL_OPENGL_ES_API);
    EGLint attrs[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    EGLContext context = eglCreateContext(egl, EGL_NO_CONFIG_KHR, EGL_NO_CONTEXT, attrs);
    if (context == EGL_NO_CONTEXT || !eglMakeCurrent(egl, EGL_NO_SURFACE, EGL_NO_SURFACE, context))
        die("EGL context");
    image_texture = (void *)eglGetProcAddress("glEGLImageTargetTexture2DOES");
}

static void pattern(uint32_t fourcc, int plane, int x, int y, int seed, unsigned char pixel[4])
{
    unsigned char r = 23 + (x * 3 + y * 5 + seed * 17) % 180;
    unsigned char g = 37 + (x * 7 + y * 11 + seed * 29) % 180;
    unsigned char b = 51 + (x * 13 + y * 17 + seed * 43) % 180;
    unsigned char a = 65 + (x * 19 + y * 23 + seed * 59) % 180;
    if (fourcc == VA_FOURCC_NV12) { pixel[0] = r; pixel[1] = plane ? b : 0; pixel[2] = 0; pixel[3] = 255; }
    else { pixel[0] = r; pixel[1] = g; pixel[2] = b; pixel[3] = a; }
}

static void memory_pixel(uint32_t fourcc, const unsigned char rgba[4], unsigned char bytes[4])
{
    if (fourcc == VA_FOURCC_BGRA || fourcc == VA_FOURCC_BGRX) { bytes[0] = rgba[2]; bytes[1] = rgba[1]; bytes[2] = rgba[0]; bytes[3] = rgba[3]; }
    else if (fourcc == VA_FOURCC_ARGB || fourcc == VA_FOURCC_XRGB) { bytes[0] = rgba[3]; bytes[1] = rgba[0]; bytes[2] = rgba[1]; bytes[3] = rgba[2]; }
    else memcpy(bytes, rgba, 4);
}

static int fill_pattern(VAImage *image, int seed)
{
    unsigned char *base;
    CHECK(vaMapBuffer(dpy, image->buf, (void **)&base));
    for (unsigned p = 0; p < image->num_planes; p++) {
        int nv12 = image->format.fourcc == VA_FOURCC_NV12;
        int width = nv12 && p ? (image->width+1)/2 : image->width, height = nv12 && p ? (image->height+1)/2 : image->height;
        int channels = nv12 ? (p ? 2 : 1) : 4;
        for (int y = 0; y < height; y++) for (int x = 0; x < width; x++) {
            unsigned char rgba[4], bytes[4];
            pattern(image->format.fourcc, p, x, y, seed, rgba);
            if (nv12) memcpy(bytes, rgba, 4); else memory_pixel(image->format.fourcc, rgba, bytes);
            memcpy(base + image->offsets[p] + y * image->pitches[p] + x * channels, bytes, channels);
        }
    }
    CHECK(vaUnmapBuffer(dpy, image->buf));
    return 0;
}

static int check_pattern(VADisplay va, VASurfaceID surface, uint32_t fourcc, int seed)
{
    VAImageFormat format = {.fourcc = fourcc, .byte_order = VA_LSB_FIRST};
    VAImage image;
    CHECK(vaCreateImage(va, &format, W, H, &image));
    CHECK(vaGetImage(va, surface, 0, 0, W, H, image.image_id));
    unsigned char *base;
    CHECK(vaMapBuffer(va, image.buf, (void **)&base));
    int bad = 0;
    for (unsigned p = 0; p < image.num_planes; p++) {
        int nv12 = fourcc == VA_FOURCC_NV12;
        int width = nv12 && p ? W / 2 : W, height = nv12 && p ? H / 2 : H;
        int channels = nv12 ? (p ? 2 : 1) : 4;
        for (int y = 0; y < height; y++) for (int x = 0; x < width; x++) {
            unsigned char rgba[4], bytes[4];
            pattern(fourcc, p, x, y, seed, rgba);
            if (nv12) memcpy(bytes, rgba, 4); else memory_pixel(fourcc, rgba, bytes);
            const unsigned char *got=base + image.offsets[p] + y * image.pitches[p] + x * channels;
            if(fourcc==VA_FOURCC_XRGB){if(memcmp(got+1,bytes+1,3))bad=1;}
            else if(fourcc==VA_FOURCC_BGRX||fourcc==VA_FOURCC_RGBX){if(memcmp(got,bytes,3))bad=1;}
            else if(memcmp(got,bytes,channels))bad=1;
        }
    }
    CHECK(vaUnmapBuffer(va, image.buf));
    CHECK(vaDestroyImage(va, image.image_id));
    if (bad) { snprintf(fail_reason, sizeof fail_reason, "GetImage pattern %.4s seed %d", (char *)&fourcc, seed); return -1; }
    return 0;
}

static GLuint sampling_shader(GLenum type, const char *source)
{
    GLuint shader=glCreateShader(type);
    glShaderSource(shader,1,&source,NULL);glCompileShader(shader);
    GLint ok=0;glGetShaderiv(shader,GL_COMPILE_STATUS,&ok);
    if(!ok){char log[160]={0};glGetShaderInfoLog(shader,sizeof log,NULL,log);snprintf(fail_reason,sizeof fail_reason,"RGB sampling shader: %s",log);glDeleteShader(shader);return 0;}
    return shader;
}

// DMA-BUF import does not promise framebuffer attachment. Sample the declared RGB
// format unchanged; only our own RGBA texture must be renderable. No channel alias.
static int sample_rgb(EGLImage image, int w, int h, unsigned char *pixels)
{
    GLuint source=0,color=0,fbo=0;int result=-1;
    glActiveTexture(GL_TEXTURE0);glGenTextures(1,&source);glBindTexture(GL_TEXTURE_EXTERNAL_OES,source);
    image_texture(GL_TEXTURE_EXTERNAL_OES,image);
    GLenum error=glGetError();
    if(error!=GL_NO_ERROR){snprintf(fail_reason,sizeof fail_reason,"RGB external image binding GL error %#x",error);goto done;}
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES,GL_TEXTURE_MIN_FILTER,GL_NEAREST);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES,GL_TEXTURE_MAG_FILTER,GL_NEAREST);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES,GL_TEXTURE_WRAP_S,GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_EXTERNAL_OES,GL_TEXTURE_WRAP_T,GL_CLAMP_TO_EDGE);
    if(!rgb_program){
        GLuint vertex=sampling_shader(GL_VERTEX_SHADER,"attribute vec2 position; varying mediump vec2 uv; void main(){uv=position*0.5+0.5;gl_Position=vec4(position,0.0,1.0);}");
        GLuint fragment=sampling_shader(GL_FRAGMENT_SHADER,"#extension GL_OES_EGL_image_external : require\nprecision mediump float; varying mediump vec2 uv; uniform samplerExternalOES source; void main(){gl_FragColor=texture2D(source,uv);}");
        if(!vertex||!fragment){if(vertex)glDeleteShader(vertex);if(fragment)glDeleteShader(fragment);goto done;}
        rgb_program=glCreateProgram();glAttachShader(rgb_program,vertex);glAttachShader(rgb_program,fragment);glBindAttribLocation(rgb_program,0,"position");glLinkProgram(rgb_program);
        glDeleteShader(vertex);glDeleteShader(fragment);
        GLint ok=0;glGetProgramiv(rgb_program,GL_LINK_STATUS,&ok);
        if(!ok){char log[160]={0};glGetProgramInfoLog(rgb_program,sizeof log,NULL,log);snprintf(fail_reason,sizeof fail_reason,"RGB sampling program: %s",log);glDeleteProgram(rgb_program);rgb_program=0;goto done;}
    }
    glGenTextures(1,&color);glBindTexture(GL_TEXTURE_2D,color);
    glTexParameteri(GL_TEXTURE_2D,GL_TEXTURE_MIN_FILTER,GL_NEAREST);glTexParameteri(GL_TEXTURE_2D,GL_TEXTURE_MAG_FILTER,GL_NEAREST);
    glTexImage2D(GL_TEXTURE_2D,0,GL_RGBA,w,h,0,GL_RGBA,GL_UNSIGNED_BYTE,NULL);
    glGenFramebuffers(1,&fbo);glBindFramebuffer(GL_FRAMEBUFFER,fbo);glFramebufferTexture2D(GL_FRAMEBUFFER,GL_COLOR_ATTACHMENT0,GL_TEXTURE_2D,color,0);
    GLenum status=glCheckFramebufferStatus(GL_FRAMEBUFFER);error=glGetError();
    if(status!=GL_FRAMEBUFFER_COMPLETE||error!=GL_NO_ERROR){snprintf(fail_reason,sizeof fail_reason,"RGB sampling output framebuffer %#x GL error %#x",status,error);goto done;}
    static const GLfloat vertices[]={-1,-1,3,-1,-1,3};
    glViewport(0,0,w,h);glDisable(GL_BLEND);glDisable(GL_SCISSOR_TEST);glDisable(GL_DEPTH_TEST);
    glUseProgram(rgb_program);glUniform1i(glGetUniformLocation(rgb_program,"source"),0);
    glBindBuffer(GL_ARRAY_BUFFER,0);glEnableVertexAttribArray(0);glVertexAttribPointer(0,2,GL_FLOAT,GL_FALSE,0,vertices);glDrawArrays(GL_TRIANGLES,0,3);
    glReadPixels(0,0,w,h,GL_RGBA,GL_UNSIGNED_BYTE,pixels);error=glGetError();
    if(error!=GL_NO_ERROR){snprintf(fail_reason,sizeof fail_reason,"RGB external sampling/readback GL error %#x",error);goto done;}
    result=0;
done:
    glUseProgram(0);glDisableVertexAttribArray(0);glDeleteFramebuffers(1,&fbo);glDeleteTextures(1,&color);glDeleteTextures(1,&source);
    return result;
}

static int check_export_pattern(const VADRMPRIMESurfaceDescriptor *desc, uint32_t fourcc, int seed)
{
    int nv12 = fourcc == VA_FOURCC_NV12;
    unsigned planes = nv12 ? 2 : 1;
    if (desc->num_objects != 1) { snprintf(fail_reason,sizeof fail_reason,"descriptor objects=%u expected one allocation",desc->num_objects); return -1; }
    for (unsigned p = 0; p < planes; p++) {
        unsigned l = desc->num_layers == 1 ? 0 : p, k = desc->num_layers == 1 ? p : 0;
        if (desc->layers[l].object_index[k] != 0) { snprintf(fail_reason,sizeof fail_reason,"plane %u object=%u expected 0",p,desc->layers[l].object_index[k]); return -1; }
        int w = nv12 && p ? (desc->width+1)/2 : desc->width, h = nv12 && p ? (desc->height+1)/2 : desc->height;
        uint32_t drm = nv12 ? (p ? VA_FOURCC('R','G','8','8') : VA_FOURCC('R','8',' ',' ')) : desc->layers[0].drm_format;
        if (nv12 && desc->num_layers>1 && desc->layers[l].drm_format!=drm) { snprintf(fail_reason,sizeof fail_reason,"plane %u declared %.4s expected %.4s",p,(char *)&desc->layers[l].drm_format,(char *)&drm); return -1; }
        EGLAttrib attrs[] = {EGL_WIDTH,w,EGL_HEIGHT,h,EGL_LINUX_DRM_FOURCC_EXT,drm,
            EGL_DMA_BUF_PLANE0_FD_EXT,desc->objects[0].fd,
            EGL_DMA_BUF_PLANE0_OFFSET_EXT,desc->layers[l].offset[k],
            EGL_DMA_BUF_PLANE0_PITCH_EXT,desc->layers[l].pitch[k],
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,(uint32_t)desc->objects[0].drm_format_modifier,
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,(uint32_t)(desc->objects[0].drm_format_modifier >> 32),EGL_NONE};
        EGLImage image = eglCreateImage(egl,EGL_NO_CONTEXT,EGL_LINUX_DMA_BUF_EXT,NULL,attrs);
        if (!image) { snprintf(fail_reason,sizeof fail_reason,"EGL import %.4s plane %u view %.4s modifier %#llx offset %u pitch %u: %#x",(char *)&fourcc,p,(char *)&drm,(unsigned long long)desc->objects[0].drm_format_modifier,desc->layers[l].offset[k],desc->layers[l].pitch[k],eglGetError()); return -1; }
        GLuint texture=0,fbo=0;
        unsigned char *pixels = malloc((size_t)w*h*4);
        GLenum error=GL_NO_ERROR;
        if(!nv12){
            if(sample_rgb(image,w,h,pixels)!=0){free(pixels);eglDestroyImage(egl,image);return -1;}
        }else{
            glGenTextures(1,&texture); glBindTexture(GL_TEXTURE_2D,texture); image_texture(GL_TEXTURE_2D,image);
            error=glGetError();
            if(error!=GL_NO_ERROR){snprintf(fail_reason,sizeof fail_reason,"EGL plane %u 2D image binding GL error %#x",p,error);free(pixels);glDeleteTextures(1,&texture);eglDestroyImage(egl,image);return -1;}
            glGenFramebuffers(1,&fbo); glBindFramebuffer(GL_FRAMEBUFFER,fbo); glFramebufferTexture2D(GL_FRAMEBUFFER,GL_COLOR_ATTACHMENT0,GL_TEXTURE_2D,texture,0);
            GLenum framebuffer_status = glCheckFramebufferStatus(GL_FRAMEBUFFER);
            if (framebuffer_status != GL_FRAMEBUFFER_COMPLETE) { snprintf(fail_reason,sizeof fail_reason,"EGL plane %u framebuffer %#x GL error %#x",p,framebuffer_status,glGetError()); free(pixels);glDeleteFramebuffers(1,&fbo); glDeleteTextures(1,&texture); eglDestroyImage(egl,image); return -1; }
            glReadPixels(0,0,w,h,GL_RGBA,GL_UNSIGNED_BYTE,pixels);
            error=glGetError();
        }
        int bad = error != GL_NO_ERROR;
        if (bad) snprintf(fail_reason,sizeof fail_reason,"EGL read %.4s plane %u seed %d GL error %#x",(char *)&fourcc,p,seed,error);
        for (int y = 0; y < h; y++) for (int x = 0; x < w; x++) {
            unsigned char want[4]; pattern(fourcc,p,x,y,seed,want);
            if (!nv12 && (fourcc == VA_FOURCC_BGRX || fourcc == VA_FOURCC_RGBX || fourcc == VA_FOURCC_XRGB)) want[3] = 255;
            unsigned char *got = pixels+((size_t)y*w+x)*4;
            if (!bad && memcmp(got,want,nv12 ? (p ? 2 : 1) : 4)) { snprintf(fail_reason,sizeof fail_reason,"EGL %.4s plane %u seed %d pixel %d,%d got %u,%u,%u,%u expected %u,%u,%u,%u",(char *)&fourcc,p,seed,x,y,got[0],got[1],got[2],got[3],want[0],want[1],want[2],want[3]); bad=1; }
        }
        free(pixels); glDeleteFramebuffers(1,&fbo); glDeleteTextures(1,&texture); eglDestroyImage(egl,image);
        if (bad) return -1;
    }
    return 0;
}

static int odd_chroma_extent(void)
{
    VASurfaceID s; CHECK(vaCreateSurfaces(dpy,VA_RT_FORMAT_YUV420,254,126,&s,1,NULL,0));
    VAImage image; CHECK(vaDeriveImage(dpy,s,&image)); TRY(fill_pattern(&image,0)); CHECK(vaSyncSurface(dpy,s));
    VADRMPRIMESurfaceDescriptor desc;
    CHECK(vaExportSurfaceHandle(dpy,s,VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,VA_EXPORT_SURFACE_READ_ONLY|VA_EXPORT_SURFACE_SEPARATE_LAYERS,&desc));
    TRY(check_export_pattern(&desc,VA_FOURCC_NV12,0));
    TRY(fill_pattern(&image,1)); CHECK(vaSyncSurface(dpy,s)); TRY(check_export_pattern(&desc,VA_FOURCC_NV12,1));
    CHECK(vaDestroyImage(dpy,image.image_id)); close_export(&desc); CHECK(vaDestroySurfaces(dpy,&s,1));
    return 0;
}

static VADisplay independent;
// Alpha-first RGB keeps its actual BA24/BX24 descriptor. Read each generation
// through the original exported fd, never through the producer's CPU picture.
static int check_export_content(const VADRMPRIMESurfaceDescriptor *desc, uint32_t fourcc, int seed)
{
    if(fourcc!=VA_FOURCC_ARGB&&fourcc!=VA_FOURCC_XRGB)return check_export_pattern(desc,fourcc,seed);
    uint32_t drm=fourcc==VA_FOURCC_ARGB?VA_FOURCC('B','A','2','4'):VA_FOURCC('B','X','2','4');
    if(desc->fourcc!=fourcc||desc->width!=W||desc->height!=H||desc->num_objects!=1||desc->num_layers!=1||desc->layers[0].num_planes!=1||desc->layers[0].object_index[0]!=0||desc->layers[0].drm_format!=drm){snprintf(fail_reason,sizeof fail_reason,"alpha-first descriptor %.4s does not preserve its declared allocation/format",(char *)&fourcc);return -1;}
    VASurfaceAttrib attrs[]={
        {.type=VASurfaceAttribMemoryType,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypeInteger,.value.i=VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}},
        {.type=VASurfaceAttribExternalBufferDescriptor,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypePointer,.value.p=(void *)desc}}};
    VASurfaceID imported;
    CHECK(vaCreateSurfaces(independent,VA_RT_FORMAT_RGB32,W,H,&imported,1,attrs,2));
    int result=check_pattern(independent,imported,fourcc,seed);
    if(result==0){
        VASurfaceAttrib pixel={.type=VASurfaceAttribPixelFormat,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypeInteger,.value.i=fourcc}};
        VASurfaceID copy;
        VAStatus status=vaCreateSurfaces(independent,VA_RT_FORMAT_RGB32,W,H,&copy,1,&pixel,1);
        if(status!=VA_STATUS_SUCCESS){snprintf(fail_reason,sizeof fail_reason,"alpha-first VPP destination: %s",vaErrorStr(status));result=-1;}
        else{
            result=process(independent,imported,copy);
            if(result==0)result=check_pattern(independent,copy,fourcc,seed);
            CHECK(vaDestroySurfaces(independent,&copy,1));
        }
    }
    CHECK(vaDestroySurfaces(independent,&imported,1));
    return result;
}

static int export_patterns(void)
{
    puts("OBSERVATION known NVIDIA615 BA24/BX24 modifier 0x0300000000606010: external_only=0, Texture2D/FBO GL_OUT_OF_MEMORY and external-texture shader consumption GL_OUT_OF_MEMORY; not retried, not a VA contract result");
    uint32_t formats[] = {VA_FOURCC_NV12,VA_FOURCC_BGRA,VA_FOURCC_BGRX,VA_FOURCC_RGBA,VA_FOURCC_RGBX,VA_FOURCC_ARGB,VA_FOURCC_XRGB};
    for (unsigned f = 0; f < sizeof formats/sizeof *formats; f++) for (int rw = 0; rw < 2; rw++) for (int composed = 0; composed < 2; composed++) {
        uint32_t fourcc = formats[f], rt = fourcc == VA_FOURCC_NV12 ? VA_RT_FORMAT_YUV420 : VA_RT_FORMAT_RGB32;
        snprintf(case_detail,sizeof case_detail,"fourcc=%.4s access=%s layers=%s",(char *)&fourcc,rw?"RW":"RO",composed?"COMPOSED":"SEPARATE");
        VASurfaceAttrib pixel = {.type=VASurfaceAttribPixelFormat,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypeInteger,.value.i=fourcc}};
        VASurfaceID surface;
        CHECK(vaCreateSurfaces(dpy,rt,W,H,&surface,1,&pixel,1));
        VAImage derived;
        CHECK(vaDeriveImage(dpy,surface,&derived));
        void *mapped;
        CHECK(vaMapBuffer(dpy,derived.buf,&mapped));
        VASurfaceStatus status;
        CHECK(vaQuerySurfaceStatus(dpy,surface,&status));
        if (status != VASurfaceRendering) { snprintf(fail_reason,sizeof fail_reason,"mapped query status=%d expected rendering",status); return -1; }
        VAStatus sync_status=vaSyncSurface(dpy,surface),destroy_status=vaDestroyImage(dpy,derived.image_id);
        if (sync_status != VA_STATUS_ERROR_SURFACE_BUSY || destroy_status == VA_STATUS_SUCCESS) { snprintf(fail_reason,sizeof fail_reason,"mapped sync=%s destroy-image=%s",vaErrorStr(sync_status),vaErrorStr(destroy_status)); return -1; }
        CHECK(vaUnmapBuffer(dpy,derived.buf));
        TRY(fill_pattern(&derived,0));
        VAStatus surface_destroy=vaDestroySurfaces(dpy,&surface,1);
        if (surface_destroy != VA_STATUS_ERROR_SURFACE_BUSY) { snprintf(fail_reason,sizeof fail_reason,"live derived destroy-surface=%s expected busy",vaErrorStr(surface_destroy)); return -1; }
        if (rw) CHECK(vaDestroyImage(dpy,derived.image_id));
        CHECK(vaSyncSurface(dpy,surface));
        VADRMPRIMESurfaceDescriptor desc;
        unsigned flags = (rw ? VA_EXPORT_SURFACE_READ_WRITE : VA_EXPORT_SURFACE_READ_ONLY) | (composed ? VA_EXPORT_SURFACE_COMPOSED_LAYERS : VA_EXPORT_SURFACE_SEPARATE_LAYERS);
        CHECK(vaExportSurfaceHandle(dpy,surface,VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,flags,&desc));
        TRY(check_export_content(&desc,fourcc,0));
        if (rw) TRY(check_pattern(dpy,surface,fourcc,0));
        if (rw) {
            VAImage unavailable;
            if (vaDeriveImage(dpy,surface,&unavailable) == VA_STATUS_SUCCESS) { vaDestroyImage(dpy,unavailable.image_id); snprintf(fail_reason,sizeof fail_reason,"GPU derive returned a nonshared image"); return -1; }
        }
        if (!rw) {
            VADRMPRIMESurfaceDescriptor denied;
            VAStatus access_status=vaExportSurfaceHandle(dpy,surface,VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,VA_EXPORT_SURFACE_READ_WRITE,&denied);
            if (access_status != VA_STATUS_ERROR_SURFACE_BUSY) { if (access_status == VA_STATUS_SUCCESS) close_export(&denied); snprintf(fail_reason,sizeof fail_reason,"live derived RW export=%s expected busy",vaErrorStr(access_status)); return -1; }
            TRY(fill_pattern(&derived,1));
            CHECK(vaSyncSurface(dpy,surface));
            // No second export: the original fd must reflect the latest CPU picture.
            TRY(check_export_content(&desc,fourcc,1));
            CHECK(vaDestroyImage(dpy,derived.image_id));
            VAImageFormat image_format = {.fourcc=fourcc,.byte_order=VA_LSB_FIRST};
            VAImage replacement;
            CHECK(vaCreateImage(dpy,&image_format,W,H,&replacement));
            TRY(fill_pattern(&replacement,2));
            CHECK(vaPutImage(dpy,surface,replacement.image_id,0,0,W,H,0,0,W,H));
            CHECK(vaDestroyImage(dpy,replacement.image_id));
            CHECK(vaSyncSurface(dpy,surface));
            TRY(check_export_content(&desc,fourcc,2));
        }
        VASurfaceAttrib attrs[] = {
            {.type=VASurfaceAttribMemoryType,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypeInteger,.value.i=VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}},
            {.type=VASurfaceAttribExternalBufferDescriptor,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypePointer,.value.p=&desc}}};
        VASurfaceID imported;
        CHECK(vaCreateSurfaces(independent,rt,W,H,&imported,1,attrs,2));
        close_export(&desc);
        CHECK(vaDestroySurfaces(dpy,&surface,1));
        TRY(check_pattern(independent,imported,fourcc,rw ? 0 : 2));
        VADRMPRIMESurfaceDescriptor again;
        CHECK(vaExportSurfaceHandle(independent,imported,VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,&again));
        CHECK(vaDestroySurfaces(independent,&imported,1));
        TRY(check_export_content(&again,fourcc,rw ? 0 : 2));
        close_export(&again);
    }
    // Writable composed exports must keep external writes authoritative over the old CPU upload.
    VASurfaceID surface; TRY(fresh(&surface)); TRY(put(surface,PUT));
    VADRMPRIMESurfaceDescriptor desc;
    CHECK(vaExportSurfaceHandle(dpy,surface,VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,VA_EXPORT_SURFACE_READ_WRITE | VA_EXPORT_SURFACE_COMPOSED_LAYERS,&desc));
    TRY(write_export(&desc,WRITTEN)); TRY(expect(surface,WRITTEN));
    close_export(&desc); CHECK(vaDestroySurfaces(dpy,&surface,1));
    return 0;
}


static int shared_images(void)
{
    VASurfaceID source, target;
    TRY(fresh(&source)); TRY(fresh(&target)); TRY(put(source,PUT));
    VAImage image;
    CHECK(vaDeriveImage(dpy,target,&image));
    if (vaGetImage(dpy,target,0,0,W,H,image.image_id) != VA_STATUS_ERROR_SURFACE_BUSY || vaPutImage(dpy,target,image.image_id,0,0,W,H,0,0,W,H) != VA_STATUS_ERROR_SURFACE_BUSY) return -1;
    CHECK(vaGetImage(dpy,source,0,0,W,H,image.image_id));
    double value[3]; TRY(means(&image,value)); TRY(compare("GetImage into derived CPU storage",value,PUT));
    CHECK(vaPutImage(dpy,source,image.image_id,0,0,W,H,0,0,W,H));
    TRY(processed_colour(source));
    CHECK(vaGetImage(dpy,source,0,0,W,H,image.image_id));
    TRY(means(&image,value)); TRY(compare("GPU readback into derived CPU storage",value,PROCESSED));
    CHECK(vaDestroyImage(dpy,image.image_id));
    TRY(expect(target,PROCESSED));
    CHECK(vaDestroySurfaces(dpy,&source,1)); CHECK(vaDestroySurfaces(dpy,&target,1));
    return 0;
}
// ---- cases -----------------------------------------------------------------------------------

static int put_only(void)
{
    VASurfaceID s;
    TRY(fresh(&s));
    int r = put(s, PUT) < 0 ? -1 : expect(s, PUT);
    vaDestroySurfaces(dpy, &s, 1);
    return r;
}

static int decode_then_put(void)
{
    struct decoded d;
    int r = decode(&d);
    if (r == 0)
        r = put(d.s, PUT) < 0 ? -1 : expect(d.s, PUT);
    release(&d);
    return r;
}

static int put_then_decode(void)
{
    struct decoded d;
    TRY(decode(&d));
    // A second decode onto the same pool surface after an upload.
    int r = put(d.s, PUT);
    if (r == 0)
        r = redecode(&d) < 0 ? -1 : expect(d.s, DECODED);
    release(&d);
    return r;
}

static int processed_then_put(void)
{
    VASurfaceID s;
    TRY(fresh(&s));
    int r = processed_colour(s);
    if (r == 0)
        r = put(s, PUT) < 0 ? -1 : expect(s, PUT);
    vaDestroySurfaces(dpy, &s, 1);
    return r;
}

static int decode_then_processed(void)
{
    struct decoded d;
    int r = decode(&d);
    if (r == 0)
        r = processed_colour(d.s) < 0 ? -1 : expect(d.s, PROCESSED);
    release(&d);
    return r;
}

static int put_then_processed(void)
{
    VASurfaceID s;
    TRY(fresh(&s));
    int r = put(s, PUT);
    if (r == 0)
        r = processed_colour(s) < 0 ? -1 : expect(s, PROCESSED);
    vaDestroySurfaces(dpy, &s, 1);
    return r;
}

static int processed_then_decode(void)
{
    struct decoded d;
    TRY(decode(&d));
    int r = processed_colour(d.s);
    if (r == 0)
        r = redecode(&d) < 0 ? -1 : expect(d.s, DECODED);
    release(&d);
    return r;
}

static int processed_then_written(void)
{
    VASurfaceID s;
    VADRMPRIMESurfaceDescriptor desc;
    TRY(fresh(&s));
    int r = processed_colour(s);
    if (r == 0 && (r = export_surface(s, VA_EXPORT_SURFACE_WRITE_ONLY, &desc)) == 0) {
        r = write_export(&desc, WRITTEN) < 0 ? -1 : expect(s, WRITTEN);
        close_export(&desc);
    }
    vaDestroySurfaces(dpy, &s, 1);
    return r;
}

static int put_then_read_write_export(void)
{
    VASurfaceID s;
    VADRMPRIMESurfaceDescriptor desc;
    TRY(fresh(&s));
    int r = put(s, PUT);
    if (r == 0 && (r = export_surface(s, VA_EXPORT_SURFACE_READ_WRITE, &desc)) == 0) {
        // The export shows the upload, and a write through it then replaces it.
        r = expect(s, PUT);
        if (r == 0)
            r = write_export(&desc, WRITTEN) < 0 ? -1 : expect(s, WRITTEN);
        close_export(&desc);
    }
    vaDestroySurfaces(dpy, &s, 1);
    return r;
}

static int decode_then_written(void)
{
    struct decoded d;
    VADRMPRIMESurfaceDescriptor desc;
    int r = decode(&d);
    if (r == 0 && (r = export_surface(d.s, VA_EXPORT_SURFACE_WRITE_ONLY, &desc)) == 0) {
        r = write_export(&desc, WRITTEN) < 0 ? -1 : expect(d.s, WRITTEN);
        close_export(&desc);
    }
    release(&d);
    return r;
}

static int written_then_decode(void)
{
    struct decoded d;
    VADRMPRIMESurfaceDescriptor desc;
    TRY(decode(&d));
    int r = export_surface(d.s, VA_EXPORT_SURFACE_WRITE_ONLY, &desc);
    if (r == 0) {
        r = write_export(&desc, WRITTEN);
        close_export(&desc);
    }
    if (r == 0)
        r = redecode(&d) < 0 ? -1 : expect(d.s, DECODED);
    release(&d);
    return r;
}

static int written_then_processed(void)
{
    VASurfaceID s;
    VADRMPRIMESurfaceDescriptor desc;
    TRY(fresh(&s));
    int r = export_surface(s, VA_EXPORT_SURFACE_WRITE_ONLY, &desc);
    if (r == 0) {
        r = write_export(&desc, WRITTEN);
        close_export(&desc);
    }
    if (r == 0)
        r = processed_colour(s) < 0 ? -1 : expect(s, PROCESSED);
    vaDestroySurfaces(dpy, &s, 1);
    return r;
}

static int written_rejects_put(void)
{
    VASurfaceID s;
    VADRMPRIMESurfaceDescriptor desc;
    TRY(fresh(&s));
    int r = export_surface(s, VA_EXPORT_SURFACE_WRITE_ONLY, &desc);
    if (r == 0) {
        r = write_export(&desc, WRITTEN);
        close_export(&desc);
    }
    if (r == 0 && put(s, PUT) == 0) {
        snprintf(fail_reason, sizeof fail_reason, "vaPutImage onto a written export succeeded");
        r = -1;
    }
    if (r == 0)
        r = expect(s, WRITTEN);
    vaDestroySurfaces(dpy, &s, 1);
    return r;
}

int main(int argc, char **argv)
{
    if (argc != 2)
        die("usage: surface_state DEVICE");
    av_log_set_level(AV_LOG_ERROR);
    if (av_hwdevice_ctx_create(&device, AV_HWDEVICE_TYPE_VAAPI, argv[1], NULL, 0) < 0)
        die("VA-API device");
    dpy = ((AVVAAPIDeviceContext *)((AVHWDeviceContext *)device->data)->hwctx)->display;
    egl_init(argv[1]);
    int independent_fd = open(argv[1], O_RDWR);
    int major, minor;
    independent = vaGetDisplayDRM(independent_fd);
    if (!independent || vaInitialize(independent,&major,&minor)) die("independent VA display");
    stream = encode_stream();
    struct {
        const char *name;
        int (*run)(void);
    } cases[] = {
        {"export-patterns-ro-rw-composed-separate", export_patterns},
        {"chroma-odd-width-padded-pitch", odd_chroma_extent},
        {"shared-derived-image-read-write-and-busy", shared_images},
        {"put", put_only},
        {"decode-then-put", decode_then_put},
        {"put-then-decode", put_then_decode},
        {"processed-then-put", processed_then_put},
        {"decode-then-processed", decode_then_processed},
        {"put-then-processed", put_then_processed},
        {"processed-then-decode", processed_then_decode},
        {"processed-then-written", processed_then_written},
        {"put-then-read-write-export-then-written", put_then_read_write_export},
        {"decode-then-written", decode_then_written},
        {"written-then-decode", written_then_decode},
        {"written-then-processed", written_then_processed},
        {"written-rejects-put", written_rejects_put},
    };
    for (size_t i = 0; i < sizeof cases / sizeof *cases; i++) {
        fail_reason[0] = 0;
        case_detail[0] = 0;
        if (cases[i].run() == 0) {
            printf("ok %s\n", cases[i].name);
        } else {
            printf("FAIL %s %s %s\n", cases[i].name, case_detail, fail_reason);
            failed = 1;
        }
    }
    glDeleteProgram(rgb_program);
    av_packet_free(&stream);
    vaTerminate(independent);
    close(independent_fd);
    av_buffer_unref(&device);
    return failed;
}
