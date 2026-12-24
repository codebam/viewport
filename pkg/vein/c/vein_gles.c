#define _POSIX_C_SOURCE 200809L
#include "vein_gles.h"

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <GLES3/gl3.h>
#include <drm_fourcc.h>
#include <gbm.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#ifndef EGL_PLATFORM_SURFACELESS_MESA
#define EGL_PLATFORM_SURFACELESS_MESA 0x31DD
#endif
#ifndef EGL_PLATFORM_GBM_MESA
#define EGL_PLATFORM_GBM_MESA 0x31D7
#endif

#ifndef EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT
#define EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT 0x3443
#define EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT 0x3444
#define EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT 0x3445
#define EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT 0x3446
#define EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT 0x3447
#define EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT 0x3448
#define EGL_DMA_BUF_PLANE3_FD_EXT          0x3440
#define EGL_DMA_BUF_PLANE3_OFFSET_EXT      0x3441
#define EGL_DMA_BUF_PLANE3_PITCH_EXT       0x3442
#define EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT 0x3449
#define EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT 0x344A
#endif

#ifndef EGL_GL_TEXTURE_2D_KHR
#define EGL_GL_TEXTURE_2D_KHR 0x30B1
#endif

#define MAX_GLES_CTXS 8u
#define MAX_GLES_FBOS 64u
#define MAX_GLES_TEXS 1024u

typedef PFNEGLGETPLATFORMDISPLAYEXTPROC   FnEglGetPlatformDisplayEXT;
typedef PFNEGLCREATEIMAGEKHRPROC          FnEglCreateImageKHR;
typedef PFNEGLDESTROYIMAGEKHRPROC         FnEglDestroyImageKHR;
typedef PFNGLEGLIMAGETARGETTEXTURE2DOESPROC FnGlEGLImageTargetTexture2DOES;
typedef EGLBoolean (*FnEglExportDMABUFImageQueryMESA)(EGLDisplay dpy, EGLImageKHR image, int *fourcc, int *num_planes, EGLuint64KHR *modifiers);
typedef EGLBoolean (*FnEglExportDMABUFImageMESA)(EGLDisplay dpy, EGLImageKHR image, int *fds, EGLint *strides, EGLint *offsets);
typedef EGLBoolean (*FnEglQueryDmaBufFormatsEXT)(EGLDisplay dpy, EGLint max_formats, EGLint *formats, EGLint *num_formats);
typedef EGLBoolean (*FnEglQueryDmaBufModifiersEXT)(EGLDisplay dpy, EGLint format, EGLint max_modifiers, EGLuint64KHR *modifiers, EGLBoolean *external_only, EGLint *num_modifiers);

typedef struct {
    GLuint fbo;
    GLuint tex;
    EGLImageKHR egl_image;
    struct gbm_bo *gbm_bo;
    int32_t width;
    int32_t height;
    uint32_t fourcc;
    uint32_t gen;
    uint8_t in_use;
} GlesFboSlot;

typedef struct {
    GLuint tex;
    GLenum target;
    EGLImageKHR egl_image;
    int32_t width;
    int32_t height;
    uint32_t fourcc;
    uint32_t gen;
    uint8_t in_use;
    uint8_t is_external;
} GlesTexSlot;

typedef struct {
    EGLDisplay dpy;
    EGLContext ctx;
    EGLSurface surf;
    struct gbm_device *gbm;
    int32_t gl_major;
    int32_t gl_minor;
    uint32_t gen;
    uint8_t in_use;
    uint8_t has_dmabuf_import;
    uint8_t has_dmabuf_modifiers;
    uint8_t has_dmabuf_export;
    uint8_t has_oes_external;
    uint8_t bg_effects_ok;

    FnEglCreateImageKHR             p_eglCreateImageKHR;
    FnEglDestroyImageKHR            p_eglDestroyImageKHR;
    FnGlEGLImageTargetTexture2DOES  p_glEGLImageTargetTexture2DOES;
    FnEglExportDMABUFImageQueryMESA p_eglExportDMABUFImageQueryMESA;
    FnEglExportDMABUFImageMESA      p_eglExportDMABUFImageMESA;
    FnEglQueryDmaBufFormatsEXT      p_eglQueryDmaBufFormatsEXT;
    FnEglQueryDmaBufModifiersEXT    p_eglQueryDmaBufModifiersEXT;

    GLuint vao;

    GLuint prog_solid;
    GLint  u_solid_rect;
    GLint  u_solid_fb;
    GLint  u_solid_color;
    GLint  u_solid_radii;
    GLint  u_solid_alpha;

    GLuint prog_tex;
    GLint  u_tex_dst;
    GLint  u_tex_src;
    GLint  u_tex_fb;
    GLint  u_tex_radii;
    GLint  u_tex_alpha;
    GLint  u_tex_transform;
    GLint  u_tex_opaque;
    GLint  u_tex_sampler;

    GLuint prog_tex_ext;
    GLint  u_ext_dst;
    GLint  u_ext_src;
    GLint  u_ext_fb;
    GLint  u_ext_radii;
    GLint  u_ext_alpha;
    GLint  u_ext_transform;
    GLint  u_ext_opaque;
    GLint  u_ext_sampler;

    GLuint prog_blur;
    GLint  u_blur_sampler;
    GLint  u_blur_dir;
    GLint  u_blur_radius;

    GLuint prog_blur_comp;
    GLint  u_bc_rect;
    GLint  u_bc_fb;
    GLint  u_bc_radii;
    GLint  u_bc_alpha;
    GLint  u_bc_sampler;

    // Reusable quarter-res ping-pong blur FBOs
    GLuint blur_fbo[2];
    GLuint blur_tex[2];
    int32_t blur_w;
    int32_t blur_h;

    GlesFboSlot fbos[MAX_GLES_FBOS];
    GlesTexSlot texs[MAX_GLES_TEXS];
} GlesCtx;

static GlesCtx g_ctxs[MAX_GLES_CTXS];

static uint64_t mk_h(uint32_t gen, uint32_t idx) {
    return ((uint64_t)gen << 32) | (uint64_t)(idx + 1u);
}

static GlesCtx *get_ctx(uint64_t h) {
    if (h == 0u) return NULL;
    uint32_t idx = (uint32_t)(h & 0xFFFFFFFFu);
    uint32_t gen = (uint32_t)(h >> 32);
    if (idx == 0u || idx > MAX_GLES_CTXS) return NULL;
    GlesCtx *c = &g_ctxs[idx - 1u];
    if (!c->in_use || c->gen != gen) return NULL;
    return c;
}

static GlesFboSlot *get_fbo(GlesCtx *c, uint64_t h) {
    if (!c || h == 0u) return NULL;
    uint32_t idx = (uint32_t)(h & 0xFFFFFFFFu);
    uint32_t gen = (uint32_t)(h >> 32);
    if (idx == 0u || idx > MAX_GLES_FBOS) return NULL;
    GlesFboSlot *s = &c->fbos[idx - 1u];
    if (!s->in_use || s->gen != gen) return NULL;
    return s;
}

static GlesTexSlot *get_tex(GlesCtx *c, uint64_t h) {
    if (!c || h == 0u) return NULL;
    uint32_t idx = (uint32_t)(h & 0xFFFFFFFFu);
    uint32_t gen = (uint32_t)(h >> 32);
    if (idx == 0u || idx > MAX_GLES_TEXS) return NULL;
    GlesTexSlot *s = &c->texs[idx - 1u];
    if (!s->in_use || s->gen != gen) return NULL;
    return s;
}

static int ext_has(const char *exts, const char *needle) {
    if (!exts || !needle) return 0;
    size_t nlen = strlen(needle);
    const char *p = exts;
    while ((p = strstr(p, needle)) != NULL) {
        char before = (p == exts) ? ' ' : p[-1];
        char after = p[nlen];
        if ((before == ' ' || before == '\t' || before == '\n') &&
            (after == ' ' || after == '\t' || after == '\n' || after == '\0')) {
            return 1;
        }
        p += nlen;
    }
    return 0;
}

static GLuint compile_shader(GLenum kind, const char *src) {
    GLuint sh = glCreateShader(kind);
    if (!sh) return 0;
    glShaderSource(sh, 1, &src, NULL);
    glCompileShader(sh);
    GLint ok = 0;
    glGetShaderiv(sh, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        glDeleteShader(sh);
        return 0;
    }
    return sh;
}

static GLuint link_program(const char *vs_src, const char *fs_src) {
    GLuint vs = compile_shader(GL_VERTEX_SHADER, vs_src);
    if (!vs) return 0;
    GLuint fs = compile_shader(GL_FRAGMENT_SHADER, fs_src);
    if (!fs) {
        glDeleteShader(vs);
        return 0;
    }
    GLuint prog = glCreateProgram();
    if (!prog) {
        glDeleteShader(vs);
        glDeleteShader(fs);
        return 0;
    }
    glAttachShader(prog, vs);
    glAttachShader(prog, fs);
    glLinkProgram(prog);
    glDeleteShader(vs);
    glDeleteShader(fs);
    GLint ok = 0;
    glGetProgramiv(prog, GL_LINK_STATUS, &ok);
    if (!ok) {
        glDeleteProgram(prog);
        return 0;
    }
    return prog;
}

