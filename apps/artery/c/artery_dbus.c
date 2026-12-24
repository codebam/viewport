// SPDX-License-Identifier: GPL-3.0-or-later
// Non-blocking libdbus-1 shim for Artery (Blood compositor).
#define _GNU_SOURCE
#include "artery_dbus.h"

#include <dlfcn.h>
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <unistd.h>

#if defined(__has_include) && __has_include(<dbus/dbus.h>)
#include <dbus/dbus.h>
#define ARTERY_HAVE_DBUS_HEADER 1
#else
#define ARTERY_HAVE_DBUS_HEADER 0
// Stable libdbus-1 ABI subset (matching dbus/dbus.h).
typedef uint32_t dbus_bool_t;
typedef struct DBusConnection DBusConnection;
typedef struct DBusMessage DBusMessage;
typedef struct DBusPendingCall DBusPendingCall;

typedef struct DBusError {
    const char *name;
    const char *message;
    unsigned int dummy1 : 1;
    unsigned int dummy2 : 1;
    unsigned int dummy3 : 1;
    unsigned int dummy4 : 1;
    unsigned int dummy5 : 1;
    void *padding1;
} DBusError;

typedef struct DBusMessageIter {
    void *dummy1;
    void *dummy2;
    uint32_t dummy3;
    int dummy4;
    int dummy5;
    int dummy6;
    int dummy7;
    int dummy8;
    int dummy9;
    int dummy10;
    int dummy11;
    int pad1;
    void *pad2;
    void *pad3;
} DBusMessageIter;

typedef enum {
    DBUS_BUS_SESSION = 0,
    DBUS_BUS_SYSTEM = 1,
    DBUS_BUS_STARTER = 2
} DBusBusType;

typedef enum {
    DBUS_HANDLER_RESULT_HANDLED = 0,
    DBUS_HANDLER_RESULT_NOT_YET_HANDLED = 1,
    DBUS_HANDLER_RESULT_NEED_MEMORY = 2
} DBusHandlerResult;

#define DBUS_MESSAGE_TYPE_INVALID       0
#define DBUS_MESSAGE_TYPE_METHOD_CALL   1
#define DBUS_MESSAGE_TYPE_METHOD_RETURN 2
#define DBUS_MESSAGE_TYPE_ERROR         3
#define DBUS_MESSAGE_TYPE_SIGNAL        4

#define DBUS_TYPE_INVALID     ((int)'\0')
#define DBUS_TYPE_BYTE        ((int)'y')
#define DBUS_TYPE_BOOLEAN     ((int)'b')
#define DBUS_TYPE_INT16       ((int)'n')
#define DBUS_TYPE_UINT16      ((int)'q')
#define DBUS_TYPE_INT32       ((int)'i')
#define DBUS_TYPE_UINT32      ((int)'u')
#define DBUS_TYPE_INT64       ((int)'x')
#define DBUS_TYPE_UINT64      ((int)'t')
#define DBUS_TYPE_DOUBLE      ((int)'d')
#define DBUS_TYPE_STRING      ((int)'s')
#define DBUS_TYPE_OBJECT_PATH ((int)'o')
#define DBUS_TYPE_SIGNATURE   ((int)'g')
#define DBUS_TYPE_UNIX_FD     ((int)'h')
#define DBUS_TYPE_ARRAY       ((int)'a')
#define DBUS_TYPE_VARIANT     ((int)'v')
#define DBUS_TYPE_STRUCT      ((int)'r')
#define DBUS_TYPE_DICT_ENTRY  ((int)'e')

#define DBUS_DISPATCH_DATA_REMAINS 0
#define DBUS_DISPATCH_COMPLETE     1
#define DBUS_DISPATCH_NEED_MEMORY  2

#endif // ARTERY_HAVE_DBUS_HEADER

typedef struct LibDbus {
    void *handle;
    int loaded;
    int failed;

    void (*error_init)(DBusError *error);
    void (*error_free)(DBusError *error);
    dbus_bool_t (*error_is_set)(const DBusError *error);

    dbus_bool_t (*threads_init_default)(void);
    DBusConnection *(*bus_get_private)(DBusBusType type, DBusError *error);
    dbus_bool_t (*bus_register)(DBusConnection *conn, DBusError *error);
    const char *(*bus_get_unique_name)(DBusConnection *conn);
    int (*bus_request_name)(DBusConnection *conn, const char *name, unsigned int flags, DBusError *error);
    int (*bus_release_name)(DBusConnection *conn, const char *name, DBusError *error);
    void (*bus_add_match)(DBusConnection *conn, const char *rule, DBusError *error);
    void (*bus_remove_match)(DBusConnection *conn, const char *rule, DBusError *error);

    DBusConnection *(*connection_open_private)(const char *address, DBusError *error);
    void (*connection_set_exit_on_disconnect)(DBusConnection *conn, dbus_bool_t exit_on_disconnect);
    void (*connection_close)(DBusConnection *conn);
    void (*connection_unref)(DBusConnection *conn);
    dbus_bool_t (*connection_get_unix_fd)(DBusConnection *conn, int *fd);
    dbus_bool_t (*connection_read_write)(DBusConnection *conn, int timeout_ms);
    dbus_bool_t (*connection_read_write_dispatch)(DBusConnection *conn, int timeout_ms);
    DBusMessage *(*connection_pop_message)(DBusConnection *conn);
    int (*connection_get_dispatch_status)(DBusConnection *conn);
    dbus_bool_t (*connection_send)(DBusConnection *conn, DBusMessage *msg, uint32_t *serial);
    void (*connection_flush)(DBusConnection *conn);
    DBusMessage *(*connection_send_with_reply_and_block)(
        DBusConnection *conn, DBusMessage *msg, int timeout_ms, DBusError *error
    );
    dbus_bool_t (*connection_get_is_connected)(DBusConnection *conn);

    DBusMessage *(*message_new_method_call)(
        const char *dest, const char *path, const char *iface, const char *method
    );
    DBusMessage *(*message_new_method_return)(DBusMessage *call);
    DBusMessage *(*message_new_error)(DBusMessage *reply_to, const char *name, const char *msg);
    DBusMessage *(*message_new_signal)(const char *path, const char *iface, const char *name);
    DBusMessage *(*message_new)(int msg_type);
    void (*message_set_serial)(DBusMessage *msg, uint32_t serial);
    void (*message_set_reply_serial)(DBusMessage *msg, uint32_t serial);
    dbus_bool_t (*message_set_destination)(DBusMessage *msg, const char *dest);
    void (*message_set_no_reply)(DBusMessage *msg, dbus_bool_t no_reply);
    void (*message_unref)(DBusMessage *msg);
    int (*message_get_type)(DBusMessage *msg);
    uint32_t (*message_get_serial)(DBusMessage *msg);
    uint32_t (*message_get_reply_serial)(DBusMessage *msg);
    const char *(*message_get_sender)(DBusMessage *msg);
    const char *(*message_get_path)(DBusMessage *msg);
    const char *(*message_get_interface)(DBusMessage *msg);
    const char *(*message_get_member)(DBusMessage *msg);
    const char *(*message_get_error_name)(DBusMessage *msg);

    dbus_bool_t (*message_iter_init)(DBusMessage *msg, DBusMessageIter *iter);
    int (*message_iter_get_arg_type)(DBusMessageIter *iter);
    int (*message_iter_get_element_type)(DBusMessageIter *iter);
    char *(*message_iter_get_signature)(DBusMessageIter *iter);
    void (*message_iter_get_basic)(DBusMessageIter *iter, void *value);
    void (*message_iter_recurse)(DBusMessageIter *iter, DBusMessageIter *sub);
    dbus_bool_t (*message_iter_next)(DBusMessageIter *iter);
    void (*message_iter_init_append)(DBusMessage *msg, DBusMessageIter *iter);
    dbus_bool_t (*message_iter_append_basic)(DBusMessageIter *iter, int type, const void *value);
    dbus_bool_t (*message_iter_open_container)(
        DBusMessageIter *iter, int type, const char *sig, DBusMessageIter *sub
    );
    dbus_bool_t (*message_iter_close_container)(DBusMessageIter *iter, DBusMessageIter *sub);

    void (*free)(void *memory);
} LibDbus;

