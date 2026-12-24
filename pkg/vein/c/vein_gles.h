#pragma once
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdint.h>
#include <stddef.h>

#define VEIN_GLES_MAX_PLANES 4u

typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t fourcc;
    uint32_t num_planes;
    uint32_t flags;
    uint32_t _pad;
    int32_t  fds[VEIN_GLES_MAX_PLANES];
    uint32_t offsets[VEIN_GLES_MAX_PLANES];
    uint32_t strides[VEIN_GLES_MAX_PLANES];
    uint64_t modifiers[VEIN_GLES_MAX_PLANES];
} VeinGlesDmabuf;

// Context lifecycle
uint64_t vein_gles_create_surfaceless(void);
uint64_t vein_gles_create_gbm(int32_t drm_fd);
void     vein_gles_destroy(uint64_t ctx_id);
int32_t  vein_gles_make_current(uint64_t ctx_id);
int32_t  vein_gles_is_gles3(uint64_t ctx_id);
int32_t  vein_gles_background_effects_available(uint64_t ctx_id);

// Framebuffer objects & scanout
uint64_t vein_gles_create_fbo(uint64_t ctx_id, int32_t width, int32_t height, uint32_t fourcc);
uint64_t vein_gles_create_scanout_fbo(
    uint64_t ctx_id,
    int32_t width,
    int32_t height,
    uint32_t fourcc,
    int32_t *out_dmabuf_fd,
    uint32_t *out_stride,
    uint64_t *out_modifier
);
void     vein_gles_destroy_fbo(uint64_t ctx_id, uint64_t fbo_id);
int32_t  vein_gles_bind_fbo(uint64_t ctx_id, uint64_t fbo_id, int32_t width, int32_t height);
void     vein_gles_finish(uint64_t ctx_id);
int32_t  vein_gles_query_dmabuf_formats(
    uint64_t ctx_id,
    uint32_t *out_fourccs,
    uint64_t *out_modifiers,
    uint32_t max_pairs
);

// Textures (SHM & DMA-BUF)
uint64_t vein_gles_upload_shm(uint64_t ctx_id, const uint8_t *pixels, uint32_t width, uint32_t height, uint32_t stride, uint32_t fourcc);
uint64_t vein_gles_import_dmabuf(uint64_t ctx_id, const VeinGlesDmabuf *desc);
void     vein_gles_destroy_texture(uint64_t ctx_id, uint64_t tex_id);

// Drawing & effects
void     vein_gles_clear(uint64_t ctx_id, float r, float g, float b, float a);
void     vein_gles_set_scissor(uint64_t ctx_id, int32_t x, int32_t y, int32_t w, int32_t h, int32_t fb_h);
void     vein_gles_disable_scissor(uint64_t ctx_id);
int32_t  vein_gles_draw_solid(
    uint64_t ctx_id,
    float x, float y, float w, float h,
    float r, float g, float b, float a,
    float rad_tl, float rad_tr, float rad_br, float rad_bl,
    float alpha,
    int32_t fb_w, int32_t fb_h
);
int32_t  vein_gles_draw_texture(
    uint64_t ctx_id,
    uint64_t tex_id,
    float dst_x, float dst_y, float dst_w, float dst_h,
    float src_x, float src_y, float src_w, float src_h,
    float rad_tl, float rad_tr, float rad_br, float rad_bl,
    float alpha,
    uint32_t transform,
    uint32_t opaque_override,
    int32_t fb_w, int32_t fb_h
);
int32_t  vein_gles_blur_region(
    uint64_t ctx_id,
    uint64_t src_fbo_id,
    float x, float y, float w, float h,
    float rad_tl, float rad_tr, float rad_br, float rad_bl,
    float alpha,
    float radius,
    int32_t fb_w, int32_t fb_h
);

// Readback & DMA-BUF export (screencopy / screenshots)
int32_t  vein_gles_read_pixels(uint64_t ctx_id, uint64_t fbo_id, int32_t x, int32_t y, int32_t w, int32_t h, uint8_t *out_rgba, size_t out_cap);
int32_t  vein_gles_export_dmabuf(uint64_t ctx_id, uint64_t fbo_id, int32_t *out_fd, uint32_t *out_stride, uint32_t *out_fourcc, uint64_t *out_modifier);
