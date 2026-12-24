/* SPDX-License-Identifier: MIT
 *
 * WPEPlatform display/view shim implementation for artery_web.
 *
 * Compiled with -DARTERY_HAS_WPE: uses real GObject subclassing against
 * <glib-object.h> and <wpe/wpe-platform.h>.
 *
 * Compiled without -DARTERY_HAS_WPE (default): probes libWPEPlatform-2.0.so.1
 * and libWPEWebKit-2.0.so.1 via dlopen(RTLD_LAZY | RTLD_LOCAL) so artery_web
 * compiles and tests in seconds without a full WPE WebKit build.
 */
#include "artery_wpe_shim.h"

#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>

static char *dup_cstring(const char *s)
{
    if (s == NULL) {
        return NULL;
    }
    size_t len = strlen(s);
    char *copy = (char *)malloc(len + 1);
    if (copy == NULL) {
        return NULL;
    }
    memcpy(copy, s, len + 1);
    return copy;
}

int artery_shim_validate_frame(const ArteryShimFrame *frame)
{
    if (frame == NULL) {
        return -3;
    }
    if (frame->n_planes == 0 || frame->n_planes > ARTERY_SHIM_MAX_PLANES) {
        return -1;
    }
    for (uint32_t i = 0; i < frame->n_planes; i++) {
        if (frame->fds[i] < 0) {
            return -2;
        }
    }
    return 0;
}

int artery_wpe_validate_planes(uint32_t n_planes, const int32_t *fds)
{
    if (n_planes == 0 || n_planes > ARTERY_SHIM_MAX_PLANES) {
        return -1;
    }
    if (fds == NULL) {
        return -3;
    }
    for (uint32_t i = 0; i < n_planes; i++) {
        if (fds[i] < 0) {
            return -2;
        }
    }
    return 0;
}

uint32_t artery_wpe_map_button(uint32_t evdev_button)
{
    switch (evdev_button) {
    case 0x110: return 1;
    case 0x112: return 2;
    case 0x111: return 3;
    default: return evdev_button >= 0x10f ? (evdev_button - 0x10f) : 0;
    }
}

int artery_wpe_reload_action(int has_current_uri, int origin_allowed, int has_shell_uri)
{
    if (has_current_uri && origin_allowed) {
        return ARTERY_RELOAD_IN_PLACE;
    }
    if (has_shell_uri) {
        return ARTERY_RELOAD_LOAD_SHELL;
    }
    return ARTERY_RELOAD_NOTHING;
}

#ifdef ARTERY_HAS_WPE

#include <glib-object.h>
#include <wpe/wpe-platform.h>

/* -------------------------------------------------------------------------
 * Direct GObject subclasses (WPEToplevel, WPEView, WPEDisplay)
 * ---------------------------------------------------------------------- */

#define ARTERY_TYPE_SHIM_TOPLEVEL (artery_shim_toplevel_get_type())
G_DECLARE_FINAL_TYPE(ArteryShimToplevel, artery_shim_toplevel,
    ARTERY, SHIM_TOPLEVEL, WPEToplevel)

struct _ArteryShimToplevel {
    WPEToplevel parent;
};

G_DEFINE_FINAL_TYPE(ArteryShimToplevel, artery_shim_toplevel, WPE_TYPE_TOPLEVEL)

static gboolean artery_shim_toplevel_resize(WPEToplevel *toplevel, int width, int height)
{
    wpe_toplevel_resized(toplevel, width, height);
    return TRUE;
}

static void artery_shim_toplevel_class_init(ArteryShimToplevelClass *klass)
{
    WPEToplevelClass *toplevel_class = WPE_TOPLEVEL_CLASS(klass);
    toplevel_class->resize = artery_shim_toplevel_resize;
}

static void artery_shim_toplevel_init(ArteryShimToplevel *self)
{
    (void)self;
}

#define ARTERY_TYPE_SHIM_VIEW (artery_shim_view_get_type())
G_DECLARE_FINAL_TYPE(ArteryShimView, artery_shim_view, ARTERY, SHIM_VIEW, WPEView)

struct _ArteryShimView {
    WPEView parent;
    ArteryShimCallbacks callbacks;
};

G_DEFINE_FINAL_TYPE(ArteryShimView, artery_shim_view, WPE_TYPE_VIEW)

