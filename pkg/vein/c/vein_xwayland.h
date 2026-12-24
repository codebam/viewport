#pragma once
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <stdint.h>
#include <stddef.h>

// Indexed atom IDs shared between C and Blood (xwayland/ffi.blood)
#define VEIN_ATOM_WL_SURFACE_ID                 0u
#define VEIN_ATOM_WL_SURFACE_SERIAL             1u
#define VEIN_ATOM_NET_WM_STATE                  2u
#define VEIN_ATOM_NET_WM_STATE_MAXIMIZED_VERT   3u
#define VEIN_ATOM_NET_WM_STATE_MAXIMIZED_HORZ   4u
#define VEIN_ATOM_NET_WM_STATE_FULLSCREEN       5u
#define VEIN_ATOM_NET_WM_STATE_MODAL            6u
#define VEIN_ATOM_NET_WM_STATE_HIDDEN           7u
#define VEIN_ATOM_NET_WM_STATE_DEMANDS_ATTN     8u
#define VEIN_ATOM_NET_WM_FULLSCREEN_MONITORS    9u
#define VEIN_ATOM_NET_WM_MOVERESIZE             10u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE            11u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE_NORMAL     12u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE_DIALOG     13u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE_UTILITY    14u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE_POPUP_MENU 15u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE_DROPDOWN   16u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE_TOOLTIP    17u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE_NOTIF      18u
#define VEIN_ATOM_NET_WM_WINDOW_TYPE_SPLASH     19u
#define VEIN_ATOM_WM_PROTOCOLS                  20u
#define VEIN_ATOM_WM_DELETE_WINDOW              21u
#define VEIN_ATOM_WM_TAKE_FOCUS                 22u
#define VEIN_ATOM_CLIPBOARD                     23u
#define VEIN_ATOM_PRIMARY                       24u
#define VEIN_ATOM_TARGETS                       25u
#define VEIN_ATOM_UTF8_STRING                   26u
#define VEIN_ATOM_INCR                          27u
#define VEIN_ATOM_XDND_AWARE                    28u
#define VEIN_ATOM_XDND_ENTER                    29u
#define VEIN_ATOM_XDND_POSITION                 30u
#define VEIN_ATOM_XDND_STATUS                   31u
#define VEIN_ATOM_XDND_DROP                     32u
#define VEIN_ATOM_XDND_FINISHED                 33u
#define VEIN_ATOM_XDND_SELECTION                34u
#define VEIN_ATOM_XDND_TYPE_LIST                35u
#define VEIN_ATOM_XDND_ACTION_COPY              36u
#define VEIN_ATOM_XDND_ACTION_MOVE              37u
#define VEIN_ATOM_XSETTINGS_S0                  38u
#define VEIN_ATOM_XSETTINGS_SETTINGS            39u
#define VEIN_ATOM_NET_WM_NAME                   40u
#define VEIN_ATOM_COUNT                         41u

// _NET_WM_STATE bitmask flags
#define VEIN_X11_STATE_MAXIMIZED_VERT 0x01u
#define VEIN_X11_STATE_MAXIMIZED_HORZ 0x02u
#define VEIN_X11_STATE_FULLSCREEN     0x04u
#define VEIN_X11_STATE_MODAL          0x08u
#define VEIN_X11_STATE_HIDDEN         0x10u
#define VEIN_X11_STATE_DEMANDS_ATTN   0x20u

// X11Wm event kinds
#define VEIN_X11_EV_NONE               0u
#define VEIN_X11_EV_MAP_REQUEST        1u
#define VEIN_X11_EV_CONFIGURE_REQUEST  2u
#define VEIN_X11_EV_CONFIGURE_NOTIFY   3u
#define VEIN_X11_EV_DESTROY_NOTIFY     4u
#define VEIN_X11_EV_UNMAP_NOTIFY       5u
#define VEIN_X11_EV_PROPERTY_NOTIFY    6u
#define VEIN_X11_EV_CLIENT_MESSAGE     7u
#define VEIN_X11_EV_FOCUS_IN           8u
#define VEIN_X11_EV_FOCUS_OUT          9u
#define VEIN_X11_EV_SELECTION_REQUEST  10u
#define VEIN_X11_EV_SELECTION_NOTIFY   11u
#define VEIN_X11_EV_SELECTION_CLEAR    12u
#define VEIN_X11_EV_CREATE_NOTIFY      13u
#define VEIN_X11_EV_ERROR              14u

