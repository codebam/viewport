/* SPDX-License-Identifier: MIT
 *
 * WPEPlatform display/view shim C ABI for artery_web.
 *
 * Two build modes:
 *   - ARTERY_HAS_WPE defined: direct GObject subclassing against wpe-platform-2.0.
 *   - Default (unset): dynamic dlopen("libWPEWebKit-2.0.so.1") /
 *     dlopen("libWPEPlatform-2.0.so.1") probe with full frame/plane validation,
 *     weak view lifecycle tracking, and off-origin reload policy helpers.
 */
#ifndef ARTERY_WPE_SHIM_H
#define ARTERY_WPE_SHIM_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define ARTERY_SHIM_MAX_PLANES 4

/* A frame WebKit has finished painting.
 * Plane fds and fence_fd are borrowed for the duration of render_frame;
 * anything that outlives the callback must dup them. */
typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t format;   /* DRM fourcc */
    uint64_t modifier;

    uint32_t n_planes;
    int32_t fds[ARTERY_SHIM_MAX_PLANES];
    uint32_t offsets[ARTERY_SHIM_MAX_PLANES];
    uint32_t strides[ARTERY_SHIM_MAX_PLANES];

    int32_t fence_fd;  /* -1 when absent */
    void *token;       /* opaque WPEBuffer handle */
} ArteryShimFrame;

typedef struct {
    void *user;
    bool (*render_frame)(void *user, const ArteryShimFrame *frame);
} ArteryShimCallbacks;

typedef struct {
    const char *primary_node;
    const char *render_node;
    const uint32_t *format_codes;
    const uint64_t *format_modifiers;
    uint32_t n_formats;
} ArteryShimDisplayConfig;

typedef struct _ArteryShimDisplay ArteryShimDisplay;

/* Reload policy outcomes matching artery.web.ReloadAction. */
enum ArteryReloadAction {
    ARTERY_RELOAD_NOTHING = 0,
    ARTERY_RELOAD_IN_PLACE = 1,
    ARTERY_RELOAD_LOAD_SHELL = 2,
};

/* Probe bits returned by artery_wpe_probe(). */
enum ArteryWpeProbeBits {
    ARTERY_WPE_PROBE_PLATFORM = 1u << 0,
    ARTERY_WPE_PROBE_WEBKIT = 1u << 1,
    ARTERY_WPE_PROBE_DIRECT = 1u << 2,
};

/* Create/destroy display handle. On failure returns NULL and writes a
 * heap-allocated message into *error_out (free with artery_shim_string_free). */
ArteryShimDisplay *artery_shim_display_new(
    const ArteryShimDisplayConfig *config,
    const ArteryShimCallbacks *callbacks,
    char **error_out);

void artery_shim_display_free(ArteryShimDisplay *display);

/* Underlying WPEDisplay pointer (borrowed), or NULL in stub/unconnected mode. */
void *artery_shim_display_handle(ArteryShimDisplay *display);

/* Non-zero if a real WPE display/runtime is active on this handle. */
int artery_shim_display_has_wpe(const ArteryShimDisplay *display);

/* Non-zero if the weak-tracked WPEView pointer is still alive. */
int artery_shim_view_alive(const ArteryShimDisplay *display);

/* Acknowledge a frame token to advance WPE's frame clock. */
void artery_shim_frame_done(ArteryShimDisplay *display, void *token);

/* Resize, map, and focus the shell view. */
void artery_shim_display_resize(ArteryShimDisplay *display, uint32_t width, uint32_t height);
void artery_shim_display_show(ArteryShimDisplay *display);

/* Input forwarding (layout coordinates; negative motion x/y sends leave). */
void artery_shim_pointer_motion(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, uint32_t modifiers);
void artery_shim_pointer_button(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, uint32_t button, bool pressed,
    uint32_t modifiers);
void artery_shim_pointer_axis(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, double dx, double dy,
    bool precise, uint32_t modifiers);
void artery_shim_keyboard_key(ArteryShimDisplay *display,
    uint32_t time_msec, uint32_t keycode, uint32_t keysym, bool pressed,
    uint32_t modifiers);

void artery_shim_string_free(char *string);

/* Validate 1..=4 DMA-BUF planes and non-negative plane fds.
 * Returns 0 on success, -1 invalid plane count, -2 negative plane fd,
 * -3 null frame pointer. */
int artery_shim_validate_frame(const ArteryShimFrame *frame);

/* Probe available WPE shared libraries (bitmask of ArteryWpeProbeBits). */
uint32_t artery_wpe_probe(void);

/* Compute reload action from origin allowance and whether a shell URI exists. */
int artery_wpe_reload_action(int has_current_uri, int origin_allowed, int has_shell_uri);

/* Notify the shim that its weak-tracked view has been finalized/released. */
void artery_shim_view_released_notify(ArteryShimDisplay *display);

/* Check plane count & fds passed flat across FFI from Blood.
 * Returns 0 if valid, negative error code otherwise. */
int artery_wpe_validate_planes(uint32_t n_planes, const int32_t *fds);

/* Map evdev button code (0x110..0x112) to WPE button index (1=L,2=M,3=R). */
uint32_t artery_wpe_map_button(uint32_t evdev_button);

#ifdef __cplusplus
}
#endif

#endif /* ARTERY_WPE_SHIM_H */
