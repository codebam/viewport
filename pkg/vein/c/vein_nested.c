#define _GNU_SOURCE
#include "vein_nested.h"

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client-core.h>

#define MAX_NESTED      8u
#define NESTED_Q_CAP    256u
#define WL_SHM_FORMAT_ARGB8888 0u

// Dynamic libwayland-client function table (avoids hard link dep in package.blood).
typedef struct {
    void *so;
    struct wl_display *(*display_connect)(const char *);
    void (*display_disconnect)(struct wl_display *);
    int (*display_get_fd)(struct wl_display *);
    int (*display_roundtrip)(struct wl_display *);
    int (*display_dispatch_pending)(struct wl_display *);
    int (*display_prepare_read)(struct wl_display *);
    int (*display_read_events)(struct wl_display *);
    void (*display_cancel_read)(struct wl_display *);
    int (*display_flush)(struct wl_display *);
    struct wl_proxy *(*proxy_marshal_flags)(struct wl_proxy *, uint32_t, const struct wl_interface *, uint32_t, uint32_t, ...);
    int (*proxy_add_listener)(struct wl_proxy *, void (**)(void), void *);
    void (*proxy_destroy)(struct wl_proxy *);
    uint32_t (*proxy_get_version)(struct wl_proxy *);

    const struct wl_interface *i_registry;
    const struct wl_interface *i_compositor;
    const struct wl_interface *i_shm;
    const struct wl_interface *i_shm_pool;
    const struct wl_interface *i_buffer;
    const struct wl_interface *i_surface;
    const struct wl_interface *i_seat;
    const struct wl_interface *i_keyboard;
    const struct wl_interface *i_pointer;
    int loaded;
} WlClientApi;

static WlClientApi g_wlc;

static int load_wlc(void) {
    if (g_wlc.loaded) return g_wlc.so ? 0 : -1;
    g_wlc.loaded = 1;
    void *so = dlopen("libwayland-client.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!so) so = dlopen("libwayland-client.so", RTLD_LAZY | RTLD_LOCAL);
    if (!so) return -1;

    #define LOAD_SYM(field, name) do { \
        void *s = dlsym(so, name); \
        if (!s) { dlclose(so); return -1; } \
        memcpy(&g_wlc.field, &s, sizeof(s)); \
    } while (0)

    LOAD_SYM(display_connect, "wl_display_connect");
    LOAD_SYM(display_disconnect, "wl_display_disconnect");
    LOAD_SYM(display_get_fd, "wl_display_get_fd");
    LOAD_SYM(display_roundtrip, "wl_display_roundtrip");
    LOAD_SYM(display_dispatch_pending, "wl_display_dispatch_pending");
    LOAD_SYM(display_prepare_read, "wl_display_prepare_read");
    LOAD_SYM(display_read_events, "wl_display_read_events");
    LOAD_SYM(display_cancel_read, "wl_display_cancel_read");
    LOAD_SYM(display_flush, "wl_display_flush");
    LOAD_SYM(proxy_marshal_flags, "wl_proxy_marshal_flags");
    LOAD_SYM(proxy_add_listener, "wl_proxy_add_listener");
    LOAD_SYM(proxy_destroy, "wl_proxy_destroy");
    LOAD_SYM(proxy_get_version, "wl_proxy_get_version");

    LOAD_SYM(i_registry, "wl_registry_interface");
    LOAD_SYM(i_compositor, "wl_compositor_interface");
    LOAD_SYM(i_shm, "wl_shm_interface");
    LOAD_SYM(i_shm_pool, "wl_shm_pool_interface");
    LOAD_SYM(i_buffer, "wl_buffer_interface");
    LOAD_SYM(i_surface, "wl_surface_interface");
    LOAD_SYM(i_seat, "wl_seat_interface");
    LOAD_SYM(i_keyboard, "wl_keyboard_interface");
    LOAD_SYM(i_pointer, "wl_pointer_interface");
    #undef LOAD_SYM

    g_wlc.so = so;
    return 0;
}

