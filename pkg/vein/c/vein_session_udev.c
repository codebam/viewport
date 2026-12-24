#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "vein_session_udev.h"

#include <errno.h>
#include <fcntl.h>
#include <libseat.h>
#include <libudev.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <unistd.h>

#define VEIN_SEAT_RING_CAP 64u
#define VEIN_MAX_SEATS     16u
#define VEIN_MAX_UDEV_MONS 16u

typedef struct {
    struct libseat *seat;
    int32_t active;
    VeinSeatEvent ring[VEIN_SEAT_RING_CAP];
    uint32_t head;
    uint32_t tail;
    uint32_t count;
} VeinSeatCtx;

typedef struct {
    struct udev *udev;
    struct udev_monitor *mon;
    int32_t fd;
} VeinUdevMonCtx;

static VeinSeatCtx *g_seats[VEIN_MAX_SEATS];
static VeinUdevMonCtx *g_udev_mons[VEIN_MAX_UDEV_MONS];

static void copy_str_z(uint8_t *dst, size_t cap, const char *src) {
    if (!dst || cap == 0) return;
    memset(dst, 0, cap);
    if (!src) return;
    size_t n = strlen(src);
    if (n >= cap) n = cap - 1;
    memcpy(dst, src, n);
}

static void seat_push_event(VeinSeatCtx *ctx, uint32_t kind) {
    if (!ctx) return;
    if (ctx->count == VEIN_SEAT_RING_CAP) {
        ctx->head = (ctx->head + 1u) % VEIN_SEAT_RING_CAP;
        ctx->count--;
    }
    ctx->ring[ctx->tail].kind = kind;
    ctx->ring[ctx->tail]._pad = 0u;
    ctx->tail = (ctx->tail + 1u) % VEIN_SEAT_RING_CAP;
    ctx->count++;
}

static void on_enable_seat(struct libseat *seat, void *userdata) {
    (void)seat;
    VeinSeatCtx *ctx = (VeinSeatCtx *)userdata;
    if (!ctx) return;
    ctx->active = 1;
    seat_push_event(ctx, VEIN_SEAT_EV_ENABLE);
}

static void on_disable_seat(struct libseat *seat, void *userdata) {
    VeinSeatCtx *ctx = (VeinSeatCtx *)userdata;
    if (!ctx) return;
    ctx->active = 0;
    seat_push_event(ctx, VEIN_SEAT_EV_DISABLE);
    if (seat) {
        libseat_disable_seat(seat);
    }
}

static struct libseat_seat_listener g_seat_listener = {
    .enable_seat = on_enable_seat,
    .disable_seat = on_disable_seat,
};

static VeinSeatCtx *seat_lookup(uint64_t seat_id) {
    if (seat_id == 0 || seat_id > VEIN_MAX_SEATS) return NULL;
    return g_seats[seat_id - 1u];
}

static VeinUdevMonCtx *udev_mon_lookup(uint64_t mon_id) {
    if (mon_id == 0 || mon_id > VEIN_MAX_UDEV_MONS) return NULL;
    return g_udev_mons[mon_id - 1u];
}

uint64_t vein_seat_open(void) {
    uint32_t slot = VEIN_MAX_SEATS;
    for (uint32_t i = 0; i < VEIN_MAX_SEATS; i++) {
        if (!g_seats[i]) {
            slot = i;
            break;
        }
    }
    if (slot == VEIN_MAX_SEATS) return 0u;

    VeinSeatCtx *ctx = (VeinSeatCtx *)calloc(1, sizeof(VeinSeatCtx));
    if (!ctx) return 0u;

    struct libseat *seat = libseat_open_seat(&g_seat_listener, ctx);
    if (!seat) {
        free(ctx);
        return 0u;
    }
    ctx->seat = seat;
    g_seats[slot] = ctx;
    return (uint64_t)(slot + 1u);
}