// Top-left origin pixel space -> NDC (-1..1, -1..1 where y=0 maps to -1 so row 0 in glReadPixels == y=0).
static const char *k_rect_vs =
    "#version 300 es\n"
    "precision highp float;\n"
    "uniform vec4 u_rect;\n"
    "uniform vec2 u_fb;\n"
    "out vec2 v_local;\n"
    "out vec2 v_uv;\n"
    "void main() {\n"
    "    vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));\n"
    "    vec2 px = u_rect.xy + corner * u_rect.zw;\n"
    "    vec2 ndc = (px / max(u_fb, vec2(1.0))) * 2.0 - 1.0;\n"
    "    gl_Position = vec4(ndc, 0.0, 1.0);\n"
    "    v_local = corner * u_rect.zw;\n"
    "    v_uv = corner;\n"
    "}\n";

static const char *k_fullscreen_vs =
    "#version 300 es\n"
    "precision highp float;\n"
    "out vec2 v_uv;\n"
    "void main() {\n"
    "    vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));\n"
    "    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);\n"
    "    v_uv = corner;\n"
    "}\n";

static const char *k_solid_fs =
    "#version 300 es\n"
    "precision highp float;\n"
    "uniform vec4 u_rect;\n"
    "uniform vec4 u_color;\n"
    "uniform vec4 u_radii;\n" // tl, tr, br, bl
    "uniform float u_alpha;\n"
    "in vec2 v_local;\n"
    "in vec2 v_uv;\n"
    "out vec4 out_color;\n"
    "float rounded_sdf(vec2 p, vec2 size, vec4 rad) {\n"
    "    vec2 half_s = size * 0.5;\n"
    "    vec2 q = p - half_s;\n"
    "    float r = (q.x < 0.0)\n"
    "        ? ((q.y < 0.0) ? rad.x : rad.w)\n"
    "        : ((q.y < 0.0) ? rad.y : rad.z);\n"
    "    r = clamp(r, 0.0, min(half_s.x, half_s.y));\n"
    "    vec2 d = abs(q) - (half_s - vec2(r));\n"
    "    return length(max(d, vec2(0.0))) + min(max(d.x, d.y), 0.0) - r;\n"
    "}\n"
    "void main() {\n"
    "    float cov = 1.0;\n"
    "    if (u_radii.x > 0.0 || u_radii.y > 0.0 || u_radii.z > 0.0 || u_radii.w > 0.0) {\n"
    "        float dist = rounded_sdf(v_local, u_rect.zw, u_radii);\n"
    "        cov = clamp(0.5 - dist, 0.0, 1.0);\n"
    "    }\n"
    "    float a = u_alpha * cov;\n"
    "    out_color = vec4(u_color.rgb * u_color.a, u_color.a) * a;\n"
    "}\n";

static const char *k_tex_fs =
    "#version 300 es\n"
    "precision highp float;\n"
    "uniform sampler2D u_tex;\n"
    "uniform vec4 u_rect;\n"
    "uniform vec4 u_src;\n"
    "uniform vec4 u_radii;\n"
    "uniform float u_alpha;\n"
    "uniform int u_transform;\n"
    "uniform int u_opaque;\n"
    "in vec2 v_local;\n"
    "in vec2 v_uv;\n"
    "out vec4 out_color;\n"
    "float rounded_sdf(vec2 p, vec2 size, vec4 rad) {\n"
    "    vec2 half_s = size * 0.5;\n"
    "    vec2 q = p - half_s;\n"
    "    float r = (q.x < 0.0)\n"
    "        ? ((q.y < 0.0) ? rad.x : rad.w)\n"
    "        : ((q.y < 0.0) ? rad.y : rad.z);\n"
    "    r = clamp(r, 0.0, min(half_s.x, half_s.y));\n"
    "    vec2 d = abs(q) - (half_s - vec2(r));\n"
    "    return length(max(d, vec2(0.0))) + min(max(d.x, d.y), 0.0) - r;\n"
    "}\n"
    "vec2 apply_tf(vec2 uv, int tf) {\n"
    "    if (tf == 1) return vec2(1.0 - uv.y, uv.x);\n"
    "    if (tf == 2) return vec2(1.0 - uv.x, 1.0 - uv.y);\n"
    "    if (tf == 3) return vec2(uv.y, 1.0 - uv.x);\n"
    "    if (tf == 4) return vec2(1.0 - uv.x, uv.y);\n"
    "    if (tf == 5) return vec2(uv.y, uv.x);\n"
    "    if (tf == 6) return vec2(uv.x, 1.0 - uv.y);\n"
    "    if (tf == 7) return vec2(1.0 - uv.y, 1.0 - uv.x);\n"
    "    return uv;\n"
    "}\n"
    "void main() {\n"
    "    vec2 tuv = u_src.xy + apply_tf(v_uv, u_transform) * u_src.zw;\n"
    "    vec4 texel = texture(u_tex, tuv);\n"
    "    if (u_opaque != 0) texel.a = 1.0;\n"
    "    float cov = 1.0;\n"
    "    if (u_radii.x > 0.0 || u_radii.y > 0.0 || u_radii.z > 0.0 || u_radii.w > 0.0) {\n"
    "        float dist = rounded_sdf(v_local, u_rect.zw, u_radii);\n"
    "        cov = clamp(0.5 - dist, 0.0, 1.0);\n"
    "    }\n"
    "    out_color = texel * (u_alpha * cov);\n"
    "}\n";

static const char *k_tex_ext_fs =
    "#version 300 es\n"
    "#extension GL_OES_EGL_image_external_essl3 : require\n"
    "precision highp float;\n"
    "uniform samplerExternalOES u_tex;\n"
    "uniform vec4 u_rect;\n"
    "uniform vec4 u_src;\n"
    "uniform vec4 u_radii;\n"
    "uniform float u_alpha;\n"
    "uniform int u_transform;\n"
    "uniform int u_opaque;\n"
    "in vec2 v_local;\n"
    "in vec2 v_uv;\n"
    "out vec4 out_color;\n"
    "float rounded_sdf(vec2 p, vec2 size, vec4 rad) {\n"
    "    vec2 half_s = size * 0.5;\n"
    "    vec2 q = p - half_s;\n"
    "    float r = (q.x < 0.0)\n"
    "        ? ((q.y < 0.0) ? rad.x : rad.w)\n"
    "        : ((q.y < 0.0) ? rad.y : rad.z);\n"
    "    r = clamp(r, 0.0, min(half_s.x, half_s.y));\n"
    "    vec2 d = abs(q) - (half_s - vec2(r));\n"
    "    return length(max(d, vec2(0.0))) + min(max(d.x, d.y), 0.0) - r;\n"
    "}\n"
    "vec2 apply_tf(vec2 uv, int tf) {\n"
    "    if (tf == 1) return vec2(1.0 - uv.y, uv.x);\n"
    "    if (tf == 2) return vec2(1.0 - uv.x, 1.0 - uv.y);\n"
    "    if (tf == 3) return vec2(uv.y, 1.0 - uv.x);\n"
    "    if (tf == 4) return vec2(1.0 - uv.x, uv.y);\n"
    "    if (tf == 5) return vec2(uv.y, uv.x);\n"
    "    if (tf == 6) return vec2(uv.x, 1.0 - uv.y);\n"
    "    if (tf == 7) return vec2(1.0 - uv.y, 1.0 - uv.x);\n"
    "    return uv;\n"
    "}\n"
    "void main() {\n"
    "    vec2 tuv = u_src.xy + apply_tf(v_uv, u_transform) * u_src.zw;\n"
    "    vec4 texel = texture(u_tex, tuv);\n"
    "    if (u_opaque != 0) texel.a = 1.0;\n"
    "    float cov = 1.0;\n"
    "    if (u_radii.x > 0.0 || u_radii.y > 0.0 || u_radii.z > 0.0 || u_radii.w > 0.0) {\n"
    "        float dist = rounded_sdf(v_local, u_rect.zw, u_radii);\n"
    "        cov = clamp(0.5 - dist, 0.0, 1.0);\n"
    "    }\n"
    "    out_color = texel * (u_alpha * cov);\n"
    "}\n";