static pthread_mutex_t g_lib_lock = PTHREAD_MUTEX_INITIALIZER;
static LibDbus g_lib;

#define LOAD_SYM(field, sym)                                         \
    do {                                                             \
        void *p = dlsym(g_lib.handle, sym);                          \
        if (!p) {                                                    \
            g_lib.failed = 1;                                        \
            pthread_mutex_unlock(&g_lib_lock);                       \
            return 0;                                                \
        }                                                            \
        memcpy(&g_lib.field, &p, sizeof(p));                         \
    } while (0)

static int ensure_libdbus(void) {
    pthread_mutex_lock(&g_lib_lock);
    if (g_lib.loaded) {
        pthread_mutex_unlock(&g_lib_lock);
        return 1;
    }
    if (g_lib.failed) {
        pthread_mutex_unlock(&g_lib_lock);
        return 0;
    }
    g_lib.handle = dlopen("libdbus-1.so.3", RTLD_LAZY | RTLD_LOCAL);
    if (!g_lib.handle) {
        g_lib.handle = dlopen("libdbus-1.so", RTLD_LAZY | RTLD_LOCAL);
    }
    if (!g_lib.handle) {
        g_lib.failed = 1;
        pthread_mutex_unlock(&g_lib_lock);
        return 0;
    }

    LOAD_SYM(error_init, "dbus_error_init");
    LOAD_SYM(error_free, "dbus_error_free");
    LOAD_SYM(error_is_set, "dbus_error_is_set");
    LOAD_SYM(threads_init_default, "dbus_threads_init_default");
    LOAD_SYM(bus_get_private, "dbus_bus_get_private");
    LOAD_SYM(bus_register, "dbus_bus_register");
    LOAD_SYM(bus_get_unique_name, "dbus_bus_get_unique_name");
    LOAD_SYM(bus_request_name, "dbus_bus_request_name");
    LOAD_SYM(bus_release_name, "dbus_bus_release_name");
    LOAD_SYM(bus_add_match, "dbus_bus_add_match");
    LOAD_SYM(bus_remove_match, "dbus_bus_remove_match");
    LOAD_SYM(connection_open_private, "dbus_connection_open_private");
    LOAD_SYM(connection_set_exit_on_disconnect, "dbus_connection_set_exit_on_disconnect");
    LOAD_SYM(connection_close, "dbus_connection_close");
    LOAD_SYM(connection_unref, "dbus_connection_unref");
    LOAD_SYM(connection_get_unix_fd, "dbus_connection_get_unix_fd");
    LOAD_SYM(connection_read_write, "dbus_connection_read_write");
    LOAD_SYM(connection_read_write_dispatch, "dbus_connection_read_write_dispatch");
    LOAD_SYM(connection_pop_message, "dbus_connection_pop_message");
    LOAD_SYM(connection_get_dispatch_status, "dbus_connection_get_dispatch_status");
    LOAD_SYM(connection_send, "dbus_connection_send");
    LOAD_SYM(connection_flush, "dbus_connection_flush");
    LOAD_SYM(connection_send_with_reply_and_block, "dbus_connection_send_with_reply_and_block");
    LOAD_SYM(connection_get_is_connected, "dbus_connection_get_is_connected");
    LOAD_SYM(message_new_method_call, "dbus_message_new_method_call");
    LOAD_SYM(message_new_method_return, "dbus_message_new_method_return");
    LOAD_SYM(message_new_error, "dbus_message_new_error");
    LOAD_SYM(message_new_signal, "dbus_message_new_signal");
    LOAD_SYM(message_new, "dbus_message_new");
    LOAD_SYM(message_set_serial, "dbus_message_set_serial");
    LOAD_SYM(message_set_reply_serial, "dbus_message_set_reply_serial");
    LOAD_SYM(message_set_destination, "dbus_message_set_destination");
    LOAD_SYM(message_set_no_reply, "dbus_message_set_no_reply");
    LOAD_SYM(message_unref, "dbus_message_unref");
    LOAD_SYM(message_get_type, "dbus_message_get_type");
    LOAD_SYM(message_get_serial, "dbus_message_get_serial");
    LOAD_SYM(message_get_reply_serial, "dbus_message_get_reply_serial");
    LOAD_SYM(message_get_sender, "dbus_message_get_sender");
    LOAD_SYM(message_get_path, "dbus_message_get_path");
    LOAD_SYM(message_get_interface, "dbus_message_get_interface");
    LOAD_SYM(message_get_member, "dbus_message_get_member");
    LOAD_SYM(message_get_error_name, "dbus_message_get_error_name");
    LOAD_SYM(message_iter_init, "dbus_message_iter_init");
    LOAD_SYM(message_iter_get_arg_type, "dbus_message_iter_get_arg_type");
    LOAD_SYM(message_iter_get_element_type, "dbus_message_iter_get_element_type");
    LOAD_SYM(message_iter_get_signature, "dbus_message_iter_get_signature");
    LOAD_SYM(message_iter_get_basic, "dbus_message_iter_get_basic");
    LOAD_SYM(message_iter_recurse, "dbus_message_iter_recurse");
    LOAD_SYM(message_iter_next, "dbus_message_iter_next");
    LOAD_SYM(message_iter_init_append, "dbus_message_iter_init_append");
    LOAD_SYM(message_iter_append_basic, "dbus_message_iter_append_basic");
    LOAD_SYM(message_iter_open_container, "dbus_message_iter_open_container");
    LOAD_SYM(message_iter_close_container, "dbus_message_iter_close_container");
    LOAD_SYM(free, "dbus_free");

    g_lib.threads_init_default();
    g_lib.loaded = 1;
    pthread_mutex_unlock(&g_lib_lock);
    return 1;
}

