#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "vein_input.h"
#include "vein_session_udev.h"

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <libinput.h>
#include <libudev.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include <xkbcommon/xkbcommon.h>

#define VEIN_MAX_INPUT_CTXS   8u
#define VEIN_MAX_INPUT_DEVS   256u
#define VEIN_MAX_OPEN_TRACK   256u
#define VEIN_MAX_XKB_STATES   64u
#define VEIN_INPUT_RING_CAP   256u

typedef struct {
    int32_t fd;
    int32_t seat_dev_id;
} TrackedFd;

typedef struct {
    uint32_t id;
    struct libinput_device *dev;
} InputDevEntry;

typedef struct {
    uint64_t seat_id;
    struct udev *udev;
    struct libinput *li;
    uint32_t next_dev_id;
    InputDevEntry devs[VEIN_MAX_INPUT_DEVS];
    TrackedFd fds[VEIN_MAX_OPEN_TRACK];
    VeinRawInputEvent ring[VEIN_INPUT_RING_CAP];
    uint32_t head;
    uint32_t tail;
    uint32_t count;
} VeinInputCtx;

typedef struct {
    struct xkb_context *ctx;
    struct xkb_keymap *keymap;
    struct xkb_state *state;
} VeinXkbCtx;

static VeinInputCtx *g_inputs[VEIN_MAX_INPUT_CTXS];
static VeinXkbCtx *g_xkb[VEIN_MAX_XKB_STATES];

typedef enum libinput_config_status (*fn_3fg_drag_set_t)(struct libinput_device *, int);

static VeinInputCtx *input_lookup(uint64_t ctx_id) {
    if (ctx_id == 0 || ctx_id > VEIN_MAX_INPUT_CTXS) return NULL;
    return g_inputs[ctx_id - 1u];
}

static VeinXkbCtx *xkb_lookup(uint64_t xkb_id) {
    if (xkb_id == 0 || xkb_id > VEIN_MAX_XKB_STATES) return NULL;
    return g_xkb[xkb_id - 1u];
}

static void input_push_event(VeinInputCtx *ctx, const VeinRawInputEvent *ev) {
    if (!ctx || !ev) return;
    if (ctx->count == VEIN_INPUT_RING_CAP) {
        ctx->head = (ctx->head + 1u) % VEIN_INPUT_RING_CAP;
        ctx->count--;
    }
    ctx->ring[ctx->tail] = *ev;
    ctx->tail = (ctx->tail + 1u) % VEIN_INPUT_RING_CAP;
    ctx->count++;
}

static uint32_t dev_find_or_add(VeinInputCtx *ctx, struct libinput_device *dev) {
    if (!ctx || !dev) return 0u;
    for (uint32_t i = 0; i < VEIN_MAX_INPUT_DEVS; i++) {
        if (ctx->devs[i].dev == dev) return ctx->devs[i].id;
    }
    for (uint32_t i = 0; i < VEIN_MAX_INPUT_DEVS; i++) {
        if (!ctx->devs[i].dev) {
            ctx->devs[i].id = ctx->next_dev_id++;
            ctx->devs[i].dev = dev;
            libinput_device_ref(dev);
            return ctx->devs[i].id;
        }
    }
    return 0u;
}

static uint32_t dev_remove(VeinInputCtx *ctx, struct libinput_device *dev) {
    if (!ctx || !dev) return 0u;
    for (uint32_t i = 0; i < VEIN_MAX_INPUT_DEVS; i++) {
        if (ctx->devs[i].dev == dev) {
            uint32_t id = ctx->devs[i].id;
            libinput_device_unref(ctx->devs[i].dev);
            ctx->devs[i].dev = NULL;
            ctx->devs[i].id = 0u;
            return id;
        }
    }
    return 0u;
}

static struct libinput_device *dev_lookup_by_id(VeinInputCtx *ctx, uint32_t id) {
    if (!ctx || id == 0u) return NULL;
    for (uint32_t i = 0; i < VEIN_MAX_INPUT_DEVS; i++) {
        if (ctx->devs[i].id == id && ctx->devs[i].dev) return ctx->devs[i].dev;
    }
    return NULL;
}