// Separable 9-tap Gaussian blur (one axis per pass, run H then V on quarter-res target).
static const char *k_blur_fs =
    "#version 300 es\n"
    "precision highp float;\n"
    "uniform sampler2D u_tex;\n"
    "uniform vec2 u_dir;\n"
    "uniform float u_radius;\n"
    "in vec2 v_uv;\n"
    "out vec4 out_color;\n"
    "void main() {\n"
    "    vec2 texel = u_dir * (u_radius / max(vec2(textureSize(u_tex, 0)), vec2(1.0)));\n"
    "    vec2 edge = vec2(0.5) / max(vec2(textureSize(u_tex, 0)), vec2(1.0));\n"
    "    vec4 sum = texture(u_tex, clamp(v_uv, edge, vec2(1.0) - edge)) * 0.227027;\n"
    "    sum += texture(u_tex, clamp(v_uv + texel * 1.0, edge, vec2(1.0) - edge)) * 0.1945946;\n"
    "    sum += texture(u_tex, clamp(v_uv - texel * 1.0, edge, vec2(1.0) - edge)) * 0.1945946;\n"
    "    sum += texture(u_tex, clamp(v_uv + texel * 2.0, edge, vec2(1.0) - edge)) * 0.1216216;\n"
    "    sum += texture(u_tex, clamp(v_uv - texel * 2.0, edge, vec2(1.0) - edge)) * 0.1216216;\n"
    "    sum += texture(u_tex, clamp(v_uv + texel * 3.0, edge, vec2(1.0) - edge)) * 0.054054;\n"
    "    sum += texture(u_tex, clamp(v_uv - texel * 3.0, edge, vec2(1.0) - edge)) * 0.054054;\n"
    "    sum += texture(u_tex, clamp(v_uv + texel * 4.0, edge, vec2(1.0) - edge)) * 0.016216;\n"
    "    sum += texture(u_tex, clamp(v_uv - texel * 4.0, edge, vec2(1.0) - edge)) * 0.016216;\n"
    "    out_color = sum;\n"
    "}\n";

static const char *k_blur_comp_fs =
    "#version 300 es\n"
    "precision highp float;\n"
    "uniform sampler2D u_tex;\n"
    "uniform vec4 u_rect;\n"
    "uniform vec2 u_fb;\n"
    "uniform vec4 u_radii;\n"
    "uniform float u_alpha;\n"
    "in vec2 v_local;\n"
    "in vec2 v_uv;\n"
    "out vec4 out_color;\n"
    "float rounded_sdf(vec2 p, vec2 size, vec4 rad) {\n"
    "    vec2 half_s = size * 0.5;\n"
    "    vec2 q = p - half_s;\n"
    "    float r = (q.x < 0.0)\n"
    "        ? ((q.y < 0.0) ? rad.x : rad.w)\n"
    "        : ((q.y < 0.0) ? rad.y : rad.z);\n"
    "    r = clamp(r, 0.0, min(half_s.x, half_s.y));\n"
    "    vec2 d = abs(q) - (half_s - vec2(r));\n"
    "    return length(max(d, vec2(0.0))) + min(max(d.x, d.y), 0.0) - r;\n"
    "}\n"
    "void main() {\n"
    "    vec2 fb_uv = (u_rect.xy + v_local) / max(u_fb, vec2(1.0));\n"
    "    vec4 texel = texture(u_tex, clamp(fb_uv, vec2(0.0), vec2(1.0)));\n"
    "    float cov = 1.0;\n"
    "    if (u_radii.x > 0.0 || u_radii.y > 0.0 || u_radii.z > 0.0 || u_radii.w > 0.0) {\n"
    "        float dist = rounded_sdf(v_local, u_rect.zw, u_radii);\n"
    "        cov = clamp(0.5 - dist, 0.0, 1.0);\n"
    "    }\n"
    "    out_color = texel * (u_alpha * cov);\n"
    "}\n";

static int init_gles_programs(GlesCtx *c) {
    glGenVertexArrays(1, &c->vao);

    c->prog_solid = link_program(k_rect_vs, k_solid_fs);
    if (!c->prog_solid) return -1;
    c->u_solid_rect  = glGetUniformLocation(c->prog_solid, "u_rect");
    c->u_solid_fb    = glGetUniformLocation(c->prog_solid, "u_fb");
    c->u_solid_color = glGetUniformLocation(c->prog_solid, "u_color");
    c->u_solid_radii = glGetUniformLocation(c->prog_solid, "u_radii");
    c->u_solid_alpha = glGetUniformLocation(c->prog_solid, "u_alpha");

    c->prog_tex = link_program(k_rect_vs, k_tex_fs);
    if (!c->prog_tex) return -1;
    c->u_tex_dst       = glGetUniformLocation(c->prog_tex, "u_rect");
    c->u_tex_src       = glGetUniformLocation(c->prog_tex, "u_src");
    c->u_tex_fb        = glGetUniformLocation(c->prog_tex, "u_fb");
    c->u_tex_radii     = glGetUniformLocation(c->prog_tex, "u_radii");
    c->u_tex_alpha     = glGetUniformLocation(c->prog_tex, "u_alpha");
    c->u_tex_transform = glGetUniformLocation(c->prog_tex, "u_transform");
    c->u_tex_opaque    = glGetUniformLocation(c->prog_tex, "u_opaque");
    c->u_tex_sampler   = glGetUniformLocation(c->prog_tex, "u_tex");

    const char *gl_exts = (const char *)glGetString(GL_EXTENSIONS);
    if (ext_has(gl_exts, "GL_OES_EGL_image_external_essl3")) {
        c->prog_tex_ext = link_program(k_rect_vs, k_tex_ext_fs);
        if (c->prog_tex_ext) {
            c->has_oes_external = 1;
            c->u_ext_dst       = glGetUniformLocation(c->prog_tex_ext, "u_rect");
            c->u_ext_src       = glGetUniformLocation(c->prog_tex_ext, "u_src");
            c->u_ext_fb        = glGetUniformLocation(c->prog_tex_ext, "u_fb");
            c->u_ext_radii     = glGetUniformLocation(c->prog_tex_ext, "u_radii");
            c->u_ext_alpha     = glGetUniformLocation(c->prog_tex_ext, "u_alpha");
            c->u_ext_transform = glGetUniformLocation(c->prog_tex_ext, "u_transform");
            c->u_ext_opaque    = glGetUniformLocation(c->prog_tex_ext, "u_opaque");
            c->u_ext_sampler   = glGetUniformLocation(c->prog_tex_ext, "u_tex");
        }
    }

    c->prog_blur = link_program(k_fullscreen_vs, k_blur_fs);
    c->prog_blur_comp = link_program(k_rect_vs, k_blur_comp_fs);
    if (c->prog_blur && c->prog_blur_comp && c->gl_major >= 3) {
        c->u_blur_sampler = glGetUniformLocation(c->prog_blur, "u_tex");
        c->u_blur_dir     = glGetUniformLocation(c->prog_blur, "u_dir");
        c->u_blur_radius  = glGetUniformLocation(c->prog_blur, "u_radius");

        c->u_bc_rect    = glGetUniformLocation(c->prog_blur_comp, "u_rect");
        c->u_bc_fb      = glGetUniformLocation(c->prog_blur_comp, "u_fb");
        c->u_bc_radii   = glGetUniformLocation(c->prog_blur_comp, "u_radii");
        c->u_bc_alpha   = glGetUniformLocation(c->prog_blur_comp, "u_alpha");
        c->u_bc_sampler = glGetUniformLocation(c->prog_blur_comp, "u_tex");
        c->bg_effects_ok = 1;
    }

    return 0;
}

