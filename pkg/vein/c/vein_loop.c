#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "vein_loop.h"

#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <time.h>
#include <unistd.h>

#define MAX_POLL_BATCH  64
#define MAX_TRACKED_FDS 1024

typedef struct {
    int32_t  epfd;
    int32_t  fd;
    uint64_t token;
    uint8_t  in_use;
} TrackedFd;

static TrackedFd g_tracked[MAX_TRACKED_FDS];

static void track_fd(int32_t epfd, int32_t fd, uint64_t token) {
    for (int i = 0; i < MAX_TRACKED_FDS; i++) {
        if (g_tracked[i].in_use && g_tracked[i].epfd == epfd && g_tracked[i].fd == fd) {
            g_tracked[i].token = token;
            return;
        }
    }
    for (int i = 0; i < MAX_TRACKED_FDS; i++) {
        if (!g_tracked[i].in_use) {
            g_tracked[i].in_use = 1;
            g_tracked[i].epfd = epfd;
            g_tracked[i].fd = fd;
            g_tracked[i].token = token;
            return;
        }
    }
}

static void untrack_fd(int32_t epfd, int32_t fd) {
    for (int i = 0; i < MAX_TRACKED_FDS; i++) {
        if (g_tracked[i].in_use && g_tracked[i].epfd == epfd && g_tracked[i].fd == fd) {
            g_tracked[i].in_use = 0;
            return;
        }
    }
}

static int32_t lookup_fd(int32_t epfd, uint64_t token) {
    for (int i = 0; i < MAX_TRACKED_FDS; i++) {
        if (g_tracked[i].in_use && g_tracked[i].epfd == epfd && g_tracked[i].token == token) {
            return g_tracked[i].fd;
        }
    }
    return -1;
}

static void untrack_epfd(int32_t epfd) {
    for (int i = 0; i < MAX_TRACKED_FDS; i++) {
        if (g_tracked[i].in_use && g_tracked[i].epfd == epfd) {
            g_tracked[i].in_use = 0;
        }
    }
}

static uint32_t mask_to_epoll(uint32_t mask) {
    uint32_t ev = 0u;
    if (mask & VEIN_LOOP_IN)  ev |= EPOLLIN;
    if (mask & VEIN_LOOP_OUT) ev |= EPOLLOUT;
    if (mask & VEIN_LOOP_ERR) ev |= EPOLLERR;
    if (mask & VEIN_LOOP_HUP) ev |= EPOLLHUP;
    return ev;
}

static uint32_t epoll_to_mask(uint32_t ev) {
    uint32_t mask = 0u;
    if (ev & EPOLLIN)  mask |= VEIN_LOOP_IN;
    if (ev & EPOLLOUT) mask |= VEIN_LOOP_OUT;
    if (ev & EPOLLERR) mask |= VEIN_LOOP_ERR;
    if (ev & EPOLLHUP) mask |= VEIN_LOOP_HUP;
    return mask;
}

uint64_t vein_loop_clock_monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0u;
    }
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

int32_t vein_loop_epoll_create(void) {
    int fd = epoll_create1(EPOLL_CLOEXEC);
    return (fd >= 0) ? (int32_t)fd : -errno;
}

int32_t vein_loop_epoll_add(int32_t epfd, int32_t fd, uint32_t mask, uint64_t token) {
    if (epfd < 0 || fd < 0) return -EINVAL;
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = mask_to_epoll(mask);
    ev.data.u64 = token;
    if (epoll_ctl(epfd, EPOLL_CTL_ADD, fd, &ev) != 0) {
        return -errno;
    }
    track_fd(epfd, fd, token);
    return 0;
}

int32_t vein_loop_epoll_mod(int32_t epfd, int32_t fd, uint32_t mask, uint64_t token) {
    if (epfd < 0 || fd < 0) return -EINVAL;
    struct epoll_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.events = mask_to_epoll(mask);
    ev.data.u64 = token;
    if (epoll_ctl(epfd, EPOLL_CTL_MOD, fd, &ev) != 0) {
        return -errno;
    }
    track_fd(epfd, fd, token);
    return 0;
}

int32_t vein_loop_epoll_del(int32_t epfd, int32_t fd) {
    if (epfd < 0 || fd < 0) return -EINVAL;
    untrack_fd(epfd, fd);
    if (epoll_ctl(epfd, EPOLL_CTL_DEL, fd, NULL) != 0) {
        return -errno;
    }
    return 0;
}

void vein_loop_epoll_close(int32_t epfd) {
    if (epfd >= 0) {
        untrack_epfd(epfd);
        close(epfd);
    }
}

