/* SPDX-License-Identifier: MIT
 *
 * Non-blocking UNIX domain socket helpers, /dev/urandom hex generator,
 * and exclusive 0700 private directory creation for artery_shell_bridge.
 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#define ARTERY_BRIDGE_MAX_BATCH (64u * 1024u)
#define ARTERY_BRIDGE_MAX_LINE (64u * 1024u * 1024u)

/* Line reader return codes. */
#define ARTERY_LINE_EOF 0
#define ARTERY_LINE_OK 1
#define ARTERY_LINE_AGAIN 2
#define ARTERY_LINE_ERR (-1)
#define ARTERY_LINE_OVERRUN (-2)

#if !defined(SOCK_NONBLOCK) || !defined(SOCK_CLOEXEC)
static int set_nonblock_cloexec(int fd)
{
    int fl = fcntl(fd, F_GETFL, 0);
    if (fl < 0) {
        return -1;
    }
    if (fcntl(fd, F_SETFL, fl | O_NONBLOCK) < 0) {
        return -1;
    }
    int fd_fl = fcntl(fd, F_GETFD, 0);
    if (fd_fl < 0) {
        return -1;
    }
    if (fcntl(fd, F_SETFD, fd_fl | FD_CLOEXEC) < 0) {
        return -1;
    }
    return 0;
}
#endif

/* Create a non-blocking, close-on-exec AF_UNIX SOCK_STREAM socketpair.
 * Returns 0 on success, -errno on failure. */
int artery_bridge_socketpair(int *out_a, int *out_b)
{
    if (out_a == NULL || out_b == NULL) {
        return -EINVAL;
    }
    int fds[2] = {-1, -1};
#if defined(SOCK_NONBLOCK) && defined(SOCK_CLOEXEC)
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, fds) != 0) {
        return -errno;
    }
#else
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, fds) != 0) {
        return -errno;
    }
    if (set_nonblock_cloexec(fds[0]) != 0 || set_nonblock_cloexec(fds[1]) != 0) {
        int saved = errno;
        close(fds[0]);
        close(fds[1]);
        return -saved;
    }
#endif
    *out_a = fds[0];
    *out_b = fds[1];
    return 0;
}

/* Connect a non-blocking, close-on-exec AF_UNIX SOCK_STREAM socket to path.
 * Returns fd >= 0 on success, -errno on failure. */
int artery_bridge_connect(const char *path)
{
    if (path == NULL || path[0] == '\0') {
        return -EINVAL;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    size_t len = strlen(path);
    if (len >= sizeof(addr.sun_path)) {
        return -ENAMETOOLONG;
    }
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, path, len + 1);

#if defined(SOCK_NONBLOCK) && defined(SOCK_CLOEXEC)
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0) {
        return -errno;
    }
#else
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        return -errno;
    }
    if (set_nonblock_cloexec(fd) != 0) {
        int saved = errno;
        close(fd);
        return -saved;
    }
#endif
    if (connect(fd, (const struct sockaddr *)&addr, sizeof(addr)) != 0) {
        if (errno != EINPROGRESS && errno != EAGAIN) {
            int saved = errno;
            close(fd);
            return -saved;
        }
    }
    return fd;
}

/* Write up to ARTERY_BRIDGE_MAX_BATCH bytes without blocking.
 * Returns bytes written >= 0 (0 on EAGAIN/EWOULDBLOCK), or -errno on error. */
int64_t artery_bridge_write_batch(int fd, const uint8_t *buf, size_t len)
{
    if (fd < 0 || (buf == NULL && len > 0)) {
        return -EINVAL;
    }
    if (len == 0) {
        return 0;
    }
    size_t chunk = len > ARTERY_BRIDGE_MAX_BATCH ? ARTERY_BRIDGE_MAX_BATCH : len;
    int flags = 0;
#ifdef MSG_NOSIGNAL
    flags |= MSG_NOSIGNAL;
#endif
    ssize_t n = send(fd, buf, chunk, flags);
    if (n < 0) {
        if (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR) {
            return 0;
        }
        return -errno;
    }
    return (int64_t)n;
}

/* Non-blocking bounded read into caller buffer.
 * Returns bytes read > 0, ARTERY_LINE_EOF (0) on peer close,
 * ARTERY_LINE_AGAIN (-11 encoded? wait: use explicit out_status). */
int artery_bridge_read_chunk(int fd, uint8_t *buf, size_t cap, size_t *out_n)
{
    if (fd < 0 || buf == NULL || out_n == NULL) {
        return ARTERY_LINE_ERR;
    }
    *out_n = 0;
    ssize_t n = recv(fd, buf, cap, 0);
    if (n > 0) {
        *out_n = (size_t)n;
        return ARTERY_LINE_OK;
    }
    if (n == 0) {
        return ARTERY_LINE_EOF;
    }
    if (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR) {
        return ARTERY_LINE_AGAIN;
    }
    return ARTERY_LINE_ERR;
}

/* Poll a single fd for readability/writability.
 * events: bit 0 = POLLIN, bit 1 = POLLOUT.
 * Returns ready bitmask (>= 0) or -errno on error. */