static uint64_t finish_ctx_init(GlesCtx *c, uint32_t slot_idx) {
    if (!eglInitialize(c->dpy, NULL, NULL)) {
        return 0u;
    }
    if (!eglBindAPI(EGL_OPENGL_ES_API)) {
        eglTerminate(c->dpy);
        return 0u;
    }

    const EGLint cfg_attribs[] = {
        EGL_SURFACE_TYPE, EGL_PBUFFER_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT,
        EGL_RED_SIZE, 8,
        EGL_GREEN_SIZE, 8,
        EGL_BLUE_SIZE, 8,
        EGL_ALPHA_SIZE, 8,
        EGL_NONE
    };
    EGLConfig cfg = NULL;
    EGLint num_cfg = 0;
    if (!eglChooseConfig(c->dpy, cfg_attribs, &cfg, 1, &num_cfg) || num_cfg < 1) {
        // Retry with EGL_SURFACE_TYPE = 0 for surfaceless-only configs
        const EGLint cfg_surfaceless[] = {
            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT,
            EGL_RED_SIZE, 8,
            EGL_GREEN_SIZE, 8,
            EGL_BLUE_SIZE, 8,
            EGL_ALPHA_SIZE, 8,
            EGL_NONE
        };
        if (!eglChooseConfig(c->dpy, cfg_surfaceless, &cfg, 1, &num_cfg) || num_cfg < 1) {
            eglTerminate(c->dpy);
            return 0u;
        }
    }

    const EGLint ctx_attribs[] = {
        EGL_CONTEXT_CLIENT_VERSION, 3,
        EGL_NONE
    };
    c->ctx = eglCreateContext(c->dpy, cfg, EGL_NO_CONTEXT, ctx_attribs);
    if (c->ctx == EGL_NO_CONTEXT) {
        eglTerminate(c->dpy);
        return 0u;
    }

    const char *egl_exts = eglQueryString(c->dpy, EGL_EXTENSIONS);
    c->surf = EGL_NO_SURFACE;
    if (!ext_has(egl_exts, "EGL_KHR_surfaceless_context")) {
        const EGLint pb_attribs[] = { EGL_WIDTH, 1, EGL_HEIGHT, 1, EGL_NONE };
        c->surf = eglCreatePbufferSurface(c->dpy, cfg, pb_attribs);
        if (c->surf == EGL_NO_SURFACE) {
            eglDestroyContext(c->dpy, c->ctx);
            eglTerminate(c->dpy);
            return 0u;
        }
    }

    if (!eglMakeCurrent(c->dpy, c->surf, c->surf, c->ctx)) {
        if (c->surf != EGL_NO_SURFACE) eglDestroySurface(c->dpy, c->surf);
        eglDestroyContext(c->dpy, c->ctx);
        eglTerminate(c->dpy);
        return 0u;
    }

    GLint maj = 0, min = 0;
    glGetIntegerv(GL_MAJOR_VERSION, &maj);
    glGetIntegerv(GL_MINOR_VERSION, &min);
    c->gl_major = maj;
    c->gl_minor = min;
    if (maj < 3) {
        eglMakeCurrent(c->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if (c->surf != EGL_NO_SURFACE) eglDestroySurface(c->dpy, c->surf);
        eglDestroyContext(c->dpy, c->ctx);
        eglTerminate(c->dpy);
        return 0u;
    }

    c->p_eglCreateImageKHR = (FnEglCreateImageKHR)eglGetProcAddress("eglCreateImageKHR");
    c->p_eglDestroyImageKHR = (FnEglDestroyImageKHR)eglGetProcAddress("eglDestroyImageKHR");
    c->p_glEGLImageTargetTexture2DOES = (FnGlEGLImageTargetTexture2DOES)eglGetProcAddress("glEGLImageTargetTexture2DOES");
    c->p_eglExportDMABUFImageQueryMESA = (FnEglExportDMABUFImageQueryMESA)eglGetProcAddress("eglExportDMABUFImageQueryMESA");
    c->p_eglExportDMABUFImageMESA = (FnEglExportDMABUFImageMESA)eglGetProcAddress("eglExportDMABUFImageMESA");
    c->p_eglQueryDmaBufFormatsEXT = (FnEglQueryDmaBufFormatsEXT)eglGetProcAddress("eglQueryDmaBufFormatsEXT");
    c->p_eglQueryDmaBufModifiersEXT = (FnEglQueryDmaBufModifiersEXT)eglGetProcAddress("eglQueryDmaBufModifiersEXT");

    if (ext_has(egl_exts, "EGL_EXT_image_dma_buf_import") &&
        c->p_eglCreateImageKHR && c->p_eglDestroyImageKHR && c->p_glEGLImageTargetTexture2DOES) {
        c->has_dmabuf_import = 1;
        if (ext_has(egl_exts, "EGL_EXT_image_dma_buf_import_modifiers")) {
            c->has_dmabuf_modifiers = 1;
        }
    }
    if (ext_has(egl_exts, "EGL_MESA_image_dma_buf_export") &&
        c->p_eglCreateImageKHR && c->p_eglExportDMABUFImageQueryMESA && c->p_eglExportDMABUFImageMESA) {
        c->has_dmabuf_export = 1;
    }

    if (init_gles_programs(c) != 0) {
        eglMakeCurrent(c->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if (c->surf != EGL_NO_SURFACE) eglDestroySurface(c->dpy, c->surf);
        eglDestroyContext(c->dpy, c->ctx);
        eglTerminate(c->dpy);
        return 0u;
    }

    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    glDisable(GL_DEPTH_TEST);
    glDisable(GL_CULL_FACE);

    c->gen = (c->gen + 1u) ? (c->gen + 1u) : 1u;
    c->in_use = 1;
    return mk_h(c->gen, slot_idx);
}

static uint32_t find_free_ctx(void) {
    for (uint32_t i = 0; i < MAX_GLES_CTXS; i++) {
        if (!g_ctxs[i].in_use) return i;
    }
    return MAX_GLES_CTXS;
}

uint64_t vein_gles_create_surfaceless(void) {
    uint32_t slot = find_free_ctx();
    if (slot >= MAX_GLES_CTXS) return 0u;
    GlesCtx *c = &g_ctxs[slot];
    uint32_t old_gen = c->gen;
    memset(c, 0, sizeof(*c));
    c->gen = old_gen;

    const char *client_exts = eglQueryString(EGL_NO_DISPLAY, EGL_EXTENSIONS);
    if (!ext_has(client_exts, "EGL_MESA_platform_surfaceless")) {
        return 0u;
    }
    FnEglGetPlatformDisplayEXT get_plat =
        (FnEglGetPlatformDisplayEXT)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!get_plat) return 0u;

    c->dpy = get_plat(EGL_PLATFORM_SURFACELESS_MESA, EGL_DEFAULT_DISPLAY, NULL);
    if (c->dpy == EGL_NO_DISPLAY) return 0u;

    return finish_ctx_init(c, slot);
}

uint64_t vein_gles_create_gbm(int32_t drm_fd) {
    if (drm_fd < 0) return 0u;
    uint32_t slot = find_free_ctx();
    if (slot >= MAX_GLES_CTXS) return 0u;
    GlesCtx *c = &g_ctxs[slot];
    uint32_t old_gen = c->gen;
    memset(c, 0, sizeof(*c));
    c->gen = old_gen;

    const char *client_exts = eglQueryString(EGL_NO_DISPLAY, EGL_EXTENSIONS);
    if (!ext_has(client_exts, "EGL_MESA_platform_gbm")) {
        return 0u;
    }
    FnEglGetPlatformDisplayEXT get_plat =
        (FnEglGetPlatformDisplayEXT)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!get_plat) return 0u;

    c->gbm = gbm_create_device(drm_fd);
    if (!c->gbm) return 0u;

    c->dpy = get_plat(EGL_PLATFORM_GBM_MESA, c->gbm, NULL);
    if (c->dpy == EGL_NO_DISPLAY) {
        gbm_device_destroy(c->gbm);
        c->gbm = NULL;
        return 0u;
    }

    uint64_t h = finish_ctx_init(c, slot);
    if (h == 0u && c->gbm) {
        gbm_device_destroy(c->gbm);
        c->gbm = NULL;
    }
    return h;
}

void vein_gles_destroy(uint64_t ctx_id) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return;
    eglMakeCurrent(c->dpy, c->surf, c->surf, c->ctx);

    for (uint32_t i = 0; i < MAX_GLES_TEXS; i++) {
        if (c->texs[i].in_use) {
            if (c->texs[i].tex) glDeleteTextures(1, &c->texs[i].tex);
            if (c->texs[i].egl_image && c->p_eglDestroyImageKHR) {
                c->p_eglDestroyImageKHR(c->dpy, c->texs[i].egl_image);
            }
            c->texs[i].in_use = 0;
        }
    }
    for (uint32_t i = 0; i < MAX_GLES_FBOS; i++) {
        if (c->fbos[i].in_use) {
            if (c->fbos[i].fbo) glDeleteFramebuffers(1, &c->fbos[i].fbo);
            if (c->fbos[i].tex) glDeleteTextures(1, &c->fbos[i].tex);
            if (c->fbos[i].egl_image && c->p_eglDestroyImageKHR) {
                c->p_eglDestroyImageKHR(c->dpy, c->fbos[i].egl_image);
            }
            if (c->fbos[i].gbm_bo) {
                gbm_bo_destroy(c->fbos[i].gbm_bo);
            }
            c->fbos[i].egl_image = EGL_NO_IMAGE_KHR;
            c->fbos[i].gbm_bo = NULL;
            c->fbos[i].in_use = 0;
        }
    }
    for (int i = 0; i < 2; i++) {
        if (c->blur_fbo[i]) glDeleteFramebuffers(1, &c->blur_fbo[i]);
        if (c->blur_tex[i]) glDeleteTextures(1, &c->blur_tex[i]);
    }
    if (c->prog_solid) glDeleteProgram(c->prog_solid);
    if (c->prog_tex) glDeleteProgram(c->prog_tex);
    if (c->prog_tex_ext) glDeleteProgram(c->prog_tex_ext);
    if (c->prog_blur) glDeleteProgram(c->prog_blur);
    if (c->prog_blur_comp) glDeleteProgram(c->prog_blur_comp);
    if (c->vao) glDeleteVertexArrays(1, &c->vao);

    eglMakeCurrent(c->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    if (c->surf != EGL_NO_SURFACE) eglDestroySurface(c->dpy, c->surf);
    if (c->ctx != EGL_NO_CONTEXT) eglDestroyContext(c->dpy, c->ctx);
    if (c->dpy != EGL_NO_DISPLAY) eglTerminate(c->dpy);
    if (c->gbm) gbm_device_destroy(c->gbm);
    c->in_use = 0;
}