void vein_loop_close_fd(int32_t fd) {
    if (fd >= 0) close(fd);
}

int32_t vein_loop_timer_create(void) {
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    return (fd >= 0) ? (int32_t)fd : -errno;
}

int32_t vein_loop_timer_set(int32_t tfd, uint64_t initial_ns, uint64_t interval_ns) {
    if (tfd < 0) return -EINVAL;
    struct itimerspec its;
    memset(&its, 0, sizeof(its));
    its.it_value.tv_sec = (time_t)(initial_ns / 1000000000ULL);
    its.it_value.tv_nsec = (long)(initial_ns % 1000000000ULL);
    its.it_interval.tv_sec = (time_t)(interval_ns / 1000000000ULL);
    its.it_interval.tv_nsec = (long)(interval_ns % 1000000000ULL);
    if (timerfd_settime(tfd, 0, &its, NULL) != 0) {
        return -errno;
    }
    return 0;
}

int32_t vein_loop_timer_disarm(int32_t tfd) {
    return vein_loop_timer_set(tfd, 0u, 0u);
}

uint64_t vein_loop_timer_read(int32_t tfd) {
    if (tfd < 0) return 0u;
    uint64_t exp = 0u;
    ssize_t n = read(tfd, &exp, sizeof(exp));
    if (n != (ssize_t)sizeof(exp)) {
        return 0u;
    }
    return exp;
}

static void fill_sigset(sigset_t *set, uint32_t sig_mask) {
    sigemptyset(set);
    if (sig_mask & VEIN_LOOP_SIG_TERM) sigaddset(set, SIGTERM);
    if (sig_mask & VEIN_LOOP_SIG_INT)  sigaddset(set, SIGINT);
    if (sig_mask & VEIN_LOOP_SIG_CHLD) sigaddset(set, SIGCHLD);
    if (sig_mask & VEIN_LOOP_SIG_USR1) sigaddset(set, SIGUSR1);
}

int32_t vein_loop_signal_create(uint32_t sig_mask) {
    sigset_t set;
    fill_sigset(&set, sig_mask);
    if (sigprocmask(SIG_BLOCK, &set, NULL) != 0) {
        return -errno;
    }
    int fd = signalfd(-1, &set, SFD_NONBLOCK | SFD_CLOEXEC);
    return (fd >= 0) ? (int32_t)fd : -errno;
}

int32_t vein_loop_signal_read(int32_t sfd) {
    if (sfd < 0) return -EINVAL;
    struct signalfd_siginfo info;
    ssize_t n = read(sfd, &info, sizeof(info));
    if (n != (ssize_t)sizeof(info)) {
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) return 0;
        return (n < 0) ? -errno : 0;
    }
    return (int32_t)info.ssi_signo;
}

int32_t vein_loop_waker_create(void) {
    int fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    return (fd >= 0) ? (int32_t)fd : -errno;
}

int32_t vein_loop_waker_wake(int32_t efd) {
    if (efd < 0) return -EINVAL;
    uint64_t val = 1u;
    ssize_t n = write(efd, &val, sizeof(val));
    if (n != (ssize_t)sizeof(val)) {
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) return 0;
        return (n < 0) ? -errno : -EIO;
    }
    return 0;
}

uint64_t vein_loop_waker_drain(int32_t efd) {
    if (efd < 0) return 0u;
    uint64_t val = 0u;
    ssize_t n = read(efd, &val, sizeof(val));
    if (n != (ssize_t)sizeof(val)) {
        return 0u;
    }
    return val;
}

int32_t vein_loop_poll(
    int32_t epfd,
    int32_t timeout_ms,
    VeinRawLoopEvent *out_events,
    uint32_t max_events,
    int32_t timer_fd,
    int32_t signal_fd,
    int32_t wake_fd
) {
    if (epfd < 0 || !out_events || max_events == 0) return -EINVAL;
    uint32_t cap = max_events > MAX_POLL_BATCH ? MAX_POLL_BATCH : max_events;
    struct epoll_event evs[MAX_POLL_BATCH];
    int n = epoll_wait(epfd, evs, (int)cap, timeout_ms);
    if (n < 0) {
        if (errno == EINTR) return 0;
        return -errno;
    }

    uint32_t written = 0;
    for (int i = 0; i < n && written < cap; i++) {
        uint64_t token = evs[i].data.u64;
        int32_t fd = lookup_fd(epfd, token);
        uint32_t mask = epoll_to_mask(evs[i].events);
        VeinRawLoopEvent rec;
        memset(&rec, 0, sizeof(rec));
        rec.token = token;
        rec.fd = fd;
        rec.events_mask = mask;

        if (timer_fd >= 0 && fd == timer_fd) {
            rec.kind = VEIN_LOOP_EV_TIMER;
            rec.timer_expirations = vein_loop_timer_read(timer_fd);
            out_events[written++] = rec;
        } else if (signal_fd >= 0 && fd == signal_fd) {
            int32_t signo = vein_loop_signal_read(signal_fd);
            while (signo > 0 && written < cap) {
                rec.kind = VEIN_LOOP_EV_SIGNAL;
                rec.signal_no = signo;
                out_events[written++] = rec;
                signo = vein_loop_signal_read(signal_fd);
            }
        } else if (wake_fd >= 0 && fd == wake_fd) {
            rec.kind = VEIN_LOOP_EV_WAKE;
            rec.timer_expirations = vein_loop_waker_drain(wake_fd);
            out_events[written++] = rec;
        } else {
            rec.kind = VEIN_LOOP_EV_FD;
            out_events[written++] = rec;
        }
    }
    return (int32_t)written;
}

