// SPDX-License-Identifier: GPL-3.0-or-later
// Non-blocking libdbus-1 shim for Artery (Blood compositor).
// Uses dlopen("libdbus-1.so.3") at runtime so no hard build-time dbus-1 header
// dependency is required; uses <dbus/dbus.h> if available on include path.
#ifndef ARTERY_DBUS_H
#define ARTERY_DBUS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Bus selection constants.
#define ARTERY_DBUS_BUS_SESSION 0
#define ARTERY_DBUS_BUS_SYSTEM  1
#define ARTERY_DBUS_BUS_PRIVATE 2

// RequestName flags (matching org.freedesktop.DBus).
#define ARTERY_DBUS_NAME_FLAG_ALLOW_REPLACEMENT 0x1u
#define ARTERY_DBUS_NAME_FLAG_REPLACE_EXISTING  0x2u
#define ARTERY_DBUS_NAME_FLAG_DO_NOT_QUEUE      0x4u

// RequestName replies.
#define ARTERY_DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER 1
#define ARTERY_DBUS_REQUEST_NAME_REPLY_IN_QUEUE      2
#define ARTERY_DBUS_REQUEST_NAME_REPLY_EXISTS        3
#define ARTERY_DBUS_REQUEST_NAME_REPLY_ALREADY_OWNER 4

// Incoming event kinds stored in the flat event ring.
#define ARTERY_DBUS_EVENT_NONE        0
#define ARTERY_DBUS_EVENT_METHOD_CALL 1
#define ARTERY_DBUS_EVENT_SIGNAL      2
#define ARTERY_DBUS_EVENT_REPLY       3
#define ARTERY_DBUS_EVENT_ERROR       4
#define ARTERY_DBUS_EVENT_DISCONNECT  5

// TLV value tags for recursive DBusMessageIter serialization/deserialization.
// Format: [u8 tag][payload...]
//   INVALID (0): empty
//   BYTE (1):    [u8]
//   BOOL (2):    [u8 0|1]
//   I16 (3):     [i16 le]
//   U16 (4):     [u16 le]
//   I32 (5):     [i32 le]
//   U32 (6):     [u32 le]
//   I64 (7):     [i64 le]
//   U64 (8):     [u64 le]
//   F64 (9):     [f64 le]
//   STR (10):    [u32 len le][bytes]
//   PATH (11):   [u32 len le][bytes]
//   SIG (12):    [u32 len le][bytes]
//   UNIX_FD (13):[i32 le] (index into sidecar fds[] array or dup'd fd)
//   VARIANT (14):[u32 sig_len le][sig_bytes][one nested TLV]
//   ARRAY (15):  [u32 elem_sig_len le][elem_sig_bytes][u32 count le][count TLVs]
//   STRUCT (16): [u32 count le][count TLVs]
//   DICT (17):   [key TLV][val TLV]
#define ARTERY_DBUS_TAG_INVALID 0u
#define ARTERY_DBUS_TAG_BYTE    1u
#define ARTERY_DBUS_TAG_BOOL    2u
#define ARTERY_DBUS_TAG_I16     3u
#define ARTERY_DBUS_TAG_U16     4u
#define ARTERY_DBUS_TAG_I32     5u
#define ARTERY_DBUS_TAG_U32     6u
#define ARTERY_DBUS_TAG_I64     7u
#define ARTERY_DBUS_TAG_U64     8u
#define ARTERY_DBUS_TAG_F64     9u
#define ARTERY_DBUS_TAG_STR     10u
#define ARTERY_DBUS_TAG_PATH    11u
#define ARTERY_DBUS_TAG_SIG     12u
#define ARTERY_DBUS_TAG_UNIX_FD 13u
#define ARTERY_DBUS_TAG_VARIANT 14u
#define ARTERY_DBUS_TAG_ARRAY   15u
#define ARTERY_DBUS_TAG_STRUCT  16u
#define ARTERY_DBUS_TAG_DICT    17u

// Flat limits for the incoming event ring.
#define ARTERY_DBUS_MAX_EVENTS   256u
#define ARTERY_DBUS_MAX_STR      256u
#define ARTERY_DBUS_MAX_BODY     65536u
#define ARTERY_DBUS_MAX_FDS      16u
#define ARTERY_DBUS_MAX_NEST     16u