// Minimal static wl_interface descriptors for xdg-shell (v1) and
// zwp_keyboard_shortcuts_inhibit_unstable_v1 (v1).
static const struct wl_interface *k_null_types[8] = { NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL };

static struct wl_interface g_xdg_wm_base_iface;
static struct wl_interface g_xdg_surface_iface;
static struct wl_interface g_xdg_toplevel_iface;
static struct wl_interface g_kbsi_mgr_iface;
static struct wl_interface g_kbsi_inh_iface;

static const struct wl_interface *k_xdg_wm_get_surf_types[2] = { &g_xdg_surface_iface, NULL };
static const struct wl_interface *k_xdg_surf_get_top_types[1] = { &g_xdg_toplevel_iface };
static const struct wl_interface *k_kbsi_inhibit_types[3] = { &g_kbsi_inh_iface, NULL, NULL };

static const struct wl_message k_xdg_wm_reqs[4] = {
    { "destroy", "", k_null_types },
    { "create_positioner", "n", k_null_types },
    { "get_xdg_surface", "no", k_xdg_wm_get_surf_types },
    { "pong", "u", k_null_types },
};
static const struct wl_message k_xdg_wm_evs[1] = {
    { "ping", "u", k_null_types },
};

static const struct wl_message k_xdg_surf_reqs[5] = {
    { "destroy", "", k_null_types },
    { "get_toplevel", "n", k_xdg_surf_get_top_types },
    { "get_popup", "n?oo", k_null_types },
    { "set_window_geometry", "iiii", k_null_types },
    { "ack_configure", "u", k_null_types },
};
static const struct wl_message k_xdg_surf_evs[1] = {
    { "configure", "u", k_null_types },
};

static const struct wl_message k_xdg_top_reqs[14] = {
    { "destroy", "", k_null_types },
    { "set_parent", "?o", k_null_types },
    { "set_title", "s", k_null_types },
    { "set_app_id", "s", k_null_types },
    { "show_window_menu", "ouii", k_null_types },
    { "move", "ou", k_null_types },
    { "resize", "ouu", k_null_types },
    { "set_max_size", "ii", k_null_types },
    { "set_min_size", "ii", k_null_types },
    { "set_maximized", "", k_null_types },
    { "unset_maximized", "", k_null_types },
    { "set_fullscreen", "?o", k_null_types },
    { "unset_fullscreen", "", k_null_types },
    { "set_minimized", "", k_null_types },
};
static const struct wl_message k_xdg_top_evs[2] = {
    { "configure", "iia", k_null_types },
    { "close", "", k_null_types },
};

static const struct wl_message k_kbsi_mgr_reqs[2] = {
    { "destroy", "", k_null_types },
    { "inhibit_shortcuts", "noo", k_kbsi_inhibit_types },
};
static const struct wl_message k_kbsi_inh_reqs[1] = {
    { "destroy", "", k_null_types },
};
static const struct wl_message k_kbsi_inh_evs[2] = {
    { "active", "", k_null_types },
    { "inactive", "", k_null_types },
};