typedef struct RingEntry {
    ArteryDbusEvent ev;
    uint8_t body[ARTERY_DBUS_MAX_BODY];
} RingEntry;

struct ArteryDbus {
    DBusConnection *conn;
    int event_fd;
    int unix_fd;
    int is_private;
    int disconnected;
    uint32_t head;
    uint32_t count;
    RingEntry ring[ARTERY_DBUS_MAX_EVENTS];
};

static void copy_str(char *dst, size_t cap, const char *src) {
    if (!cap) return;
    if (!src) {
        dst[0] = '\0';
        return;
    }
    size_t n = strlen(src);
    if (n >= cap) n = cap - 1;
    memcpy(dst, src, n);
    dst[n] = '\0';
}

static void wake_eventfd(ArteryDbus *bus) {
    if (bus->event_fd >= 0) {
        uint64_t one = 1;
        ssize_t ignored = write(bus->event_fd, &one, sizeof(one));
        (void)ignored;
    }
}

typedef struct TlvBuf {
    uint8_t *data;
    size_t len;
    size_t cap;
    int overflow;
} TlvBuf;

static void tlv_write(TlvBuf *b, const void *src, size_t n) {
    if (b->overflow || b->len + n > b->cap) {
        b->overflow = 1;
        return;
    }
    memcpy(b->data + b->len, src, n);
    b->len += n;
}

static void tlv_u8(TlvBuf *b, uint8_t v) {
    tlv_write(b, &v, 1);
}

static void tlv_u32(TlvBuf *b, uint32_t v) {
    uint8_t buf[4];
    buf[0] = (uint8_t)(v & 0xffu);
    buf[1] = (uint8_t)((v >> 8) & 0xffu);
    buf[2] = (uint8_t)((v >> 16) & 0xffu);
    buf[3] = (uint8_t)((v >> 24) & 0xffu);
    tlv_write(b, buf, 4);
}

static void tlv_u16(TlvBuf *b, uint16_t v) {
    uint8_t buf[2];
    buf[0] = (uint8_t)(v & 0xffu);
    buf[1] = (uint8_t)((v >> 8) & 0xffu);
    tlv_write(b, buf, 2);
}

static void tlv_u64(TlvBuf *b, uint64_t v) {
    uint8_t buf[8];
    for (int i = 0; i < 8; i++) {
        buf[i] = (uint8_t)((v >> (i * 8)) & 0xffu);
    }
    tlv_write(b, buf, 8);
}

static void tlv_str(TlvBuf *b, uint8_t tag, const char *s) {
    size_t n = s ? strlen(s) : 0;
    tlv_u8(b, tag);
    tlv_u32(b, (uint32_t)n);
    if (n > 0) tlv_write(b, s, n);
}