static int create_memfd_internal(const char *name) {
#ifdef MFD_CLOEXEC
    return (int)syscall(SYS_memfd_create, name ? name : "vein-test", (unsigned int)MFD_CLOEXEC);
#else
    return (int)syscall(SYS_memfd_create, name ? name : "vein-test", 1u);
#endif
}

int32_t vein_loop_test_memfd_create(const char *name, uint64_t size_bytes) {
    int fd = create_memfd_internal(name);
    if (fd < 0) return -errno;
    if (size_bytes > 0) {
        if (ftruncate(fd, (off_t)size_bytes) != 0) {
            int err = errno;
            close(fd);
            return -err;
        }
    }
    return (int32_t)fd;
}

int32_t vein_loop_test_memfd_truncate(int32_t fd, uint64_t new_size_bytes) {
    if (fd < 0) return -EINVAL;
    if (ftruncate(fd, (off_t)new_size_bytes) != 0) {
        return -errno;
    }
    return 0;
}

int32_t vein_loop_test_memfd_write(int32_t fd, uint64_t offset, const uint8_t *data, size_t len) {
    if (fd < 0 || (!data && len > 0)) return -EINVAL;
    ssize_t n = pwrite(fd, data, len, (off_t)offset);
    if (n < 0) return -errno;
    return (int32_t)n;
}

void vein_loop_test_memfd_close(int32_t fd) {
    if (fd >= 0) close(fd);
}

int32_t vein_loop_test_socketpair(int32_t *out_server_fd, int32_t *out_client_fd) {
    if (!out_server_fd || !out_client_fd) return -EINVAL;
    int fds[2] = {-1, -1};
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, fds) != 0) {
        return -errno;
    }
    *out_server_fd = fds[0];
    *out_client_fd = fds[1];
    return 0;
}

static int wl_send_all(int fd, const void *buf, size_t len, int attach_fd) {
    struct iovec iov;
    iov.iov_base = (void *)buf;
    iov.iov_len = len;
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    char cmsg_buf[CMSG_SPACE(sizeof(int))];
    memset(cmsg_buf, 0, sizeof(cmsg_buf));
    if (attach_fd >= 0) {
        msg.msg_control = cmsg_buf;
        msg.msg_controllen = sizeof(cmsg_buf);
        struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
        cmsg->cmsg_level = SOL_SOCKET;
        cmsg->cmsg_type = SCM_RIGHTS;
        cmsg->cmsg_len = CMSG_LEN(sizeof(int));
        memcpy(CMSG_DATA(cmsg), &attach_fd, sizeof(int));
    }
    ssize_t n = sendmsg(fd, &msg, MSG_NOSIGNAL);
    return (n == (ssize_t)len) ? 0 : -1;
}

static size_t put_u32(uint8_t *dst, size_t off, uint32_t v) {
    memcpy(dst + off, &v, 4);
    return off + 4;
}

static size_t put_str(uint8_t *dst, size_t off, const char *s) {
    uint32_t slen = (uint32_t)strlen(s) + 1u;
    off = put_u32(dst, off, slen);
    memcpy(dst + off, s, slen);
    off += slen;
    while (off % 4 != 0) dst[off++] = 0;
    return off;
}

static uint32_t read_u32(const uint8_t *src) {
    uint32_t v = 0;
    memcpy(&v, src, 4);
    return v;
}