static gboolean artery_shim_view_render_buffer(WPEView *view,
    WPEBuffer *buffer, const WPERectangle *damage, guint n_damage,
    GError **error)
{
    (void)damage;
    (void)n_damage;
    ArteryShimView *self = ARTERY_SHIM_VIEW(view);

    if (self->callbacks.render_frame == NULL) {
        wpe_view_buffer_rendered(view, buffer);
        return TRUE;
    }

    if (!WPE_IS_BUFFER_DMA_BUF(buffer)) {
        g_set_error_literal(error, WPE_VIEW_ERROR, WPE_VIEW_ERROR_RENDER_FAILED,
            "WebKit produced a buffer that is not a dma-buf");
        return FALSE;
    }

    WPEBufferDMABuf *dmabuf = WPE_BUFFER_DMA_BUF(buffer);
    ArteryShimFrame frame;
    memset(&frame, 0, sizeof(frame));
    frame.width = (uint32_t)wpe_buffer_get_width(buffer);
    frame.height = (uint32_t)wpe_buffer_get_height(buffer);
    frame.format = wpe_buffer_dma_buf_get_format(dmabuf);
    frame.modifier = wpe_buffer_dma_buf_get_modifier(dmabuf);
    frame.n_planes = wpe_buffer_dma_buf_get_n_planes(dmabuf);
    frame.fence_fd = -1;
    frame.token = buffer;
    for (uint32_t i = 0; i < ARTERY_SHIM_MAX_PLANES; i++) {
        frame.fds[i] = -1;
    }

    if (frame.n_planes == 0 || frame.n_planes > ARTERY_SHIM_MAX_PLANES) {
        g_set_error(error, WPE_VIEW_ERROR, WPE_VIEW_ERROR_RENDER_FAILED,
            "DMA-BUF plane count %u out of range 1..4", frame.n_planes);
        return FALSE;
    }

    for (uint32_t i = 0; i < frame.n_planes; i++) {
        int fd = wpe_buffer_dma_buf_get_fd(dmabuf, i);
        if (fd < 0) {
            g_set_error(error, WPE_VIEW_ERROR, WPE_VIEW_ERROR_RENDER_FAILED,
                "DMA-BUF plane %u has negative fd", i);
            return FALSE;
        }
        frame.fds[i] = fd;
        frame.offsets[i] = wpe_buffer_dma_buf_get_offset(dmabuf, i);
        frame.strides[i] = wpe_buffer_dma_buf_get_stride(dmabuf, i);
    }

    if (artery_shim_validate_frame(&frame) != 0) {
        g_set_error_literal(error, WPE_VIEW_ERROR, WPE_VIEW_ERROR_RENDER_FAILED,
            "DMA-BUF frame failed validation");
        return FALSE;
    }

    frame.fence_fd = wpe_buffer_get_rendering_fence(buffer);
    if (!self->callbacks.render_frame(self->callbacks.user, &frame)) {
        g_set_error_literal(error, WPE_VIEW_ERROR, WPE_VIEW_ERROR_RENDER_FAILED,
            "compositor refused the frame");
        return FALSE;
    }
    return TRUE;
}

static void artery_shim_view_class_init(ArteryShimViewClass *klass)
{
    WPEViewClass *view_class = WPE_VIEW_CLASS(klass);
    view_class->render_buffer = artery_shim_view_render_buffer;
}

static void artery_shim_view_init(ArteryShimView *self)
{
    (void)self;
}

#define ARTERY_TYPE_SHIM_DISPLAY (artery_shim_display_get_type())
G_DECLARE_FINAL_TYPE(ArteryShimDisplay_, artery_shim_display,
    ARTERY, SHIM_DISPLAY, WPEDisplay)

struct _ArteryShimDisplay_ {
    WPEDisplay parent;
    WPEDRMDevice *drm_device;
    WPEBufferFormats *formats;
    ArteryShimCallbacks callbacks;
    WPEView *view; /* weak pointer cleared automatically on view finalize */
};

G_DEFINE_FINAL_TYPE(ArteryShimDisplay_, artery_shim_display, WPE_TYPE_DISPLAY)

static gboolean artery_shim_display_connect(WPEDisplay *display, GError **error)
{
    ArteryShimDisplay_ *self = ARTERY_SHIM_DISPLAY(display);
    if (self->drm_device == NULL) {
        g_set_error_literal(error, WPE_DISPLAY_ERROR,
            WPE_DISPLAY_ERROR_CONNECTION_FAILED,
            "no DRM render node was given to the display");
        return FALSE;
    }
    return TRUE;
}