int32_t vein_gles_make_current(uint64_t ctx_id) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return -1;
    return eglMakeCurrent(c->dpy, c->surf, c->surf, c->ctx) ? 0 : -1;
}

int32_t vein_gles_is_gles3(uint64_t ctx_id) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return 0;
    return c->gl_major >= 3 ? 1 : 0;
}

int32_t vein_gles_background_effects_available(uint64_t ctx_id) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return 0;
    return c->bg_effects_ok ? 1 : 0;
}

uint64_t vein_gles_create_fbo(uint64_t ctx_id, int32_t width, int32_t height, uint32_t fourcc) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c || width <= 0 || height <= 0) return 0u;
    if (vein_gles_make_current(ctx_id) != 0) return 0u;

    uint32_t idx = MAX_GLES_FBOS;
    for (uint32_t i = 0; i < MAX_GLES_FBOS; i++) {
        if (!c->fbos[i].in_use) { idx = i; break; }
    }
    if (idx >= MAX_GLES_FBOS) return 0u;

    GLuint tex = 0, fbo = 0;
    glGenTextures(1, &tex);
    glBindTexture(GL_TEXTURE_2D, tex);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, width, height, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);

    glGenFramebuffers(1, &fbo);
    glBindFramebuffer(GL_FRAMEBUFFER, fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
    GLenum status = glCheckFramebufferStatus(GL_FRAMEBUFFER);
    glBindTexture(GL_TEXTURE_2D, 0);

    if (status != GL_FRAMEBUFFER_COMPLETE) {
        glDeleteFramebuffers(1, &fbo);
        glDeleteTextures(1, &tex);
        return 0u;
    }

    GlesFboSlot *s = &c->fbos[idx];
    s->fbo = fbo;
    s->tex = tex;
    s->egl_image = EGL_NO_IMAGE_KHR;
    s->gbm_bo = NULL;
    s->width = width;
    s->height = height;
    s->fourcc = fourcc;
    s->gen = (s->gen + 1u) ? (s->gen + 1u) : 1u;
    s->in_use = 1;
    return mk_h(s->gen, idx);
}

static int pair_already_emitted(
    const uint32_t *fourccs,
    const uint64_t *mods,
    uint32_t count,
    uint32_t fourcc,
    uint64_t mod
) {
    for (uint32_t i = 0; i < count; i++) {
        if (fourccs[i] == fourcc && mods[i] == mod) return 1;
    }
    return 0;
}

static void emit_dmabuf_format_mods(
    GlesCtx *c,
    uint32_t fmt,
    uint32_t *out_fourccs,
    uint64_t *out_modifiers,
    uint32_t max_pairs,
    uint32_t *io_count
) {
    if (*io_count >= max_pairs) return;
    if (!c->p_eglQueryDmaBufModifiersEXT) {
        if (!pair_already_emitted(out_fourccs, out_modifiers, *io_count, fmt, DRM_FORMAT_MOD_LINEAR)) {
            out_fourccs[*io_count] = fmt;
            out_modifiers[*io_count] = DRM_FORMAT_MOD_LINEAR;
            (*io_count)++;
        }
        return;
    }

    EGLint num_mods = 0;
    if (!c->p_eglQueryDmaBufModifiersEXT(c->dpy, (EGLint)fmt, 0, NULL, NULL, &num_mods) || num_mods <= 0) {
        if (!pair_already_emitted(out_fourccs, out_modifiers, *io_count, fmt, DRM_FORMAT_MOD_LINEAR)) {
            out_fourccs[*io_count] = fmt;
            out_modifiers[*io_count] = DRM_FORMAT_MOD_LINEAR;
            (*io_count)++;
        }
        return;
    }

    EGLuint64KHR *mods = (EGLuint64KHR *)malloc((size_t)num_mods * sizeof(EGLuint64KHR));
    EGLBoolean *ext_only = (EGLBoolean *)malloc((size_t)num_mods * sizeof(EGLBoolean));
    if (!mods || !ext_only) {
        free(mods);
        free(ext_only);
        return;
    }

    EGLint got = 0;
    if (c->p_eglQueryDmaBufModifiersEXT(c->dpy, (EGLint)fmt, num_mods, mods, ext_only, &got) && got > 0) {
        // Prioritize DRM_FORMAT_MOD_LINEAR first if present and non-external-only.
        for (EGLint i = 0; i < got && *io_count < max_pairs; i++) {
            if (mods[i] == DRM_FORMAT_MOD_LINEAR && !ext_only[i]) {
                if (!pair_already_emitted(out_fourccs, out_modifiers, *io_count, fmt, DRM_FORMAT_MOD_LINEAR)) {
                    out_fourccs[*io_count] = fmt;
                    out_modifiers[*io_count] = DRM_FORMAT_MOD_LINEAR;
                    (*io_count)++;
                }
                break;
            }
        }
        for (EGLint i = 0; i < got && *io_count < max_pairs; i++) {
            if (ext_only[i]) continue;
            uint64_t m = (uint64_t)mods[i];
            if (!pair_already_emitted(out_fourccs, out_modifiers, *io_count, fmt, m)) {
                out_fourccs[*io_count] = fmt;
                out_modifiers[*io_count] = m;
                (*io_count)++;
            }
        }
    }
    free(mods);
    free(ext_only);
}

int32_t vein_gles_query_dmabuf_formats(
    uint64_t ctx_id,
    uint32_t *out_fourccs,
    uint64_t *out_modifiers,
    uint32_t max_pairs
) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c || !out_fourccs || !out_modifiers || max_pairs == 0u) return 0;

    static const uint32_t k_priority_fourccs[] = {
        DRM_FORMAT_XRGB8888,
        DRM_FORMAT_ARGB8888,
        DRM_FORMAT_XBGR8888,
        DRM_FORMAT_ABGR8888,
        DRM_FORMAT_XRGB2101010,
        DRM_FORMAT_ARGB2101010,
    };
    const size_t n_prio = sizeof(k_priority_fourccs) / sizeof(k_priority_fourccs[0]);
    uint32_t count = 0u;

    if (c->has_dmabuf_modifiers && c->p_eglQueryDmaBufFormatsEXT) {
        EGLint num_fmts = 0;
        if (c->p_eglQueryDmaBufFormatsEXT(c->dpy, 0, NULL, &num_fmts) && num_fmts > 0) {
            EGLint *fmts = (EGLint *)malloc((size_t)num_fmts * sizeof(EGLint));
            if (fmts) {
                EGLint got = 0;
                if (c->p_eglQueryDmaBufFormatsEXT(c->dpy, num_fmts, fmts, &got) && got > 0) {
                    // Priority formats first.
                    for (size_t p = 0; p < n_prio && count < max_pairs; p++) {
                        uint32_t target = k_priority_fourccs[p];
                        for (EGLint i = 0; i < got; i++) {
                            if ((uint32_t)fmts[i] == target) {
                                emit_dmabuf_format_mods(c, target, out_fourccs, out_modifiers, max_pairs, &count);
                                break;
                            }
                        }
                    }
                    // Remaining driver-advertised formats.
                    for (EGLint i = 0; i < got && count < max_pairs; i++) {
                        uint32_t fmt = (uint32_t)fmts[i];
                        int is_prio = 0;
                        for (size_t p = 0; p < n_prio; p++) {
                            if (k_priority_fourccs[p] == fmt) { is_prio = 1; break; }
                        }
                        if (is_prio) continue;
                        emit_dmabuf_format_mods(c, fmt, out_fourccs, out_modifiers, max_pairs, &count);
                    }
                }
                free(fmts);
            }
        }
    }

    if (count == 0u) {
        if (count < max_pairs) {
            out_fourccs[count] = DRM_FORMAT_XRGB8888;
            out_modifiers[count] = DRM_FORMAT_MOD_LINEAR;
            count++;
        }
        if (count < max_pairs) {
            out_fourccs[count] = DRM_FORMAT_ARGB8888;
            out_modifiers[count] = DRM_FORMAT_MOD_LINEAR;
            count++;
        }
    }
    return (int32_t)count;
}