// Recursive DBusMessageIter -> TLV decoder.
static void decode_iter_one(
    DBusMessageIter *it,
    TlvBuf *out,
    int32_t *fds,
    uint32_t *fd_count,
    uint32_t depth
) {
    if (out->overflow || depth > ARTERY_DBUS_MAX_NEST) {
        out->overflow = 1;
        return;
    }
    int type = g_lib.message_iter_get_arg_type(it);
    switch (type) {
    case DBUS_TYPE_BYTE: {
        uint8_t v = 0;
        g_lib.message_iter_get_basic(it, &v);
        tlv_u8(out, ARTERY_DBUS_TAG_BYTE);
        tlv_u8(out, v);
        break;
    }
    case DBUS_TYPE_BOOLEAN: {
        dbus_bool_t v = 0;
        g_lib.message_iter_get_basic(it, &v);
        tlv_u8(out, ARTERY_DBUS_TAG_BOOL);
        tlv_u8(out, v ? 1u : 0u);
        break;
    }
    case DBUS_TYPE_INT16: {
        int16_t v = 0;
        g_lib.message_iter_get_basic(it, &v);
        tlv_u8(out, ARTERY_DBUS_TAG_I16);
        tlv_u16(out, (uint16_t)v);
        break;
    }
    case DBUS_TYPE_UINT16: {
        uint16_t v = 0;
        g_lib.message_iter_get_basic(it, &v);
        tlv_u8(out, ARTERY_DBUS_TAG_U16);
        tlv_u16(out, v);
        break;
    }
    case DBUS_TYPE_INT32: {
        int32_t v = 0;
        g_lib.message_iter_get_basic(it, &v);
        tlv_u8(out, ARTERY_DBUS_TAG_I32);
        tlv_u32(out, (uint32_t)v);
        break;
    }
    case DBUS_TYPE_UINT32: {
        uint32_t v = 0;
        g_lib.message_iter_get_basic(it, &v);
        tlv_u8(out, ARTERY_DBUS_TAG_U32);
        tlv_u32(out, v);
        break;
    }
    case DBUS_TYPE_INT64: {
        int64_t v = 0;
        g_lib.message_iter_get_basic(it, &v);
        tlv_u8(out, ARTERY_DBUS_TAG_I64);
        tlv_u64(out, (uint64_t)v);
        break;
    }
    case DBUS_TYPE_UINT64: {
        uint64_t v = 0;
        g_lib.message_iter_get_basic(it, &v);
        tlv_u8(out, ARTERY_DBUS_TAG_U64);
        tlv_u64(out, v);
        break;
    }
    case DBUS_TYPE_DOUBLE: {
        double v = 0.0;
        uint64_t bits = 0;
        g_lib.message_iter_get_basic(it, &v);
        memcpy(&bits, &v, sizeof(bits));
        tlv_u8(out, ARTERY_DBUS_TAG_F64);
        tlv_u64(out, bits);
        break;
    }
    case DBUS_TYPE_STRING: {
        const char *s = NULL;
        g_lib.message_iter_get_basic(it, &s);
        tlv_str(out, ARTERY_DBUS_TAG_STR, s);
        break;
    }
    case DBUS_TYPE_OBJECT_PATH: {
        const char *s = NULL;
        g_lib.message_iter_get_basic(it, &s);
        tlv_str(out, ARTERY_DBUS_TAG_PATH, s);
        break;
    }
    case DBUS_TYPE_SIGNATURE: {
        const char *s = NULL;
        g_lib.message_iter_get_basic(it, &s);
        tlv_str(out, ARTERY_DBUS_TAG_SIG, s);
        break;
    }
    case DBUS_TYPE_UNIX_FD: {
        int fd = -1;
        g_lib.message_iter_get_basic(it, &fd);
        int32_t saved = -1;
        if (fd >= 0 && *fd_count < ARTERY_DBUS_MAX_FDS) {
            saved = fd;
            fds[*fd_count] = fd;
            (*fd_count)++;
        } else if (fd >= 0) {
            close(fd);
        }
        tlv_u8(out, ARTERY_DBUS_TAG_UNIX_FD);
        tlv_u32(out, (uint32_t)saved);
        break;
    }
    case DBUS_TYPE_VARIANT: {
        DBusMessageIter sub;
        g_lib.message_iter_recurse(it, &sub);
        char *sig = g_lib.message_iter_get_signature(&sub);
        tlv_u8(out, ARTERY_DBUS_TAG_VARIANT);
        size_t slen = sig ? strlen(sig) : 0;
        tlv_u32(out, (uint32_t)slen);
        if (slen > 0) tlv_write(out, sig, slen);
        if (sig) g_lib.free(sig);
        if (g_lib.message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
            decode_iter_one(&sub, out, fds, fd_count, depth + 1);
        }
        break;
    }
    case DBUS_TYPE_ARRAY: {
        char *outer_sig = g_lib.message_iter_get_signature(it);
        const char *elem_sig = (outer_sig && outer_sig[0] == 'a') ? (outer_sig + 1) : "";
        DBusMessageIter sub;
        g_lib.message_iter_recurse(it, &sub);
        tlv_u8(out, ARTERY_DBUS_TAG_ARRAY);
        size_t slen = strlen(elem_sig);
        tlv_u32(out, (uint32_t)slen);
        if (slen > 0) tlv_write(out, elem_sig, slen);
        if (outer_sig) g_lib.free(outer_sig);
        size_t count_pos = out->len;
        tlv_u32(out, 0);
        uint32_t count = 0;
        while (g_lib.message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
            decode_iter_one(&sub, out, fds, fd_count, depth + 1);
            if (out->overflow) return;
            count++;
            g_lib.message_iter_next(&sub);
        }
        if (!out->overflow && count_pos + 4 <= out->cap) {
            out->data[count_pos] = (uint8_t)(count & 0xffu);
            out->data[count_pos + 1] = (uint8_t)((count >> 8) & 0xffu);
            out->data[count_pos + 2] = (uint8_t)((count >> 16) & 0xffu);
            out->data[count_pos + 3] = (uint8_t)((count >> 24) & 0xffu);
        }
        break;
    }
    case DBUS_TYPE_STRUCT: {
        DBusMessageIter sub;
        g_lib.message_iter_recurse(it, &sub);
        tlv_u8(out, ARTERY_DBUS_TAG_STRUCT);
        size_t count_pos = out->len;
        tlv_u32(out, 0);
        uint32_t count = 0;
        while (g_lib.message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
            decode_iter_one(&sub, out, fds, fd_count, depth + 1);
            if (out->overflow) return;
            count++;
            g_lib.message_iter_next(&sub);
        }
        if (!out->overflow && count_pos + 4 <= out->cap) {
            out->data[count_pos] = (uint8_t)(count & 0xffu);
            out->data[count_pos + 1] = (uint8_t)((count >> 8) & 0xffu);
            out->data[count_pos + 2] = (uint8_t)((count >> 16) & 0xffu);
            out->data[count_pos + 3] = (uint8_t)((count >> 24) & 0xffu);
        }
        break;
    }
    case DBUS_TYPE_DICT_ENTRY: {
        DBusMessageIter sub;
        g_lib.message_iter_recurse(it, &sub);
        tlv_u8(out, ARTERY_DBUS_TAG_DICT);
        if (g_lib.message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
            decode_iter_one(&sub, out, fds, fd_count, depth + 1);
            g_lib.message_iter_next(&sub);
        }
        if (g_lib.message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
            decode_iter_one(&sub, out, fds, fd_count, depth + 1);
        }
        break;
    }
    default:
        tlv_u8(out, ARTERY_DBUS_TAG_INVALID);
        break;
    }
}

