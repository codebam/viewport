#pragma once
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <stdint.h>
#include <stddef.h>

// Event kinds returned by vein_loop_poll
#define VEIN_LOOP_EV_FD     1u
#define VEIN_LOOP_EV_TIMER  2u
#define VEIN_LOOP_EV_SIGNAL 3u
#define VEIN_LOOP_EV_WAKE   4u

// Interest mask bits (matches epoll flags abstracted for Blood)
#define VEIN_LOOP_IN   0x01u
#define VEIN_LOOP_OUT  0x02u
#define VEIN_LOOP_ERR  0x04u
#define VEIN_LOOP_HUP  0x08u

// Built-in default signalfd mask bits
#define VEIN_LOOP_SIG_TERM 0x01u
#define VEIN_LOOP_SIG_INT  0x02u
#define VEIN_LOOP_SIG_CHLD 0x04u
#define VEIN_LOOP_SIG_USR1 0x08u

typedef struct {
    uint64_t token;
    uint32_t kind;
    int32_t  fd;
    uint32_t events_mask;
    uint32_t _pad;
    uint64_t timer_expirations;
    int32_t  signal_no;
    int32_t  _pad2;
} VeinRawLoopEvent;

// Monotonic clock helper (CLOCK_MONOTONIC)
uint64_t vein_loop_clock_monotonic_ns(void);

// epoll lifecycle & registration
int32_t vein_loop_epoll_create(void);
int32_t vein_loop_epoll_add(int32_t epfd, int32_t fd, uint32_t mask, uint64_t token);
int32_t vein_loop_epoll_mod(int32_t epfd, int32_t fd, uint32_t mask, uint64_t token);
int32_t vein_loop_epoll_del(int32_t epfd, int32_t fd);
void    vein_loop_epoll_close(int32_t epfd);
void    vein_loop_close_fd(int32_t fd);

// timerfd (CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC)
int32_t  vein_loop_timer_create(void);
int32_t  vein_loop_timer_set(int32_t tfd, uint64_t initial_ns, uint64_t interval_ns);
int32_t  vein_loop_timer_disarm(int32_t tfd);
uint64_t vein_loop_timer_read(int32_t tfd);

// signalfd (SIGTERM, SIGINT, SIGCHLD, SIGUSR1)
int32_t vein_loop_signal_create(uint32_t sig_mask);
int32_t vein_loop_signal_read(int32_t sfd);

// eventfd cross-thread waker (EFD_NONBLOCK | EFD_CLOEXEC)
int32_t  vein_loop_waker_create(void);
int32_t  vein_loop_waker_wake(int32_t efd);
uint64_t vein_loop_waker_drain(int32_t efd);

// Poll epoll and decode raw loop events.
// Returns number of events written (>= 0), or -errno on fatal error.
// timer_fd / signal_fd / wake_fd may be -1 to disable automatic decoding.
int32_t vein_loop_poll(
    int32_t epfd,
    int32_t timeout_ms,
    VeinRawLoopEvent *out_events,
    uint32_t max_events,
    int32_t timer_fd,
    int32_t signal_fd,
    int32_t wake_fd
);

// Test helpers: memfd creation/truncation/close and socketpair for SHM SIGBUS tests
int32_t vein_loop_test_memfd_create(const char *name, uint64_t size_bytes);
int32_t vein_loop_test_memfd_truncate(int32_t fd, uint64_t new_size_bytes);
int32_t vein_loop_test_memfd_write(int32_t fd, uint64_t offset, const uint8_t *data, size_t len);
void    vein_loop_test_memfd_close(int32_t fd);
int32_t vein_loop_test_socketpair(int32_t *out_server_fd, int32_t *out_client_fd);
// Phase 1: sends wl_display.get_registry(2) and wl_display.sync(3).
int32_t vein_loop_test_shm_client_hello(int32_t client_fd);
// Phase 2 (after server dispatches phase 1): reads registry events, binds wl_compositor & wl_shm,
// sends wl_shm.create_pool(memfd, pool_size), create_buffer(w,h,stride,ARGB8888),
// create_surface, attach, commit. Returns 0 on success, < 0 on error.
int32_t vein_loop_test_shm_client_attach(
    int32_t client_fd,
    int32_t memfd,
    uint32_t pool_size,
    uint32_t width,
    uint32_t height,
    uint32_t stride
);