static uint32_t dev_cap_mask(struct libinput_device *dev) {
    uint32_t m = 0u;
    if (!dev) return m;
    if (libinput_device_has_capability(dev, LIBINPUT_DEVICE_CAP_KEYBOARD)) m |= VEIN_DEV_CAP_KEYBOARD;
    if (libinput_device_has_capability(dev, LIBINPUT_DEVICE_CAP_POINTER)) m |= VEIN_DEV_CAP_POINTER;
    if (libinput_device_has_capability(dev, LIBINPUT_DEVICE_CAP_TOUCH)) m |= VEIN_DEV_CAP_TOUCH;
    if (libinput_device_has_capability(dev, LIBINPUT_DEVICE_CAP_TABLET_TOOL)) m |= VEIN_DEV_CAP_TABLET_TOOL;
    if (libinput_device_has_capability(dev, LIBINPUT_DEVICE_CAP_TABLET_PAD)) m |= VEIN_DEV_CAP_TABLET_PAD;
    if (libinput_device_has_capability(dev, LIBINPUT_DEVICE_CAP_GESTURE)) m |= VEIN_DEV_CAP_GESTURE;
    return m;
}

static int open_restricted(const char *path, int flags, void *user_data) {
    VeinInputCtx *ctx = (VeinInputCtx *)user_data;
    if (!path) return -EINVAL;
    int32_t fd = -1;
    int32_t seat_dev_id = -1;
    if (ctx && ctx->seat_id != 0u) {
        int32_t rc = vein_seat_open_restricted_internal(ctx->seat_id, path, &fd, &seat_dev_id);
        if (rc == 0 && fd >= 0) {
            for (uint32_t i = 0; i < VEIN_MAX_OPEN_TRACK; i++) {
                if (ctx->fds[i].fd < 0) {
                    ctx->fds[i].fd = fd;
                    ctx->fds[i].seat_dev_id = seat_dev_id;
                    break;
                }
            }
            return fd;
        }
        return rc < 0 ? rc : -EACCES;
    }
    int direct = open(path, flags | O_CLOEXEC);
    return direct < 0 ? -errno : direct;
}

static void close_restricted(int fd, void *user_data) {
    VeinInputCtx *ctx = (VeinInputCtx *)user_data;
    if (fd < 0) return;
    if (ctx && ctx->seat_id != 0u) {
        for (uint32_t i = 0; i < VEIN_MAX_OPEN_TRACK; i++) {
            if (ctx->fds[i].fd == fd) {
                int32_t dev_id = ctx->fds[i].seat_dev_id;
                ctx->fds[i].fd = -1;
                ctx->fds[i].seat_dev_id = -1;
                if (dev_id >= 0) {
                    vein_seat_close_restricted_internal(ctx->seat_id, dev_id);
                }
                close(fd);
                return;
            }
        }
    }
    close(fd);
}

static const struct libinput_interface g_li_iface = {
    .open_restricted = open_restricted,
    .close_restricted = close_restricted,
};

uint64_t vein_input_create(uint64_t seat_id, const char *seat_name) {
    uint32_t slot = VEIN_MAX_INPUT_CTXS;
    for (uint32_t i = 0; i < VEIN_MAX_INPUT_CTXS; i++) {
        if (!g_inputs[i]) {
            slot = i;
            break;
        }
    }
    if (slot == VEIN_MAX_INPUT_CTXS) return 0u;

    VeinInputCtx *ctx = (VeinInputCtx *)calloc(1, sizeof(VeinInputCtx));
    if (!ctx) return 0u;
    ctx->seat_id = seat_id;
    ctx->next_dev_id = 1u;
    for (uint32_t i = 0; i < VEIN_MAX_OPEN_TRACK; i++) {
        ctx->fds[i].fd = -1;
        ctx->fds[i].seat_dev_id = -1;
    }

    ctx->udev = udev_new();
    if (!ctx->udev) {
        free(ctx);
        return 0u;
    }
    ctx->li = libinput_udev_create_context(&g_li_iface, ctx, ctx->udev);
    if (!ctx->li) {
        udev_unref(ctx->udev);
        free(ctx);
        return 0u;
    }
    const char *sname = (seat_name && seat_name[0] != '\0') ? seat_name : "seat0";
    if (libinput_udev_assign_seat(ctx->li, sname) != 0) {
        libinput_unref(ctx->li);
        udev_unref(ctx->udev);
        free(ctx);
        return 0u;
    }
    g_inputs[slot] = ctx;
    return (uint64_t)(slot + 1u);
}

void vein_input_destroy(uint64_t ctx_id) {
    if (ctx_id == 0 || ctx_id > VEIN_MAX_INPUT_CTXS) return;
    VeinInputCtx *ctx = g_inputs[ctx_id - 1u];
    if (!ctx) return;
    g_inputs[ctx_id - 1u] = NULL;
    for (uint32_t i = 0; i < VEIN_MAX_INPUT_DEVS; i++) {
        if (ctx->devs[i].dev) {
            libinput_device_unref(ctx->devs[i].dev);
            ctx->devs[i].dev = NULL;
        }
    }
    if (ctx->li) libinput_unref(ctx->li);
    if (ctx->udev) udev_unref(ctx->udev);
    free(ctx);
}

