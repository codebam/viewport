#define _GNU_SOURCE
#include "vein_xwayland.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#include <xcb/xcb.h>
#include <xcb/xcb_ewmh.h>
#include <xcb/xcb_icccm.h>
#include <xcb/xproto.h>

#define MAX_XW_WMS 8u

static const char *const k_atom_names[VEIN_ATOM_COUNT] = {
    "WL_SURFACE_ID",
    "WL_SURFACE_SERIAL",
    "_NET_WM_STATE",
    "_NET_WM_STATE_MAXIMIZED_VERT",
    "_NET_WM_STATE_MAXIMIZED_HORZ",
    "_NET_WM_STATE_FULLSCREEN",
    "_NET_WM_STATE_MODAL",
    "_NET_WM_STATE_HIDDEN",
    "_NET_WM_STATE_DEMANDS_ATTENTION",
    "_NET_WM_FULLSCREEN_MONITORS",
    "_NET_WM_MOVERESIZE",
    "_NET_WM_WINDOW_TYPE",
    "_NET_WM_WINDOW_TYPE_NORMAL",
    "_NET_WM_WINDOW_TYPE_DIALOG",
    "_NET_WM_WINDOW_TYPE_UTILITY",
    "_NET_WM_WINDOW_TYPE_POPUP_MENU",
    "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
    "_NET_WM_WINDOW_TYPE_TOOLTIP",
    "_NET_WM_WINDOW_TYPE_NOTIFICATION",
    "_NET_WM_WINDOW_TYPE_SPLASH",
    "WM_PROTOCOLS",
    "WM_DELETE_WINDOW",
    "WM_TAKE_FOCUS",
    "CLIPBOARD",
    "PRIMARY",
    "TARGETS",
    "UTF8_STRING",
    "INCR",
    "XdndAware",
    "XdndEnter",
    "XdndPosition",
    "XdndStatus",
    "XdndDrop",
    "XdndFinished",
    "XdndSelection",
    "XdndTypeList",
    "XdndActionCopy",
    "XdndActionMove",
    "_XSETTINGS_S0",
    "_XSETTINGS_SETTINGS",
    "_NET_WM_NAME",
};

typedef struct {
    xcb_connection_t *conn;
    xcb_ewmh_connection_t ewmh;
    int ewmh_ready;
    xcb_window_t root;
    xcb_window_t wm_window;
    xcb_window_t xsettings_window;
    xcb_atom_t atoms[VEIN_ATOM_COUNT];
    uint32_t gen;
    uint8_t in_use;
} VeinXwWm;

static VeinXwWm g_wms[MAX_XW_WMS];
static uint32_t g_next_gen = 1u;

static VeinXwWm *get_wm(uint64_t wm_id) {
    if (wm_id == 0u) return NULL;
    uint32_t idx = (uint32_t)(wm_id & 0xffffffffu);
    uint32_t gen = (uint32_t)(wm_id >> 32);
    if (idx >= MAX_XW_WMS) return NULL;
    if (!g_wms[idx].in_use || g_wms[idx].gen != gen) return NULL;
    return &g_wms[idx];
}

static int clear_cloexec(int fd) {
    if (fd < 0) return -1;
    int flags = fcntl(fd, F_GETFD, 0);
    if (flags < 0) return -1;
    return fcntl(fd, F_SETFD, flags & ~FD_CLOEXEC);
}

static int set_nonblock(int fd) {
    if (fd < 0) return -1;
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0) return -1;
    return fcntl(fd, F_SETFL, flags | O_NONBLOCK);
}

int32_t vein_xw_probe_ei_portal(void) {
    int pfd[2];
    if (pipe(pfd) < 0) return 0;

    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return 0;
    }
    if (pid == 0) {
        close(pfd[0]);
        dup2(pfd[1], STDOUT_FILENO);
        dup2(pfd[1], STDERR_FILENO);
        close(pfd[1]);
        char *const argv[] = { "Xwayland", "-help", NULL };
        execvp("Xwayland", argv);
        _exit(127);
    }

    close(pfd[1]);
    char buf[8192];
    size_t used = 0;
    while (used + 1 < sizeof(buf)) {
        ssize_t n = read(pfd[0], buf + used, sizeof(buf) - 1 - used);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            break;
        }
        used += (size_t)n;
    }
    buf[used] = '\0';
    close(pfd[0]);

    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}

    return strstr(buf, "-enable-ei-portal") != NULL ? 1 : 0;
}