static void init_custom_ifaces(void) {
    static int inited = 0;
    if (inited) return;
    inited = 1;

    k_xdg_wm_get_surf_types[1] = g_wlc.i_surface;
    k_kbsi_inhibit_types[1] = g_wlc.i_surface;
    k_kbsi_inhibit_types[2] = g_wlc.i_seat;

    g_xdg_wm_base_iface.name = "xdg_wm_base";
    g_xdg_wm_base_iface.version = 1;
    g_xdg_wm_base_iface.method_count = 4;
    g_xdg_wm_base_iface.methods = k_xdg_wm_reqs;
    g_xdg_wm_base_iface.event_count = 1;
    g_xdg_wm_base_iface.events = k_xdg_wm_evs;

    g_xdg_surface_iface.name = "xdg_surface";
    g_xdg_surface_iface.version = 1;
    g_xdg_surface_iface.method_count = 5;
    g_xdg_surface_iface.methods = k_xdg_surf_reqs;
    g_xdg_surface_iface.event_count = 1;
    g_xdg_surface_iface.events = k_xdg_surf_evs;

    g_xdg_toplevel_iface.name = "xdg_toplevel";
    g_xdg_toplevel_iface.version = 1;
    g_xdg_toplevel_iface.method_count = 14;
    g_xdg_toplevel_iface.methods = k_xdg_top_reqs;
    g_xdg_toplevel_iface.event_count = 2;
    g_xdg_toplevel_iface.events = k_xdg_top_evs;

    g_kbsi_mgr_iface.name = "zwp_keyboard_shortcuts_inhibit_manager_v1";
    g_kbsi_mgr_iface.version = 1;
    g_kbsi_mgr_iface.method_count = 2;
    g_kbsi_mgr_iface.methods = k_kbsi_mgr_reqs;
    g_kbsi_mgr_iface.event_count = 0;
    g_kbsi_mgr_iface.events = NULL;

    g_kbsi_inh_iface.name = "zwp_keyboard_shortcuts_inhibitor_v1";
    g_kbsi_inh_iface.version = 1;
    g_kbsi_inh_iface.method_count = 1;
    g_kbsi_inh_iface.methods = k_kbsi_inh_reqs;
    g_kbsi_inh_iface.event_count = 2;
    g_kbsi_inh_iface.events = k_kbsi_inh_evs;
}

typedef struct {
    struct wl_display *dpy;
    struct wl_proxy *registry;
    struct wl_proxy *compositor;
    struct wl_proxy *shm;
    struct wl_proxy *xdg_wm;
    struct wl_proxy *seat;
    struct wl_proxy *keyboard;
    struct wl_proxy *pointer;
    struct wl_proxy *surface;
    struct wl_proxy *xdg_surface;
    struct wl_proxy *xdg_toplevel;
    struct wl_proxy *kbsi_mgr;
    struct wl_proxy *kbsi_inh;

    int32_t width;
    int32_t height;
    int32_t pending_w;
    int32_t pending_h;
    int32_t configured;
    int32_t shortcuts_inhibited;
    int32_t want_inhibit;

    VeinNestedEvent q[NESTED_Q_CAP];
    uint32_t q_head;
    uint32_t q_tail;
    uint32_t q_count;

    uint32_t gen;
    uint8_t in_use;
} NestedSlot;

static NestedSlot g_nested[MAX_NESTED];

static NestedSlot *get_nested(uint64_t h) {
    if (h == 0u) return NULL;
    uint32_t idx = (uint32_t)(h & 0xFFFFFFFFu);
    uint32_t gen = (uint32_t)(h >> 32);
    if (idx == 0u || idx > MAX_NESTED) return NULL;
    NestedSlot *s = &g_nested[idx - 1u];
    if (!s->in_use || s->gen != gen) return NULL;
    return s;
}

static void push_ev(NestedSlot *s, const VeinNestedEvent *ev) {
    if (!s || s->q_count >= NESTED_Q_CAP) return;
    s->q[s->q_tail] = *ev;
    s->q_tail = (s->q_tail + 1u) % NESTED_Q_CAP;
    s->q_count++;
}

// --- Listener callbacks ---
static void on_kbsi_active(void *data, struct wl_proxy *inh) {
    (void)inh;
    ((NestedSlot *)data)->shortcuts_inhibited = 1;
}
static void on_kbsi_inactive(void *data, struct wl_proxy *inh) {
    (void)inh;
    ((NestedSlot *)data)->shortcuts_inhibited = 0;
}
static void (*k_kbsi_listener[2])(void) = {
    (void (*)(void))on_kbsi_active,
    (void (*)(void))on_kbsi_inactive,
};

static void on_xdg_wm_ping(void *data, struct wl_proxy *wm, uint32_t serial) {
    (void)data;
    g_wlc.proxy_marshal_flags(wm, 3 /* pong */, NULL, g_wlc.proxy_get_version(wm), 0, serial);
}
static void (*k_xdg_wm_listener[1])(void) = {
    (void (*)(void))on_xdg_wm_ping,
};