int32_t vein_input_get_fd(uint64_t ctx_id) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    if (!ctx || !ctx->li) return -1;
    return (int32_t)libinput_get_fd(ctx->li);
}

int32_t vein_input_suspend(uint64_t ctx_id) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    if (!ctx || !ctx->li) return -1;
    libinput_suspend(ctx->li);
    return 0;
}

int32_t vein_input_resume(uint64_t ctx_id) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    if (!ctx || !ctx->li) return -1;
    return (int32_t)libinput_resume(ctx->li);
}

static void translate_pointer_axis(VeinInputCtx *ctx, struct libinput_event *ev, uint32_t kind, uint32_t dev_id) {
    struct libinput_event_pointer *p = libinput_event_get_pointer_event(ev);
    VeinRawInputEvent r;
    memset(&r, 0, sizeof(r));
    r.kind = kind;
    r.device_id = dev_id;
    r.time_usec = libinput_event_pointer_get_time_usec(p);
    if (libinput_event_pointer_has_axis(p, LIBINPUT_POINTER_AXIS_SCROLL_VERTICAL)) {
        r.dy = libinput_event_pointer_get_scroll_value(p, LIBINPUT_POINTER_AXIS_SCROLL_VERTICAL);
        if (kind == VEIN_IN_POINTER_AXIS_WHEEL) {
            r.v120_y = libinput_event_pointer_get_scroll_value_v120(p, LIBINPUT_POINTER_AXIS_SCROLL_VERTICAL);
        }
    }
    if (libinput_event_pointer_has_axis(p, LIBINPUT_POINTER_AXIS_SCROLL_HORIZONTAL)) {
        r.dx = libinput_event_pointer_get_scroll_value(p, LIBINPUT_POINTER_AXIS_SCROLL_HORIZONTAL);
        if (kind == VEIN_IN_POINTER_AXIS_WHEEL) {
            r.v120_x = libinput_event_pointer_get_scroll_value_v120(p, LIBINPUT_POINTER_AXIS_SCROLL_HORIZONTAL);
        }
    }
    input_push_event(ctx, &r);
}