uint64_t vein_gles_create_scanout_fbo(
    uint64_t ctx_id,
    int32_t width,
    int32_t height,
    uint32_t fourcc,
    int32_t *out_dmabuf_fd,
    uint32_t *out_stride,
    uint64_t *out_modifier
) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c || !c->gbm || width <= 0 || height <= 0 ||
        !out_dmabuf_fd || !out_stride || !out_modifier) {
        return 0u;
    }
    if (!c->p_eglCreateImageKHR || !c->p_eglDestroyImageKHR || !c->p_glEGLImageTargetTexture2DOES) {
        return 0u;
    }
    if (vein_gles_make_current(ctx_id) != 0) return 0u;

    uint32_t idx = MAX_GLES_FBOS;
    for (uint32_t i = 0; i < MAX_GLES_FBOS; i++) {
        if (!c->fbos[i].in_use) { idx = i; break; }
    }
    if (idx >= MAX_GLES_FBOS) return 0u;

    uint32_t fmt = (fourcc != 0u) ? fourcc : DRM_FORMAT_XRGB8888;
    // Allocate a scanout+rendering linear BO so KMS gets a guaranteed single-plane scanout buffer
    // without multi-plane DCC/tiling corruption on amdgpu/intel.
    struct gbm_bo *bo = gbm_bo_create(
        c->gbm,
        (uint32_t)width,
        (uint32_t)height,
        fmt,
        GBM_BO_USE_SCANOUT | GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR
    );
    if (!bo) {
        uint64_t linear_mod = DRM_FORMAT_MOD_LINEAR;
        bo = gbm_bo_create_with_modifiers(
            c->gbm,
            (uint32_t)width,
            (uint32_t)height,
            fmt,
            &linear_mod,
            1u
        );
    }
    if (!bo) return 0u;

    int fd = gbm_bo_get_fd(bo);
    uint32_t stride = gbm_bo_get_stride(bo);
    uint32_t offset = gbm_bo_get_offset(bo, 0);
    uint64_t modifier = gbm_bo_get_modifier(bo);
    if (fd < 0 || stride == 0u) {
        if (fd >= 0) close(fd);
        gbm_bo_destroy(bo);
        return 0u;
    }

    EGLint attribs[24];
    int n = 0;
    attribs[n++] = EGL_WIDTH;
    attribs[n++] = (EGLint)width;
    attribs[n++] = EGL_HEIGHT;
    attribs[n++] = (EGLint)height;
    attribs[n++] = EGL_LINUX_DRM_FOURCC_EXT;
    attribs[n++] = (EGLint)fmt;
    attribs[n++] = EGL_DMA_BUF_PLANE0_FD_EXT;
    attribs[n++] = (EGLint)fd;
    attribs[n++] = EGL_DMA_BUF_PLANE0_OFFSET_EXT;
    attribs[n++] = (EGLint)offset;
    attribs[n++] = EGL_DMA_BUF_PLANE0_PITCH_EXT;
    attribs[n++] = (EGLint)stride;
    if (c->has_dmabuf_modifiers && modifier != DRM_FORMAT_MOD_INVALID) {
        attribs[n++] = EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT;
        attribs[n++] = (EGLint)(modifier & 0xFFFFFFFFu);
        attribs[n++] = EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT;
        attribs[n++] = (EGLint)((modifier >> 32) & 0xFFFFFFFFu);
    }
    attribs[n++] = EGL_NONE;

    EGLImageKHR img = c->p_eglCreateImageKHR(c->dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attribs);
    if (img == EGL_NO_IMAGE_KHR) {
        close(fd);
        gbm_bo_destroy(bo);
        return 0u;
    }

    GLuint tex = 0, fbo = 0;
    glGenTextures(1, &tex);
    glBindTexture(GL_TEXTURE_2D, tex);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    c->p_glEGLImageTargetTexture2DOES(GL_TEXTURE_2D, img);

    glGenFramebuffers(1, &fbo);
    glBindFramebuffer(GL_FRAMEBUFFER, fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
    GLenum status = glCheckFramebufferStatus(GL_FRAMEBUFFER);
    glBindTexture(GL_TEXTURE_2D, 0);

    if (status != GL_FRAMEBUFFER_COMPLETE) {
        glDeleteFramebuffers(1, &fbo);
        glDeleteTextures(1, &tex);
        c->p_eglDestroyImageKHR(c->dpy, img);
        close(fd);
        gbm_bo_destroy(bo);
        return 0u;
    }

    GlesFboSlot *s = &c->fbos[idx];
    s->fbo = fbo;
    s->tex = tex;
    s->egl_image = img;
    s->gbm_bo = bo;
    s->width = width;
    s->height = height;
    s->fourcc = fmt;
    s->gen = (s->gen + 1u) ? (s->gen + 1u) : 1u;
    s->in_use = 1;

    *out_dmabuf_fd = fd;
    *out_stride = stride;
    *out_modifier = modifier;
    return mk_h(s->gen, idx);
}

void vein_gles_destroy_fbo(uint64_t ctx_id, uint64_t fbo_id) {
    GlesCtx *c = get_ctx(ctx_id);
    GlesFboSlot *s = get_fbo(c, fbo_id);
    if (!c || !s) return;
    if (vein_gles_make_current(ctx_id) == 0) {
        if (s->fbo) glDeleteFramebuffers(1, &s->fbo);
        if (s->tex) glDeleteTextures(1, &s->tex);
    }
    if (s->egl_image && c->p_eglDestroyImageKHR) {
        c->p_eglDestroyImageKHR(c->dpy, s->egl_image);
    }
    if (s->gbm_bo) {
        gbm_bo_destroy(s->gbm_bo);
    }
    s->fbo = 0;
    s->tex = 0;
    s->egl_image = EGL_NO_IMAGE_KHR;
    s->gbm_bo = NULL;
    s->in_use = 0;
}

void vein_gles_finish(uint64_t ctx_id) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return;
    if (vein_gles_make_current(ctx_id) == 0) {
        glFinish();
    }
}

int32_t vein_gles_bind_fbo(uint64_t ctx_id, uint64_t fbo_id, int32_t width, int32_t height) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return -1;
    if (vein_gles_make_current(ctx_id) != 0) return -1;
    if (fbo_id == 0u) {
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        if (width > 0 && height > 0) glViewport(0, 0, width, height);
        return 0;
    }
    GlesFboSlot *s = get_fbo(c, fbo_id);
    if (!s) return -1;
    glBindFramebuffer(GL_FRAMEBUFFER, s->fbo);
    glViewport(0, 0, s->width, s->height);
    glDisable(GL_SCISSOR_TEST);
    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    return 0;
}

uint64_t vein_gles_upload_shm(uint64_t ctx_id, const uint8_t *pixels, uint32_t width, uint32_t height, uint32_t stride, uint32_t fourcc) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c || !pixels || width == 0u || height == 0u || stride < width * 4u) return 0u;
    if (vein_gles_make_current(ctx_id) != 0) return 0u;

    uint32_t idx = MAX_GLES_TEXS;
    for (uint32_t i = 0; i < MAX_GLES_TEXS; i++) {
        if (!c->texs[i].in_use) { idx = i; break; }
    }
    if (idx >= MAX_GLES_TEXS) return 0u;

    GLuint tex = 0;
    glGenTextures(1, &tex);
    glBindTexture(GL_TEXTURE_2D, tex);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glPixelStorei(GL_UNPACK_ALIGNMENT, 4);

    // Fast zero-swizzle direct upload via GL_BGRA_EXT / GL_RGBA when stride is 4-byte aligned.
    int uploaded = 0;
    if ((stride & 3u) == 0u &&
        (fourcc == DRM_FORMAT_ARGB8888 || fourcc == DRM_FORMAT_XRGB8888)) {
        while (glGetError() != GL_NO_ERROR) {}
        glPixelStorei(GL_UNPACK_ROW_LENGTH, (GLint)(stride / 4u));
        glTexImage2D(GL_TEXTURE_2D, 0, 0x80E1 /* GL_BGRA_EXT */, (GLsizei)width, (GLsizei)height, 0, 0x80E1 /* GL_BGRA_EXT */, GL_UNSIGNED_BYTE, pixels);
        glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
        if (glGetError() == GL_NO_ERROR) {
            uploaded = 1;
        }
    } else if ((stride & 3u) == 0u &&
               (fourcc == DRM_FORMAT_ABGR8888 || fourcc == DRM_FORMAT_XBGR8888)) {
        while (glGetError() != GL_NO_ERROR) {}
        glPixelStorei(GL_UNPACK_ROW_LENGTH, (GLint)(stride / 4u));
        glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, (GLsizei)width, (GLsizei)height, 0, GL_RGBA, GL_UNSIGNED_BYTE, pixels);
        glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
        if (glGetError() == GL_NO_ERROR) {
            uploaded = 1;
        }
    }

    if (!uploaded) {
        size_t row_bytes = (size_t)width * 4u;
        uint8_t *rgba = (uint8_t *)malloc(row_bytes * (size_t)height);
        if (!rgba) {
            glBindTexture(GL_TEXTURE_2D, 0);
            glDeleteTextures(1, &tex);
            return 0u;
        }
        for (uint32_t y = 0; y < height; y++) {
            const uint8_t *src = pixels + (size_t)y * (size_t)stride;
            uint8_t *dst = rgba + (size_t)y * row_bytes;
            if (fourcc == DRM_FORMAT_ARGB8888) {
                for (uint32_t x = 0; x < width; x++) {
                    dst[x*4+0] = src[x*4+2];
                    dst[x*4+1] = src[x*4+1];
                    dst[x*4+2] = src[x*4+0];
                    dst[x*4+3] = src[x*4+3];
                }
            } else if (fourcc == DRM_FORMAT_XRGB8888) {
                for (uint32_t x = 0; x < width; x++) {
                    dst[x*4+0] = src[x*4+2];
                    dst[x*4+1] = src[x*4+1];
                    dst[x*4+2] = src[x*4+0];
                    dst[x*4+3] = 255u;
                }
            } else if (fourcc == DRM_FORMAT_XBGR8888) {
                for (uint32_t x = 0; x < width; x++) {
                    dst[x*4+0] = src[x*4+0];
                    dst[x*4+1] = src[x*4+1];
                    dst[x*4+2] = src[x*4+2];
                    dst[x*4+3] = 255u;
                }
            } else if (fourcc == DRM_FORMAT_ABGR8888) {
                memcpy(dst, src, row_bytes);
            } else {
                free(rgba);
                glBindTexture(GL_TEXTURE_2D, 0);
                glDeleteTextures(1, &tex);
                return 0u;
            }
        }
        glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, (GLsizei)width, (GLsizei)height, 0, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
        free(rgba);
    }
    glBindTexture(GL_TEXTURE_2D, 0);

    GlesTexSlot *s = &c->texs[idx];
    s->tex = tex;
    s->target = GL_TEXTURE_2D;
    s->egl_image = EGL_NO_IMAGE_KHR;
    s->width = (int32_t)width;
    s->height = (int32_t)height;
    s->fourcc = fourcc;
    s->is_external = 0;
    s->gen = (s->gen + 1u) ? (s->gen + 1u) : 1u;
    s->in_use = 1;
    return mk_h(s->gen, idx);
}