static WPEView *artery_shim_display_create_view(WPEDisplay *display)
{
    ArteryShimDisplay_ *self = ARTERY_SHIM_DISPLAY(display);
    ArteryShimView *view = g_object_new(ARTERY_TYPE_SHIM_VIEW,
        "display", display, NULL);
    view->callbacks = self->callbacks;
    if (self->view != NULL) {
        g_object_remove_weak_pointer(G_OBJECT(self->view), (gpointer *)&self->view);
    }
    self->view = WPE_VIEW(view);
    g_object_add_weak_pointer(G_OBJECT(view), (gpointer *)&self->view);
    return WPE_VIEW(view);
}

static WPEToplevel *artery_shim_display_create_toplevel(WPEDisplay *display, guint max_views)
{
    (void)max_views;
    return WPE_TOPLEVEL(g_object_new(ARTERY_TYPE_SHIM_TOPLEVEL,
        "display", display, NULL));
}

static WPEDRMDevice *artery_shim_display_get_drm_device(WPEDisplay *display)
{
    return ARTERY_SHIM_DISPLAY(display)->drm_device;
}

static WPEBufferFormats *artery_shim_display_get_preferred_buffer_formats(WPEDisplay *display)
{
    ArteryShimDisplay_ *self = ARTERY_SHIM_DISPLAY(display);
    return self->formats != NULL ? g_object_ref(self->formats) : NULL;
}

static void artery_shim_display_dispose(GObject *object)
{
    ArteryShimDisplay_ *self = ARTERY_SHIM_DISPLAY(object);
    if (self->view != NULL) {
        g_object_remove_weak_pointer(G_OBJECT(self->view), (gpointer *)&self->view);
        self->view = NULL;
    }
    g_clear_object(&self->formats);
    g_clear_pointer(&self->drm_device, wpe_drm_device_unref);
    G_OBJECT_CLASS(artery_shim_display_parent_class)->dispose(object);
}

static void artery_shim_display_class_init(ArteryShimDisplay_Class *klass)
{
    GObjectClass *object_class = G_OBJECT_CLASS(klass);
    object_class->dispose = artery_shim_display_dispose;

    WPEDisplayClass *display_class = WPE_DISPLAY_CLASS(klass);
    display_class->connect = artery_shim_display_connect;
    display_class->create_view = artery_shim_display_create_view;
    display_class->create_toplevel = artery_shim_display_create_toplevel;
    display_class->get_drm_device = artery_shim_display_get_drm_device;
    display_class->get_preferred_buffer_formats =
        artery_shim_display_get_preferred_buffer_formats;
}

static void artery_shim_display_init(ArteryShimDisplay_ *self)
{
    (void)self;
}

struct _ArteryShimDisplay {
    ArteryShimDisplay_ *display;
};

uint32_t artery_wpe_probe(void)
{
    return ARTERY_WPE_PROBE_PLATFORM | ARTERY_WPE_PROBE_WEBKIT | ARTERY_WPE_PROBE_DIRECT;
}

ArteryShimDisplay *artery_shim_display_new(
    const ArteryShimDisplayConfig *config,
    const ArteryShimCallbacks *callbacks,
    char **error_out)
{
    if (config == NULL || config->render_node == NULL || config->primary_node == NULL) {
        if (error_out != NULL) {
            *error_out = dup_cstring("both a primary and a render node are required");
        }
        return NULL;
    }

    ArteryShimDisplay_ *display = g_object_new(ARTERY_TYPE_SHIM_DISPLAY, NULL);
    display->drm_device = wpe_drm_device_new(config->primary_node, config->render_node);
    if (display->drm_device == NULL) {
        if (error_out != NULL) {
            *error_out = dup_cstring("could not open the DRM device for the display");
        }
        g_object_unref(display);
        return NULL;
    }
    if (callbacks != NULL) {
        display->callbacks = *callbacks;
    }
    if (config->n_formats > 0 && config->format_codes != NULL && config->format_modifiers != NULL) {
        WPEBufferFormatsBuilder *builder = wpe_buffer_formats_builder_new(display->drm_device);
        wpe_buffer_formats_builder_append_group(builder,
            display->drm_device, WPE_BUFFER_FORMAT_USAGE_RENDERING);
        for (uint32_t i = 0; i < config->n_formats; i++) {
            wpe_buffer_formats_builder_append_format(builder,
                config->format_codes[i], config->format_modifiers[i]);
        }
        display->formats = wpe_buffer_formats_builder_end(builder);
    }

    ArteryShimDisplay *handle = (ArteryShimDisplay *)calloc(1, sizeof(*handle));
    if (handle == NULL) {
        g_object_unref(display);
        if (error_out != NULL) {
            *error_out = dup_cstring("out of memory allocating display handle");
        }
        return NULL;
    }
    handle->display = display;
    return handle;
}

