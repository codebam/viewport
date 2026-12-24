#include "vein_abi.h"
#include "vein_wl_protocols.gen.h"
#include <sys/socket.h>
#include <unistd.h>
#include <string.h>
#include <stdint.h>

// Minimal Wayland wire client helpers used only in vein unit tests to test
// real socket roundtrips (bind, create_surface, get_xdg_surface, get_toplevel,
// commit, destroy, and global filtering) over socketpair without needing libwayland-client.
static int send_msg(int fd, uint32_t obj, uint16_t opcode, const uint32_t *words, uint16_t word_count) {
    uint16_t size = (uint16_t)(8u + word_count * 4u);
    uint32_t buf[64];
    buf[0] = obj;
    buf[1] = ((uint32_t)size << 16) | (uint32_t)opcode;
    for (uint16_t i = 0; i < word_count; i++) buf[2 + i] = words[i];
    ssize_t w = send(fd, buf, size, 0);
    return w == (ssize_t)size ? 0 : -1;
}

static uint32_t pack_str(uint32_t *dst, const char *s) {
    uint32_t len = (uint32_t)strlen(s) + 1u;
    uint32_t words = (len + 3u) / 4u;
    dst[0] = len;
    memset(dst + 1, 0, words * 4u);
    memcpy(dst + 1, s, len);
    return 1u + words;
}

int32_t vein_test_socketpair_client_run(uint64_t disp_id, uint32_t cap_mask) {
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) != 0) return -1;
    uint64_t cid = vein_wl_client_create_fd(disp_id, sv[0], cap_mask);
    if (cid == 0) { close(sv[0]); close(sv[1]); return -2; }

    int cfd = sv[1];
    // 1. wl_display@1.get_registry(new_id=2)
    uint32_t w1[1] = { 2u };
    if (send_msg(cfd, 1u, 1u, w1, 1u) != 0) { close(cfd); return -3; }
    // 2. wl_display@1.sync(new_id=3)
    uint32_t w2[1] = { 3u };
    if (send_msg(cfd, 1u, 0u, w2, 1u) != 0) { close(cfd); return -4; }

    vein_wl_dispatch_once(disp_id, 50);

    // Read registry globals + sync done from cfd
    uint8_t rbuf[4096];
    ssize_t rn = recv(cfd, rbuf, sizeof(rbuf), MSG_DONTWAIT);
    if (rn <= 0) { close(cfd); return -5; }

    // Walk incoming wl_registry.global events (obj=2, opcode=0) and record wl_compositor & xdg_wm_base names
    uint32_t comp_name = 0, wm_name = 0, xw_name = 0;
    size_t pos = 0;
    while (pos + 8 <= (size_t)rn) {
        uint32_t obj = 0, hdr = 0;
        memcpy(&obj, rbuf + pos, 4);
        memcpy(&hdr, rbuf + pos + 4, 4);
        uint16_t op = (uint16_t)(hdr & 0xFFFFu);
        uint16_t sz = (uint16_t)(hdr >> 16);
        if (sz < 8 || pos + sz > (size_t)rn) break;
        if (obj == 2u && op == 0u && sz >= 20u) {
            uint32_t gname = 0, slen = 0;
            memcpy(&gname, rbuf + pos + 8, 4);
            memcpy(&slen, rbuf + pos + 12, 4);
            const char *iface = (const char *)(rbuf + pos + 16);
            if (slen > 0 && pos + 16 + slen <= pos + sz) {
                if (strcmp(iface, "wl_compositor") == 0) comp_name = gname;
                if (strcmp(iface, "xdg_wm_base") == 0) wm_name = gname;
                if (strcmp(iface, "xwayland_shell_v1") == 0) xw_name = gname;
            }
        }
        pos += sz;
    }

    if (comp_name == 0 || wm_name == 0) { close(cfd); return -6; }
    // Default client must NOT see XWayland-only global!
    if ((cap_mask & VEIN_CLIENT_CAP_XWAYLAND) == 0 && xw_name != 0) { close(cfd); return -7; }

    // 3. wl_registry@2.bind(comp_name, "wl_compositor", ver=4, new_id=4)
    uint32_t bbuf[32];
    uint32_t idx = 0;
    bbuf[idx++] = comp_name;
    idx += pack_str(bbuf + idx, "wl_compositor");
    bbuf[idx++] = 4u;
    bbuf[idx++] = 4u;
    if (send_msg(cfd, 2u, 0u, bbuf, (uint16_t)idx) != 0) { close(cfd); return -8; }

    // 4. wl_registry@2.bind(wm_name, "xdg_wm_base", ver=3, new_id=5)
    idx = 0;
    bbuf[idx++] = wm_name;
    idx += pack_str(bbuf + idx, "xdg_wm_base");
    bbuf[idx++] = 3u;
    bbuf[idx++] = 5u;
    if (send_msg(cfd, 2u, 0u, bbuf, (uint16_t)idx) != 0) { close(cfd); return -9; }

    // 5. Batched in one buffer: create_surface(6) -> get_xdg_surface(7, 6) -> get_toplevel(8) -> set_title("hi") -> commit(6) -> destroy_toplevel(8)
    uint32_t cs[1] = { 6u };
    send_msg(cfd, 4u, 0u, cs, 1u);
    uint32_t xs[2] = { 7u, 6u };
    send_msg(cfd, 5u, 2u, xs, 2u);
    uint32_t xt[1] = { 8u };
    send_msg(cfd, 7u, 1u, xt, 1u); // xdg_surface.get_toplevel is opcode 1!
    uint32_t st[8];
    uint32_t st_len = pack_str(st, "hello vein");
    send_msg(cfd, 8u, 2u, st, (uint16_t)st_len);
    send_msg(cfd, 6u, 6u, NULL, 0u); // wl_surface.commit
    send_msg(cfd, 8u, 0u, NULL, 0u); // xdg_toplevel.destroy (destructor!)

    vein_wl_dispatch_once(disp_id, 50);
    // Drain any wl_display.delete_id / error events
    recv(cfd, rbuf, sizeof(rbuf), MSG_DONTWAIT);
    close(cfd);
    vein_wl_dispatch_once(disp_id, 50);
    return 0;
}