uint64_t vein_gles_import_dmabuf(uint64_t ctx_id, const VeinGlesDmabuf *desc) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c || !desc || !c->has_dmabuf_import) return 0u;
    if (desc->num_planes == 0u || desc->num_planes > VEIN_GLES_MAX_PLANES) return 0u;
    if (desc->width == 0u || desc->height == 0u) return 0u;
    if (vein_gles_make_current(ctx_id) != 0) return 0u;

    uint32_t idx = MAX_GLES_TEXS;
    for (uint32_t i = 0; i < MAX_GLES_TEXS; i++) {
        if (!c->texs[i].in_use) { idx = i; break; }
    }
    if (idx >= MAX_GLES_TEXS) return 0u;

    EGLint attribs[48];
    int n = 0;
    attribs[n++] = EGL_WIDTH;
    attribs[n++] = (EGLint)desc->width;
    attribs[n++] = EGL_HEIGHT;
    attribs[n++] = (EGLint)desc->height;
    attribs[n++] = EGL_LINUX_DRM_FOURCC_EXT;
    attribs[n++] = (EGLint)desc->fourcc;

    static const EGLint k_fd[4] = {
        EGL_DMA_BUF_PLANE0_FD_EXT, EGL_DMA_BUF_PLANE1_FD_EXT,
        EGL_DMA_BUF_PLANE2_FD_EXT, EGL_DMA_BUF_PLANE3_FD_EXT
    };
    static const EGLint k_off[4] = {
        EGL_DMA_BUF_PLANE0_OFFSET_EXT, EGL_DMA_BUF_PLANE1_OFFSET_EXT,
        EGL_DMA_BUF_PLANE2_OFFSET_EXT, EGL_DMA_BUF_PLANE3_OFFSET_EXT
    };
    static const EGLint k_pitch[4] = {
        EGL_DMA_BUF_PLANE0_PITCH_EXT, EGL_DMA_BUF_PLANE1_PITCH_EXT,
        EGL_DMA_BUF_PLANE2_PITCH_EXT, EGL_DMA_BUF_PLANE3_PITCH_EXT
    };
    static const EGLint k_mod_lo[4] = {
        EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT
    };
    static const EGLint k_mod_hi[4] = {
        EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT,
        EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT, EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT
    };

    for (uint32_t p = 0; p < desc->num_planes; p++) {
        attribs[n++] = k_fd[p];
        attribs[n++] = desc->fds[p];
        attribs[n++] = k_off[p];
        attribs[n++] = (EGLint)desc->offsets[p];
        attribs[n++] = k_pitch[p];
        attribs[n++] = (EGLint)desc->strides[p];
        if (c->has_dmabuf_modifiers && desc->modifiers[p] != DRM_FORMAT_MOD_INVALID) {
            attribs[n++] = k_mod_lo[p];
            attribs[n++] = (EGLint)(desc->modifiers[p] & 0xFFFFFFFFu);
            attribs[n++] = k_mod_hi[p];
            attribs[n++] = (EGLint)((desc->modifiers[p] >> 32) & 0xFFFFFFFFu);
        }
    }
    attribs[n++] = EGL_NONE;

    EGLImageKHR img = c->p_eglCreateImageKHR(c->dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attribs);
    if (img == EGL_NO_IMAGE_KHR) return 0u;

    int is_yuv = (desc->fourcc == DRM_FORMAT_NV12 || desc->fourcc == DRM_FORMAT_NV21 ||
                  desc->fourcc == DRM_FORMAT_NV16 || desc->fourcc == DRM_FORMAT_YUV420 ||
                  desc->fourcc == DRM_FORMAT_YVU420 || desc->fourcc == DRM_FORMAT_YUV422 ||
                  desc->fourcc == DRM_FORMAT_YUV444 || desc->fourcc == DRM_FORMAT_P010 ||
                  desc->fourcc == DRM_FORMAT_P016);
    GLenum target = (is_yuv && c->has_oes_external) ? GL_TEXTURE_EXTERNAL_OES : GL_TEXTURE_2D;

    GLuint tex = 0;
    glGenTextures(1, &tex);
    glBindTexture(target, tex);
    glTexParameteri(target, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(target, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(target, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(target, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    c->p_glEGLImageTargetTexture2DOES(target, img);
    glBindTexture(target, 0);

    GlesTexSlot *s = &c->texs[idx];
    s->tex = tex;
    s->target = target;
    s->egl_image = img;
    s->width = (int32_t)desc->width;
    s->height = (int32_t)desc->height;
    s->fourcc = desc->fourcc;
    s->is_external = (target == GL_TEXTURE_EXTERNAL_OES) ? 1 : 0;
    s->gen = (s->gen + 1u) ? (s->gen + 1u) : 1u;
    s->in_use = 1;
    return mk_h(s->gen, idx);
}

void vein_gles_destroy_texture(uint64_t ctx_id, uint64_t tex_id) {
    GlesCtx *c = get_ctx(ctx_id);
    GlesTexSlot *s = get_tex(c, tex_id);
    if (!c || !s) return;
    if (vein_gles_make_current(ctx_id) == 0) {
        if (s->tex) glDeleteTextures(1, &s->tex);
        if (s->egl_image && c->p_eglDestroyImageKHR) {
            c->p_eglDestroyImageKHR(c->dpy, s->egl_image);
        }
    }
    s->in_use = 0;
}

void vein_gles_clear(uint64_t ctx_id, float r, float g, float b, float a) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return;
    glClearColor(r, g, b, a);
    glClear(GL_COLOR_BUFFER_BIT);
}

void vein_gles_set_scissor(uint64_t ctx_id, int32_t x, int32_t y, int32_t w, int32_t h, int32_t fb_h) {
    (void)fb_h;
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return;
    if (w < 0) w = 0;
    if (h < 0) h = 0;
    glEnable(GL_SCISSOR_TEST);
    glScissor(x, y, w, h);
}

void vein_gles_disable_scissor(uint64_t ctx_id) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c) return;
    glDisable(GL_SCISSOR_TEST);
}

int32_t vein_gles_draw_solid(
    uint64_t ctx_id,
    float x, float y, float w, float h,
    float r, float g, float b, float a,
    float rad_tl, float rad_tr, float rad_br, float rad_bl,
    float alpha,
    int32_t fb_w, int32_t fb_h
) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c || !c->prog_solid || fb_w <= 0 || fb_h <= 0) return -1;
    glUseProgram(c->prog_solid);
    glBindVertexArray(c->vao);
    glUniform4f(c->u_solid_rect, x, y, w, h);
    glUniform2f(c->u_solid_fb, (float)fb_w, (float)fb_h);
    glUniform4f(c->u_solid_color, r, g, b, a);
    glUniform4f(c->u_solid_radii, rad_tl, rad_tr, rad_br, rad_bl);
    glUniform1f(c->u_solid_alpha, alpha);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glBindVertexArray(0);
    return 0;
}