int32_t vein_xw_socketpair(int32_t *out_fd0, int32_t *out_fd1) {
    if (!out_fd0 || !out_fd1) return -1;
    int fds[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, fds) < 0) {
        return -1;
    }
    *out_fd0 = fds[0];
    *out_fd1 = fds[1];
    return 0;
}

int32_t vein_xw_pipe(int32_t *out_read_fd, int32_t *out_write_fd) {
    if (!out_read_fd || !out_write_fd) return -1;
    int fds[2];
    if (pipe(fds) < 0) {
        return -1;
    }
    fcntl(fds[0], F_SETFD, FD_CLOEXEC);
    fcntl(fds[1], F_SETFD, FD_CLOEXEC);
    set_nonblock(fds[0]);
    *out_read_fd = fds[0];
    *out_write_fd = fds[1];
    return 0;
}

static void add_env_if_set(char *envp[], int *count, int max_count, const char *name, char *storage[], int *scount) {
    if (*count >= max_count - 1) return;
    const char *val = getenv(name);
    if (!val || val[0] == '\0') return;
    size_t len = strlen(name) + 1 + strlen(val) + 1;
    char *entry = malloc(len);
    if (!entry) return;
    snprintf(entry, len, "%s=%s", name, val);
    envp[(*count)++] = entry;
    storage[(*scount)++] = entry;
}

int32_t vein_xw_spawn(
    int32_t wm_fd,
    int32_t wl_fd,
    int32_t display_write_fd,
    int32_t listen_fd,
    int32_t enable_ei_portal,
    int32_t dpi,
    int32_t cursor_size,
    const char *xwayland_bin,
    int32_t *out_pid
) {
    if (wm_fd < 0 || wl_fd < 0 || display_write_fd < 0 || !out_pid) return -1;
    const char *bin = (xwayland_bin && xwayland_bin[0] != '\0') ? xwayland_bin : "Xwayland";

    pid_t pid = fork();
    if (pid < 0) return -1;
    if (pid == 0) {
        if (clear_cloexec(wm_fd) < 0) _exit(126);
        if (clear_cloexec(wl_fd) < 0) _exit(126);
        if (clear_cloexec(display_write_fd) < 0) _exit(126);
        if (listen_fd >= 0 && clear_cloexec(listen_fd) < 0) _exit(126);

        char wm_str[16];
        char dfd_str[16];
        char lfd_str[16];
        char dpi_str[16];
        char ws_env[32];
        char cs_env[32];

        snprintf(wm_str, sizeof(wm_str), "%d", wm_fd);
        snprintf(dfd_str, sizeof(dfd_str), "%d", display_write_fd);
        snprintf(ws_env, sizeof(ws_env), "WAYLAND_SOCKET=%d", wl_fd);

        char *argv[20];
        int argc = 0;
        argv[argc++] = (char *)bin;
        argv[argc++] = "-rootless";
        argv[argc++] = "-terminate";
        argv[argc++] = "-core";
        if (listen_fd >= 0) {
            snprintf(lfd_str, sizeof(lfd_str), "%d", listen_fd);
            argv[argc++] = "-listenfd";
            argv[argc++] = lfd_str;
        }
        argv[argc++] = "-wm";
        argv[argc++] = wm_str;
        argv[argc++] = "-displayfd";
        argv[argc++] = dfd_str;
        if (dpi > 0) {
            snprintf(dpi_str, sizeof(dpi_str), "%d", dpi);
            argv[argc++] = "-dpi";
            argv[argc++] = dpi_str;
        }
        if (enable_ei_portal) {
            argv[argc++] = "-enable-ei-portal";
        }
        argv[argc] = NULL;

        // Clean environment: PATH, XDG_RUNTIME_DIR, optional DBUS_SESSION_BUS_ADDRESS,
        // WAYLAND_SOCKET, and isolated XCURSOR_SIZE
        char *envp[16];
        char *storage[8];
        int ec = 0;
        int sc = 0;
        add_env_if_set(envp, &ec, 16, "PATH", storage, &sc);
        add_env_if_set(envp, &ec, 16, "XDG_RUNTIME_DIR", storage, &sc);
        add_env_if_set(envp, &ec, 16, "DBUS_SESSION_BUS_ADDRESS", storage, &sc);
        envp[ec++] = ws_env;
        if (cursor_size > 0) {
            snprintf(cs_env, sizeof(cs_env), "XCURSOR_SIZE=%d", cursor_size);
            envp[ec++] = cs_env;
        }
        envp[ec] = NULL;

        execvpe(bin, argv, envp);
        for (int i = 0; i < sc; i++) free(storage[i]);
        _exit(127);
    }

    *out_pid = (int32_t)pid;
    return 0;
}