static void on_xdg_surf_configure(void *data, struct wl_proxy *surf, uint32_t serial) {
    NestedSlot *s = (NestedSlot *)data;
    g_wlc.proxy_marshal_flags(surf, 4 /* ack_configure */, NULL, g_wlc.proxy_get_version(surf), 0, serial);
    s->configured = 1;
    if (s->pending_w > 0 && s->pending_h > 0 && (s->pending_w != s->width || s->pending_h != s->height)) {
        s->width = s->pending_w;
        s->height = s->pending_h;
        VeinNestedEvent ev;
        memset(&ev, 0, sizeof(ev));
        ev.kind = VEIN_NESTED_EV_RESIZE;
        ev.width = s->width;
        ev.height = s->height;
        push_ev(s, &ev);
    }
}
static void (*k_xdg_surf_listener[1])(void) = {
    (void (*)(void))on_xdg_surf_configure,
};

static void on_xdg_top_configure(void *data, struct wl_proxy *top, int32_t w, int32_t h, struct wl_array *states) {
    (void)top; (void)states;
    NestedSlot *s = (NestedSlot *)data;
    if (w > 0 && h > 0) {
        s->pending_w = w;
        s->pending_h = h;
    }
}
static void on_xdg_top_close(void *data, struct wl_proxy *top) {
    (void)top;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_CLOSE;
    push_ev((NestedSlot *)data, &ev);
}
static void (*k_xdg_top_listener[2])(void) = {
    (void (*)(void))on_xdg_top_configure,
    (void (*)(void))on_xdg_top_close,
};

static void on_kb_keymap(void *d, struct wl_proxy *p, uint32_t fmt, int32_t fd, uint32_t sz) {
    (void)d; (void)p; (void)fmt; (void)sz;
    if (fd >= 0) close(fd);
}
static void on_kb_enter(void *d, struct wl_proxy *p, uint32_t ser, struct wl_proxy *s, struct wl_array *keys) {
    (void)d; (void)p; (void)ser; (void)s; (void)keys;
}
static void on_kb_leave(void *d, struct wl_proxy *p, uint32_t ser, struct wl_proxy *s) {
    (void)d; (void)p; (void)ser; (void)s;
}
static void on_kb_key(void *data, struct wl_proxy *p, uint32_t ser, uint32_t time, uint32_t key, uint32_t state) {
    (void)p; (void)ser;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_KEY;
    ev.time_ms = time;
    ev.key = key;
    ev.state = state;
    push_ev((NestedSlot *)data, &ev);
}
static void on_kb_mods(void *data, struct wl_proxy *p, uint32_t ser, uint32_t dep, uint32_t lat, uint32_t lck, uint32_t grp) {
    (void)p; (void)ser;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_MODIFIERS;
    ev.mods_depressed = dep;
    ev.mods_latched = lat;
    ev.mods_locked = lck;
    ev.mods_group = grp;
    push_ev((NestedSlot *)data, &ev);
}
static void on_kb_repeat(void *d, struct wl_proxy *p, int32_t rate, int32_t delay) {
    (void)d; (void)p; (void)rate; (void)delay;
}
static void (*k_kb_listener[6])(void) = {
    (void (*)(void))on_kb_keymap,
    (void (*)(void))on_kb_enter,
    (void (*)(void))on_kb_leave,
    (void (*)(void))on_kb_key,
    (void (*)(void))on_kb_mods,
    (void (*)(void))on_kb_repeat,
};