void artery_shim_display_free(ArteryShimDisplay *display)
{
    if (display == NULL) {
        return;
    }
    g_clear_object(&display->display);
    free(display);
}

void *artery_shim_display_handle(ArteryShimDisplay *display)
{
    return display != NULL ? display->display : NULL;
}

int artery_shim_display_has_wpe(const ArteryShimDisplay *display)
{
    return (display != NULL && display->display != NULL) ? 1 : 0;
}

int artery_shim_view_alive(const ArteryShimDisplay *display)
{
    return (display != NULL && display->display != NULL && display->display->view != NULL) ? 1 : 0;
}

void artery_shim_view_released_notify(ArteryShimDisplay *display)
{
    if (display == NULL || display->display == NULL) {
        return;
    }
    if (display->display->view != NULL) {
        g_object_remove_weak_pointer(G_OBJECT(display->display->view),
            (gpointer *)&display->display->view);
        display->display->view = NULL;
    }
}

void artery_shim_frame_done(ArteryShimDisplay *display, void *token)
{
    if (display == NULL || display->display == NULL || token == NULL) {
        return;
    }
    if (display->display->view != NULL) {
        wpe_view_buffer_rendered(display->display->view, WPE_BUFFER(token));
    }
}

void artery_shim_display_resize(ArteryShimDisplay *display, uint32_t width, uint32_t height)
{
    if (display != NULL && display->display != NULL && display->display->view != NULL) {
        wpe_view_resized(display->display->view, (int)width, (int)height);
    }
}

void artery_shim_display_show(ArteryShimDisplay *display)
{
    if (display != NULL && display->display != NULL && display->display->view != NULL) {
        wpe_view_map(display->display->view);
        wpe_view_focus_in(display->display->view);
    }
}

void artery_shim_pointer_motion(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, uint32_t modifiers)
{
    if (display == NULL || display->display == NULL || display->display->view == NULL) {
        return;
    }
    WPEView *view = display->display->view;
    WPEEventType type = (x < 0.0 || y < 0.0)
        ? WPE_EVENT_POINTER_LEAVE : WPE_EVENT_POINTER_MOVE;
    WPEEvent *event = wpe_event_pointer_move_new(type, view,
        WPE_INPUT_SOURCE_MOUSE, time_msec, modifiers, x, y, 0, 0);
    wpe_view_event(view, event);
    wpe_event_unref(event);
}

void artery_shim_pointer_button(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, uint32_t button, bool pressed,
    uint32_t modifiers)
{
    if (display == NULL || display->display == NULL || display->display->view == NULL) {
        return;
    }
    WPEView *view = display->display->view;
    guint wpe_button = artery_wpe_map_button(button);
    WPEEvent *event = wpe_event_pointer_button_new(
        pressed ? WPE_EVENT_POINTER_DOWN : WPE_EVENT_POINTER_UP,
        view, WPE_INPUT_SOURCE_MOUSE, time_msec, modifiers, wpe_button,
        x, y, pressed ? 1 : 0);
    wpe_view_event(view, event);
    wpe_event_unref(event);
}

void artery_shim_pointer_axis(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, double dx, double dy,
    bool precise, uint32_t modifiers)
{
    if (display == NULL || display->display == NULL || display->display->view == NULL) {
        return;
    }
    WPEView *view = display->display->view;
    WPEEvent *event = wpe_event_scroll_new(view, WPE_INPUT_SOURCE_MOUSE,
        time_msec, modifiers, -dx, -dy, precise, FALSE, x, y);
    wpe_view_event(view, event);
    wpe_event_unref(event);
}

void artery_shim_keyboard_key(ArteryShimDisplay *display,
    uint32_t time_msec, uint32_t keycode, uint32_t keysym, bool pressed,
    uint32_t modifiers)
{
    if (display == NULL || display->display == NULL || display->display->view == NULL) {
        return;
    }
    WPEView *view = display->display->view;
    WPEEvent *event = wpe_event_keyboard_new(
        pressed ? WPE_EVENT_KEYBOARD_KEY_DOWN : WPE_EVENT_KEYBOARD_KEY_UP,
        view, WPE_INPUT_SOURCE_KEYBOARD, time_msec, modifiers, keycode, keysym);
    wpe_view_event(view, event);
    wpe_event_unref(event);
}

