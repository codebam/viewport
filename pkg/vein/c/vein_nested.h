#pragma once
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdint.h>
#include <stddef.h>

// Nested Wayland host client event kinds
#define VEIN_NESTED_EV_NONE           0u
#define VEIN_NESTED_EV_RESIZE         1u
#define VEIN_NESTED_EV_CLOSE          2u
#define VEIN_NESTED_EV_KEY            3u
#define VEIN_NESTED_EV_MODIFIERS      4u
#define VEIN_NESTED_EV_POINTER_ENTER  5u
#define VEIN_NESTED_EV_POINTER_LEAVE  6u
#define VEIN_NESTED_EV_POINTER_MOTION 7u
#define VEIN_NESTED_EV_POINTER_BUTTON 8u
#define VEIN_NESTED_EV_POINTER_AXIS   9u
#define VEIN_NESTED_EV_FRAME          10u

typedef struct {
    uint32_t kind;
    uint32_t time_ms;
    int32_t  width;
    int32_t  height;
    uint32_t key;
    uint32_t state;
    uint32_t mods_depressed;
    uint32_t mods_latched;
    uint32_t mods_locked;
    uint32_t mods_group;
    double   x;
    double   y;
    uint32_t button;
    uint32_t axis;
    double   value;
} VeinNestedEvent;

uint64_t vein_nested_create(const char *title, int32_t width, int32_t height, int32_t inhibit_shortcuts);
void     vein_nested_destroy(uint64_t handle);
int32_t  vein_nested_get_fd(uint64_t handle);
int32_t  vein_nested_dispatch(uint64_t handle, int32_t timeout_ms);
int32_t  vein_nested_pop_event(uint64_t handle, VeinNestedEvent *out_ev);
int32_t  vein_nested_present_shm(uint64_t handle, const uint8_t *rgba, int32_t width, int32_t height, int32_t stride);
void     vein_nested_set_title(uint64_t handle, const char *title);
int32_t  vein_nested_shortcuts_inhibited(uint64_t handle);