static void on_ptr_enter(void *data, struct wl_proxy *p, uint32_t ser, struct wl_proxy *s, wl_fixed_t x, wl_fixed_t y) {
    (void)p; (void)ser; (void)s;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_POINTER_ENTER;
    ev.x = wl_fixed_to_double(x);
    ev.y = wl_fixed_to_double(y);
    push_ev((NestedSlot *)data, &ev);
}
static void on_ptr_leave(void *data, struct wl_proxy *p, uint32_t ser, struct wl_proxy *s) {
    (void)p; (void)ser; (void)s;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_POINTER_LEAVE;
    push_ev((NestedSlot *)data, &ev);
}
static void on_ptr_motion(void *data, struct wl_proxy *p, uint32_t time, wl_fixed_t x, wl_fixed_t y) {
    (void)p;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_POINTER_MOTION;
    ev.time_ms = time;
    ev.x = wl_fixed_to_double(x);
    ev.y = wl_fixed_to_double(y);
    push_ev((NestedSlot *)data, &ev);
}
static void on_ptr_button(void *data, struct wl_proxy *p, uint32_t ser, uint32_t time, uint32_t btn, uint32_t state) {
    (void)p; (void)ser;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_POINTER_BUTTON;
    ev.time_ms = time;
    ev.button = btn;
    ev.state = state;
    push_ev((NestedSlot *)data, &ev);
}
static void on_ptr_axis(void *data, struct wl_proxy *p, uint32_t time, uint32_t axis, wl_fixed_t val) {
    (void)p;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_POINTER_AXIS;
    ev.time_ms = time;
    ev.axis = axis;
    ev.value = wl_fixed_to_double(val);
    push_ev((NestedSlot *)data, &ev);
}
static void on_ptr_frame(void *data, struct wl_proxy *p) {
    (void)p;
    VeinNestedEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = VEIN_NESTED_EV_FRAME;
    push_ev((NestedSlot *)data, &ev);
}
static void on_ptr_axis_source(void *d, struct wl_proxy *p, uint32_t axis_source) {
    (void)d; (void)p; (void)axis_source;
}
static void on_ptr_axis_stop(void *d, struct wl_proxy *p, uint32_t time, uint32_t axis) {
    (void)d; (void)p; (void)time; (void)axis;
}
static void on_ptr_axis_discrete(void *d, struct wl_proxy *p, uint32_t axis, int32_t discrete) {
    (void)d; (void)p; (void)axis; (void)discrete;
}
static void (*k_ptr_listener[9])(void) = {
    (void (*)(void))on_ptr_enter,
    (void (*)(void))on_ptr_leave,
    (void (*)(void))on_ptr_motion,
    (void (*)(void))on_ptr_button,
    (void (*)(void))on_ptr_axis,
    (void (*)(void))on_ptr_frame,
    (void (*)(void))on_ptr_axis_source,
    (void (*)(void))on_ptr_axis_stop,
    (void (*)(void))on_ptr_axis_discrete,
};

static void on_seat_caps(void *data, struct wl_proxy *seat, uint32_t caps) {
    NestedSlot *s = (NestedSlot *)data;
    if ((caps & 2u /* keyboard */) && !s->keyboard) {
        s->keyboard = g_wlc.proxy_marshal_flags(seat, 1 /* get_keyboard */, g_wlc.i_keyboard, g_wlc.proxy_get_version(seat), 0, NULL);
        if (s->keyboard) g_wlc.proxy_add_listener(s->keyboard, k_kb_listener, s);
    }
    if ((caps & 1u /* pointer */) && !s->pointer) {
        s->pointer = g_wlc.proxy_marshal_flags(seat, 0 /* get_pointer */, g_wlc.i_pointer, g_wlc.proxy_get_version(seat), 0, NULL);
        if (s->pointer) g_wlc.proxy_add_listener(s->pointer, k_ptr_listener, s);
    }
}
static void on_seat_name(void *d, struct wl_proxy *p, const char *name) {
    (void)d; (void)p; (void)name;
}
static void (*k_seat_listener[2])(void) = {
    (void (*)(void))on_seat_caps,
    (void (*)(void))on_seat_name,
};