int32_t vein_xw_read_display_fd(int32_t read_fd, int32_t timeout_ms, uint8_t *out_buf, size_t out_cap) {
    if (read_fd < 0 || !out_buf || out_cap == 0) return -1;
    struct pollfd pfd;
    pfd.fd = read_fd;
    pfd.events = POLLIN;
    pfd.revents = 0;

    int pr = poll(&pfd, 1, timeout_ms);
    if (pr <= 0) return pr == 0 ? 0 : -1;

    size_t used = 0;
    while (used < out_cap) {
        ssize_t n = read(read_fd, out_buf + used, out_cap - used);
        if (n > 0) {
            used += (size_t)n;
            if (memchr(out_buf, '\n', used) != NULL) break;
        } else if (n == 0) {
            break;
        } else {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            return -1;
        }
    }
    while (used > 0 && (out_buf[used - 1] == '\n' || out_buf[used - 1] == '\r')) {
        used--;
    }
    return (int32_t)used;
}

int32_t vein_xw_waitpid(int32_t pid, int32_t nohang, int32_t *out_status) {
    if (pid <= 0) return -1;
    int status = 0;
    int opts = nohang ? WNOHANG : 0;
    pid_t r = waitpid((pid_t)pid, &status, opts);
    if (out_status) *out_status = status;
    return (int32_t)r;
}

int32_t vein_xw_kill(int32_t pid, int32_t sig) {
    if (pid <= 0) return -1;
    return kill((pid_t)pid, sig);
}

void vein_xw_close_fd(int32_t fd) {
    if (fd >= 0) close(fd);
}