void vein_seat_close(uint64_t seat_id) {
    if (seat_id == 0 || seat_id > VEIN_MAX_SEATS) return;
    VeinSeatCtx *ctx = g_seats[seat_id - 1u];
    if (!ctx) return;
    g_seats[seat_id - 1u] = NULL;
    if (ctx->seat) {
        libseat_close_seat(ctx->seat);
    }
    free(ctx);
}

int32_t vein_seat_get_fd(uint64_t seat_id) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !ctx->seat) return -1;
    return (int32_t)libseat_get_fd(ctx->seat);
}

int32_t vein_seat_dispatch(uint64_t seat_id, int32_t timeout_ms) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !ctx->seat) return -1;
    return (int32_t)libseat_dispatch(ctx->seat, timeout_ms);
}

int32_t vein_seat_switch_session(uint64_t seat_id, int32_t session) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !ctx->seat) return -1;
    return (int32_t)libseat_switch_session(ctx->seat, session);
}

int32_t vein_seat_open_device(uint64_t seat_id, const char *path, int32_t *out_fd) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !ctx->seat || !path || !out_fd) return -EINVAL;
    int fd = -1;
    int dev_id = libseat_open_device(ctx->seat, path, &fd);
    if (dev_id < 0) return -errno;
    *out_fd = (int32_t)fd;
    return (int32_t)dev_id;
}

int32_t vein_seat_close_device(uint64_t seat_id, int32_t device_id) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !ctx->seat || device_id < 0) return -EINVAL;
    return (int32_t)libseat_close_device(ctx->seat, device_id);
}

int32_t vein_seat_pop_event(uint64_t seat_id, VeinSeatEvent *out_ev) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !out_ev) return -1;
    if (ctx->count == 0u) return 0;
    *out_ev = ctx->ring[ctx->head];
    ctx->head = (ctx->head + 1u) % VEIN_SEAT_RING_CAP;
    ctx->count--;
    return 1;
}

int32_t vein_seat_name(uint64_t seat_id, uint8_t *out_buf, size_t cap) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !ctx->seat || !out_buf || cap == 0) return -1;
    const char *name = libseat_seat_name(ctx->seat);
    if (!name) return -1;
    size_t n = strlen(name);
    if (n > cap) n = cap;
    memcpy(out_buf, name, n);
    return (int32_t)n;
}

int32_t vein_seat_is_active(uint64_t seat_id) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx) return 0;
    return ctx->active;
}

int32_t vein_seat_open_restricted_internal(uint64_t seat_id, const char *path, int32_t *out_fd, int32_t *out_dev_id) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !ctx->seat || !path || !out_fd || !out_dev_id) return -EINVAL;
    int fd = -1;
    int dev_id = libseat_open_device(ctx->seat, path, &fd);
    if (dev_id < 0) return -errno;
    *out_fd = (int32_t)fd;
    *out_dev_id = (int32_t)dev_id;
    return 0;
}

int32_t vein_seat_close_restricted_internal(uint64_t seat_id, int32_t dev_id) {
    VeinSeatCtx *ctx = seat_lookup(seat_id);
    if (!ctx || !ctx->seat || dev_id < 0) return -EINVAL;
    return (int32_t)libseat_close_device(ctx->seat, dev_id);
}

int32_t vein_seat_socketpair_unix(int32_t *out_fd0, int32_t *out_fd1) {
    if (!out_fd0 || !out_fd1) return -EINVAL;
    int sv[2] = {-1, -1};
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0, sv) < 0) {
        return -errno;
    }
    *out_fd0 = (int32_t)sv[0];
    *out_fd1 = (int32_t)sv[1];
    return 0;
}

int32_t vein_seat_fd_read(int32_t fd, uint8_t *buf, size_t cap) {
    if (fd < 0 || (!buf && cap > 0)) return -EINVAL;
    ssize_t n;
    do {
        n = recv(fd, buf, cap, MSG_DONTWAIT);
    } while (n < 0 && errno == EINTR);
    if (n < 0) {
        if (errno == EAGAIN || errno == EWOULDBLOCK) return 0;
        return -errno;
    }
    if (n == 0) return -EPIPE;
    return (int32_t)n;
}

