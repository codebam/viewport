#pragma once
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdint.h>
#include <stddef.h>

#define VEIN_VK_MAX_PLANES 4u

// YCbCr matrix / range / siting codes (wp-color-representation-v1 aligned)
#define VEIN_YCBCR_MATRIX_AUTO   0u
#define VEIN_YCBCR_MATRIX_BT709  1u
#define VEIN_YCBCR_MATRIX_BT601  2u
#define VEIN_YCBCR_MATRIX_BT2020 3u

#define VEIN_YCBCR_RANGE_AUTO   0u
#define VEIN_YCBCR_RANGE_NARROW 1u
#define VEIN_YCBCR_RANGE_FULL   2u

#define VEIN_YCBCR_SITING_COSITED_EVEN 0u
#define VEIN_YCBCR_SITING_MIDPOINT     1u

typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t fourcc;
    uint32_t num_planes;
    uint32_t ycbcr_matrix;
    uint32_t ycbcr_range;
    uint32_t ycbcr_siting;
    uint32_t _pad;
    int32_t  fds[VEIN_VK_MAX_PLANES];
    uint32_t offsets[VEIN_VK_MAX_PLANES];
    uint32_t strides[VEIN_VK_MAX_PLANES];
    uint64_t modifiers[VEIN_VK_MAX_PLANES];
} VeinVkDmabuf;

// Exact 128-byte push constant block matching viewport-vulkan/shaders/common.glsl
typedef struct {
    float pos_a[4];
    float pos_b[4];
    float tex_a[4];
    float color[4];
    float misc[4];
    float csc0[4];
    float csc1[4];
    float csc2[4];
} VeinVkPush;

// Context lifecycle
uint64_t vein_vk_create(uint64_t drm_dev_t, int32_t prefer_software);
void     vein_vk_destroy(uint64_t ctx_id);
int32_t  vein_vk_has_dmabuf_import(uint64_t ctx_id);
int32_t  vein_vk_has_ycbcr(uint64_t ctx_id);
int32_t  vein_vk_has_external_semaphore(uint64_t ctx_id);
int32_t  vein_vk_device_name(uint64_t ctx_id, uint8_t *out_buf, size_t cap);

// Render targets
uint64_t vein_vk_create_target(uint64_t ctx_id, int32_t width, int32_t height, uint32_t fourcc);
uint64_t vein_vk_create_scanout_target(
    uint64_t ctx_id,
    int32_t drm_fd,
    int32_t width,
    int32_t height,
    uint32_t fourcc,
    int32_t *out_dmabuf_fd,
    uint32_t *out_stride,
    uint64_t *out_modifier
);
void     vein_vk_destroy_target(uint64_t ctx_id, uint64_t target_id);
int32_t  vein_vk_query_dmabuf_formats(
    uint64_t ctx_id,
    uint32_t *out_fourccs,
    uint64_t *out_modifiers,
    uint32_t max_pairs
);

// Textures (SHM & DMA-BUF with YCbCr conversion cache)
uint64_t vein_vk_upload_shm(uint64_t ctx_id, const uint8_t *pixels, uint32_t width, uint32_t height, uint32_t stride, uint32_t fourcc);
uint64_t vein_vk_import_dmabuf(uint64_t ctx_id, const VeinVkDmabuf *desc);
void     vein_vk_destroy_texture(uint64_t ctx_id, uint64_t tex_id);

// 3D Color LUT (.cube RGBA float data, size^3 samples, R varying fastest)
int32_t  vein_vk_upload_lut(uint64_t ctx_id, uint32_t size, const float *rgba_data, size_t float_count);
void     vein_vk_clear_lut(uint64_t ctx_id);

// Frame recording & submission
int32_t  vein_vk_begin_frame(uint64_t ctx_id, uint64_t target_id, float r, float g, float b, float a);
int32_t  vein_vk_draw_solid(uint64_t ctx_id, const VeinVkPush *push);
int32_t  vein_vk_draw_texture(uint64_t ctx_id, uint64_t tex_id, const VeinVkPush *push);
int32_t  vein_vk_capture_and_blur(uint64_t ctx_id, uint64_t target_id, float x, float y, float w, float h, float alpha, int32_t fb_w, int32_t fb_h);
int32_t  vein_vk_end_frame(uint64_t ctx_id, uint64_t target_id, int32_t wait_sync_fd, int32_t *out_signal_sync_fd);

// Staging readback
int32_t  vein_vk_read_pixels(uint64_t ctx_id, uint64_t target_id, int32_t x, int32_t y, int32_t w, int32_t h, uint8_t *out_rgba, size_t out_cap);
int32_t  vein_vk_read_pixels_bgra(uint64_t ctx_id, uint64_t target_id, int32_t x, int32_t y, int32_t w, int32_t h, uint8_t *out_bgra, size_t out_cap);