static void on_reg_global(void *data, struct wl_proxy *reg, uint32_t name, const char *iface, uint32_t ver) {
    NestedSlot *s = (NestedSlot *)data;
    if (strcmp(iface, "wl_compositor") == 0) {
        uint32_t v = ver < 4u ? ver : 4u;
        s->compositor = g_wlc.proxy_marshal_flags(reg, 0 /* bind */, g_wlc.i_compositor, v, 0, name, g_wlc.i_compositor->name, v, NULL);
    } else if (strcmp(iface, "wl_shm") == 0) {
        s->shm = g_wlc.proxy_marshal_flags(reg, 0, g_wlc.i_shm, 1, 0, name, g_wlc.i_shm->name, 1, NULL);
    } else if (strcmp(iface, "xdg_wm_base") == 0) {
        s->xdg_wm = g_wlc.proxy_marshal_flags(reg, 0, &g_xdg_wm_base_iface, 1, 0, name, g_xdg_wm_base_iface.name, 1, NULL);
        if (s->xdg_wm) g_wlc.proxy_add_listener(s->xdg_wm, k_xdg_wm_listener, s);
    } else if (strcmp(iface, "wl_seat") == 0 && !s->seat) {
        uint32_t v = ver < 5u ? ver : 5u;
        s->seat = g_wlc.proxy_marshal_flags(reg, 0, g_wlc.i_seat, v, 0, name, g_wlc.i_seat->name, v, NULL);
        if (s->seat) g_wlc.proxy_add_listener(s->seat, k_seat_listener, s);
    } else if (strcmp(iface, "zwp_keyboard_shortcuts_inhibit_manager_v1") == 0 && !s->kbsi_mgr) {
        s->kbsi_mgr = g_wlc.proxy_marshal_flags(reg, 0, &g_kbsi_mgr_iface, 1, 0, name, g_kbsi_mgr_iface.name, 1, NULL);
    }
}
static void on_reg_remove(void *d, struct wl_proxy *r, uint32_t name) {
    (void)d; (void)r; (void)name;
}
static void (*k_reg_listener[2])(void) = {
    (void (*)(void))on_reg_global,
    (void (*)(void))on_reg_remove,
};

static void on_buf_release(void *data, struct wl_proxy *buf) {
    (void)data;
    g_wlc.proxy_destroy(buf);
}
static void (*k_buf_listener[1])(void) = {
    (void (*)(void))on_buf_release,
};

uint64_t vein_nested_create(const char *title, int32_t width, int32_t height, int32_t inhibit_shortcuts) {
    if (load_wlc() != 0) return 0u;
    init_custom_ifaces();

    uint32_t slot = MAX_NESTED;
    for (uint32_t i = 0; i < MAX_NESTED; i++) {
        if (!g_nested[i].in_use) { slot = i; break; }
    }
    if (slot >= MAX_NESTED) return 0u;

    NestedSlot *s = &g_nested[slot];
    uint32_t old_gen = s->gen;
    memset(s, 0, sizeof(*s));
    s->gen = old_gen;
    s->width = width > 0 ? width : 1280;
    s->height = height > 0 ? height : 720;
    s->want_inhibit = inhibit_shortcuts ? 1 : 0;

    s->dpy = g_wlc.display_connect(NULL);
    if (!s->dpy) return 0u;

    s->registry = g_wlc.proxy_marshal_flags((struct wl_proxy *)s->dpy, 1 /* get_registry */, g_wlc.i_registry, 1, 0, NULL);
    if (!s->registry) {
        g_wlc.display_disconnect(s->dpy);
        return 0u;
    }
    g_wlc.proxy_add_listener(s->registry, k_reg_listener, s);
    g_wlc.display_roundtrip(s->dpy);
    g_wlc.display_roundtrip(s->dpy);

    if (!s->compositor || !s->shm || !s->xdg_wm) {
        s->gen = (s->gen + 1u) ? (s->gen + 1u) : 1u;
        s->in_use = 1;
        vein_nested_destroy(((uint64_t)s->gen << 32) | (uint64_t)(slot + 1u));
        return 0u;
    }

    s->surface = g_wlc.proxy_marshal_flags(s->compositor, 0 /* create_surface */, g_wlc.i_surface, g_wlc.proxy_get_version(s->compositor), 0, NULL);
    s->xdg_surface = g_wlc.proxy_marshal_flags(s->xdg_wm, 2 /* get_xdg_surface */, &g_xdg_surface_iface, 1, 0, NULL, s->surface);
    g_wlc.proxy_add_listener(s->xdg_surface, k_xdg_surf_listener, s);
    s->xdg_toplevel = g_wlc.proxy_marshal_flags(s->xdg_surface, 1 /* get_toplevel */, &g_xdg_toplevel_iface, 1, 0, NULL);
    g_wlc.proxy_add_listener(s->xdg_toplevel, k_xdg_top_listener, s);

    g_wlc.proxy_marshal_flags(s->xdg_toplevel, 2 /* set_title */, NULL, 1, 0, title ? title : "vein");
    g_wlc.proxy_marshal_flags(s->xdg_toplevel, 3 /* set_app_id */, NULL, 1, 0, "vein");

    if (s->want_inhibit && s->kbsi_mgr && s->seat) {
        s->kbsi_inh = g_wlc.proxy_marshal_flags(s->kbsi_mgr, 1 /* inhibit_shortcuts */, &g_kbsi_inh_iface, 1, 0, NULL, s->surface, s->seat);
        if (s->kbsi_inh) g_wlc.proxy_add_listener(s->kbsi_inh, k_kbsi_listener, s);
    }

    g_wlc.proxy_marshal_flags(s->surface, 6 /* commit */, NULL, g_wlc.proxy_get_version(s->surface), 0);
    g_wlc.display_roundtrip(s->dpy);

    s->gen = (s->gen + 1u) ? (s->gen + 1u) : 1u;
    s->in_use = 1;
    return ((uint64_t)s->gen << 32) | (uint64_t)(slot + 1u);
}