#else /* !ARTERY_HAS_WPE: dlopen runtime loader */

/* -------------------------------------------------------------------------
 * Dynamic dlopen mode for fast builds without wpewebkit installed.
 * Loads libWPEPlatform-2.0.so.1 / libWPEWebKit-2.0.so.1 on demand and
 * resolves WPE entry points; when absent, returns clear errors cleanly.
 * ---------------------------------------------------------------------- */

typedef void *(*fn_wpe_drm_device_new)(const char *primary, const char *render);
typedef void (*fn_wpe_drm_device_unref)(void *device);
typedef void (*fn_wpe_view_buffer_rendered)(void *view, void *buffer);
typedef void (*fn_wpe_view_resized)(void *view, int w, int h);
typedef void (*fn_wpe_view_map)(void *view);
typedef void (*fn_wpe_view_focus_in)(void *view);

typedef struct {
    void *platform_lib;
    void *webkit_lib;
    fn_wpe_drm_device_new drm_device_new;
    fn_wpe_drm_device_unref drm_device_unref;
    fn_wpe_view_buffer_rendered view_buffer_rendered;
    fn_wpe_view_resized view_resized;
    fn_wpe_view_map view_map;
    fn_wpe_view_focus_in view_focus_in;
} ArteryWpeDynamic;

struct _ArteryShimDisplay {
    ArteryWpeDynamic dyn;
    void *drm_device;
    void *weak_view;
    int view_alive;
    ArteryShimCallbacks callbacks;
    uint32_t width;
    uint32_t height;
    int mapped;
};

static uint32_t wpe_dlopen_load(ArteryWpeDynamic *dyn)
{
    uint32_t bits = 0;
    if (dyn->platform_lib == NULL) {
        dyn->platform_lib = dlopen("libWPEPlatform-2.0.so.1", RTLD_LAZY | RTLD_LOCAL);
    }
    if (dyn->webkit_lib == NULL) {
        dyn->webkit_lib = dlopen("libWPEWebKit-2.0.so.1", RTLD_LAZY | RTLD_LOCAL);
    }
    if (dyn->platform_lib != NULL) {
        bits |= ARTERY_WPE_PROBE_PLATFORM;
        *(void **)&dyn->drm_device_new = dlsym(dyn->platform_lib, "wpe_drm_device_new");
        *(void **)&dyn->drm_device_unref = dlsym(dyn->platform_lib, "wpe_drm_device_unref");
        *(void **)&dyn->view_buffer_rendered = dlsym(dyn->platform_lib, "wpe_view_buffer_rendered");
        *(void **)&dyn->view_resized = dlsym(dyn->platform_lib, "wpe_view_resized");
        *(void **)&dyn->view_map = dlsym(dyn->platform_lib, "wpe_view_map");
        *(void **)&dyn->view_focus_in = dlsym(dyn->platform_lib, "wpe_view_focus_in");
    }
    if (dyn->webkit_lib != NULL) {
        bits |= ARTERY_WPE_PROBE_WEBKIT;
    }
    return bits;
}

static void wpe_dlopen_close(ArteryWpeDynamic *dyn)
{
    if (dyn->webkit_lib != NULL) {
        dlclose(dyn->webkit_lib);
        dyn->webkit_lib = NULL;
    }
    if (dyn->platform_lib != NULL) {
        dlclose(dyn->platform_lib);
        dyn->platform_lib = NULL;
    }
}

uint32_t artery_wpe_probe(void)
{
    ArteryWpeDynamic dyn;
    memset(&dyn, 0, sizeof(dyn));
    uint32_t bits = wpe_dlopen_load(&dyn);
    wpe_dlopen_close(&dyn);
    return bits;
}