uint64_t vein_xw_wm_connect(int32_t wm_fd) {
    if (wm_fd < 0) return 0u;
    uint32_t slot = MAX_XW_WMS;
    for (uint32_t i = 0; i < MAX_XW_WMS; i++) {
        if (!g_wms[i].in_use) {
            slot = i;
            break;
        }
    }
    if (slot == MAX_XW_WMS) return 0u;

    xcb_connection_t *conn = xcb_connect_to_fd(wm_fd, NULL);
    if (!conn || xcb_connection_has_error(conn)) {
        if (conn) xcb_disconnect(conn);
        return 0u;
    }

    int fd = xcb_get_file_descriptor(conn);
    set_nonblock(fd);

    const xcb_setup_t *setup = xcb_get_setup(conn);
    xcb_screen_iterator_t it = xcb_setup_roots_iterator(setup);
    xcb_screen_t *screen = it.data;
    if (!screen) {
        xcb_disconnect(conn);
        return 0u;
    }

    VeinXwWm *wm = &g_wms[slot];
    memset(wm, 0, sizeof(*wm));
    wm->conn = conn;
    wm->root = screen->root;
    wm->gen = g_next_gen++;
    if (g_next_gen == 0u) g_next_gen = 1u;
    wm->in_use = 1u;

    // Initialize EWMH
    xcb_intern_atom_cookie_t *ewmh_cookies = xcb_ewmh_init_atoms(conn, &wm->ewmh);
    if (ewmh_cookies && xcb_ewmh_init_atoms_replies(&wm->ewmh, ewmh_cookies, NULL)) {
        wm->ewmh_ready = 1;
    }

    // Batch-intern all required atoms
    xcb_intern_atom_cookie_t cookies[VEIN_ATOM_COUNT];
    for (uint32_t i = 0; i < VEIN_ATOM_COUNT; i++) {
        cookies[i] = xcb_intern_atom(conn, 0, (uint16_t)strlen(k_atom_names[i]), k_atom_names[i]);
    }
    for (uint32_t i = 0; i < VEIN_ATOM_COUNT; i++) {
        xcb_intern_atom_reply_t *rep = xcb_intern_atom_reply(conn, cookies[i], NULL);
        if (rep) {
            wm->atoms[i] = rep->atom;
            free(rep);
        }
    }

    // Select WM substructure events on root
    uint32_t mask = XCB_EVENT_MASK_SUBSTRUCTURE_REDIRECT
                  | XCB_EVENT_MASK_SUBSTRUCTURE_NOTIFY
                  | XCB_EVENT_MASK_PROPERTY_CHANGE;
    xcb_change_window_attributes(conn, wm->root, XCB_CW_EVENT_MASK, &mask);

    // Create hidden WM owner window & xsettings owner window
    wm->wm_window = xcb_generate_id(conn);
    xcb_create_window(
        conn, XCB_COPY_FROM_PARENT, wm->wm_window, wm->root,
        0, 0, 1, 1, 0,
        XCB_WINDOW_CLASS_INPUT_ONLY,
        XCB_COPY_FROM_PARENT,
        0, NULL
    );

    wm->xsettings_window = xcb_generate_id(conn);
    xcb_create_window(
        conn, XCB_COPY_FROM_PARENT, wm->xsettings_window, wm->root,
        0, 0, 1, 1, 0,
        XCB_WINDOW_CLASS_INPUT_ONLY,
        XCB_COPY_FROM_PARENT,
        0, NULL
    );

    if (wm->ewmh_ready) {
        xcb_ewmh_set_supporting_wm_check(&wm->ewmh, wm->root, wm->wm_window);
        xcb_ewmh_set_supporting_wm_check(&wm->ewmh, wm->wm_window, wm->wm_window);
        xcb_ewmh_set_wm_name(&wm->ewmh, wm->wm_window, 4, "vein");
        xcb_atom_t supported[] = {
            wm->atoms[VEIN_ATOM_NET_WM_STATE],
            wm->atoms[VEIN_ATOM_NET_WM_STATE_MAXIMIZED_VERT],
            wm->atoms[VEIN_ATOM_NET_WM_STATE_MAXIMIZED_HORZ],
            wm->atoms[VEIN_ATOM_NET_WM_STATE_FULLSCREEN],
            wm->atoms[VEIN_ATOM_NET_WM_STATE_MODAL],
            wm->atoms[VEIN_ATOM_NET_WM_STATE_HIDDEN],
            wm->atoms[VEIN_ATOM_NET_WM_STATE_DEMANDS_ATTN],
            wm->atoms[VEIN_ATOM_NET_WM_FULLSCREEN_MONITORS],
            wm->atoms[VEIN_ATOM_NET_WM_MOVERESIZE],
            wm->atoms[VEIN_ATOM_NET_WM_WINDOW_TYPE],
            wm->atoms[VEIN_ATOM_NET_WM_NAME],
        };
        xcb_ewmh_set_supported(&wm->ewmh, 0, sizeof(supported) / sizeof(supported[0]), supported);
    }

    xcb_flush(conn);
    return ((uint64_t)wm->gen << 32) | (uint64_t)slot;
}

void vein_xw_wm_disconnect(uint64_t wm_id) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm) return;
    if (wm->ewmh_ready) {
        xcb_ewmh_connection_wipe(&wm->ewmh);
        wm->ewmh_ready = 0;
    }
    if (wm->conn) {
        xcb_disconnect(wm->conn);
        wm->conn = NULL;
    }
    wm->in_use = 0u;
}

int32_t vein_xw_wm_fd(uint64_t wm_id) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn) return -1;
    return xcb_get_file_descriptor(wm->conn);
}

uint32_t vein_xw_wm_root(uint64_t wm_id) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm) return 0u;
    return wm->root;
}

uint32_t vein_xw_wm_atom(uint64_t wm_id, uint32_t atom_id) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || atom_id >= VEIN_ATOM_COUNT) return 0u;
    return wm->atoms[atom_id];
}

