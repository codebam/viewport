#include <stdint.h>
#include <wayland-server-core.h>
#include <xf86drm.h>
#include <gbm.h>
#include <vulkan/vulkan.h>
#include <libinput.h>
#include <xkbcommon/xkbcommon.h>
#include <libseat.h>
#include <libudev.h>
#include <xcb/xcb.h>
#include <xcb/xcb_ewmh.h>
#include <xcb/xcb_icccm.h>
#include <EGL/egl.h>
#include <GLES3/gl3.h>

uint64_t vein_probe_abi(void) {
    struct wl_display *d = wl_display_create();
    if (!d) return 0;
    wl_display_destroy(d);
    return 1;
}
