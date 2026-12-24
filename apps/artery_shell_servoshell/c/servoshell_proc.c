/* SPDX-License-Identifier: MIT
 *
 * Signal handling, child stop sequence (SIGTERM -> 1500ms -> SIGKILL),
 * 0700/0600 userscript directory management, and loopback /proc/net/tcp peer
 * UID verification for artery_shell_servoshell.
 */
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define ARTERY_SERVOSHELL_TERM_GRACE_MS 1500
#define ARTERY_SERVOSHELL_TERM_POLL_MS 20

static volatile sig_atomic_t g_stopping = 0;

static void on_stop_signal(int sig)
{
    (void)sig;
    g_stopping = 1;
}

void artery_servoshell_catch_signals(void)
{
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_stop_signal;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = 0;
    (void)sigaction(SIGTERM, &sa, NULL);
    (void)sigaction(SIGINT, &sa, NULL);
}

int artery_servoshell_is_stopping(void)
{
    return g_stopping ? 1 : 0;
}

/* Stop child process: SIGTERM first, poll every 20ms up to grace_ms (default 1500ms),
 * then SIGKILL + blocking waitpid. Returns raw wait status or -errno on error. */
int artery_servoshell_stop_child(int32_t pid, int grace_ms)
{
    if (pid <= 0) {
        return 0;
    }
    int wait_ms = grace_ms > 0 ? grace_ms : ARTERY_SERVOSHELL_TERM_GRACE_MS;
    if (kill((pid_t)pid, SIGTERM) != 0 && errno != ESRCH) {
        return -errno;
    }
    int status = 0;
    int waited = 0;
    while (waited < wait_ms) {
        pid_t r = waitpid((pid_t)pid, &status, WNOHANG);
        if (r == (pid_t)pid) {
            return status;
        }
        if (r < 0) {
            return -errno;
        }
        struct timespec ts = { .tv_sec = 0, .tv_nsec = ARTERY_SERVOSHELL_TERM_POLL_MS * 1000 * 1000 };
        nanosleep(&ts, NULL);
        waited += ARTERY_SERVOSHELL_TERM_POLL_MS;
    }
    (void)kill((pid_t)pid, SIGKILL);
    if (waitpid((pid_t)pid, &status, 0) < 0) {
        return -errno;
    }
    return status;
}

/* Write viewport-bridge.js with mode 0600 (O_CREAT | O_EXCL | O_WRONLY) inside an
 * existing 0700 directory so no symlink or pre-existing file can be adopted. */
int artery_servoshell_write_script(const char *dir_path, const uint8_t *script, size_t len)
{
    if (dir_path == NULL || (script == NULL && len > 0)) {
        return -EINVAL;
    }
    size_t d_len = strlen(dir_path);
    const char *name = "/viewport-bridge.js";
    size_t p_cap = d_len + strlen(name) + 1;
    char *full = (char *)malloc(p_cap);
    if (full == NULL) {
        return -ENOMEM;
    }
    snprintf(full, p_cap, "%s%s", dir_path, name);
    int fd = open(full, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
    free(full);
    if (fd < 0) {
        return -errno;
    }
    size_t done = 0;
    while (done < len) {
        ssize_t n = write(fd, script + done, len - done);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            int saved = errno;
            close(fd);
            return -saved;
        }
        done += (size_t)n;
    }
    if (close(fd) != 0) {
        return -errno;
    }
    return 0;
}

/* Remove the bridge script and its 0700 directory. */
int artery_servoshell_remove_script_dir(const char *dir_path)
{
    if (dir_path == NULL || dir_path[0] == '\0') {
        return -EINVAL;
    }
    size_t d_len = strlen(dir_path);
    const char *name = "/viewport-bridge.js";
    size_t p_cap = d_len + strlen(name) + 1;
    char *full = (char *)malloc(p_cap);
    if (full != NULL) {
        snprintf(full, p_cap, "%s%s", dir_path, name);
        (void)unlink(full);
        free(full);
    }
    return rmdir(dir_path) == 0 ? 0 : -errno;
}

/* Format IPv4 address:port as /proc/net/tcp little-endian hex key. */
void artery_servoshell_ipv4_proc_key(uint8_t a, uint8_t b, uint8_t c, uint8_t d,
    uint16_t port, char *out, size_t out_cap)
{
    if (out == NULL || out_cap < 14) {
        return;
    }
    snprintf(out, out_cap, "%02X%02X%02X%02X:%04X", d, c, b, a, port);
}

uint32_t artery_servoshell_geteuid(void)
{
    return (uint32_t)geteuid();
}