int32_t vein_xw_wm_poll_event(uint64_t wm_id, VeinX11Event *out_ev) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !out_ev) return -1;
    memset(out_ev, 0, sizeof(*out_ev));

    if (xcb_connection_has_error(wm->conn)) return -1;

    xcb_generic_event_t *ev = xcb_poll_for_event(wm->conn);
    if (!ev) return 0;

    uint8_t rt = ev->response_type & ~0x80u;
    switch (rt) {
    case XCB_CREATE_NOTIFY: {
        xcb_create_notify_event_t *e = (xcb_create_notify_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_CREATE_NOTIFY;
        out_ev->window = e->window;
        out_ev->parent = e->parent;
        out_ev->x = e->x;
        out_ev->y = e->y;
        out_ev->width = e->width;
        out_ev->height = e->height;
        out_ev->override_redirect = e->override_redirect;
        break;
    }
    case XCB_MAP_REQUEST: {
        xcb_map_request_event_t *e = (xcb_map_request_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_MAP_REQUEST;
        out_ev->window = e->window;
        out_ev->parent = e->parent;
        break;
    }
    case XCB_CONFIGURE_REQUEST: {
        xcb_configure_request_event_t *e = (xcb_configure_request_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_CONFIGURE_REQUEST;
        out_ev->window = e->window;
        out_ev->parent = e->parent;
        out_ev->x = e->x;
        out_ev->y = e->y;
        out_ev->width = e->width;
        out_ev->height = e->height;
        out_ev->value_mask = e->value_mask;
        out_ev->data0 = e->sibling;
        out_ev->data1 = e->stack_mode;
        break;
    }
    case XCB_CONFIGURE_NOTIFY: {
        xcb_configure_notify_event_t *e = (xcb_configure_notify_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_CONFIGURE_NOTIFY;
        out_ev->window = e->window;
        out_ev->x = e->x;
        out_ev->y = e->y;
        out_ev->width = e->width;
        out_ev->height = e->height;
        out_ev->override_redirect = e->override_redirect;
        break;
    }
    case XCB_DESTROY_NOTIFY: {
        xcb_destroy_notify_event_t *e = (xcb_destroy_notify_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_DESTROY_NOTIFY;
        out_ev->window = e->window;
        break;
    }
    case XCB_UNMAP_NOTIFY: {
        xcb_unmap_notify_event_t *e = (xcb_unmap_notify_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_UNMAP_NOTIFY;
        out_ev->window = e->window;
        break;
    }
    case XCB_PROPERTY_NOTIFY: {
        xcb_property_notify_event_t *e = (xcb_property_notify_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_PROPERTY_NOTIFY;
        out_ev->window = e->window;
        out_ev->atom = e->atom;
        out_ev->data0 = e->state;
        out_ev->data1 = e->time;
        break;
    }
    case XCB_CLIENT_MESSAGE: {
        xcb_client_message_event_t *e = (xcb_client_message_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_CLIENT_MESSAGE;
        out_ev->window = e->window;
        out_ev->atom = e->type;
        out_ev->data0 = e->data.data32[0];
        out_ev->data1 = e->data.data32[1];
        out_ev->data2 = e->data.data32[2];
        out_ev->data3 = e->data.data32[3];
        out_ev->data4 = e->data.data32[4];
        break;
    }
    case XCB_FOCUS_IN: {
        xcb_focus_in_event_t *e = (xcb_focus_in_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_FOCUS_IN;
        out_ev->window = e->event;
        out_ev->data0 = e->mode;
        out_ev->data1 = e->detail;
        break;
    }
    case XCB_FOCUS_OUT: {
        xcb_focus_out_event_t *e = (xcb_focus_out_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_FOCUS_OUT;
        out_ev->window = e->event;
        out_ev->data0 = e->mode;
        out_ev->data1 = e->detail;
        break;
    }
    case XCB_SELECTION_REQUEST: {
        xcb_selection_request_event_t *e = (xcb_selection_request_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_SELECTION_REQUEST;
        out_ev->window = e->owner;
        out_ev->parent = e->requestor;
        out_ev->atom = e->selection;
        out_ev->target = e->target;
        out_ev->data0 = e->property;
        out_ev->data1 = e->time;
        break;
    }
    case XCB_SELECTION_NOTIFY: {
        xcb_selection_notify_event_t *e = (xcb_selection_notify_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_SELECTION_NOTIFY;
        out_ev->window = e->requestor;
        out_ev->atom = e->selection;
        out_ev->target = e->target;
        out_ev->data0 = e->property;
        out_ev->data1 = e->time;
        break;
    }
    case XCB_SELECTION_CLEAR: {
        xcb_selection_clear_event_t *e = (xcb_selection_clear_event_t *)ev;
        out_ev->kind = VEIN_X11_EV_SELECTION_CLEAR;
        out_ev->window = e->owner;
        out_ev->atom = e->selection;
        out_ev->data0 = e->time;
        break;
    }
    case 0: {
        xcb_generic_error_t *err = (xcb_generic_error_t *)ev;
        out_ev->kind = VEIN_X11_EV_ERROR;
        out_ev->window = err->resource_id;
        out_ev->data0 = err->error_code;
        out_ev->data1 = err->major_code;
        out_ev->data2 = err->minor_code;
        break;
    }
    default:
        out_ev->kind = VEIN_X11_EV_NONE;
        break;
    }

    free(ev);
    return 1;
}

int32_t vein_xw_wm_flush(uint64_t wm_id) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn) return -1;
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_map_window(uint64_t wm_id, uint32_t win) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn) return -1;
    xcb_map_window(wm->conn, win);
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_unmap_window(uint64_t wm_id, uint32_t win) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn) return -1;
    xcb_unmap_window(wm->conn, win);
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_configure_window(uint64_t wm_id, uint32_t win, int32_t x, int32_t y, uint32_t w, uint32_t h, uint32_t mask) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn) return -1;
    uint32_t values[4];
    int n = 0;
    uint16_t applied = 0;
    if (mask & XCB_CONFIG_WINDOW_X) {
        values[n++] = (uint32_t)x;
        applied |= XCB_CONFIG_WINDOW_X;
    }
    if (mask & XCB_CONFIG_WINDOW_Y) {
        values[n++] = (uint32_t)y;
        applied |= XCB_CONFIG_WINDOW_Y;
    }
    if (mask & XCB_CONFIG_WINDOW_WIDTH) {
        values[n++] = w > 0u ? w : 1u;
        applied |= XCB_CONFIG_WINDOW_WIDTH;
    }
    if (mask & XCB_CONFIG_WINDOW_HEIGHT) {
        values[n++] = h > 0u ? h : 1u;
        applied |= XCB_CONFIG_WINDOW_HEIGHT;
    }
    if (applied != 0) {
        xcb_configure_window(wm->conn, win, applied, values);
    }
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_set_focus(uint64_t wm_id, uint32_t win, uint32_t time) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn) return -1;
    xcb_set_input_focus(wm->conn, XCB_INPUT_FOCUS_POINTER_ROOT, win ? win : XCB_INPUT_FOCUS_NONE, time);
    if (win) {
        xcb_client_message_event_t ev;
        memset(&ev, 0, sizeof(ev));
        ev.response_type = XCB_CLIENT_MESSAGE;
        ev.window = win;
        ev.type = wm->atoms[VEIN_ATOM_WM_PROTOCOLS];
        ev.format = 32;
        ev.data.data32[0] = wm->atoms[VEIN_ATOM_WM_TAKE_FOCUS];
        ev.data.data32[1] = time;
        xcb_send_event(wm->conn, 0, win, XCB_EVENT_MASK_NO_EVENT, (const char *)&ev);
    }
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_send_delete(uint64_t wm_id, uint32_t win, uint32_t time) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !win) return -1;
    xcb_client_message_event_t ev;
    memset(&ev, 0, sizeof(ev));
    ev.response_type = XCB_CLIENT_MESSAGE;
    ev.window = win;
    ev.type = wm->atoms[VEIN_ATOM_WM_PROTOCOLS];
    ev.format = 32;
    ev.data.data32[0] = wm->atoms[VEIN_ATOM_WM_DELETE_WINDOW];
    ev.data.data32[1] = time;
    xcb_send_event(wm->conn, 0, win, XCB_EVENT_MASK_NO_EVENT, (const char *)&ev);
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_grab_keyboard(uint64_t wm_id, uint32_t win, uint32_t time) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !win) return -1;
    xcb_grab_keyboard_cookie_t ck = xcb_grab_keyboard(
        wm->conn, 0, win, time, XCB_GRAB_MODE_ASYNC, XCB_GRAB_MODE_ASYNC
    );
    xcb_grab_keyboard_reply_t *rep = xcb_grab_keyboard_reply(wm->conn, ck, NULL);
    if (!rep) return -1;
    int32_t ok = (rep->status == XCB_GRAB_STATUS_SUCCESS) ? 0 : -(int32_t)rep->status;
    free(rep);
    return ok;
}

int32_t vein_xw_wm_ungrab_keyboard(uint64_t wm_id, uint32_t time) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn) return -1;
    xcb_ungrab_keyboard(wm->conn, time);
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_get_property_u32(uint64_t wm_id, uint32_t win, uint32_t atom_id, uint32_t *out_val) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !out_val || atom_id >= VEIN_ATOM_COUNT) return -1;
    xcb_get_property_cookie_t ck = xcb_get_property(wm->conn, 0, win, wm->atoms[atom_id], XCB_ATOM_CARDINAL, 0, 1);
    xcb_get_property_reply_t *rep = xcb_get_property_reply(wm->conn, ck, NULL);
    if (!rep) return -1;
    int32_t rc = -1;
    if (xcb_get_property_value_length(rep) >= 4) {
        uint32_t val = 0;
        memcpy(&val, xcb_get_property_value(rep), 4);
        *out_val = val;
        rc = 0;
    }
    free(rep);
    return rc;
}