void vein_nested_destroy(uint64_t handle) {
    NestedSlot *s = get_nested(handle);
    if (!s) return;
    if (s->kbsi_inh) g_wlc.proxy_marshal_flags(s->kbsi_inh, 0, NULL, 1, WL_MARSHAL_FLAG_DESTROY);
    if (s->kbsi_mgr) g_wlc.proxy_marshal_flags(s->kbsi_mgr, 0, NULL, 1, WL_MARSHAL_FLAG_DESTROY);
    if (s->xdg_toplevel) g_wlc.proxy_marshal_flags(s->xdg_toplevel, 0, NULL, 1, WL_MARSHAL_FLAG_DESTROY);
    if (s->xdg_surface) g_wlc.proxy_marshal_flags(s->xdg_surface, 0, NULL, 1, WL_MARSHAL_FLAG_DESTROY);
    if (s->surface) g_wlc.proxy_destroy(s->surface);
    if (s->keyboard) g_wlc.proxy_destroy(s->keyboard);
    if (s->pointer) g_wlc.proxy_destroy(s->pointer);
    if (s->seat) g_wlc.proxy_destroy(s->seat);
    if (s->xdg_wm) g_wlc.proxy_marshal_flags(s->xdg_wm, 0, NULL, 1, WL_MARSHAL_FLAG_DESTROY);
    if (s->shm) g_wlc.proxy_destroy(s->shm);
    if (s->compositor) g_wlc.proxy_destroy(s->compositor);
    if (s->registry) g_wlc.proxy_destroy(s->registry);
    if (s->dpy) g_wlc.display_disconnect(s->dpy);
    s->in_use = 0;
}

int32_t vein_nested_get_fd(uint64_t handle) {
    NestedSlot *s = get_nested(handle);
    return (s && s->dpy) ? g_wlc.display_get_fd(s->dpy) : -1;
}

