#pragma once
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#define VEIN_MAX_DMABUF_PLANES 4u
#define VEIN_DRM_MODE_MAX      64u
#define VEIN_DRM_SNAP_MAX      128u

// Colorspace / HDR enums
#define VEIN_DRM_COLORSPACE_DEFAULT   0u
#define VEIN_DRM_COLORSPACE_BT2020RGB 1u
#define VEIN_HDR_EOTF_TRADITIONAL_GAMMA 0u
#define VEIN_HDR_EOTF_PQ                2u

// Lease error codes normalized
#define VEIN_DRM_MASTER_DROP_DENIED 1

typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t refresh_mhz;
    uint32_t flags;
    uint32_t type;
    uint32_t preferred;
    uint32_t clock_khz;
    uint32_t _pad;
    uint8_t  name[32];
} VeinDrmMode;

typedef struct {
    uint32_t connector_id;
    uint32_t connector_type;
    uint32_t connector_type_id;
    uint32_t connected;
    uint32_t crtc_id;
    uint32_t physical_w_mm;
    uint32_t physical_h_mm;
    uint32_t non_desktop;
    uint32_t mode_count;
    uint32_t has_hdr_metadata;
    uint32_t hdr_max_cll;
    uint32_t hdr_max_fall;
    uint32_t hdr_min_luma_0001;
    uint32_t _pad;
    uint8_t  make[32];
    uint8_t  model[32];
    uint8_t  serial[32];
} VeinDrmConnectorInfo;

typedef struct {
    uint32_t crtc_id;
    uint32_t active;
    uint32_t mode_valid;
    uint32_t width;
    uint32_t height;
    uint32_t refresh_mhz;
} VeinDrmCrtcInfo;

typedef struct {
    uint32_t plane_id;
    uint32_t possible_crtcs;
    uint32_t plane_type; // 0=overlay, 1=primary, 2=cursor
    uint32_t crtc_id;
} VeinDrmPlaneInfo;

typedef struct {
    uint32_t crtc_id;
    uint32_t frame;
    uint32_t sec;
    uint32_t usec;
    uint64_t user_data;
} VeinDrmFlipEvent;

typedef struct {
    uint64_t bo_handle;
    uint32_t width;
    uint32_t height;
    uint32_t format;
    uint32_t num_planes;
    uint64_t modifier;
    int32_t  fds[VEIN_MAX_DMABUF_PLANES];
    uint32_t strides[VEIN_MAX_DMABUF_PLANES];
    uint32_t offsets[VEIN_MAX_DMABUF_PLANES];
} VeinGbmExport;

typedef struct {
    uint32_t eotf;
    uint32_t max_cll;
    uint32_t max_fall;
    uint32_t max_luma;
    uint32_t min_luma_0001;
    uint32_t _pad;
} VeinHdrStaticMeta;