int32_t vein_xw_wm_get_property_u64(uint64_t wm_id, uint32_t win, uint32_t atom_id, uint64_t *out_val) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !out_val || atom_id >= VEIN_ATOM_COUNT) return -1;
    xcb_get_property_cookie_t ck = xcb_get_property(wm->conn, 0, win, wm->atoms[atom_id], XCB_ATOM_CARDINAL, 0, 2);
    xcb_get_property_reply_t *rep = xcb_get_property_reply(wm->conn, ck, NULL);
    if (!rep) return -1;
    int32_t rc = -1;
    int len = xcb_get_property_value_length(rep);
    if (len >= 8) {
        uint32_t parts[2] = { 0, 0 };
        memcpy(parts, xcb_get_property_value(rep), 8);
        *out_val = ((uint64_t)parts[1] << 32) | (uint64_t)parts[0];
        rc = 0;
    }
    free(rep);
    return rc;
}

int32_t vein_xw_wm_get_property_text(uint64_t wm_id, uint32_t win, uint32_t atom_id, uint8_t *out_buf, size_t out_cap) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !out_buf || out_cap == 0 || atom_id >= VEIN_ATOM_COUNT) return -1;
    xcb_get_property_cookie_t ck = xcb_get_property(wm->conn, 0, win, wm->atoms[atom_id], XCB_GET_PROPERTY_TYPE_ANY, 0, 1024);
    xcb_get_property_reply_t *rep = xcb_get_property_reply(wm->conn, ck, NULL);
    if (!rep) return -1;
    int len = xcb_get_property_value_length(rep);
    if (len < 0) {
        free(rep);
        return -1;
    }
    size_t copy = (size_t)len < out_cap ? (size_t)len : out_cap;
    if (copy > 0) {
        memcpy(out_buf, xcb_get_property_value(rep), copy);
    }
    free(rep);
    return (int32_t)copy;
}

