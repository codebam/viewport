#pragma once
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

// Seat events
#define VEIN_SEAT_EV_NONE    0u
#define VEIN_SEAT_EV_ENABLE  1u
#define VEIN_SEAT_EV_DISABLE 2u

// Udev device kinds
#define VEIN_UDEV_DEV_NONE  0u
#define VEIN_UDEV_DEV_DRM   1u
#define VEIN_UDEV_DEV_INPUT 2u

// Udev monitor actions
#define VEIN_UDEV_ACT_NONE   0u
#define VEIN_UDEV_ACT_ADD    1u
#define VEIN_UDEV_ACT_REMOVE 2u
#define VEIN_UDEV_ACT_CHANGE 3u

typedef struct {
    uint32_t kind;
    uint32_t _pad;
} VeinSeatEvent;

typedef struct {
    uint64_t devnum;
    uint32_t kind;
    uint32_t boot_vga;
    uint8_t  devnode[128];
    uint8_t  sysname[64];
    uint8_t  syspath[256];
} VeinUdevDevice;

typedef struct {
    uint32_t action;
    uint32_t kind;
    uint64_t devnum;
    uint32_t boot_vga;
    uint32_t _pad;
    uint8_t  devnode[128];
    uint8_t  sysname[64];
} VeinUdevEvent;

// libseat session management
uint64_t vein_seat_open(void);
void     vein_seat_close(uint64_t seat_id);
int32_t  vein_seat_get_fd(uint64_t seat_id);
int32_t  vein_seat_dispatch(uint64_t seat_id, int32_t timeout_ms);
int32_t  vein_seat_switch_session(uint64_t seat_id, int32_t session);
int32_t  vein_seat_open_device(uint64_t seat_id, const char *path, int32_t *out_fd);
int32_t  vein_seat_close_device(uint64_t seat_id, int32_t device_id);
int32_t  vein_seat_pop_event(uint64_t seat_id, VeinSeatEvent *out_ev);
int32_t  vein_seat_name(uint64_t seat_id, uint8_t *out_buf, size_t cap);
int32_t  vein_seat_is_active(uint64_t seat_id);

// Internal helper for vein_input.c restricted open/close
int32_t  vein_seat_open_restricted_internal(uint64_t seat_id, const char *path, int32_t *out_fd, int32_t *out_dev_id);
int32_t  vein_seat_close_restricted_internal(uint64_t seat_id, int32_t dev_id);

// POSIX UNIX socketpair helpers for pure-Blood EIS
int32_t  vein_seat_socketpair_unix(int32_t *out_fd0, int32_t *out_fd1);
int32_t  vein_seat_fd_read(int32_t fd, uint8_t *buf, size_t cap);
int32_t  vein_seat_fd_write(int32_t fd, const uint8_t *buf, size_t len);
void     vein_seat_fd_close(int32_t fd);

// libudev enumeration and hotplug monitor
int32_t  vein_udev_enum_drm(VeinUdevDevice *out_devs, uint32_t max_devs);
int32_t  vein_udev_enum_input(VeinUdevDevice *out_devs, uint32_t max_devs);
uint64_t vein_udev_monitor_open(const char *subsystem);
void     vein_udev_monitor_close(uint64_t mon_id);
int32_t  vein_udev_monitor_get_fd(uint64_t mon_id);
int32_t  vein_udev_monitor_pop_event(uint64_t mon_id, VeinUdevEvent *out_ev);

#ifdef __cplusplus
}
#endif