// libdrm atomic KMS
uint64_t vein_drm_open_fd(int32_t fd);
void     vein_drm_close(uint64_t drm_id);
int32_t  vein_drm_get_fd(uint64_t drm_id);
int32_t  vein_drm_snapshot_state(uint64_t drm_id);
int32_t  vein_drm_restore_state(uint64_t drm_id);
int32_t  vein_drm_enum_connectors(uint64_t drm_id, VeinDrmConnectorInfo *out_conns, uint32_t max_conns);
int32_t  vein_drm_get_connector_modes(uint64_t drm_id, uint32_t connector_id, VeinDrmMode *out_modes, uint32_t max_modes);
int32_t  vein_drm_enum_crtcs(uint64_t drm_id, VeinDrmCrtcInfo *out_crtcs, uint32_t max_crtcs);
int32_t  vein_drm_enum_planes(uint64_t drm_id, VeinDrmPlaneInfo *out_planes, uint32_t max_planes);
int32_t  vein_drm_set_vrr(uint64_t drm_id, uint32_t crtc_id, uint32_t enabled);
int32_t  vein_drm_set_hdr_metadata(uint64_t drm_id, uint32_t connector_id, uint32_t colorspace, const VeinHdrStaticMeta *meta);
int32_t  vein_drm_set_gamma_lut(uint64_t drm_id, uint32_t crtc_id, const uint16_t *rgb, uint32_t lut_size);
int32_t  vein_drm_set_ctm(uint64_t drm_id, uint32_t crtc_id, const int64_t *matrix9);
int32_t  vein_drm_atomic_modeset_commit(
    uint64_t drm_id,
    uint32_t connector_id,
    uint32_t crtc_id,
    uint32_t plane_id,
    uint32_t fb_id,
    uint32_t mode_index,
    uint32_t test_only,
    uint32_t allow_modeset,
    uint64_t user_data
);
int32_t  vein_drm_handle_events(uint64_t drm_id);
int32_t  vein_drm_pop_flip_event(uint64_t drm_id, VeinDrmFlipEvent *out_ev);
int32_t  vein_drm_create_lease(uint64_t drm_id, const uint32_t *object_ids, uint32_t object_count, uint32_t *out_lessee_id);
int32_t  vein_drm_revoke_lease(uint64_t drm_id, uint32_t lessee_id);
int32_t  vein_drm_drop_master_safe(uint64_t drm_id);
int32_t  vein_drm_parse_edid(const uint8_t *edid, size_t len, VeinDrmConnectorInfo *out_info);
int32_t  vein_drm_present_dumb(
    uint64_t drm_id,
    uint32_t connector_id,
    uint32_t crtc_id,
    uint32_t mode_index,
    const uint8_t *bgra,
    uint32_t width,
    uint32_t height,
    uint32_t stride
);
int32_t  vein_drm_present_dumb_region(
    uint64_t drm_id,
    uint32_t connector_id,
    uint32_t crtc_id,
    uint32_t mode_index,
    const uint8_t *bgra,
    uint32_t fb_width,
    uint32_t fb_height,
    uint32_t fb_stride,
    uint32_t src_x,
    uint32_t src_y,
    uint32_t out_w,
    uint32_t out_h
);
int32_t  vein_drm_move_cursor(
    uint64_t drm_id,
    uint32_t crtc_id,
    int32_t x,
    int32_t y,
    int32_t visible
);
int32_t  vein_drm_set_cursor_image(
    uint64_t drm_id,
    uint32_t crtc_id,
    const uint8_t *bgra,
    uint32_t width,
    uint32_t height,
    int32_t hot_x,
    int32_t hot_y
);
int32_t  vein_drm_get_gamma_size(uint64_t drm_id, uint32_t crtc_id);
uint64_t vein_drm_device_rdev(uint64_t drm_id);
uint32_t vein_drm_add_fb_from_dmabuf(
    uint64_t drm_id,
    uint32_t width,
    uint32_t height,
    uint32_t fourcc,
    uint32_t stride,
    uint32_t offset,
    uint64_t modifier,
    int32_t dmabuf_fd
);
void     vein_drm_rm_fb(uint64_t drm_id, uint32_t fb_id);
int32_t  vein_drm_present_fb(
    uint64_t drm_id,
    uint32_t connector_id,
    uint32_t crtc_id,
    uint32_t mode_index,
    uint32_t fb_id
);

// DRM timeline syncobj (wp_linux_drm_syncobj_v1)
uint32_t vein_drm_syncobj_import(uint64_t drm_id, int32_t syncobj_fd);
void     vein_drm_syncobj_destroy(uint64_t drm_id, uint32_t handle);
int32_t  vein_drm_syncobj_wait(uint64_t drm_id, uint32_t handle, uint64_t point, int64_t timeout_ms);
int32_t  vein_drm_syncobj_signal(uint64_t drm_id, uint32_t handle, uint64_t point);

// libgbm buffer objects
uint64_t vein_gbm_create_device(int32_t drm_fd);
void     vein_gbm_destroy_device(uint64_t gbm_id);
uint64_t vein_gbm_bo_create(
    uint64_t gbm_id,
    uint32_t width,
    uint32_t height,
    uint32_t format,
    const uint64_t *modifiers,
    uint32_t modifier_count,
    uint32_t flags,
    VeinGbmExport *out_export
);
void     vein_gbm_bo_destroy(uint64_t gbm_id, uint64_t bo_handle);

#ifdef __cplusplus
}
#endif