int32_t vein_loop_test_shm_client_hello(int32_t client_fd) {
    if (client_fd < 0) return -EINVAL;
    uint8_t msg[64];
    size_t off = 0;
    off = put_u32(msg, off, 1u);
    off = put_u32(msg, off, (12u << 16) | 1u); // wl_display.get_registry
    off = put_u32(msg, off, 2u);
    off = put_u32(msg, off, 1u);
    off = put_u32(msg, off, (12u << 16) | 0u); // wl_display.sync
    off = put_u32(msg, off, 3u);
    return wl_send_all(client_fd, msg, off, -1) == 0 ? 0 : -1;
}

int32_t vein_loop_test_shm_client_attach(
    int32_t client_fd,
    int32_t memfd,
    uint32_t pool_size,
    uint32_t width,
    uint32_t height,
    uint32_t stride
) {
    if (client_fd < 0 || memfd < 0) return -EINVAL;

    uint8_t rbuf[4096];
    ssize_t rn = recv(client_fd, rbuf, sizeof(rbuf), MSG_DONTWAIT);
    if (rn <= 0) return -2;

    uint32_t shm_name = 0;
    uint32_t comp_name = 0;
    size_t pos = 0;
    while (pos + 8 <= (size_t)rn) {
        uint32_t sender = read_u32(rbuf + pos);
        uint32_t word = read_u32(rbuf + pos + 4);
        uint32_t sz = word >> 16;
        uint32_t op = word & 0xFFFFu;
        if (sz < 8 || pos + sz > (size_t)rn) break;
        if (sender == 2u && op == 0u && sz >= 20u) {
            uint32_t name = read_u32(rbuf + pos + 8);
            uint32_t slen = read_u32(rbuf + pos + 12);
            if (slen > 0 && pos + 16 + slen <= pos + sz) {
                const char *iface = (const char *)(rbuf + pos + 16);
                if (iface[slen - 1u] == '\0') {
                    if (strcmp(iface, "wl_shm") == 0) shm_name = name;
                    if (strcmp(iface, "wl_compositor") == 0) comp_name = name;
                }
            }
        }
        pos += sz;
    }
    if (shm_name == 0 || comp_name == 0) return -4;

    uint8_t msg[512];
    size_t off = 0;
    size_t start1 = off;
    off = put_u32(msg, off, 2u);
    size_t sz1 = off;
    off += 4;
    off = put_u32(msg, off, comp_name);
    off = put_str(msg, off, "wl_compositor");
    off = put_u32(msg, off, 4u);
    off = put_u32(msg, off, 4u);
    put_u32(msg, sz1, ((uint32_t)(off - start1) << 16) | 0u);

    size_t start2 = off;
    off = put_u32(msg, off, 2u);
    size_t sz2 = off;
    off += 4;
    off = put_u32(msg, off, shm_name);
    off = put_str(msg, off, "wl_shm");
    off = put_u32(msg, off, 1u);
    off = put_u32(msg, off, 5u);
    put_u32(msg, sz2, ((uint32_t)(off - start2) << 16) | 0u);
    if (wl_send_all(client_fd, msg, off, -1) != 0) return -5;

    // wl_shm(5).create_pool(new_id=6, fd=memfd, size=pool_size)
    off = 0;
    off = put_u32(msg, off, 5u);
    off = put_u32(msg, off, (16u << 16) | 0u);
    off = put_u32(msg, off, 6u);
    off = put_u32(msg, off, pool_size);
    if (wl_send_all(client_fd, msg, off, memfd) != 0) return -6;

    // wl_shm_pool(6).create_buffer(7, 0, w, h, stride, ARGB8888=0)
    // wl_compositor(4).create_surface(8)
    // wl_surface(8).attach(7, 0, 0)
    // wl_surface(8).commit()
    off = 0;
    off = put_u32(msg, off, 6u);
    off = put_u32(msg, off, (32u << 16) | 0u);
    off = put_u32(msg, off, 7u);
    off = put_u32(msg, off, 0u);
    off = put_u32(msg, off, width);
    off = put_u32(msg, off, height);
    off = put_u32(msg, off, stride);
    off = put_u32(msg, off, 0u);

    off = put_u32(msg, off, 4u);
    off = put_u32(msg, off, (12u << 16) | 0u);
    off = put_u32(msg, off, 8u);

    off = put_u32(msg, off, 8u);
    off = put_u32(msg, off, (20u << 16) | 1u);
    off = put_u32(msg, off, 7u);
    off = put_u32(msg, off, 0u);
    off = put_u32(msg, off, 0u);

    off = put_u32(msg, off, 8u);
    off = put_u32(msg, off, (8u << 16) | 6u);

    if (wl_send_all(client_fd, msg, off, -1) != 0) return -7;
    return 0;
}