// Opaque handle wrapping a libdbus-1 connection, eventfd, and event ring.
typedef struct ArteryDbus ArteryDbus;

// Flat event header returned by artery_dbus_poll_event().
typedef struct ArteryDbusEvent {
    uint32_t kind;
    uint32_t serial;
    uint32_t reply_serial;
    uint32_t body_len;
    uint32_t fd_count;
    uint32_t _pad;
    char sender[ARTERY_DBUS_MAX_STR];
    char path[ARTERY_DBUS_MAX_STR];
    char iface[ARTERY_DBUS_MAX_STR];
    char member[ARTERY_DBUS_MAX_STR];
    char error_name[ARTERY_DBUS_MAX_STR];
    int32_t fds[ARTERY_DBUS_MAX_FDS];
} ArteryDbusEvent;

// Open a session or system bus connection. Returns NULL on failure.
ArteryDbus *artery_dbus_open(int32_t bus_kind, char *err_buf, size_t err_cap);

// Open a private / P2P connection (e.g. AT-SPI accessibility bus).
// Returns NULL on failure.
ArteryDbus *artery_dbus_open_private(const char *address, char *err_buf, size_t err_cap);

// Close and free the connection and its eventfd.
void artery_dbus_close(ArteryDbus *bus);

// Return the eventfd woken whenever incoming events are queued, or -1.
int32_t artery_dbus_event_fd(const ArteryDbus *bus);

// Return the underlying D-Bus socket fd if available, or -1.
int32_t artery_dbus_unix_fd(const ArteryDbus *bus);

// Return the unique name assigned by the bus daemon (e.g. ":1.42").
int32_t artery_dbus_unique_name(const ArteryDbus *bus, char *out_buf, size_t out_cap);

// Request a well-known bus name. Returns ARTERY_DBUS_REQUEST_NAME_REPLY_* or <0 on error.
int32_t artery_dbus_request_name(ArteryDbus *bus, const char *name, uint32_t flags);

// Release a previously requested bus name. Returns 0 on success, <0 on error.
int32_t artery_dbus_release_name(ArteryDbus *bus, const char *name);

// Register or remove a D-Bus match rule. Returns 0 on success, <0 on error.
int32_t artery_dbus_add_match(ArteryDbus *bus, const char *rule);
int32_t artery_dbus_remove_match(ArteryDbus *bus, const char *rule);

// Pump non-blocking socket I/O into the internal event ring.
// Returns number of newly queued events, or <0 on fatal error.
int32_t artery_dbus_dispatch(ArteryDbus *bus, int32_t timeout_ms);

// Pop one event header + TLV body bytes from the ring.
// Returns 1 if an event was popped, 0 if empty, <0 on error.
int32_t artery_dbus_poll_event(
    ArteryDbus *bus,
    ArteryDbusEvent *out_ev,
    uint8_t *out_body,
    size_t out_body_cap
);

// Send a method call and wait up to timeout_ms for its reply.
// body_tlv holds count concatenated TLV items. fds/fd_count provide UNIX_FD
// arguments referenced by ARTERY_DBUS_TAG_UNIX_FD indices.
// Returns 0 on reply (written to out_ev/out_body), 1 on error reply, <0 on transport failure.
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
);

// Send a method reply to a received method call.
int32_t artery_dbus_send_reply(
    ArteryDbus *bus,
    const char *dest,
    uint32_t reply_serial,
    const uint8_t *body_tlv,
    size_t body_len,
    uint32_t arg_count,
    const int32_t *fds,
    uint32_t fd_count
);

// Send a D-Bus error reply to a received method call.
int32_t artery_dbus_send_error(
    ArteryDbus *bus,
    const char *dest,
    uint32_t reply_serial,
    const char *error_name,
    const char *error_msg
);

// Emit a D-Bus signal (dest may be NULL or empty for broadcast).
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
);

// Check whether libdbus-1.so.3 can be loaded on this host (1 = yes, 0 = no).
int32_t artery_dbus_available(void);

#ifdef __cplusplus
}
#endif

#endif // ARTERY_DBUS_H