int32_t vein_nested_dispatch(uint64_t handle, int32_t timeout_ms) {
    NestedSlot *s = get_nested(handle);
    if (!s || !s->dpy) return -1;

    while (g_wlc.display_prepare_read(s->dpy) != 0) {
        g_wlc.display_dispatch_pending(s->dpy);
    }
    g_wlc.display_flush(s->dpy);

    struct pollfd pfd;
    pfd.fd = g_wlc.display_get_fd(s->dpy);
    pfd.events = POLLIN;
    pfd.revents = 0;
    int pr = poll(&pfd, 1, timeout_ms);
    if (pr > 0 && (pfd.revents & POLLIN)) {
        g_wlc.display_read_events(s->dpy);
        return g_wlc.display_dispatch_pending(s->dpy);
    } else {
        g_wlc.display_cancel_read(s->dpy);
        return pr < 0 ? -1 : 0;
    }
}

int32_t vein_nested_pop_event(uint64_t handle, VeinNestedEvent *out_ev) {
    NestedSlot *s = get_nested(handle);
    if (!s || !out_ev || s->q_count == 0u) return 0;
    *out_ev = s->q[s->q_head];
    s->q_head = (s->q_head + 1u) % NESTED_Q_CAP;
    s->q_count--;
    return 1;
}

int32_t vein_nested_present_shm(uint64_t handle, const uint8_t *rgba, int32_t width, int32_t height, int32_t stride) {
    NestedSlot *s = get_nested(handle);
    if (!s || !s->shm || !s->surface || !rgba || width <= 0 || height <= 0 || stride < width * 4) {
        return -1;
    }
    size_t out_stride = (size_t)width * 4u;
    size_t size = out_stride * (size_t)height;
    int fd = memfd_create("vein-nested-shm", MFD_CLOEXEC);
    if (fd < 0) return -1;
    if (ftruncate(fd, (off_t)size) != 0) {
        close(fd);
        return -1;
    }
    uint8_t *map = (uint8_t *)mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        close(fd);
        return -1;
    }
    // Convert RGBA -> ARGB8888 (little-endian B,G,R,A)
    for (int32_t y = 0; y < height; y++) {
        const uint8_t *src = rgba + (size_t)y * (size_t)stride;
        uint8_t *dst = map + (size_t)y * out_stride;
        for (int32_t x = 0; x < width; x++) {
            dst[x*4+0] = src[x*4+2];
            dst[x*4+1] = src[x*4+1];
            dst[x*4+2] = src[x*4+0];
            dst[x*4+3] = src[x*4+3];
        }
    }
    munmap(map, size);

    struct wl_proxy *pool = g_wlc.proxy_marshal_flags(s->shm, 0 /* create_pool */, g_wlc.i_shm_pool, 1, 0, NULL, fd, (int32_t)size);
    close(fd);
    if (!pool) return -1;

    struct wl_proxy *buf = g_wlc.proxy_marshal_flags(pool, 0 /* create_buffer */, g_wlc.i_buffer, 1, 0, NULL, 0, width, height, (int32_t)out_stride, WL_SHM_FORMAT_ARGB8888);
    g_wlc.proxy_destroy(pool);
    if (!buf) return -1;
    g_wlc.proxy_add_listener(buf, k_buf_listener, s);

    g_wlc.proxy_marshal_flags(s->surface, 1 /* attach */, NULL, g_wlc.proxy_get_version(s->surface), 0, buf, 0, 0);
    g_wlc.proxy_marshal_flags(s->surface, 2 /* damage */, NULL, g_wlc.proxy_get_version(s->surface), 0, 0, 0, width, height);
    g_wlc.proxy_marshal_flags(s->surface, 6 /* commit */, NULL, g_wlc.proxy_get_version(s->surface), 0);
    g_wlc.display_flush(s->dpy);
    return 0;
}

void vein_nested_set_title(uint64_t handle, const char *title) {
    NestedSlot *s = get_nested(handle);
    if (!s || !s->xdg_toplevel) return;
    g_wlc.proxy_marshal_flags(s->xdg_toplevel, 2 /* set_title */, NULL, 1, 0, title ? title : "vein");
    g_wlc.display_flush(s->dpy);
}

int32_t vein_nested_shortcuts_inhibited(uint64_t handle) {
    NestedSlot *s = get_nested(handle);
    return (s && s->shortcuts_inhibited) ? 1 : 0;
}