static void decode_message(
    DBusMessage *msg,
    ArteryDbusEvent *ev,
    uint8_t *body_out,
    size_t body_cap
) {
    memset(ev, 0, sizeof(*ev));
    for (uint32_t i = 0; i < ARTERY_DBUS_MAX_FDS; i++) {
        ev->fds[i] = -1;
    }
    int mt = g_lib.message_get_type(msg);
    switch (mt) {
    case DBUS_MESSAGE_TYPE_METHOD_CALL:
        ev->kind = ARTERY_DBUS_EVENT_METHOD_CALL;
        break;
    case DBUS_MESSAGE_TYPE_SIGNAL:
        ev->kind = ARTERY_DBUS_EVENT_SIGNAL;
        break;
    case DBUS_MESSAGE_TYPE_METHOD_RETURN:
        ev->kind = ARTERY_DBUS_EVENT_REPLY;
        break;
    case DBUS_MESSAGE_TYPE_ERROR:
        ev->kind = ARTERY_DBUS_EVENT_ERROR;
        break;
    default:
        ev->kind = ARTERY_DBUS_EVENT_NONE;
        break;
    }
    ev->serial = g_lib.message_get_serial(msg);
    ev->reply_serial = g_lib.message_get_reply_serial(msg);
    copy_str(ev->sender, sizeof(ev->sender), g_lib.message_get_sender(msg));
    copy_str(ev->path, sizeof(ev->path), g_lib.message_get_path(msg));
    copy_str(ev->iface, sizeof(ev->iface), g_lib.message_get_interface(msg));
    copy_str(ev->member, sizeof(ev->member), g_lib.message_get_member(msg));
    copy_str(ev->error_name, sizeof(ev->error_name), g_lib.message_get_error_name(msg));

    if (!body_out || body_cap == 0) return;
    DBusMessageIter it;
    TlvBuf buf = { body_out, 0, body_cap, 0 };
    if (g_lib.message_iter_init(msg, &it)) {
        while (g_lib.message_iter_get_arg_type(&it) != DBUS_TYPE_INVALID) {
            decode_iter_one(&it, &buf, ev->fds, &ev->fd_count, 0);
            if (buf.overflow) break;
            g_lib.message_iter_next(&it);
        }
    }
    ev->body_len = (uint32_t)(buf.overflow ? 0 : buf.len);
}

typedef struct TlvReader {
    const uint8_t *data;
    size_t len;
    size_t pos;
    int bad;
} TlvReader;

static int tlv_read_bytes(TlvReader *r, void *dst, size_t n) {
    if (r->bad || r->pos + n > r->len) {
        r->bad = 1;
        return 0;
    }
    memcpy(dst, r->data + r->pos, n);
    r->pos += n;
    return 1;
}

static uint8_t tlv_read_u8(TlvReader *r) {
    uint8_t v = 0;
    tlv_read_bytes(r, &v, 1);
    return v;
}

static uint16_t tlv_read_u16(TlvReader *r) {
    uint8_t b[2] = {0, 0};
    tlv_read_bytes(r, b, 2);
    return (uint16_t)b[0] | ((uint16_t)b[1] << 8);
}

static uint32_t tlv_read_u32(TlvReader *r) {
    uint8_t b[4] = {0, 0, 0, 0};
    tlv_read_bytes(r, b, 4);
    return (uint32_t)b[0]
        | ((uint32_t)b[1] << 8)
        | ((uint32_t)b[2] << 16)
        | ((uint32_t)b[3] << 24);
}

static uint64_t tlv_read_u64(TlvReader *r) {
    uint8_t b[8] = {0};
    tlv_read_bytes(r, b, 8);
    uint64_t v = 0;
    for (int i = 0; i < 8; i++) {
        v |= ((uint64_t)b[i]) << (i * 8);
    }
    return v;
}

static char *tlv_read_cstr(TlvReader *r) {
    uint32_t n = tlv_read_u32(r);
    if (r->bad || r->pos + n > r->len) {
        r->bad = 1;
        return NULL;
    }
    char *s = (char *)malloc((size_t)n + 1);
    if (!s) {
        r->bad = 1;
        return NULL;
    }
    if (n > 0) memcpy(s, r->data + r->pos, n);
    s[n] = '\0';
    r->pos += n;
    return s;
}