typedef struct {
    uint32_t kind;
    uint32_t window;
    uint32_t parent;
    uint32_t atom;
    uint32_t target;
    int32_t  x;
    int32_t  y;
    int32_t  width;
    int32_t  height;
    uint32_t value_mask;
    uint32_t override_redirect;
    uint32_t data0;
    uint32_t data1;
    uint32_t data2;
    uint32_t data3;
    uint32_t data4;
} VeinX11Event;

// Process lifecycle helpers
int32_t  vein_xw_probe_ei_portal(void);
int32_t  vein_xw_socketpair(int32_t *out_fd0, int32_t *out_fd1);
int32_t  vein_xw_pipe(int32_t *out_read_fd, int32_t *out_write_fd);
int32_t  vein_xw_spawn(
    int32_t wm_fd,
    int32_t wl_fd,
    int32_t display_write_fd,
    int32_t listen_fd,
    int32_t enable_ei_portal,
    int32_t dpi,
    int32_t cursor_size,
    const char *xwayland_bin,
    int32_t *out_pid
);
int32_t  vein_xw_read_display_fd(int32_t read_fd, int32_t timeout_ms, uint8_t *out_buf, size_t out_cap);
int32_t  vein_xw_waitpid(int32_t pid, int32_t nohang, int32_t *out_status);
int32_t  vein_xw_kill(int32_t pid, int32_t sig);
void     vein_xw_close_fd(int32_t fd);

// libxcb + xcb-ewmh + xcb-icccm X11 window manager bridge
uint64_t vein_xw_wm_connect(int32_t wm_fd);
void     vein_xw_wm_disconnect(uint64_t wm_id);
int32_t  vein_xw_wm_fd(uint64_t wm_id);
uint32_t vein_xw_wm_root(uint64_t wm_id);
uint32_t vein_xw_wm_atom(uint64_t wm_id, uint32_t atom_id);
int32_t  vein_xw_wm_poll_event(uint64_t wm_id, VeinX11Event *out_ev);
int32_t  vein_xw_wm_flush(uint64_t wm_id);
int32_t  vein_xw_wm_map_window(uint64_t wm_id, uint32_t win);
int32_t  vein_xw_wm_unmap_window(uint64_t wm_id, uint32_t win);
int32_t  vein_xw_wm_configure_window(uint64_t wm_id, uint32_t win, int32_t x, int32_t y, uint32_t w, uint32_t h, uint32_t mask);
int32_t  vein_xw_wm_set_focus(uint64_t wm_id, uint32_t win, uint32_t time);
int32_t  vein_xw_wm_send_delete(uint64_t wm_id, uint32_t win, uint32_t time);
int32_t  vein_xw_wm_grab_keyboard(uint64_t wm_id, uint32_t win, uint32_t time);
int32_t  vein_xw_wm_ungrab_keyboard(uint64_t wm_id, uint32_t time);
int32_t  vein_xw_wm_get_property_u32(uint64_t wm_id, uint32_t win, uint32_t atom_id, uint32_t *out_val);
int32_t  vein_xw_wm_get_property_u64(uint64_t wm_id, uint32_t win, uint32_t atom_id, uint64_t *out_val);
int32_t  vein_xw_wm_get_property_text(uint64_t wm_id, uint32_t win, uint32_t atom_id, uint8_t *out_buf, size_t out_cap);
int32_t  vein_xw_wm_get_window_attrs(uint64_t wm_id, uint32_t win, int32_t *out_x, int32_t *out_y, int32_t *out_w, int32_t *out_h, uint32_t *out_override_redirect);
int32_t  vein_xw_wm_set_net_wm_state(uint64_t wm_id, uint32_t win, uint32_t flags);
int32_t  vein_xw_wm_set_xsettings(uint64_t wm_id, const uint8_t *data, size_t data_len);
int32_t  vein_xw_wm_set_selection_owner(uint64_t wm_id, uint32_t sel_atom_id, uint32_t time);
int32_t  vein_xw_wm_convert_selection(uint64_t wm_id, uint32_t sel_atom_id, uint32_t target_atom, uint32_t prop_atom, uint32_t time);
int32_t  vein_xw_wm_change_property_bytes(uint64_t wm_id, uint32_t win, uint32_t prop_atom, uint32_t type_atom, const uint8_t *data, size_t data_len);
int32_t  vein_xw_wm_send_selection_notify(uint64_t wm_id, uint32_t requestor, uint32_t selection, uint32_t target, uint32_t property, uint32_t time);