int32_t vein_seat_fd_write(int32_t fd, const uint8_t *buf, size_t len) {
    if (fd < 0 || (!buf && len > 0)) return -EINVAL;
    ssize_t n;
    do {
        n = send(fd, buf, len, MSG_DONTWAIT | MSG_NOSIGNAL);
    } while (n < 0 && errno == EINTR);
    if (n < 0) {
        if (errno == EAGAIN || errno == EWOULDBLOCK) return 0;
        return -errno;
    }
    return (int32_t)n;
}

void vein_seat_fd_close(int32_t fd) {
    if (fd >= 0) close(fd);
}

static uint32_t check_boot_vga(struct udev_device *dev) {
    if (!dev) return 0u;
    struct udev_device *parent = udev_device_get_parent(dev);
    if (!parent) return 0u;
    const char *v = udev_device_get_sysattr_value(parent, "boot_vga");
    if (v && v[0] == '1') return 1u;
    return 0u;
}

static int32_t enum_subsystem(const char *subsystem, uint32_t kind, const char *sysname_prefix, VeinUdevDevice *out_devs, uint32_t max_devs) {
    if (!out_devs || max_devs == 0) return 0;
    struct udev *udev = udev_new();
    if (!udev) return -1;

    struct udev_enumerate *en = udev_enumerate_new(udev);
    if (!en) {
        udev_unref(udev);
        return -1;
    }
    udev_enumerate_add_match_subsystem(en, subsystem);
    if (sysname_prefix) {
        udev_enumerate_add_match_sysname(en, sysname_prefix);
    }
    udev_enumerate_scan_devices(en);

    uint32_t count = 0;
    struct udev_list_entry *entries = udev_enumerate_get_list_entry(en);
    struct udev_list_entry *entry = NULL;
    udev_list_entry_foreach(entry, entries) {
        if (count >= max_devs) break;
        const char *path = udev_list_entry_get_name(entry);
        if (!path) continue;
        struct udev_device *dev = udev_device_new_from_syspath(udev, path);
        if (!dev) continue;
        const char *devnode = udev_device_get_devnode(dev);
        const char *sysname = udev_device_get_sysname(dev);
        if (!devnode || !sysname) {
            udev_device_unref(dev);
            continue;
        }
        VeinUdevDevice *dst = &out_devs[count];
        memset(dst, 0, sizeof(*dst));
        dst->devnum = (uint64_t)udev_device_get_devnum(dev);
        dst->kind = kind;
        dst->boot_vga = (kind == VEIN_UDEV_DEV_DRM) ? check_boot_vga(dev) : 0u;
        copy_str_z(dst->devnode, sizeof(dst->devnode), devnode);
        copy_str_z(dst->sysname, sizeof(dst->sysname), sysname);
        copy_str_z(dst->syspath, sizeof(dst->syspath), path);
        count++;
        udev_device_unref(dev);
    }

    udev_enumerate_unref(en);
    udev_unref(udev);
    return (int32_t)count;
}

int32_t vein_udev_enum_drm(VeinUdevDevice *out_devs, uint32_t max_devs) {
    return enum_subsystem("drm", VEIN_UDEV_DEV_DRM, "card[0-9]*", out_devs, max_devs);
}

int32_t vein_udev_enum_input(VeinUdevDevice *out_devs, uint32_t max_devs) {
    return enum_subsystem("input", VEIN_UDEV_DEV_INPUT, "event[0-9]*", out_devs, max_devs);
}