int32_t vein_gles_draw_texture(
    uint64_t ctx_id,
    uint64_t tex_id,
    float dst_x, float dst_y, float dst_w, float dst_h,
    float src_x, float src_y, float src_w, float src_h,
    float rad_tl, float rad_tr, float rad_br, float rad_bl,
    float alpha,
    uint32_t transform,
    uint32_t opaque_override,
    int32_t fb_w, int32_t fb_h
) {
    GlesCtx *c = get_ctx(ctx_id);
    GlesTexSlot *t = get_tex(c, tex_id);
    if (!c || !t || fb_w <= 0 || fb_h <= 0) return -1;

    int use_ext = t->is_external && c->has_oes_external && c->prog_tex_ext;
    GLuint prog = use_ext ? c->prog_tex_ext : c->prog_tex;
    glUseProgram(prog);
    glBindVertexArray(c->vao);
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(t->target, t->tex);

    int eff_opaque = (opaque_override || t->fourcc == DRM_FORMAT_XRGB8888 || t->fourcc == DRM_FORMAT_XBGR8888) ? 1 : 0;
    if (use_ext) {
        glUniform1i(c->u_ext_sampler, 0);
        glUniform4f(c->u_ext_dst, dst_x, dst_y, dst_w, dst_h);
        glUniform4f(c->u_ext_src, src_x, src_y, src_w, src_h);
        glUniform2f(c->u_ext_fb, (float)fb_w, (float)fb_h);
        glUniform4f(c->u_ext_radii, rad_tl, rad_tr, rad_br, rad_bl);
        glUniform1f(c->u_ext_alpha, alpha);
        glUniform1i(c->u_ext_transform, (GLint)(transform & 7u));
        glUniform1i(c->u_ext_opaque, eff_opaque);
    } else {
        glUniform1i(c->u_tex_sampler, 0);
        glUniform4f(c->u_tex_dst, dst_x, dst_y, dst_w, dst_h);
        glUniform4f(c->u_tex_src, src_x, src_y, src_w, src_h);
        glUniform2f(c->u_tex_fb, (float)fb_w, (float)fb_h);
        glUniform4f(c->u_tex_radii, rad_tl, rad_tr, rad_br, rad_bl);
        glUniform1f(c->u_tex_alpha, alpha);
        glUniform1i(c->u_tex_transform, (GLint)(transform & 7u));
        glUniform1i(c->u_tex_opaque, eff_opaque);
    }
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glBindTexture(t->target, 0);
    glBindVertexArray(0);
    return 0;
}

static int ensure_blur_fbos(GlesCtx *c, int32_t qw, int32_t qh) {
    if (qw < 1) qw = 1;
    if (qh < 1) qh = 1;
    if (c->blur_w == qw && c->blur_h == qh && c->blur_fbo[0] && c->blur_fbo[1]) {
        return 0;
    }
    for (int i = 0; i < 2; i++) {
        if (c->blur_fbo[i]) glDeleteFramebuffers(1, &c->blur_fbo[i]);
        if (c->blur_tex[i]) glDeleteTextures(1, &c->blur_tex[i]);
        glGenTextures(1, &c->blur_tex[i]);
        glBindTexture(GL_TEXTURE_2D, c->blur_tex[i]);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, qw, qh, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);

        glGenFramebuffers(1, &c->blur_fbo[i]);
        glBindFramebuffer(GL_FRAMEBUFFER, c->blur_fbo[i]);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, c->blur_tex[i], 0);
        if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) {
            return -1;
        }
    }
    glBindTexture(GL_TEXTURE_2D, 0);
    c->blur_w = qw;
    c->blur_h = qh;
    return 0;
}

int32_t vein_gles_blur_region(
    uint64_t ctx_id,
    uint64_t src_fbo_id,
    float x, float y, float w, float h,
    float rad_tl, float rad_tr, float rad_br, float rad_bl,
    float alpha,
    float radius,
    int32_t fb_w, int32_t fb_h
) {
    GlesCtx *c = get_ctx(ctx_id);
    GlesFboSlot *src = get_fbo(c, src_fbo_id);
    if (!c || !src || !c->bg_effects_ok || fb_w <= 0 || fb_h <= 0) return -1;

    int32_t qw = (src->width + 3) / 4;
    int32_t qh = (src->height + 3) / 4;
    if (ensure_blur_fbos(c, qw, qh) != 0) return -1;

    GLboolean had_scissor = glIsEnabled(GL_SCISSOR_TEST);
    glDisable(GL_SCISSOR_TEST);
    glDisable(GL_BLEND);

    // 1) capture_to blit: downsample source FBO to quarter-res ping-pong buffer 0
    glBindFramebuffer(GL_READ_FRAMEBUFFER, src->fbo);
    glBindFramebuffer(GL_DRAW_FRAMEBUFFER, c->blur_fbo[0]);
    glBlitFramebuffer(0, 0, src->width, src->height, 0, 0, qw, qh, GL_COLOR_BUFFER_BIT, GL_LINEAR);

    // 2) Horizontal 9-tap Gaussian pass: blur_tex[0] -> blur_fbo[1]
    glBindFramebuffer(GL_FRAMEBUFFER, c->blur_fbo[1]);
    glViewport(0, 0, qw, qh);
    glUseProgram(c->prog_blur);
    glBindVertexArray(c->vao);
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, c->blur_tex[0]);
    glUniform1i(c->u_blur_sampler, 0);
    glUniform2f(c->u_blur_dir, 1.0f, 0.0f);
    glUniform1f(c->u_blur_radius, radius > 0.0f ? radius : 1.5f);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);

    // 3) Vertical 9-tap Gaussian pass: blur_tex[1] -> blur_fbo[0]
    glBindFramebuffer(GL_FRAMEBUFFER, c->blur_fbo[0]);
    glBindTexture(GL_TEXTURE_2D, c->blur_tex[1]);
    glUniform2f(c->u_blur_dir, 0.0f, 1.0f);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);

    // 4) Composite blurred region back onto src->fbo with rounded SDF clip & alpha
    glBindFramebuffer(GL_FRAMEBUFFER, src->fbo);
    glViewport(0, 0, src->width, src->height);
    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    if (had_scissor) glEnable(GL_SCISSOR_TEST);

    glUseProgram(c->prog_blur_comp);
    glBindTexture(GL_TEXTURE_2D, c->blur_tex[0]);
    glUniform1i(c->u_bc_sampler, 0);
    glUniform4f(c->u_bc_rect, x, y, w, h);
    glUniform2f(c->u_bc_fb, (float)fb_w, (float)fb_h);
    glUniform4f(c->u_bc_radii, rad_tl, rad_tr, rad_br, rad_bl);
    glUniform1f(c->u_bc_alpha, alpha);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);

    glBindTexture(GL_TEXTURE_2D, 0);
    glBindVertexArray(0);
    return 0;
}

int32_t vein_gles_read_pixels(uint64_t ctx_id, uint64_t fbo_id, int32_t x, int32_t y, int32_t w, int32_t h, uint8_t *out_rgba, size_t out_cap) {
    GlesCtx *c = get_ctx(ctx_id);
    if (!c || !out_rgba || w <= 0 || h <= 0) return -1;
    size_t needed = (size_t)w * (size_t)h * 4u;
    if (out_cap < needed) return -1;
    if (vein_gles_make_current(ctx_id) != 0) return -1;

    if (fbo_id != 0u) {
        GlesFboSlot *s = get_fbo(c, fbo_id);
        if (!s) return -1;
        glBindFramebuffer(GL_FRAMEBUFFER, s->fbo);
    } else {
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
    }
    glPixelStorei(GL_PACK_ALIGNMENT, 4);
    glReadPixels(x, y, w, h, GL_RGBA, GL_UNSIGNED_BYTE, out_rgba);
    return (glGetError() == GL_NO_ERROR) ? (int32_t)needed : -1;
}

int32_t vein_gles_export_dmabuf(uint64_t ctx_id, uint64_t fbo_id, int32_t *out_fd, uint32_t *out_stride, uint32_t *out_fourcc, uint64_t *out_modifier) {
    GlesCtx *c = get_ctx(ctx_id);
    GlesFboSlot *s = get_fbo(c, fbo_id);
    if (!c || !s || !c->has_dmabuf_export || !out_fd || !out_stride || !out_fourcc || !out_modifier) {
        return -1;
    }
    if (vein_gles_make_current(ctx_id) != 0) return -1;

    EGLImageKHR img = c->p_eglCreateImageKHR(
        c->dpy, c->ctx, EGL_GL_TEXTURE_2D_KHR,
        (EGLClientBuffer)(uintptr_t)s->tex, NULL
    );
    if (img == EGL_NO_IMAGE_KHR) return -1;

    int fourcc = 0, num_planes = 0;
    EGLuint64KHR mod = DRM_FORMAT_MOD_INVALID;
    if (!c->p_eglExportDMABUFImageQueryMESA(c->dpy, img, &fourcc, &num_planes, &mod) || num_planes < 1) {
        c->p_eglDestroyImageKHR(c->dpy, img);
        return -1;
    }

    int fd = -1;
    EGLint stride = 0, offset = 0;
    if (!c->p_eglExportDMABUFImageMESA(c->dpy, img, &fd, &stride, &offset) || fd < 0) {
        c->p_eglDestroyImageKHR(c->dpy, img);
        return -1;
    }

    c->p_eglDestroyImageKHR(c->dpy, img);
    *out_fd = fd;
    *out_stride = (uint32_t)stride;
    *out_fourcc = (uint32_t)fourcc;
    *out_modifier = (uint64_t)mod;
    return 0;
}