int artery_bridge_poll_fd(int fd, int want_events, int timeout_ms)
{
    if (fd < 0) {
        return -EINVAL;
    }
    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = 0;
    pfd.revents = 0;
    if (want_events & 1) {
        pfd.events |= POLLIN;
    }
    if (want_events & 2) {
        pfd.events |= POLLOUT;
    }
    int rc = poll(&pfd, 1, timeout_ms);
    if (rc < 0) {
        if (errno == EINTR) {
            return 0;
        }
        return -errno;
    }
    int out = 0;
    if (pfd.revents & (POLLIN | POLLHUP | POLLERR)) {
        out |= 1;
    }
    if (pfd.revents & POLLOUT) {
        out |= 2;
    }
    if (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) {
        out |= 4;
    }
    return out;
}

int artery_bridge_shutdown_write(int fd)
{
    if (fd < 0) {
        return -EINVAL;
    }
    if (shutdown(fd, SHUT_WR) != 0) {
        return -errno;
    }
    return 0;
}

int artery_bridge_close(int fd)
{
    if (fd < 0) {
        return -EINVAL;
    }
    if (close(fd) != 0) {
        return -errno;
    }
    return 0;
}

/* Read n_bytes from /dev/urandom and write 2*n_bytes lowercase hex chars into out.
 * out_cap must be >= 2 * n_bytes + 1. Returns 0 on success, -errno on failure. */
int artery_bridge_random_hex(size_t n_bytes, char *out, size_t out_cap)
{
    static const char hex[] = "0123456789abcdef";
    if (out == NULL || out_cap < n_bytes * 2 + 1) {
        return -EINVAL;
    }
    if (n_bytes == 0) {
        out[0] = '\0';
        return 0;
    }
    int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return -errno;
    }
    size_t done = 0;
    while (done < n_bytes) {
        uint8_t raw[64];
        size_t want = n_bytes - done;
        if (want > sizeof(raw)) {
            want = sizeof(raw);
        }
        ssize_t n = read(fd, raw, want);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) {
                continue;
            }
            int saved = (n < 0) ? errno : EIO;
            close(fd);
            return -saved;
        }
        for (ssize_t i = 0; i < n; i++) {
            uint8_t b = raw[i];
            out[(done + (size_t)i) * 2] = hex[(b >> 4) & 0x0f];
            out[(done + (size_t)i) * 2 + 1] = hex[b & 0x0f];
        }
        done += (size_t)n;
    }
    close(fd);
    out[n_bytes * 2] = '\0';
    return 0;
}

/* Create a fresh 0700 directory under base_dir (or /tmp if NULL/empty).
 * Fails on EEXIST and retries up to 8 times with random 8-byte hex suffixes,
 * so a pre-existing directory or symlink can never be adopted. */
int artery_bridge_private_dir(const char *base_dir, const char *prefix, char *out_path, size_t out_cap)
{
    if (prefix == NULL || out_path == NULL || out_cap == 0) {
        return -EINVAL;
    }
    const char *base = (base_dir != NULL && base_dir[0] != '\0') ? base_dir : "/tmp";
    for (int attempt = 0; attempt < 8; attempt++) {
        char suffix[17];
        int rc = artery_bridge_random_hex(8, suffix, sizeof(suffix));
        if (rc != 0) {
            return rc;
        }
        int written = snprintf(out_path, out_cap, "%s/%s-%s", base, prefix, suffix);
        if (written < 0 || (size_t)written >= out_cap) {
            return -ENAMETOOLONG;
        }
        if (mkdir(out_path, 0700) == 0) {
            return 0;
        }
        if (errno == EEXIST) {
            continue;
        }
        return -errno;
    }
    return -EEXIST;
}

/* Recursively remove a directory tree without following symlinks. */
int artery_bridge_remove_dir_all(const char *path)
{
    if (path == NULL || path[0] == '\0') {
        return -EINVAL;
    }
    struct stat st;
    if (lstat(path, &st) != 0) {
        return errno == ENOENT ? 0 : -errno;
    }
    if (!S_ISDIR(st.st_mode)) {
        return unlink(path) == 0 ? 0 : -errno;
    }
    DIR *dir = opendir(path);
    if (dir == NULL) {
        return -errno;
    }
    struct dirent *ent;
    int first_err = 0;
    while ((ent = readdir(dir)) != NULL) {
        if (strcmp(ent->d_name, ".") == 0 || strcmp(ent->d_name, "..") == 0) {
            continue;
        }
        size_t p_len = strlen(path);
        size_t n_len = strlen(ent->d_name);
        size_t child_cap = p_len + 1 + n_len + 1;
        char *child = (char *)malloc(child_cap);
        if (child == NULL) {
            first_err = -ENOMEM;
            break;
        }
        snprintf(child, child_cap, "%s/%s", path, ent->d_name);
        int rc = artery_bridge_remove_dir_all(child);
        free(child);
        if (rc != 0 && first_err == 0) {
            first_err = rc;
        }
    }
    closedir(dir);
    if (rmdir(path) != 0 && first_err == 0) {
        first_err = -errno;
    }
    return first_err;
}
