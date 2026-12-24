#pragma once
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdint.h>
#include <stddef.h>

#define VEIN_CLIENT_CAP_DEFAULT   0x00000001u
#define VEIN_CLIENT_CAP_XWAYLAND  0x00000002u
#define VEIN_CLIENT_CAP_SANDBOXED 0x00000004u

#define VEIN_MAX_ARGS 8u

// Event kinds produced by vein_wl_core.c -> Blood
#define VEIN_WL_EV_CLIENT_CONNECT    1u
#define VEIN_WL_EV_CLIENT_DISCONNECT 2u
#define VEIN_WL_EV_GLOBAL_BIND       3u
#define VEIN_WL_EV_REQUEST           4u
#define VEIN_WL_EV_OBJ_DESTROY       5u
#define VEIN_WL_EV_SHM_SIGBUS        6u

// Arg wire types in VeinWlArg
#define VEIN_ARG_NONE   0u
#define VEIN_ARG_INT    1u
#define VEIN_ARG_UINT   2u
#define VEIN_ARG_FIXED  3u
#define VEIN_ARG_STR    4u
#define VEIN_ARG_OBJ    5u
#define VEIN_ARG_NEW_ID 6u
#define VEIN_ARG_ARRAY  7u
#define VEIN_ARG_FD     8u

typedef struct {
    uint32_t kind;
    uint32_t iface_idx;
    int32_t  i;
    uint32_t u;
    int32_t  fixed_raw;
    uint64_t obj_id;
    uint32_t offset;
    uint32_t len;
    int32_t  fd;
    uint32_t _pad;
} VeinWlArg;

typedef struct {
    uint32_t kind;
    uint32_t iface_idx;
    uint32_t opcode;
    uint32_t version;
    uint64_t client_id;
    uint64_t obj_id;
    uint64_t new_obj_id;
    uint32_t global_id;
    uint32_t arg_count;
    VeinWlArg args[VEIN_MAX_ARGS];
} VeinWlEvent;

typedef struct {
    uint32_t cap_mask;
    int32_t  pid;
    uint32_t uid;
    uint32_t gid;
} VeinClientCreds;

typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t format;
    int32_t  offset;
    uint32_t data_len;
} VeinShmCopyMeta;

// Display & protocol core
uint64_t vein_wl_display_create(void);
void     vein_wl_display_destroy(uint64_t disp_id);
int32_t  vein_wl_display_add_socket(uint64_t disp_id, const char *name);
int32_t  vein_wl_display_add_socket_auto(uint64_t disp_id, uint8_t *out_buf, size_t out_cap);
int32_t  vein_wl_display_get_fd(uint64_t disp_id);
uint64_t vein_wl_client_create_fd(uint64_t disp_id, int32_t fd, uint32_t cap_mask);
void     vein_wl_client_set_caps(uint64_t client_id, uint32_t cap_mask);
int32_t  vein_wl_client_get_creds(uint64_t client_id, VeinClientCreds *out_creds);
void     vein_wl_client_destroy(uint64_t client_id);
uint32_t vein_wl_global_create(uint64_t disp_id, uint32_t iface_idx, uint32_t version, uint32_t required_caps, uint32_t forbidden_caps);
void     vein_wl_global_destroy(uint64_t disp_id, uint32_t global_id);
void     vein_wl_set_default_output(uint64_t disp_id, int32_t width, int32_t height, int32_t refresh_mhz);
void     vein_wl_set_dmabuf_feedback(uint64_t disp_id, int32_t table_fd, uint32_t table_size, uint64_t main_dev, uint32_t num_formats, const uint16_t *linear_indices, uint32_t linear_count);
uint64_t vein_wl_add_output_global(uint64_t disp_id, uint64_t output_id, int32_t x, int32_t y, int32_t w, int32_t h, int32_t refresh_mhz, int32_t phys_w_mm, int32_t phys_h_mm, const char *name, const char *desc);
uint64_t vein_wl_obj_output_id(uint64_t obj_id);
void     vein_wl_upsert_toplevel_snap(uint64_t disp_id, uint64_t win_id, const char *app_id, const char *title);
void     vein_wl_remove_toplevel_snap(uint64_t disp_id, uint64_t win_id);
uint64_t vein_wl_obj_window_id(uint64_t obj_id);
int32_t  vein_wl_dispatch_once(uint64_t disp_id, int32_t timeout_ms);
void     vein_wl_flush_clients(uint64_t disp_id);
uint32_t vein_wl_event_count(uint64_t disp_id);
int32_t  vein_wl_pop_event(uint64_t disp_id, VeinWlEvent *out_ev, uint8_t *payload_buf, size_t payload_cap);
uint64_t vein_wl_resource_create_server(uint64_t client_id, uint32_t iface_idx, uint32_t version);
void     vein_wl_resource_destroy(uint64_t obj_id);
int32_t  vein_wl_post_event(uint64_t obj_id, uint32_t opcode, const VeinWlArg *args, uint32_t arg_count, const uint8_t *payload, size_t payload_len);
void     vein_wl_post_error(uint64_t obj_id, uint32_t code, const char *msg);
void     vein_wl_post_no_memory(uint64_t client_id);
uint32_t vein_wl_obj_version(uint64_t obj_id);
uint32_t vein_wl_obj_iface(uint64_t obj_id);
uint64_t vein_wl_obj_client(uint64_t obj_id);
int32_t  vein_wl_shm_copy_buffer(uint64_t buffer_obj_id, uint8_t *dst, size_t dst_cap, VeinShmCopyMeta *out_meta);
uint32_t vein_wl_shm_buffer_size(uint64_t buffer_obj_id);
int32_t  vein_wl_shm_write_buffer(uint64_t buffer_obj_id, const uint8_t *src, size_t src_len, uint32_t src_w, uint32_t src_h, uint32_t src_stride, int32_t reg_x, int32_t reg_y);
int32_t  vein_wl_shm_init(uint64_t disp_id);
int32_t  vein_wl_create_memfd_with_bytes(const uint8_t *data, size_t len);
void     vein_wl_close_fd(int32_t fd);
