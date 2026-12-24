#pragma once
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

// Max safe keymap size (16 MiB)
#define VEIN_XKB_MAX_KEYMAP_SIZE (16u * 1024u * 1024u)

// RawInputEvent kinds
#define VEIN_IN_NONE                0u
#define VEIN_IN_DEVICE_ADDED        1u
#define VEIN_IN_DEVICE_REMOVED      2u
#define VEIN_IN_KEY                 3u
#define VEIN_IN_POINTER_MOTION      4u
#define VEIN_IN_POINTER_ABS         5u
#define VEIN_IN_POINTER_BUTTON      6u
#define VEIN_IN_POINTER_AXIS_WHEEL  7u
#define VEIN_IN_POINTER_AXIS_FINGER 8u
#define VEIN_IN_POINTER_AXIS_CONT   9u
#define VEIN_IN_TOUCH_DOWN          10u
#define VEIN_IN_TOUCH_UP            11u
#define VEIN_IN_TOUCH_MOTION        12u
#define VEIN_IN_TOUCH_FRAME         13u
#define VEIN_IN_TOUCH_CANCEL        14u
#define VEIN_IN_TABLET_AXIS         15u
#define VEIN_IN_TABLET_PROXIMITY    16u
#define VEIN_IN_TABLET_TIP          17u
#define VEIN_IN_TABLET_BUTTON       18u
#define VEIN_IN_GESTURE_SWIPE_BEGIN 19u
#define VEIN_IN_GESTURE_SWIPE_UPD   20u
#define VEIN_IN_GESTURE_SWIPE_END   21u
#define VEIN_IN_GESTURE_PINCH_BEGIN 22u
#define VEIN_IN_GESTURE_PINCH_UPD   23u
#define VEIN_IN_GESTURE_PINCH_END   24u
#define VEIN_IN_GESTURE_HOLD_BEGIN  25u
#define VEIN_IN_GESTURE_HOLD_END    26u

// Device capability flags
#define VEIN_DEV_CAP_KEYBOARD     (1u << 0)
#define VEIN_DEV_CAP_POINTER      (1u << 1)
#define VEIN_DEV_CAP_TOUCH        (1u << 2)
#define VEIN_DEV_CAP_TABLET_TOOL  (1u << 3)
#define VEIN_DEV_CAP_TABLET_PAD   (1u << 4)
#define VEIN_DEV_CAP_GESTURE      (1u << 5)

// Device config IDs
#define VEIN_CFG_TAP                1u
#define VEIN_CFG_TAP_BUTTON_MAP     2u
#define VEIN_CFG_NATURAL_SCROLL     3u
#define VEIN_CFG_ACCEL_SPEED        4u
#define VEIN_CFG_ACCEL_PROFILE      5u
#define VEIN_CFG_LEFT_HANDED        6u
#define VEIN_CFG_MIDDLE_EMULATION   7u
#define VEIN_CFG_CLICK_METHOD       8u
#define VEIN_CFG_SCROLL_METHOD      9u
#define VEIN_CFG_DWT                10u
#define VEIN_CFG_3FG_DRAG           11u

typedef struct {
    uint32_t kind;
    uint32_t device_id;
    uint64_t time_usec;
    uint32_t code;       // keycode, button, axis, tool_type, cap_mask
    uint32_t state;      // pressed/released, proximity in/out, tip down/up, cancelled
    int32_t  slot;       // touch slot or finger count
    uint32_t _pad;
    double   dx;         // x / dx / tilt_x
    double   dy;         // y / dy / tilt_y
    double   unaccel_dx; // unaccel dx / scale / distance
    double   unaccel_dy; // unaccel dy / rotation / pressure
    double   v120_x;     // axis v120 x / slider
    double   v120_y;     // axis v120 y / wheel
    uint64_t tool_serial;
    uint64_t tool_id;
} VeinRawInputEvent;

typedef struct {
    uint32_t keysym;
    uint32_t mods_depressed;
    uint32_t mods_latched;
    uint32_t mods_locked;
    uint32_t group;
    uint32_t utf8_len;
    uint8_t  utf8[32];
} VeinXkbKeyResult;

// libinput context
uint64_t vein_input_create(uint64_t seat_id, const char *seat_name);
void     vein_input_destroy(uint64_t ctx_id);
int32_t  vein_input_get_fd(uint64_t ctx_id);
int32_t  vein_input_dispatch(uint64_t ctx_id);
int32_t  vein_input_pop_event(uint64_t ctx_id, VeinRawInputEvent *out_ev);
int32_t  vein_input_suspend(uint64_t ctx_id);
int32_t  vein_input_resume(uint64_t ctx_id);
int32_t  vein_input_device_name(uint64_t ctx_id, uint32_t device_id, uint8_t *out_buf, size_t cap);
int32_t  vein_input_device_config_i32(uint64_t ctx_id, uint32_t device_id, uint32_t cfg_id, int32_t val);
int32_t  vein_input_device_config_f64(uint64_t ctx_id, uint32_t device_id, uint32_t cfg_id, double val);
int32_t  vein_input_device_config_calib_matrix(uint64_t ctx_id, uint32_t device_id, const float *matrix6);

// xkbcommon
uint64_t vein_xkb_create_rmlvo(const char *rules, const char *model, const char *layout, const char *variant, const char *options);
uint64_t vein_xkb_keymap_from_fd_safe(int32_t fd, uint64_t claimed_size);
void     vein_xkb_destroy(uint64_t xkb_id);
int32_t  vein_xkb_feed_key(uint64_t xkb_id, uint32_t evdev_keycode, uint32_t pressed, VeinXkbKeyResult *out_res);
int32_t  vein_xkb_get_mods(uint64_t xkb_id, uint32_t *out_dep, uint32_t *out_lat, uint32_t *out_lock, uint32_t *out_group);
int32_t  vein_xkb_export_keymap_memfd(uint64_t xkb_id, uint64_t *out_size);
int32_t  vein_xkb_create_test_memfd(const uint8_t *data, size_t len, uint64_t truncate_size);

#ifdef __cplusplus
}
#endif