int32_t vein_xw_wm_get_window_attrs(
    uint64_t wm_id,
    uint32_t win,
    int32_t *out_x,
    int32_t *out_y,
    int32_t *out_w,
    int32_t *out_h,
    uint32_t *out_override_redirect
) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !win) return -1;
    xcb_get_geometry_cookie_t gck = xcb_get_geometry(wm->conn, win);
    xcb_get_window_attributes_cookie_t ack = xcb_get_window_attributes(wm->conn, win);
    xcb_get_geometry_reply_t *grep = xcb_get_geometry_reply(wm->conn, gck, NULL);
    xcb_get_window_attributes_reply_t *arep = xcb_get_window_attributes_reply(wm->conn, ack, NULL);
    if (!grep || !arep) {
        free(grep);
        free(arep);
        return -1;
    }
    if (out_x) *out_x = grep->x;
    if (out_y) *out_y = grep->y;
    if (out_w) *out_w = grep->width;
    if (out_h) *out_h = grep->height;
    if (out_override_redirect) *out_override_redirect = arep->override_redirect;
    free(grep);
    free(arep);
    return 0;
}

int32_t vein_xw_wm_set_net_wm_state(uint64_t wm_id, uint32_t win, uint32_t flags) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !win) return -1;
    xcb_atom_t states[6];
    uint32_t n = 0;
    if (flags & VEIN_X11_STATE_MAXIMIZED_VERT) states[n++] = wm->atoms[VEIN_ATOM_NET_WM_STATE_MAXIMIZED_VERT];
    if (flags & VEIN_X11_STATE_MAXIMIZED_HORZ) states[n++] = wm->atoms[VEIN_ATOM_NET_WM_STATE_MAXIMIZED_HORZ];
    if (flags & VEIN_X11_STATE_FULLSCREEN)     states[n++] = wm->atoms[VEIN_ATOM_NET_WM_STATE_FULLSCREEN];
    if (flags & VEIN_X11_STATE_MODAL)          states[n++] = wm->atoms[VEIN_ATOM_NET_WM_STATE_MODAL];
    if (flags & VEIN_X11_STATE_HIDDEN)         states[n++] = wm->atoms[VEIN_ATOM_NET_WM_STATE_HIDDEN];
    if (flags & VEIN_X11_STATE_DEMANDS_ATTN)   states[n++] = wm->atoms[VEIN_ATOM_NET_WM_STATE_DEMANDS_ATTN];
    xcb_change_property(
        wm->conn, XCB_PROP_MODE_REPLACE, win,
        wm->atoms[VEIN_ATOM_NET_WM_STATE], XCB_ATOM_ATOM, 32, n, states
    );
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_set_xsettings(uint64_t wm_id, const uint8_t *data, size_t data_len) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !data) return -1;
    xcb_atom_t prop = wm->atoms[VEIN_ATOM_XSETTINGS_SETTINGS];
    xcb_atom_t sel = wm->atoms[VEIN_ATOM_XSETTINGS_S0];
    xcb_change_property(
        wm->conn, XCB_PROP_MODE_REPLACE, wm->xsettings_window,
        prop, prop, 8, (uint32_t)data_len, data
    );
    xcb_set_selection_owner(wm->conn, wm->xsettings_window, sel, XCB_CURRENT_TIME);
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_set_selection_owner(uint64_t wm_id, uint32_t sel_atom_id, uint32_t time) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || sel_atom_id >= VEIN_ATOM_COUNT) return -1;
    xcb_set_selection_owner(wm->conn, wm->wm_window, wm->atoms[sel_atom_id], time);
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_convert_selection(uint64_t wm_id, uint32_t sel_atom_id, uint32_t target_atom, uint32_t prop_atom, uint32_t time) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || sel_atom_id >= VEIN_ATOM_COUNT) return -1;
    xcb_convert_selection(wm->conn, wm->wm_window, wm->atoms[sel_atom_id], target_atom, prop_atom, time);
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_change_property_bytes(uint64_t wm_id, uint32_t win, uint32_t prop_atom, uint32_t type_atom, const uint8_t *data, size_t data_len) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !win) return -1;
    xcb_change_property(
        wm->conn, XCB_PROP_MODE_REPLACE, win, prop_atom, type_atom, 8, (uint32_t)data_len, data
    );
    return xcb_flush(wm->conn);
}

int32_t vein_xw_wm_send_selection_notify(uint64_t wm_id, uint32_t requestor, uint32_t selection, uint32_t target, uint32_t property, uint32_t time) {
    VeinXwWm *wm = get_wm(wm_id);
    if (!wm || !wm->conn || !requestor) return -1;
    xcb_selection_notify_event_t ev;
    memset(&ev, 0, sizeof(ev));
    ev.response_type = XCB_SELECTION_NOTIFY;
    ev.requestor = requestor;
    ev.selection = selection;
    ev.target = target;
    ev.property = property;
    ev.time = time;
    xcb_send_event(wm->conn, 0, requestor, XCB_EVENT_MASK_NO_EVENT, (const char *)&ev);
    return xcb_flush(wm->conn);
}