ArteryShimDisplay *artery_shim_display_new(
    const ArteryShimDisplayConfig *config,
    const ArteryShimCallbacks *callbacks,
    char **error_out)
{
    if (config == NULL || config->render_node == NULL || config->primary_node == NULL) {
        if (error_out != NULL) {
            *error_out = dup_cstring("both a primary and a render node are required");
        }
        return NULL;
    }

    ArteryWpeDynamic dyn;
    memset(&dyn, 0, sizeof(dyn));
    uint32_t bits = wpe_dlopen_load(&dyn);
    if ((bits & ARTERY_WPE_PROBE_PLATFORM) == 0 || (bits & ARTERY_WPE_PROBE_WEBKIT) == 0) {
        wpe_dlopen_close(&dyn);
        if (error_out != NULL) {
            *error_out = dup_cstring(
                "libWPEPlatform-2.0.so.1 / libWPEWebKit-2.0.so.1 not available");
        }
        return NULL;
    }

    void *drm = NULL;
    if (dyn.drm_device_new != NULL) {
        drm = dyn.drm_device_new(config->primary_node, config->render_node);
        if (drm == NULL) {
            wpe_dlopen_close(&dyn);
            if (error_out != NULL) {
                *error_out = dup_cstring("could not open the DRM device for the display");
            }
            return NULL;
        }
    }

    ArteryShimDisplay *handle = (ArteryShimDisplay *)calloc(1, sizeof(*handle));
    if (handle == NULL) {
        if (drm != NULL && dyn.drm_device_unref != NULL) {
            dyn.drm_device_unref(drm);
        }
        wpe_dlopen_close(&dyn);
        if (error_out != NULL) {
            *error_out = dup_cstring("out of memory allocating display handle");
        }
        return NULL;
    }
    handle->dyn = dyn;
    handle->drm_device = drm;
    if (callbacks != NULL) {
        handle->callbacks = *callbacks;
    }
    return handle;
}

void artery_shim_display_free(ArteryShimDisplay *display)
{
    if (display == NULL) {
        return;
    }
    display->weak_view = NULL;
    display->view_alive = 0;
    if (display->drm_device != NULL && display->dyn.drm_device_unref != NULL) {
        display->dyn.drm_device_unref(display->drm_device);
        display->drm_device = NULL;
    }
    wpe_dlopen_close(&display->dyn);
    free(display);
}

void *artery_shim_display_handle(ArteryShimDisplay *display)
{
    return display != NULL ? display->drm_device : NULL;
}

int artery_shim_display_has_wpe(const ArteryShimDisplay *display)
{
    return (display != NULL && display->dyn.platform_lib != NULL &&
            display->dyn.webkit_lib != NULL) ? 1 : 0;
}

int artery_shim_view_alive(const ArteryShimDisplay *display)
{
    return (display != NULL && display->view_alive && display->weak_view != NULL) ? 1 : 0;
}

void artery_shim_view_released_notify(ArteryShimDisplay *display)
{
    if (display == NULL) {
        return;
    }
    display->weak_view = NULL;
    display->view_alive = 0;
}

void artery_shim_frame_done(ArteryShimDisplay *display, void *token)
{
    if (display == NULL || token == NULL || !display->view_alive || display->weak_view == NULL) {
        return;
    }
    if (display->dyn.view_buffer_rendered != NULL) {
        display->dyn.view_buffer_rendered(display->weak_view, token);
    }
}

void artery_shim_display_resize(ArteryShimDisplay *display, uint32_t width, uint32_t height)
{
    if (display == NULL) {
        return;
    }
    display->width = width;
    display->height = height;
    if (display->view_alive && display->weak_view != NULL && display->dyn.view_resized != NULL) {
        display->dyn.view_resized(display->weak_view, (int)width, (int)height);
    }
}

void artery_shim_display_show(ArteryShimDisplay *display)
{
    if (display == NULL) {
        return;
    }
    display->mapped = 1;
    if (display->view_alive && display->weak_view != NULL) {
        if (display->dyn.view_map != NULL) {
            display->dyn.view_map(display->weak_view);
        }
        if (display->dyn.view_focus_in != NULL) {
            display->dyn.view_focus_in(display->weak_view);
        }
    }
}

void artery_shim_pointer_motion(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, uint32_t modifiers)
{
    (void)display; (void)time_msec; (void)x; (void)y; (void)modifiers;
}

void artery_shim_pointer_button(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, uint32_t button, bool pressed,
    uint32_t modifiers)
{
    (void)display; (void)time_msec; (void)x; (void)y; (void)button; (void)pressed; (void)modifiers;
}

void artery_shim_pointer_axis(ArteryShimDisplay *display,
    uint32_t time_msec, double x, double y, double dx, double dy,
    bool precise, uint32_t modifiers)
{
    (void)display; (void)time_msec; (void)x; (void)y; (void)dx; (void)dy; (void)precise; (void)modifiers;
}

void artery_shim_keyboard_key(ArteryShimDisplay *display,
    uint32_t time_msec, uint32_t keycode, uint32_t keysym, bool pressed,
    uint32_t modifiers)
{
    (void)display; (void)time_msec; (void)keycode; (void)keysym; (void)pressed; (void)modifiers;
}

#endif /* ARTERY_HAS_WPE */

void artery_shim_string_free(char *string)
{
    free(string);
}