// Recursive TLV -> DBusMessageIter encoder.
static int encode_iter_one(
    TlvReader *r,
    DBusMessageIter *it,
    const int32_t *fds,
    uint32_t fd_count,
    uint32_t depth
) {
    if (r->bad || depth > ARTERY_DBUS_MAX_NEST) return -1;
    uint8_t tag = tlv_read_u8(r);
    if (r->bad) return -1;
    switch (tag) {
    case ARTERY_DBUS_TAG_BYTE: {
        uint8_t v = tlv_read_u8(r);
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_BYTE, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_BOOL: {
        dbus_bool_t v = tlv_read_u8(r) ? 1 : 0;
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_BOOLEAN, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_I16: {
        int16_t v = (int16_t)tlv_read_u16(r);
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_INT16, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_U16: {
        uint16_t v = tlv_read_u16(r);
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_UINT16, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_I32: {
        int32_t v = (int32_t)tlv_read_u32(r);
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_INT32, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_U32: {
        uint32_t v = tlv_read_u32(r);
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_UINT32, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_I64: {
        int64_t v = (int64_t)tlv_read_u64(r);
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_INT64, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_U64: {
        uint64_t v = tlv_read_u64(r);
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_UINT64, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_F64: {
        uint64_t bits = tlv_read_u64(r);
        double v = 0.0;
        memcpy(&v, &bits, sizeof(v));
        if (r->bad || !g_lib.message_iter_append_basic(it, DBUS_TYPE_DOUBLE, &v)) return -1;
        return 0;
    }
    case ARTERY_DBUS_TAG_STR:
    case ARTERY_DBUS_TAG_PATH:
    case ARTERY_DBUS_TAG_SIG: {
        char *s = tlv_read_cstr(r);
        if (!s) return -1;
        int dt = DBUS_TYPE_STRING;
        if (tag == ARTERY_DBUS_TAG_PATH) dt = DBUS_TYPE_OBJECT_PATH;
        if (tag == ARTERY_DBUS_TAG_SIG) dt = DBUS_TYPE_SIGNATURE;
        const char *cs = s;
        dbus_bool_t ok = g_lib.message_iter_append_basic(it, dt, &cs);
        free(s);
        return ok ? 0 : -1;
    }
    case ARTERY_DBUS_TAG_UNIX_FD: {
        uint32_t idx = tlv_read_u32(r);
        if (r->bad || !fds || idx >= fd_count) return -1;
        int fd = fds[idx];
        if (fd < 0) return -1;
        return g_lib.message_iter_append_basic(it, DBUS_TYPE_UNIX_FD, &fd) ? 0 : -1;
    }
    case ARTERY_DBUS_TAG_VARIANT: {
        char *sig = tlv_read_cstr(r);
        if (!sig) return -1;
        DBusMessageIter sub;
        if (!g_lib.message_iter_open_container(it, DBUS_TYPE_VARIANT, sig, &sub)) {
            free(sig);
            return -1;
        }
        free(sig);
        int rc = encode_iter_one(r, &sub, fds, fd_count, depth + 1);
        if (!g_lib.message_iter_close_container(it, &sub)) return -1;
        return rc;
    }
    case ARTERY_DBUS_TAG_ARRAY: {
        char *sig = tlv_read_cstr(r);
        if (!sig) return -1;
        uint32_t count = tlv_read_u32(r);
        if (r->bad) {
            free(sig);
            return -1;
        }
        DBusMessageIter sub;
        if (!g_lib.message_iter_open_container(it, DBUS_TYPE_ARRAY, sig, &sub)) {
            free(sig);
            return -1;
        }
        free(sig);
        int rc = 0;
        for (uint32_t i = 0; i < count; i++) {
            if (encode_iter_one(r, &sub, fds, fd_count, depth + 1) < 0) {
                rc = -1;
                break;
            }
        }
        if (!g_lib.message_iter_close_container(it, &sub)) return -1;
        return rc;
    }
    case ARTERY_DBUS_TAG_STRUCT: {
        uint32_t count = tlv_read_u32(r);
        if (r->bad) return -1;
        DBusMessageIter sub;
        if (!g_lib.message_iter_open_container(it, DBUS_TYPE_STRUCT, NULL, &sub)) {
            return -1;
        }
        int rc = 0;
        for (uint32_t i = 0; i < count; i++) {
            if (encode_iter_one(r, &sub, fds, fd_count, depth + 1) < 0) {
                rc = -1;
                break;
            }
        }
        if (!g_lib.message_iter_close_container(it, &sub)) return -1;
        return rc;
    }
    case ARTERY_DBUS_TAG_DICT: {
        DBusMessageIter sub;
        if (!g_lib.message_iter_open_container(it, DBUS_TYPE_DICT_ENTRY, NULL, &sub)) {
            return -1;
        }
        int rc = encode_iter_one(r, &sub, fds, fd_count, depth + 1);
        if (rc == 0) {
            rc = encode_iter_one(r, &sub, fds, fd_count, depth + 1);
        }
        if (!g_lib.message_iter_close_container(it, &sub)) return -1;
        return rc;
    }
    default:
        return -1;
    }
}

static int encode_body_tlv(
    DBusMessage *msg,
    const uint8_t *body_tlv,
    size_t body_len,
    uint32_t arg_count,
    const int32_t *fds,
    uint32_t fd_count
) {
    if (!body_tlv || arg_count == 0) return 0;
    DBusMessageIter it;
    g_lib.message_iter_init_append(msg, &it);
    TlvReader r = { body_tlv, body_len, 0, 0 };
    for (uint32_t i = 0; i < arg_count; i++) {
        if (encode_iter_one(&r, &it, fds, fd_count, 0) < 0) return -1;
    }
    return 0;
}

static ArteryDbus *wrap_connection(DBusConnection *conn, int is_private) {
    ArteryDbus *bus = (ArteryDbus *)calloc(1, sizeof(ArteryDbus));
    if (!bus) {
        g_lib.connection_close(conn);
        g_lib.connection_unref(conn);
        return NULL;
    }
    g_lib.connection_set_exit_on_disconnect(conn, 0);
    bus->conn = conn;
    bus->is_private = is_private;
    bus->event_fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    bus->unix_fd = -1;
    int fd = -1;
    if (g_lib.connection_get_unix_fd(conn, &fd)) {
        bus->unix_fd = fd;
    }
    return bus;
}

static void enqueue_message(ArteryDbus *bus, DBusMessage *msg) {
    if (bus->count >= ARTERY_DBUS_MAX_EVENTS) {
        // Drop oldest entry on saturation, closing any owned fds.
        RingEntry *oldest = &bus->ring[bus->head];
        for (uint32_t i = 0; i < oldest->ev.fd_count; i++) {
            if (oldest->ev.fds[i] >= 0) close(oldest->ev.fds[i]);
        }
        bus->head = (bus->head + 1u) % ARTERY_DBUS_MAX_EVENTS;
        bus->count--;
    }
    uint32_t tail = (bus->head + bus->count) % ARTERY_DBUS_MAX_EVENTS;
    RingEntry *slot = &bus->ring[tail];
    decode_message(msg, &slot->ev, slot->body, sizeof(slot->body));
    bus->count++;
    wake_eventfd(bus);
}

static void enqueue_disconnect(ArteryDbus *bus) {
    if (bus->disconnected) return;
    bus->disconnected = 1;
    if (bus->count >= ARTERY_DBUS_MAX_EVENTS) {
        RingEntry *oldest = &bus->ring[bus->head];
        for (uint32_t i = 0; i < oldest->ev.fd_count; i++) {
            if (oldest->ev.fds[i] >= 0) close(oldest->ev.fds[i]);
        }
        bus->head = (bus->head + 1u) % ARTERY_DBUS_MAX_EVENTS;
        bus->count--;
    }
    uint32_t tail = (bus->head + bus->count) % ARTERY_DBUS_MAX_EVENTS;
    RingEntry *slot = &bus->ring[tail];
    memset(&slot->ev, 0, sizeof(slot->ev));
    slot->ev.kind = ARTERY_DBUS_EVENT_DISCONNECT;
    bus->count++;
    wake_eventfd(bus);
}

int32_t artery_dbus_available(void) {
    return ensure_libdbus();
}

ArteryDbus *artery_dbus_open(int32_t bus_kind, char *err_buf, size_t err_cap) {
    if (!ensure_libdbus()) {
        copy_str(err_buf, err_cap, "libdbus-1.so.3 unavailable");
        return NULL;
    }
    DBusBusType bt = (bus_kind == ARTERY_DBUS_BUS_SYSTEM) ? DBUS_BUS_SYSTEM : DBUS_BUS_SESSION;
    DBusError err;
    g_lib.error_init(&err);
    DBusConnection *conn = g_lib.bus_get_private(bt, &err);
    if (!conn || g_lib.error_is_set(&err)) {
        copy_str(err_buf, err_cap, err.message ? err.message : "dbus_bus_get_private failed");
        g_lib.error_free(&err);
        if (conn) {
            g_lib.connection_close(conn);
            g_lib.connection_unref(conn);
        }
        return NULL;
    }
    g_lib.error_free(&err);
    ArteryDbus *bus = wrap_connection(conn, 0);
    if (!bus) copy_str(err_buf, err_cap, "out of memory");
    return bus;
}

ArteryDbus *artery_dbus_open_private(const char *address, char *err_buf, size_t err_cap) {
    if (!address || !address[0]) {
        copy_str(err_buf, err_cap, "empty dbus address");
        return NULL;
    }
    if (!ensure_libdbus()) {
        copy_str(err_buf, err_cap, "libdbus-1.so.3 unavailable");
        return NULL;
    }
    DBusError err;
    g_lib.error_init(&err);
    DBusConnection *conn = g_lib.connection_open_private(address, &err);
    if (!conn || g_lib.error_is_set(&err)) {
        copy_str(err_buf, err_cap, err.message ? err.message : "dbus_connection_open_private failed");
        g_lib.error_free(&err);
        if (conn) {
            g_lib.connection_close(conn);
            g_lib.connection_unref(conn);
        }
        return NULL;
    }
    g_lib.error_free(&err);
    // Register with the bus daemon when opening a private bus (e.g. AT-SPI bus).
    g_lib.error_init(&err);
    if (!g_lib.bus_register(conn, &err)) {
        g_lib.error_free(&err);
        // P2P sockets may not implement org.freedesktop.DBus.Hello; keep open.
    } else {
        g_lib.error_free(&err);
    }
    ArteryDbus *bus = wrap_connection(conn, 1);
    if (!bus) copy_str(err_buf, err_cap, "out of memory");
    return bus;
}

void artery_dbus_close(ArteryDbus *bus) {
    if (!bus) return;
    while (bus->count > 0) {
        RingEntry *e = &bus->ring[bus->head];
        for (uint32_t i = 0; i < e->ev.fd_count; i++) {
            if (e->ev.fds[i] >= 0) close(e->ev.fds[i]);
        }
        bus->head = (bus->head + 1u) % ARTERY_DBUS_MAX_EVENTS;
        bus->count--;
    }
    if (bus->conn) {
        g_lib.connection_close(bus->conn);
        g_lib.connection_unref(bus->conn);
        bus->conn = NULL;
    }
    if (bus->event_fd >= 0) {
        close(bus->event_fd);
        bus->event_fd = -1;
    }
    free(bus);
}

int32_t artery_dbus_event_fd(const ArteryDbus *bus) {
    return bus ? bus->event_fd : -1;
}

int32_t artery_dbus_unix_fd(const ArteryDbus *bus) {
    return bus ? bus->unix_fd : -1;
}

int32_t artery_dbus_unique_name(const ArteryDbus *bus, char *out_buf, size_t out_cap) {
    if (!bus || !bus->conn || !out_buf || out_cap == 0) return -1;
    const char *name = g_lib.bus_get_unique_name(bus->conn);
    if (!name) return -1;
    copy_str(out_buf, out_cap, name);
    return (int32_t)strlen(out_buf);
}

int32_t artery_dbus_request_name(ArteryDbus *bus, const char *name, uint32_t flags) {
    if (!bus || !bus->conn || !name) return -1;
    DBusError err;
    g_lib.error_init(&err);
    int rc = g_lib.bus_request_name(bus->conn, name, flags, &err);
    if (g_lib.error_is_set(&err)) {
        g_lib.error_free(&err);
        return -1;
    }
    g_lib.error_free(&err);
    return rc;
}

int32_t artery_dbus_release_name(ArteryDbus *bus, const char *name) {
    if (!bus || !bus->conn || !name) return -1;
    DBusError err;
    g_lib.error_init(&err);
    int rc = g_lib.bus_release_name(bus->conn, name, &err);
    int failed = g_lib.error_is_set(&err);
    g_lib.error_free(&err);
    return failed ? -1 : rc;
}

int32_t artery_dbus_add_match(ArteryDbus *bus, const char *rule) {
    if (!bus || !bus->conn || !rule) return -1;
    DBusError err;
    g_lib.error_init(&err);
    g_lib.bus_add_match(bus->conn, rule, &err);
    g_lib.connection_flush(bus->conn);
    int failed = g_lib.error_is_set(&err);
    g_lib.error_free(&err);
    return failed ? -1 : 0;
}

int32_t artery_dbus_remove_match(ArteryDbus *bus, const char *rule) {
    if (!bus || !bus->conn || !rule) return -1;
    DBusError err;
    g_lib.error_init(&err);
    g_lib.bus_remove_match(bus->conn, rule, &err);
    g_lib.connection_flush(bus->conn);
    int failed = g_lib.error_is_set(&err);
    g_lib.error_free(&err);
    return failed ? -1 : 0;
}

static void drain_queued(ArteryDbus *bus) {
    if (!bus || !bus->conn) return;
    for (;;) {
        DBusMessage *m = g_lib.connection_pop_message(bus->conn);
        if (!m) break;
        enqueue_message(bus, m);
        g_lib.message_unref(m);
    }
}

int32_t artery_dbus_dispatch(ArteryDbus *bus, int32_t timeout_ms) {
    if (!bus || !bus->conn) return -1;
    if (!g_lib.connection_read_write(bus->conn, timeout_ms)) {
        enqueue_disconnect(bus);
        return -1;
    }
    int32_t queued = 0;
    for (;;) {
        DBusMessage *msg = g_lib.connection_pop_message(bus->conn);
        if (!msg) break;
        enqueue_message(bus, msg);
        g_lib.message_unref(msg);
        queued++;
    }
    if (!g_lib.connection_get_is_connected(bus->conn)) {
        enqueue_disconnect(bus);
    }
    return queued;
}

int32_t artery_dbus_poll_event(
    ArteryDbus *bus,
    ArteryDbusEvent *out_ev,
    uint8_t *out_body,
    size_t out_body_cap
) {
    if (!bus || !out_ev) return -1;
    if (bus->count == 0) {
        if (bus->event_fd >= 0) {
            uint64_t drain = 0;
            ssize_t ignored = read(bus->event_fd, &drain, sizeof(drain));
            (void)ignored;
        }
        return 0;
    }
    RingEntry *e = &bus->ring[bus->head];
    *out_ev = e->ev;
    if (out_body && out_body_cap > 0 && e->ev.body_len > 0) {
        size_t n = e->ev.body_len;
        if (n > out_body_cap) n = out_body_cap;
        memcpy(out_body, e->body, n);
        out_ev->body_len = (uint32_t)n;
    } else {
        out_ev->body_len = 0;
    }
    bus->head = (bus->head + 1u) % ARTERY_DBUS_MAX_EVENTS;
    bus->count--;
    return 1;
}

int32_t artery_dbus_call(
    ArteryDbus *bus,
    const char *dest,
    const char *path,
    const char *iface,
    const char *method,
    const uint8_t *body_tlv,
    size_t body_len,
    uint32_t arg_count,
    const int32_t *fds,
    uint32_t fd_count,
    int32_t timeout_ms,
    ArteryDbusEvent *out_ev,
    uint8_t *out_body,
    size_t out_body_cap
) {
    if (!bus || !bus->conn || !path || !iface || !method) return -1;
    DBusMessage *msg = g_lib.message_new_method_call(dest, path, iface, method);
    if (!msg) return -1;
    if (encode_body_tlv(msg, body_tlv, body_len, arg_count, fds, fd_count) < 0) {
        g_lib.message_unref(msg);
        return -1;
    }
    DBusError err;
    g_lib.error_init(&err);
    DBusMessage *reply = g_lib.connection_send_with_reply_and_block(
        bus->conn, msg, timeout_ms > 0 ? timeout_ms : -1, &err
    );
    g_lib.message_unref(msg);
    if (!reply || g_lib.error_is_set(&err)) {
        if (out_ev) {
            memset(out_ev, 0, sizeof(*out_ev));
            out_ev->kind = ARTERY_DBUS_EVENT_ERROR;
            copy_str(out_ev->error_name, sizeof(out_ev->error_name), err.name);
            copy_str(out_ev->member, sizeof(out_ev->member), err.message);
        }
        g_lib.error_free(&err);
        if (reply) g_lib.message_unref(reply);
        return 1;
    }
    g_lib.error_free(&err);
    if (out_ev) {
        decode_message(reply, out_ev, out_body, out_body_cap);
    }
    int is_err = g_lib.message_get_type(reply) == DBUS_MESSAGE_TYPE_ERROR;
    g_lib.message_unref(reply);
    drain_queued(bus);
    return is_err ? 1 : 0;
}

int32_t artery_dbus_send_reply(
    ArteryDbus *bus,
    const char *dest,
    uint32_t reply_serial,
    const uint8_t *body_tlv,
    size_t body_len,
    uint32_t arg_count,
    const int32_t *fds,
    uint32_t fd_count
) {
    if (!bus || !bus->conn || reply_serial == 0) return 0;
    DBusMessage *msg = g_lib.message_new(DBUS_MESSAGE_TYPE_METHOD_RETURN);
    if (!msg) return -1;
    g_lib.message_set_reply_serial(msg, reply_serial);
    if (dest && dest[0]) g_lib.message_set_destination(msg, dest);
    g_lib.message_set_no_reply(msg, 1);
    if (encode_body_tlv(msg, body_tlv, body_len, arg_count, fds, fd_count) < 0) {
        g_lib.message_unref(msg);
        return -1;
    }
    dbus_bool_t ok = g_lib.connection_send(bus->conn, msg, NULL);
    g_lib.connection_flush(bus->conn);
    g_lib.message_unref(msg);
    return ok ? 0 : -1;
}

int32_t artery_dbus_send_error(
    ArteryDbus *bus,
    const char *dest,
    uint32_t reply_serial,
    const char *error_name,
    const char *error_msg
) {
    if (!bus || !bus->conn || !error_name || reply_serial == 0) return 0;
    DBusMessage *msg = g_lib.message_new(DBUS_MESSAGE_TYPE_ERROR);
    if (!msg) return -1;
    g_lib.message_set_reply_serial(msg, reply_serial);
    if (dest && dest[0]) g_lib.message_set_destination(msg, dest);
    // Append the error name/message using a dummy call reply when possible.
    g_lib.message_unref(msg);

    DBusMessage *dummy = g_lib.message_new_method_call(
        NULL, "/org/freedesktop/DBus", "org.freedesktop.DBus", "Dummy"
    );
    if (!dummy) return -1;
    g_lib.message_set_serial(dummy, reply_serial);
    DBusMessage *err_msg = g_lib.message_new_error(
        dummy, error_name, error_msg ? error_msg : ""
    );
    g_lib.message_unref(dummy);
    if (!err_msg) return -1;
    g_lib.message_set_reply_serial(err_msg, reply_serial);
    if (dest && dest[0]) g_lib.message_set_destination(err_msg, dest);
    g_lib.message_set_no_reply(err_msg, 1);
    dbus_bool_t ok = g_lib.connection_send(bus->conn, err_msg, NULL);
    g_lib.connection_flush(bus->conn);
    g_lib.message_unref(err_msg);
    return ok ? 0 : -1;
}

int32_t artery_dbus_emit_signal(
    ArteryDbus *bus,
    const char *dest,
    const char *path,
    const char *iface,
    const char *member,
    const uint8_t *body_tlv,
    size_t body_len,
    uint32_t arg_count,
    const int32_t *fds,
    uint32_t fd_count
) {
    if (!bus || !bus->conn || !path || !iface || !member) return -1;
    DBusMessage *msg = g_lib.message_new_signal(path, iface, member);
    if (!msg) return -1;
    if (dest && dest[0]) g_lib.message_set_destination(msg, dest);
    if (encode_body_tlv(msg, body_tlv, body_len, arg_count, fds, fd_count) < 0) {
        g_lib.message_unref(msg);
        return -1;
    }
    dbus_bool_t ok = g_lib.connection_send(bus->conn, msg, NULL);
    g_lib.connection_flush(bus->conn);
    g_lib.message_unref(msg);
    return ok ? 0 : -1;
}