uint64_t vein_udev_monitor_open(const char *subsystem) {
    uint32_t slot = VEIN_MAX_UDEV_MONS;
    for (uint32_t i = 0; i < VEIN_MAX_UDEV_MONS; i++) {
        if (!g_udev_mons[i]) {
            slot = i;
            break;
        }
    }
    if (slot == VEIN_MAX_UDEV_MONS) return 0u;

    struct udev *udev = udev_new();
    if (!udev) return 0u;
    struct udev_monitor *mon = udev_monitor_new_from_netlink(udev, "udev");
    if (!mon) {
        udev_unref(udev);
        return 0u;
    }

    if (subsystem && subsystem[0] != '\0') {
        udev_monitor_filter_add_match_subsystem_devtype(mon, subsystem, NULL);
    } else {
        udev_monitor_filter_add_match_subsystem_devtype(mon, "drm", NULL);
        udev_monitor_filter_add_match_subsystem_devtype(mon, "input", NULL);
    }

    if (udev_monitor_enable_receiving(mon) < 0) {
        udev_monitor_unref(mon);
        udev_unref(udev);
        return 0u;
    }

    int fd = udev_monitor_get_fd(mon);
    if (fd >= 0) {
        int flags = fcntl(fd, F_GETFL, 0);
        if (flags >= 0) {
            fcntl(fd, F_SETFL, flags | O_NONBLOCK);
        }
    }

    VeinUdevMonCtx *ctx = (VeinUdevMonCtx *)calloc(1, sizeof(VeinUdevMonCtx));
    if (!ctx) {
        udev_monitor_unref(mon);
        udev_unref(udev);
        return 0u;
    }
    ctx->udev = udev;
    ctx->mon = mon;
    ctx->fd = (int32_t)fd;
    g_udev_mons[slot] = ctx;
    return (uint64_t)(slot + 1u);
}

void vein_udev_monitor_close(uint64_t mon_id) {
    if (mon_id == 0 || mon_id > VEIN_MAX_UDEV_MONS) return;
    VeinUdevMonCtx *ctx = g_udev_mons[mon_id - 1u];
    if (!ctx) return;
    g_udev_mons[mon_id - 1u] = NULL;
    if (ctx->mon) udev_monitor_unref(ctx->mon);
    if (ctx->udev) udev_unref(ctx->udev);
    free(ctx);
}

int32_t vein_udev_monitor_get_fd(uint64_t mon_id) {
    VeinUdevMonCtx *ctx = udev_mon_lookup(mon_id);
    if (!ctx) return -1;
    return ctx->fd;
}

int32_t vein_udev_monitor_pop_event(uint64_t mon_id, VeinUdevEvent *out_ev) {
    VeinUdevMonCtx *ctx = udev_mon_lookup(mon_id);
    if (!ctx || !ctx->mon || !out_ev) return -1;

    struct udev_device *dev = udev_monitor_receive_device(ctx->mon);
    if (!dev) return 0;

    memset(out_ev, 0, sizeof(*out_ev));
    const char *act = udev_device_get_action(dev);
    if (act) {
        if (strcmp(act, "add") == 0) out_ev->action = VEIN_UDEV_ACT_ADD;
        else if (strcmp(act, "remove") == 0) out_ev->action = VEIN_UDEV_ACT_REMOVE;
        else if (strcmp(act, "change") == 0) out_ev->action = VEIN_UDEV_ACT_CHANGE;
    }
    const char *sub = udev_device_get_subsystem(dev);
    if (sub) {
        if (strcmp(sub, "drm") == 0) {
            out_ev->kind = VEIN_UDEV_DEV_DRM;
            out_ev->boot_vga = check_boot_vga(dev);
        } else if (strcmp(sub, "input") == 0) {
            out_ev->kind = VEIN_UDEV_DEV_INPUT;
        }
    }
    out_ev->devnum = (uint64_t)udev_device_get_devnum(dev);
    copy_str_z(out_ev->devnode, sizeof(out_ev->devnode), udev_device_get_devnode(dev));
    copy_str_z(out_ev->sysname, sizeof(out_ev->sysname), udev_device_get_sysname(dev));
    udev_device_unref(dev);
    return 1;
}