int32_t vein_input_dispatch(uint64_t ctx_id) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    if (!ctx || !ctx->li) return -1;
    int rc = libinput_dispatch(ctx->li);
    if (rc != 0) return (int32_t)rc;

    int32_t drained = 0;
    struct libinput_event *ev = NULL;
    while ((ev = libinput_get_event(ctx->li)) != NULL) {
        enum libinput_event_type t = libinput_event_get_type(ev);
        struct libinput_device *dev = libinput_event_get_device(ev);
        VeinRawInputEvent r;
        memset(&r, 0, sizeof(r));

        switch (t) {
        case LIBINPUT_EVENT_DEVICE_ADDED:
            r.kind = VEIN_IN_DEVICE_ADDED;
            r.device_id = dev_find_or_add(ctx, dev);
            r.code = dev_cap_mask(dev);
            input_push_event(ctx, &r);
            break;
        case LIBINPUT_EVENT_DEVICE_REMOVED:
            r.kind = VEIN_IN_DEVICE_REMOVED;
            r.device_id = dev_remove(ctx, dev);
            input_push_event(ctx, &r);
            break;
        case LIBINPUT_EVENT_KEYBOARD_KEY: {
            struct libinput_event_keyboard *k = libinput_event_get_keyboard_event(ev);
            r.kind = VEIN_IN_KEY;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_keyboard_get_time_usec(k);
            r.code = libinput_event_keyboard_get_key(k);
            r.state = (libinput_event_keyboard_get_key_state(k) == LIBINPUT_KEY_STATE_PRESSED) ? 1u : 0u;
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_POINTER_MOTION: {
            struct libinput_event_pointer *p = libinput_event_get_pointer_event(ev);
            r.kind = VEIN_IN_POINTER_MOTION;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_pointer_get_time_usec(p);
            r.dx = libinput_event_pointer_get_dx(p);
            r.dy = libinput_event_pointer_get_dy(p);
            r.unaccel_dx = libinput_event_pointer_get_dx_unaccelerated(p);
            r.unaccel_dy = libinput_event_pointer_get_dy_unaccelerated(p);
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_POINTER_MOTION_ABSOLUTE: {
            struct libinput_event_pointer *p = libinput_event_get_pointer_event(ev);
            r.kind = VEIN_IN_POINTER_ABS;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_pointer_get_time_usec(p);
            r.dx = libinput_event_pointer_get_absolute_x_transformed(p, 1.0);
            r.dy = libinput_event_pointer_get_absolute_y_transformed(p, 1.0);
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_POINTER_BUTTON: {
            struct libinput_event_pointer *p = libinput_event_get_pointer_event(ev);
            r.kind = VEIN_IN_POINTER_BUTTON;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_pointer_get_time_usec(p);
            r.code = libinput_event_pointer_get_button(p);
            r.state = (libinput_event_pointer_get_button_state(p) == LIBINPUT_BUTTON_STATE_PRESSED) ? 1u : 0u;
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_POINTER_SCROLL_WHEEL:
            translate_pointer_axis(ctx, ev, VEIN_IN_POINTER_AXIS_WHEEL, dev_find_or_add(ctx, dev));
            break;
        case LIBINPUT_EVENT_POINTER_SCROLL_FINGER:
            translate_pointer_axis(ctx, ev, VEIN_IN_POINTER_AXIS_FINGER, dev_find_or_add(ctx, dev));
            break;
        case LIBINPUT_EVENT_POINTER_SCROLL_CONTINUOUS:
            translate_pointer_axis(ctx, ev, VEIN_IN_POINTER_AXIS_CONT, dev_find_or_add(ctx, dev));
            break;
        case LIBINPUT_EVENT_TOUCH_DOWN: {
            struct libinput_event_touch *tc = libinput_event_get_touch_event(ev);
            r.kind = VEIN_IN_TOUCH_DOWN;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_touch_get_time_usec(tc);
            r.slot = libinput_event_touch_get_seat_slot(tc);
            r.dx = libinput_event_touch_get_x_transformed(tc, 1.0);
            r.dy = libinput_event_touch_get_y_transformed(tc, 1.0);
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_TOUCH_UP: {
            struct libinput_event_touch *tc = libinput_event_get_touch_event(ev);
            r.kind = VEIN_IN_TOUCH_UP;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_touch_get_time_usec(tc);
            r.slot = libinput_event_touch_get_seat_slot(tc);
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_TOUCH_MOTION: {
            struct libinput_event_touch *tc = libinput_event_get_touch_event(ev);
            r.kind = VEIN_IN_TOUCH_MOTION;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_touch_get_time_usec(tc);
            r.slot = libinput_event_touch_get_seat_slot(tc);
            r.dx = libinput_event_touch_get_x_transformed(tc, 1.0);
            r.dy = libinput_event_touch_get_y_transformed(tc, 1.0);
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_TOUCH_FRAME:
            r.kind = VEIN_IN_TOUCH_FRAME;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_touch_get_time_usec(libinput_event_get_touch_event(ev));
            input_push_event(ctx, &r);
            break;
        case LIBINPUT_EVENT_TOUCH_CANCEL:
            r.kind = VEIN_IN_TOUCH_CANCEL;
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_touch_get_time_usec(libinput_event_get_touch_event(ev));
            input_push_event(ctx, &r);
            break;
        case LIBINPUT_EVENT_TABLET_TOOL_AXIS:
        case LIBINPUT_EVENT_TABLET_TOOL_PROXIMITY:
        case LIBINPUT_EVENT_TABLET_TOOL_TIP:
        case LIBINPUT_EVENT_TABLET_TOOL_BUTTON: {
            struct libinput_event_tablet_tool *tb = libinput_event_get_tablet_tool_event(ev);
            struct libinput_tablet_tool *tool = libinput_event_tablet_tool_get_tool(tb);
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_tablet_tool_get_time_usec(tb);
            r.dx = libinput_event_tablet_tool_get_x_transformed(tb, 1.0);
            r.dy = libinput_event_tablet_tool_get_y_transformed(tb, 1.0);
            r.unaccel_dx = libinput_event_tablet_tool_get_distance(tb);
            r.unaccel_dy = libinput_event_tablet_tool_get_pressure(tb);
            r.v120_x = libinput_event_tablet_tool_get_slider_position(tb);
            r.v120_y = libinput_event_tablet_tool_get_wheel_delta(tb);
            if (tool) {
                r.tool_serial = libinput_tablet_tool_get_serial(tool);
                r.tool_id = libinput_tablet_tool_get_tool_id(tool);
            }
            if (t == LIBINPUT_EVENT_TABLET_TOOL_AXIS) {
                r.kind = VEIN_IN_TABLET_AXIS;
            } else if (t == LIBINPUT_EVENT_TABLET_TOOL_PROXIMITY) {
                r.kind = VEIN_IN_TABLET_PROXIMITY;
                r.state = (libinput_event_tablet_tool_get_proximity_state(tb) == LIBINPUT_TABLET_TOOL_PROXIMITY_STATE_IN) ? 1u : 0u;
            } else if (t == LIBINPUT_EVENT_TABLET_TOOL_TIP) {
                r.kind = VEIN_IN_TABLET_TIP;
                r.state = (libinput_event_tablet_tool_get_tip_state(tb) == LIBINPUT_TABLET_TOOL_TIP_DOWN) ? 1u : 0u;
            } else {
                r.kind = VEIN_IN_TABLET_BUTTON;
                r.code = libinput_event_tablet_tool_get_button(tb);
                r.state = (libinput_event_tablet_tool_get_button_state(tb) == LIBINPUT_BUTTON_STATE_PRESSED) ? 1u : 0u;
            }
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_GESTURE_SWIPE_BEGIN:
        case LIBINPUT_EVENT_GESTURE_SWIPE_UPDATE:
        case LIBINPUT_EVENT_GESTURE_SWIPE_END: {
            struct libinput_event_gesture *g = libinput_event_get_gesture_event(ev);
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_gesture_get_time_usec(g);
            r.slot = libinput_event_gesture_get_finger_count(g);
            if (t == LIBINPUT_EVENT_GESTURE_SWIPE_BEGIN) {
                r.kind = VEIN_IN_GESTURE_SWIPE_BEGIN;
            } else if (t == LIBINPUT_EVENT_GESTURE_SWIPE_UPDATE) {
                r.kind = VEIN_IN_GESTURE_SWIPE_UPD;
                r.dx = libinput_event_gesture_get_dx(g);
                r.dy = libinput_event_gesture_get_dy(g);
            } else {
                r.kind = VEIN_IN_GESTURE_SWIPE_END;
                r.state = libinput_event_gesture_get_cancelled(g) ? 1u : 0u;
            }
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_GESTURE_PINCH_BEGIN:
        case LIBINPUT_EVENT_GESTURE_PINCH_UPDATE:
        case LIBINPUT_EVENT_GESTURE_PINCH_END: {
            struct libinput_event_gesture *g = libinput_event_get_gesture_event(ev);
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_gesture_get_time_usec(g);
            r.slot = libinput_event_gesture_get_finger_count(g);
            if (t == LIBINPUT_EVENT_GESTURE_PINCH_BEGIN) {
                r.kind = VEIN_IN_GESTURE_PINCH_BEGIN;
            } else if (t == LIBINPUT_EVENT_GESTURE_PINCH_UPDATE) {
                r.kind = VEIN_IN_GESTURE_PINCH_UPD;
                r.dx = libinput_event_gesture_get_dx(g);
                r.dy = libinput_event_gesture_get_dy(g);
                r.unaccel_dx = libinput_event_gesture_get_scale(g);
                r.unaccel_dy = libinput_event_gesture_get_angle_delta(g);
            } else {
                r.kind = VEIN_IN_GESTURE_PINCH_END;
                r.state = libinput_event_gesture_get_cancelled(g) ? 1u : 0u;
            }
            input_push_event(ctx, &r);
            break;
        }
        case LIBINPUT_EVENT_GESTURE_HOLD_BEGIN:
        case LIBINPUT_EVENT_GESTURE_HOLD_END: {
            struct libinput_event_gesture *g = libinput_event_get_gesture_event(ev);
            r.device_id = dev_find_or_add(ctx, dev);
            r.time_usec = libinput_event_gesture_get_time_usec(g);
            r.slot = libinput_event_gesture_get_finger_count(g);
            if (t == LIBINPUT_EVENT_GESTURE_HOLD_BEGIN) {
                r.kind = VEIN_IN_GESTURE_HOLD_BEGIN;
            } else {
                r.kind = VEIN_IN_GESTURE_HOLD_END;
                r.state = libinput_event_gesture_get_cancelled(g) ? 1u : 0u;
            }
            input_push_event(ctx, &r);
            break;
        }
        default:
            break;
        }

        libinput_event_destroy(ev);
        drained++;
    }
    return drained;
}

int32_t vein_input_pop_event(uint64_t ctx_id, VeinRawInputEvent *out_ev) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    if (!ctx || !out_ev) return -1;
    if (ctx->count == 0u) return 0;
    *out_ev = ctx->ring[ctx->head];
    ctx->head = (ctx->head + 1u) % VEIN_INPUT_RING_CAP;
    ctx->count--;
    return 1;
}

int32_t vein_input_device_name(uint64_t ctx_id, uint32_t device_id, uint8_t *out_buf, size_t cap) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    struct libinput_device *dev = dev_lookup_by_id(ctx, device_id);
    if (!dev || !out_buf || cap == 0) return -1;
    const char *name = libinput_device_get_name(dev);
    if (!name) return 0;
    size_t n = strlen(name);
    if (n > cap) n = cap;
    memcpy(out_buf, name, n);
    return (int32_t)n;
}

int32_t vein_input_device_config_i32(uint64_t ctx_id, uint32_t device_id, uint32_t cfg_id, int32_t val) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    struct libinput_device *dev = dev_lookup_by_id(ctx, device_id);
    if (!dev) return -ENODEV;
    enum libinput_config_status st = LIBINPUT_CONFIG_STATUS_UNSUPPORTED;

    switch (cfg_id) {
    case VEIN_CFG_TAP:
        st = libinput_device_config_tap_set_enabled(dev, val ? LIBINPUT_CONFIG_TAP_ENABLED : LIBINPUT_CONFIG_TAP_DISABLED);
        break;
    case VEIN_CFG_TAP_BUTTON_MAP:
        st = libinput_device_config_tap_set_button_map(dev, val ? LIBINPUT_CONFIG_TAP_MAP_LMR : LIBINPUT_CONFIG_TAP_MAP_LRM);
        break;
    case VEIN_CFG_NATURAL_SCROLL:
        st = libinput_device_config_scroll_set_natural_scroll_enabled(dev, val ? 1 : 0);
        break;
    case VEIN_CFG_ACCEL_PROFILE:
        if (val == 0) st = libinput_device_config_accel_set_profile(dev, LIBINPUT_CONFIG_ACCEL_PROFILE_NONE);
        else if (val == 1) st = libinput_device_config_accel_set_profile(dev, LIBINPUT_CONFIG_ACCEL_PROFILE_FLAT);
        else st = libinput_device_config_accel_set_profile(dev, LIBINPUT_CONFIG_ACCEL_PROFILE_ADAPTIVE);
        break;
    case VEIN_CFG_LEFT_HANDED:
        st = libinput_device_config_left_handed_set(dev, val ? 1 : 0);
        break;
    case VEIN_CFG_MIDDLE_EMULATION:
        st = libinput_device_config_middle_emulation_set_enabled(dev, val ? LIBINPUT_CONFIG_MIDDLE_EMULATION_ENABLED : LIBINPUT_CONFIG_MIDDLE_EMULATION_DISABLED);
        break;
    case VEIN_CFG_CLICK_METHOD:
        if (val == 0) st = libinput_device_config_click_set_method(dev, LIBINPUT_CONFIG_CLICK_METHOD_NONE);
        else if (val == 1) st = libinput_device_config_click_set_method(dev, LIBINPUT_CONFIG_CLICK_METHOD_BUTTON_AREAS);
        else st = libinput_device_config_click_set_method(dev, LIBINPUT_CONFIG_CLICK_METHOD_CLICKFINGER);
        break;
    case VEIN_CFG_SCROLL_METHOD:
        if (val == 0) st = libinput_device_config_scroll_set_method(dev, LIBINPUT_CONFIG_SCROLL_NO_SCROLL);
        else if (val == 1) st = libinput_device_config_scroll_set_method(dev, LIBINPUT_CONFIG_SCROLL_2FG);
        else if (val == 2) st = libinput_device_config_scroll_set_method(dev, LIBINPUT_CONFIG_SCROLL_EDGE);
        else st = libinput_device_config_scroll_set_method(dev, LIBINPUT_CONFIG_SCROLL_ON_BUTTON_DOWN);
        break;
    case VEIN_CFG_DWT:
        st = libinput_device_config_dwt_set_enabled(dev, val ? LIBINPUT_CONFIG_DWT_ENABLED : LIBINPUT_CONFIG_DWT_DISABLED);
        break;
    case VEIN_CFG_3FG_DRAG: {
        void *sym = dlsym(RTLD_DEFAULT, "libinput_device_config_3fg_drag_set_enabled");
        if (!sym) return -ENOTSUP;
        fn_3fg_drag_set_t fn = NULL;
        memcpy(&fn, &sym, sizeof(fn));
        st = fn(dev, val);
        break;
    }
    default:
        return -EINVAL;
    }

    if (st == LIBINPUT_CONFIG_STATUS_SUCCESS) return 0;
    if (st == LIBINPUT_CONFIG_STATUS_UNSUPPORTED) return -ENOTSUP;
    return -EINVAL;
}

int32_t vein_input_device_config_f64(uint64_t ctx_id, uint32_t device_id, uint32_t cfg_id, double val) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    struct libinput_device *dev = dev_lookup_by_id(ctx, device_id);
    if (!dev) return -ENODEV;
    if (cfg_id != VEIN_CFG_ACCEL_SPEED) return -EINVAL;
    enum libinput_config_status st = libinput_device_config_accel_set_speed(dev, val);
    if (st == LIBINPUT_CONFIG_STATUS_SUCCESS) return 0;
    if (st == LIBINPUT_CONFIG_STATUS_UNSUPPORTED) return -ENOTSUP;
    return -EINVAL;
}

int32_t vein_input_device_config_calib_matrix(uint64_t ctx_id, uint32_t device_id, const float *matrix6) {
    VeinInputCtx *ctx = input_lookup(ctx_id);
    struct libinput_device *dev = dev_lookup_by_id(ctx, device_id);
    if (!dev || !matrix6) return -EINVAL;
    enum libinput_config_status st = libinput_device_config_calibration_set_matrix(dev, matrix6);
    if (st == LIBINPUT_CONFIG_STATUS_SUCCESS) return 0;
    if (st == LIBINPUT_CONFIG_STATUS_UNSUPPORTED) return -ENOTSUP;
    return -EINVAL;
}

static uint64_t xkb_alloc_slot(struct xkb_context *ctx, struct xkb_keymap *keymap) {
    uint32_t slot = VEIN_MAX_XKB_STATES;
    for (uint32_t i = 0; i < VEIN_MAX_XKB_STATES; i++) {
        if (!g_xkb[i]) {
            slot = i;
            break;
        }
    }
    if (slot == VEIN_MAX_XKB_STATES) {
        xkb_keymap_unref(keymap);
        xkb_context_unref(ctx);
        return 0u;
    }
    struct xkb_state *state = xkb_state_new(keymap);
    if (!state) {
        xkb_keymap_unref(keymap);
        xkb_context_unref(ctx);
        return 0u;
    }
    VeinXkbCtx *xc = (VeinXkbCtx *)calloc(1, sizeof(VeinXkbCtx));
    if (!xc) {
        xkb_state_unref(state);
        xkb_keymap_unref(keymap);
        xkb_context_unref(ctx);
        return 0u;
    }
    xc->ctx = ctx;
    xc->keymap = keymap;
    xc->state = state;
    g_xkb[slot] = xc;
    return (uint64_t)(slot + 1u);
}

uint64_t vein_xkb_create_rmlvo(const char *rules, const char *model, const char *layout, const char *variant, const char *options) {
    struct xkb_context *ctx = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
    if (!ctx) return 0u;
    struct xkb_rule_names names;
    memset(&names, 0, sizeof(names));
    names.rules = (rules && rules[0] != '\0') ? rules : NULL;
    names.model = (model && model[0] != '\0') ? model : NULL;
    names.layout = (layout && layout[0] != '\0') ? layout : NULL;
    names.variant = (variant && variant[0] != '\0') ? variant : NULL;
    names.options = (options && options[0] != '\0') ? options : NULL;

    struct xkb_keymap *keymap = xkb_keymap_new_from_names(ctx, &names, XKB_KEYMAP_COMPILE_NO_FLAGS);
    if (!keymap) {
        xkb_context_unref(ctx);
        return 0u;
    }
    return xkb_alloc_slot(ctx, keymap);
}

// Hostile-client-safe keymap loader: NEVER mmap past st_size!
// Verifies regular file, bounds <= 16 MiB, st_size >= claimed_size, and reads into heap buffer.
uint64_t vein_xkb_keymap_from_fd_safe(int32_t fd, uint64_t claimed_size) {
    if (fd < 0) return 0u;
    if (claimed_size == 0u || claimed_size > (uint64_t)VEIN_XKB_MAX_KEYMAP_SIZE) return 0u;

    struct stat st;
    if (fstat(fd, &st) != 0) return 0u;
    if (!S_ISREG(st.st_mode)) return 0u;
    if (st.st_size < 0 || (uint64_t)st.st_size < claimed_size) return 0u;

    size_t sz = (size_t)claimed_size;
    char *buf = (char *)malloc(sz + 1u);
    if (!buf) return 0u;

    size_t off = 0u;
    while (off < sz) {
        ssize_t n = pread(fd, buf + off, sz - off, (off_t)off);
        if (n < 0) {
            if (errno == EINTR) continue;
            free(buf);
            return 0u;
        }
        if (n == 0) {
            // File shrank concurrently before full claimed_size read -> reject safely!
            free(buf);
            return 0u;
        }
        off += (size_t)n;
    }
    buf[sz] = '\0';

    size_t parse_len = sz;
    if (parse_len > 0u && buf[parse_len - 1u] == '\0') {
        parse_len--;
    }

    struct xkb_context *ctx = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
    if (!ctx) {
        free(buf);
        return 0u;
    }
    struct xkb_keymap *keymap = xkb_keymap_new_from_buffer(
        ctx, buf, parse_len, XKB_KEYMAP_FORMAT_TEXT_V1, XKB_KEYMAP_COMPILE_NO_FLAGS
    );
    free(buf);
    if (!keymap) {
        xkb_context_unref(ctx);
        return 0u;
    }
    return xkb_alloc_slot(ctx, keymap);
}

void vein_xkb_destroy(uint64_t xkb_id) {
    if (xkb_id == 0 || xkb_id > VEIN_MAX_XKB_STATES) return;
    VeinXkbCtx *xc = g_xkb[xkb_id - 1u];
    if (!xc) return;
    g_xkb[xkb_id - 1u] = NULL;
    if (xc->state) xkb_state_unref(xc->state);
    if (xc->keymap) xkb_keymap_unref(xc->keymap);
    if (xc->ctx) xkb_context_unref(xc->ctx);
    free(xc);
}

int32_t vein_xkb_feed_key(uint64_t xkb_id, uint32_t evdev_keycode, uint32_t pressed, VeinXkbKeyResult *out_res) {
    VeinXkbCtx *xc = xkb_lookup(xkb_id);
    if (!xc || !xc->state || !out_res) return -1;
    memset(out_res, 0, sizeof(*out_res));

    xkb_keycode_t xkb_code = (xkb_keycode_t)(evdev_keycode + 8u);
    out_res->keysym = (uint32_t)xkb_state_key_get_one_sym(xc->state, xkb_code);
    int ulen = xkb_state_key_get_utf8(xc->state, xkb_code, (char *)out_res->utf8, sizeof(out_res->utf8) - 1u);
    if (ulen > 0) {
        out_res->utf8_len = (uint32_t)ulen;
    }

    xkb_state_update_key(xc->state, xkb_code, pressed ? XKB_KEY_DOWN : XKB_KEY_UP);

    out_res->mods_depressed = (uint32_t)xkb_state_serialize_mods(xc->state, XKB_STATE_MODS_DEPRESSED);
    out_res->mods_latched = (uint32_t)xkb_state_serialize_mods(xc->state, XKB_STATE_MODS_LATCHED);
    out_res->mods_locked = (uint32_t)xkb_state_serialize_mods(xc->state, XKB_STATE_MODS_LOCKED);
    out_res->group = (uint32_t)xkb_state_serialize_layout(xc->state, XKB_STATE_LAYOUT_EFFECTIVE);
    return 0;
}

int32_t vein_xkb_get_mods(uint64_t xkb_id, uint32_t *out_dep, uint32_t *out_lat, uint32_t *out_lock, uint32_t *out_group) {
    VeinXkbCtx *xc = xkb_lookup(xkb_id);
    if (!xc || !xc->state) return -1;
    if (out_dep) *out_dep = (uint32_t)xkb_state_serialize_mods(xc->state, XKB_STATE_MODS_DEPRESSED);
    if (out_lat) *out_lat = (uint32_t)xkb_state_serialize_mods(xc->state, XKB_STATE_MODS_LATCHED);
    if (out_lock) *out_lock = (uint32_t)xkb_state_serialize_mods(xc->state, XKB_STATE_MODS_LOCKED);
    if (out_group) *out_group = (uint32_t)xkb_state_serialize_layout(xc->state, XKB_STATE_LAYOUT_EFFECTIVE);
    return 0;
}

int32_t vein_xkb_export_keymap_memfd(uint64_t xkb_id, uint64_t *out_size) {
    VeinXkbCtx *xc = xkb_lookup(xkb_id);
    if (!xc || !xc->keymap || !out_size) return -1;

    char *str = xkb_keymap_get_as_string(xc->keymap, XKB_KEYMAP_FORMAT_TEXT_V1);
    if (!str) return -1;
    size_t len = strlen(str) + 1u; // include trailing NUL per wl_keyboard spec

    int fd = memfd_create("vein-xkb-keymap", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) {
        free(str);
        return -errno;
    }

    size_t off = 0u;
    while (off < len) {
        ssize_t n = write(fd, str + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            close(fd);
            free(str);
            return -errno;
        }
        off += (size_t)n;
    }
    free(str);

    fcntl(fd, F_ADD_SEALS, F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_WRITE | F_SEAL_SEAL);
    lseek(fd, 0, SEEK_SET);
    *out_size = (uint64_t)len;
    return (int32_t)fd;
}

int32_t vein_xkb_create_test_memfd(const uint8_t *data, size_t len, uint64_t truncate_size) {
    int fd = memfd_create("vein-xkb-test", MFD_CLOEXEC);
    if (fd < 0) return -errno;
    size_t off = 0u;
    while (data && off < len) {
        ssize_t n = write(fd, data + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            close(fd);
            return -errno;
        }
        off += (size_t)n;
    }
    if (ftruncate(fd, (off_t)truncate_size) != 0) {
        int e = errno;
        close(fd);
        return -e;
    }
    lseek(fd, 0, SEEK_SET);
    return (int32_t)fd;
}
