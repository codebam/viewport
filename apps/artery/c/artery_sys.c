/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE

#include "artery_sys.h"

#include <dlfcn.h>
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pwd.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* ---- PAM ABI definitions (minimal, avoids build-time libpam-dev dep) ---- */

#define ARTERY_PAM_SUCCESS 0
#define ARTERY_PAM_PROMPT_ECHO_OFF 1
#define ARTERY_PAM_PROMPT_ECHO_ON 2
#define ARTERY_PAM_ERROR_MSG 3
#define ARTERY_PAM_TEXT_INFO 4
#define ARTERY_PAM_CONV_ERR 19

struct artery_pam_message {
    int msg_style;
    const char *msg;
};

struct artery_pam_response {
    char *resp;
    int resp_retcode;
};

typedef int (*artery_pam_conv_fn)(
    int num_msg,
    const struct artery_pam_message **msg,
    struct artery_pam_response **resp,
    void *appdata_ptr
);

struct artery_pam_conv {
    artery_pam_conv_fn conv;
    void *appdata_ptr;
};

typedef void artery_pam_handle_t;

typedef int (*pam_start_fn)(
    const char *service_name,
    const char *user,
    const struct artery_pam_conv *pam_conversation,
    artery_pam_handle_t **pamh
);
typedef int (*pam_authenticate_fn)(artery_pam_handle_t *pamh, int flags);
typedef int (*pam_acct_mgmt_fn)(artery_pam_handle_t *pamh, int flags);
typedef int (*pam_end_fn)(artery_pam_handle_t *pamh, int pam_status);
typedef const char *(*pam_strerror_fn)(artery_pam_handle_t *pamh, int errnum);

struct ArteryPamHandle {
    void *dl;
    pam_start_fn start;
    pam_authenticate_fn authenticate;
    pam_acct_mgmt_fn acct_mgmt;
    pam_end_fn end;
    pam_strerror_fn strerror;
};

static void write_err(char *buf, size_t cap, const char *msg) {
    if (!buf || cap == 0) {
        return;
    }
    if (!msg) {
        buf[0] = '\0';
        return;
    }
    size_t n = strlen(msg);
    if (n >= cap) {
        n = cap - 1;
    }
    memcpy(buf, msg, n);
    buf[n] = '\0';
}

static int artery_pam_conversation(
    int num_msg,
    const struct artery_pam_message **msg,
    struct artery_pam_response **resp,
    void *appdata_ptr
) {
    if (num_msg <= 0 || !msg || !resp) {
        return ARTERY_PAM_CONV_ERR;
    }
    const char *password = (const char *)appdata_ptr;
    struct artery_pam_response *answers =
        (struct artery_pam_response *)calloc((size_t)num_msg, sizeof(*answers));
    if (!answers) {
        return ARTERY_PAM_CONV_ERR;
    }
    for (int i = 0; i < num_msg; i++) {
        if (!msg[i]) {
            continue;
        }
        int style = msg[i]->msg_style;
        if (style == ARTERY_PAM_PROMPT_ECHO_OFF || style == ARTERY_PAM_PROMPT_ECHO_ON) {
            if (!password) {
                for (int j = 0; j < i; j++) {
                    if (answers[j].resp) {
                        artery_sys_zero(answers[j].resp, strlen(answers[j].resp));
                        free(answers[j].resp);
                    }
                }
                free(answers);
                return ARTERY_PAM_CONV_ERR;
            }
            size_t len = strlen(password);
            char *copy = (char *)malloc(len + 1);
            if (!copy) {
                for (int j = 0; j < i; j++) {
                    if (answers[j].resp) {
                        artery_sys_zero(answers[j].resp, strlen(answers[j].resp));
                        free(answers[j].resp);
                    }
                }
                free(answers);
                return ARTERY_PAM_CONV_ERR;
            }
            memcpy(copy, password, len + 1);
            answers[i].resp = copy;
            answers[i].resp_retcode = 0;
        }
    }
    *resp = answers;
    return ARTERY_PAM_SUCCESS;
}

/* ---- Process & clocks ---- */

__attribute__((constructor))
static void artery_sys_ignore_sigpipe(void) {
    signal(SIGPIPE, SIG_IGN);
}

void artery_sys_exit_now(int32_t code) {
    _exit((int)code);
}

uint32_t artery_sys_geteuid(void) {
    return (uint32_t)geteuid();
}

int32_t artery_sys_getpid(void) {
    return (int32_t)getpid();
}

uint64_t artery_sys_monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    if (ts.tv_sec < 0) {
        return 0;
    }
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

int64_t artery_sys_realtime_sec(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_REALTIME, &ts) != 0) {
        return 0;
    }
    return (int64_t)ts.tv_sec;
}

/* ---- PAM dlopen authenticator ---- */

ArteryPamHandle *artery_pam_open(char *err_buf, size_t err_cap) {
    dlerror();
    void *dl = dlopen("libpam.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!dl) {
        const char *e = dlerror();
        write_err(err_buf, err_cap, e ? e : "dlopen(libpam.so.0) failed");
        return NULL;
    }

    ArteryPamHandle *h = (ArteryPamHandle *)calloc(1, sizeof(*h));
    if (!h) {
        dlclose(dl);
        write_err(err_buf, err_cap, "out of memory");
        return NULL;
    }
    h->dl = dl;
    h->start = (pam_start_fn)dlsym(dl, "pam_start");
    h->authenticate = (pam_authenticate_fn)dlsym(dl, "pam_authenticate");
    h->acct_mgmt = (pam_acct_mgmt_fn)dlsym(dl, "pam_acct_mgmt");
    h->end = (pam_end_fn)dlsym(dl, "pam_end");
    h->strerror = (pam_strerror_fn)dlsym(dl, "pam_strerror");

    if (!h->start || !h->authenticate || !h->acct_mgmt || !h->end || !h->strerror) {
        write_err(err_buf, err_cap, "missing required PAM symbol in libpam.so.0");
        dlclose(dl);
        free(h);
        return NULL;
    }
    write_err(err_buf, err_cap, "");
    return h;
}

void artery_pam_close(ArteryPamHandle *handle) {
    if (!handle) {
        return;
    }
    if (handle->dl) {
        dlclose(handle->dl);
    }
    free(handle);
}

int32_t artery_pam_authenticate(
    ArteryPamHandle *handle,
    const char *service,
    const char *user,
    const char *password,
    char *err_buf,
    size_t err_cap
) {
    if (!handle || !service || !user || !password) {
        write_err(err_buf, err_cap, "invalid PAM argument");
        return ARTERY_PAM_CONV_ERR;
    }
    struct artery_pam_conv conv;
    conv.conv = artery_pam_conversation;
    conv.appdata_ptr = (void *)password;

    artery_pam_handle_t *pamh = NULL;
    int rc = handle->start(service, user, &conv, &pamh);
    if (rc != ARTERY_PAM_SUCCESS || !pamh) {
        write_err(err_buf, err_cap, handle->strerror(pamh, rc));
        if (pamh) {
            handle->end(pamh, rc);
        }
        return (int32_t)rc;
    }

    rc = handle->authenticate(pamh, 0);
    if (rc == ARTERY_PAM_SUCCESS) {
        rc = handle->acct_mgmt(pamh, 0);
    }
    if (rc != ARTERY_PAM_SUCCESS) {
        write_err(err_buf, err_cap, handle->strerror(pamh, rc));
    } else {
        write_err(err_buf, err_cap, "");
    }
    handle->end(pamh, rc);
    return (int32_t)rc;
}

int32_t artery_sys_current_user(char *out_buf, size_t out_cap) {
    if (!out_buf || out_cap == 0) {
        return -EINVAL;
    }
    long buf_len = sysconf(_SC_GETPW_R_SIZE_MAX);
    if (buf_len <= 0 || buf_len > 65536) {
        buf_len = 16384;
    }
    char *scratch = (char *)malloc((size_t)buf_len);
    if (!scratch) {
        return -ENOMEM;
    }
    struct passwd pwd;
    struct passwd *result = NULL;
    int rc = getpwuid_r(geteuid(), &pwd, scratch, (size_t)buf_len, &result);
    if (rc != 0 || !result || !result->pw_name) {
        free(scratch);
        return rc != 0 ? -rc : -ENOENT;
    }
    size_t n = strlen(result->pw_name);
    if (n >= out_cap) {
        free(scratch);
        return -ENAMETOOLONG;
    }
    memcpy(out_buf, result->pw_name, n + 1);
    free(scratch);
    return (int32_t)n;
}

int32_t artery_sys_pam_service_exists(const char *service) {
    if (!service || !service[0]) {
        return 0;
    }
    char path[256];
    int written = snprintf(path, sizeof(path), "/etc/pam.d/%s", service);
    if (written <= 0 || (size_t)written >= sizeof(path)) {
        return 0;
    }
    return access(path, R_OK) == 0 ? 1 : 0;
}

/* ---- UNIX domain sockets & peer credentials ---- */

int32_t artery_sys_socketpair(int32_t *out_fds) {
    if (!out_fds) {
        return -EINVAL;
    }
    int sv[2] = {-1, -1};
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) != 0) {
        return -errno;
    }
    out_fds[0] = (int32_t)sv[0];
    out_fds[1] = (int32_t)sv[1];
    return 0;
}

int32_t artery_sys_peercred(
    int32_t fd,
    int32_t *out_pid,
    uint32_t *out_uid,
    uint32_t *out_gid
) {
    struct ucred cred;
    socklen_t len = sizeof(cred);
    memset(&cred, 0, sizeof(cred));
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &len) != 0) {
        return -errno;
    }
    if (out_pid) {
        *out_pid = (int32_t)cred.pid;
    }
    if (out_uid) {
        *out_uid = (uint32_t)cred.uid;
    }
    if (out_gid) {
        *out_gid = (uint32_t)cred.gid;
    }
    return 0;
}

static int fill_sun_addr(struct sockaddr_un *addr, const char *path) {
    if (!path || !path[0]) {
        return -EINVAL;
    }
    size_t len = strlen(path);
    if (len >= sizeof(addr->sun_path)) {
        return -ENAMETOOLONG;
    }
    memset(addr, 0, sizeof(*addr));
    addr->sun_family = AF_UNIX;
    memcpy(addr->sun_path, path, len + 1);
    return 0;
}

int32_t artery_sys_unix_listen(const char *path, int32_t backlog, int32_t unlink_existing) {
    struct sockaddr_un addr;
    int rc = fill_sun_addr(&addr, path);
    if (rc < 0) {
        return rc;
    }
    if (unlink_existing) {
        if (unlink(path) != 0 && errno != ENOENT) {
            return -errno;
        }
    }
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) {
        return -errno;
    }
    mode_t old_umask = umask(0177);
    int bind_rc = bind(fd, (struct sockaddr *)&addr, (socklen_t)sizeof(addr));
    int bind_err = errno;
    umask(old_umask);
    if (bind_rc != 0) {
        close(fd);
        return -bind_err;
    }
    if (chmod(path, 0600) != 0) {
        int err = errno;
        close(fd);
        unlink(path);
        return -err;
    }
    if (listen(fd, backlog > 0 ? backlog : 64) != 0) {
        int err = errno;
        close(fd);
        unlink(path);
        return -err;
    }
    return (int32_t)fd;
}

int32_t artery_sys_unix_connect(const char *path, int32_t nonblock) {
    struct sockaddr_un addr;
    int rc = fill_sun_addr(&addr, path);
    if (rc < 0) {
        return rc;
    }
    int flags = SOCK_STREAM | SOCK_CLOEXEC | (nonblock ? SOCK_NONBLOCK : 0);
    int fd = socket(AF_UNIX, flags, 0);
    if (fd < 0) {
        return -errno;
    }
    while (connect(fd, (struct sockaddr *)&addr, (socklen_t)sizeof(addr)) != 0) {
        if (errno == EINTR) {
            continue;
        }
        if (nonblock && errno == EINPROGRESS) {
            return (int32_t)fd;
        }
        int err = errno;
        close(fd);
        return -err;
    }
    return (int32_t)fd;
}

int32_t artery_sys_unix_accept(int32_t listen_fd) {
    for (;;) {
        int fd = accept4(listen_fd, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
        if (fd >= 0) {
            return (int32_t)fd;
        }
        if (errno == EINTR) {
            continue;
        }
        return -errno;
    }
}

int64_t artery_sys_fd_read(int32_t fd, uint8_t *buf, size_t cap) {
    if (!buf && cap > 0) {
        return -EINVAL;
    }
    for (;;) {
        ssize_t n = read(fd, buf, cap);
        if (n >= 0) {
            return (int64_t)n;
        }
        if (errno == EINTR) {
            continue;
        }
        return -(int64_t)errno;
    }
}

int64_t artery_sys_fd_write(int32_t fd, const uint8_t *buf, size_t len) {
    if (!buf && len > 0) {
        return -EINVAL;
    }
    for (;;) {
        ssize_t n = write(fd, buf, len);
        if (n >= 0) {
            return (int64_t)n;
        }
        if (errno == EINTR) {
            continue;
        }
        return -(int64_t)errno;
    }
}

int32_t artery_sys_fd_close(int32_t fd) {
    if (fd < 0) {
        return 0;
    }
    if (close(fd) != 0) {
        return -errno;
    }
    return 0;
}

int32_t artery_sys_fd_set_nonblock(int32_t fd, int32_t nonblock) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0) {
        return -errno;
    }
    int next = nonblock ? (flags | O_NONBLOCK) : (flags & ~O_NONBLOCK);
    if (fcntl(fd, F_SETFL, next) != 0) {
        return -errno;
    }
    return 0;
}

int32_t artery_sys_fd_poll(int32_t fd, int32_t events, int32_t timeout_ms) {
    struct pollfd pfd;
    pfd.fd = fd;
    pfd.events = 0;
    pfd.revents = 0;
    if (events & 1) {
        pfd.events |= POLLIN;
    }
    if (events & 2) {
        pfd.events |= POLLOUT;
    }
    int rc = poll(&pfd, 1, timeout_ms);
    if (rc < 0) {
        if (errno == EINTR) {
            return 0;
        }
        return -errno;
    }
    if (rc == 0) {
        return 0;
    }
    int32_t out = 0;
    if (pfd.revents & POLLIN) {
        out |= 1;
    }
    if (pfd.revents & POLLOUT) {
        out |= 2;
    }
    if (pfd.revents & (POLLERR | POLLHUP | POLLNVAL)) {
        out |= 4;
    }
    return out;
}

int32_t artery_sys_unlink(const char *path) {
    if (!path) {
        return -EINVAL;
    }
    if (unlink(path) != 0) {
        return -errno;
    }
    return 0;
}

int32_t artery_sys_validate_unix_socket(const char *path, uint32_t *out_uid, uint32_t *out_mode) {
    if (!path || !path[0]) {
        return -EINVAL;
    }
    struct stat st;
    if (lstat(path, &st) != 0) {
        return -errno;
    }
    uint32_t mode = (uint32_t)(st.st_mode & 0777);
    if (out_uid) {
        *out_uid = (uint32_t)st.st_uid;
    }
    if (out_mode) {
        *out_mode = mode;
    }
    if (S_ISLNK(st.st_mode)) {
        return 1;
    }
    if (!S_ISSOCK(st.st_mode)) {
        return 2;
    }
    if ((uint32_t)st.st_uid != (uint32_t)geteuid()) {
        return 3;
    }
    if (mode != 0600) {
        return 4;
    }
    return 0;
}

static int32_t read_canonical_link(const char *link_path, char *out_buf, size_t out_cap) {
    if (!out_buf || out_cap == 0) {
        return -EINVAL;
    }
    char raw[PATH_MAX];
    ssize_t n = readlink(link_path, raw, sizeof(raw) - 1);
    if (n < 0) {
        return -errno;
    }
    raw[n] = '\0';
    char resolved[PATH_MAX];
    const char *src = realpath(raw, resolved);
    if (!src) {
        src = raw;
    }
    size_t len = strlen(src);
    if (len >= out_cap) {
        return -ENAMETOOLONG;
    }
    memcpy(out_buf, src, len + 1);
    return (int32_t)len;
}

int32_t artery_sys_peer_exe(int32_t pid, char *out_buf, size_t out_cap) {
    if (pid <= 0) {
        return -EINVAL;
    }
    char link_path[64];
    snprintf(link_path, sizeof(link_path), "/proc/%d/exe", (int)pid);
    return read_canonical_link(link_path, out_buf, out_cap);
}

int32_t artery_sys_self_exe(char *out_buf, size_t out_cap) {
    return read_canonical_link("/proc/self/exe", out_buf, out_cap);
}

/* ---- inotify config/shell watcher ---- */

int32_t artery_sys_inotify_init(void) {
    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    if (fd < 0) {
        return -errno;
    }
    return (int32_t)fd;
}

int32_t artery_sys_inotify_add_watch(int32_t inotify_fd, const char *path) {
    if (inotify_fd < 0 || !path || !path[0]) {
        return -EINVAL;
    }
    uint32_t mask = IN_CLOSE_WRITE | IN_MOVED_TO | IN_CREATE | IN_DELETE | IN_ATTRIB | IN_MODIFY;
    int wd = inotify_add_watch(inotify_fd, path, mask);
    if (wd < 0) {
        return -errno;
    }
    return (int32_t)wd;
}

int32_t artery_sys_inotify_drain(int32_t inotify_fd) {
    if (inotify_fd < 0) {
        return -EINVAL;
    }
    char buf[4096] __attribute__((aligned(__alignof__(struct inotify_event))));
    int32_t count = 0;
    for (;;) {
        ssize_t n = read(inotify_fd, buf, sizeof(buf));
        if (n < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                return count;
            }
            if (errno == EINTR) {
                continue;
            }
            return -errno;
        }
        if (n == 0) {
            return count;
        }
        size_t offset = 0;
        while (offset + sizeof(struct inotify_event) <= (size_t)n) {
            const struct inotify_event *ev = (const struct inotify_event *)(buf + offset);
            count += 1;
            offset += sizeof(struct inotify_event) + (size_t)ev->len;
        }
    }
}

int32_t artery_sys_inotify_rm_watch(int32_t inotify_fd, int32_t wd) {
    if (inotify_fd < 0 || wd < 0) {
        return -EINVAL;
    }
    if (inotify_rm_watch(inotify_fd, wd) != 0) {
        return -errno;
    }
    return 0;
}

/* ---- Child process spawn & lifecycle ---- */

int32_t artery_sys_spawn_child(
    const char *exec_path,
    const char *const *argv,
    const char *const *envp,
    int32_t inherit_fd_src,
    const char *inherit_env_key,
    int32_t *out_pid
) {
    if (!exec_path || !argv || !out_pid) {
        return -EINVAL;
    }
    int dup_fd = -1;
    if (inherit_fd_src >= 0) {
        /* Clear CLOEXEC on a duplicate only inside child below. */
        dup_fd = fcntl(inherit_fd_src, F_DUPFD_CLOEXEC, 3);
        if (dup_fd < 0) {
            return -errno;
        }
    }

    pid_t pid = fork();
    if (pid < 0) {
        int err = errno;
        if (dup_fd >= 0) {
            close(dup_fd);
        }
        return -err;
    }

    if (pid == 0) {
        sigset_t empty_mask;
        sigemptyset(&empty_mask);
        sigprocmask(SIG_SETMASK, &empty_mask, NULL);
        /* Child process: unblock inherited socket fd and publish its number. */
        if (dup_fd >= 0) {
            int fl = fcntl(dup_fd, F_GETFD, 0);
            if (fl >= 0) {
                fcntl(dup_fd, F_SETFD, fl & ~FD_CLOEXEC);
            }
            if (inherit_env_key && inherit_env_key[0]) {
                char fd_str[32];
                snprintf(fd_str, sizeof(fd_str), "%d", dup_fd);
                setenv(inherit_env_key, fd_str, 1);
            }
        }
        if (envp) {
            execve(exec_path, (char *const *)argv, (char *const *)envp);
        } else {
            execvp(exec_path, (char *const *)argv);
        }
        _exit(127);
    }

    if (dup_fd >= 0) {
        close(dup_fd);
    }
    *out_pid = (int32_t)pid;
    return 0;
}

int32_t artery_sys_try_wait(int32_t pid, int32_t *out_status) {
    if (pid <= 0) {
        return -EINVAL;
    }
    int status = 0;
    pid_t rc = waitpid((pid_t)pid, &status, WNOHANG);
    if (rc < 0) {
        return -errno;
    }
    if (rc == 0) {
        return 0;
    }
    if (WIFEXITED(status)) {
        if (out_status) {
            *out_status = (int32_t)WEXITSTATUS(status);
        }
        return 1;
    }
    if (WIFSIGNALED(status)) {
        if (out_status) {
            *out_status = (int32_t)WTERMSIG(status);
        }
        return 2;
    }
    return 0;
}

int32_t artery_sys_kill(int32_t pid, int32_t sig) {
    if (pid <= 0) {
        return -EINVAL;
    }
    if (kill((pid_t)pid, (int)sig) != 0) {
        return -errno;
    }
    return 0;
}

int32_t artery_sys_setenv(const char *key, const char *val) {
    if (!key || !key[0] || !val) {
        return -EINVAL;
    }
    if (setenv(key, val, 1) != 0) {
        return -errno;
    }
    return 0;
}

void artery_sys_zero(void *ptr, size_t len) {
    if (!ptr || len == 0) {
        return;
    }
    volatile unsigned char *p = (volatile unsigned char *)ptr;
    while (len-- > 0) {
        *p++ = 0;
    }
}

void artery_sys_sleep_ms(uint32_t duration_ms) {
    struct timespec req;
    req.tv_sec = (time_t)(duration_ms / 1000U);
    req.tv_nsec = (long)((duration_ms % 1000U) * 1000000UL);
    struct timespec rem;
    while (nanosleep(&req, &rem) != 0 && errno == EINTR) {
        req = rem;
    }
}

void artery_sys_flush_stdio(void) {
    fflush(stdout);
    fflush(stderr);
}

int32_t artery_sys_is_debug_build(void) {
#ifdef ARTERY_RELEASE
    return 0;
#else
    return 1;
#endif
}

int32_t artery_sys_realpath(const char *path, char *out_buf, size_t out_cap) {
    if (!path || !path[0] || !out_buf || out_cap == 0) {
        return -EINVAL;
    }
    char resolved[PATH_MAX];
    const char *r = realpath(path, resolved);
    if (!r) {
        return -errno;
    }
    size_t len = strlen(r);
    if (len >= out_cap) {
        return -ENAMETOOLONG;
    }
    memcpy(out_buf, r, len + 1);
    return (int32_t)len;
}

int32_t artery_sys_spawn_shell(
    const char *exec_path,
    const char *wayland_display,
    const char *ipc_socket,
    const char *shell_url,
    const char *runtime_dir,
    int32_t wayland_fd_src,
    int32_t *out_pid
) {
    if (!exec_path || !exec_path[0] || !out_pid) {
        return -EINVAL;
    }
    int dup_fd = -1;
    if (wayland_fd_src >= 0) {
        dup_fd = fcntl(wayland_fd_src, F_DUPFD_CLOEXEC, 3);
        if (dup_fd < 0) {
            return -errno;
        }
    }
    pid_t pid = fork();
    if (pid < 0) {
        int err = errno;
        if (dup_fd >= 0) {
            close(dup_fd);
        }
        return -err;
    }
    if (pid == 0) {
        sigset_t empty_mask;
        sigemptyset(&empty_mask);
        sigprocmask(SIG_SETMASK, &empty_mask, NULL);
        if (runtime_dir && runtime_dir[0]) {
            setenv("XDG_RUNTIME_DIR", runtime_dir, 1);
        }
        if (wayland_display && wayland_display[0]) {
            setenv("WAYLAND_DISPLAY", wayland_display, 1);
        }
        if (ipc_socket && ipc_socket[0]) {
            setenv("VIEWPORT_IPC_SOCKET", ipc_socket, 1);
            setenv("ARTERY_IPC_SOCKET", ipc_socket, 1);
            setenv("VIEWPORT_SOCKET", ipc_socket, 1);
            setenv("ARTERY_SOCKET", ipc_socket, 1);
        }
        if (shell_url && shell_url[0]) {
            setenv("VIEWPORT_SHELL_URL", shell_url, 1);
        }
        setenv("GDK_BACKEND", "wayland", 1);
        if (dup_fd >= 0) {
            int fl = fcntl(dup_fd, F_GETFD, 0);
            if (fl >= 0) {
                fcntl(dup_fd, F_SETFD, fl & ~FD_CLOEXEC);
            }
            char fd_str[32];
            snprintf(fd_str, sizeof(fd_str), "%d", dup_fd);
            setenv("WAYLAND_SOCKET", fd_str, 1);
        }
        char *argv[] = { (char *)exec_path, NULL };
        execvp(exec_path, argv);
        _exit(127);
    }
    if (dup_fd >= 0) {
        close(dup_fd);
    }
    *out_pid = (int32_t)pid;
    return 0;
}

int32_t artery_sys_create_keymap_fd(const char *keymap_data, size_t len) {
    if (!keymap_data || len == 0) {
        return -EINVAL;
    }
    int fd = memfd_create("artery-keymap", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) {
        return -errno;
    }
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, keymap_data + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            int err = errno;
            close(fd);
            return -err;
        }
        off += (size_t)n;
    }
    lseek(fd, 0, SEEK_SET);
    return (int32_t)fd;
}

void artery_sys_eprint_raw(const char *msg, size_t len) {
    if (!msg || len == 0) return;
    fwrite(msg, 1, len, stderr);
    fflush(stderr);
}

int32_t artery_sys_pipe(int32_t *out_fds) {
    if (!out_fds) return -EINVAL;
    int fds[2] = { -1, -1 };
    if (pipe2(fds, O_CLOEXEC | O_NONBLOCK) != 0) {
        return -errno;
    }
    out_fds[0] = (int32_t)fds[0];
    out_fds[1] = (int32_t)fds[1];
    return 0;
}

int32_t artery_sys_spawn_sh(const char *cmd, int32_t *out_pid) {
    if (!cmd || !cmd[0] || !out_pid) return -EINVAL;
    pid_t pid = fork();
    if (pid < 0) {
        return -errno;
    }
    if (pid == 0) {
        sigset_t empty_mask;
        sigemptyset(&empty_mask);
        sigprocmask(SIG_SETMASK, &empty_mask, NULL);
        char *argv[] = { (char *)"sh", (char *)"-c", (char *)cmd, NULL };
        execv("/bin/sh", argv);
        execvp("sh", argv);
        _exit(127);
    }
    *out_pid = (int32_t)pid;
    return 0;
}

int32_t artery_sys_fd_write_all(int32_t fd, const uint8_t *buf, size_t len) {
    if (fd < 0) return -EINVAL;
    if (!buf || len == 0) return 0;
    size_t off = 0;
    int retries = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n > 0) {
            off += (size_t)n;
            retries = 0;
            continue;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK) && retries < 20) {
            struct pollfd pfd = { .fd = fd, .events = POLLOUT, .revents = 0 };
            (void)poll(&pfd, 1, 50);
            retries++;
            continue;
        }
        return n < 0 ? -errno : -EIO;
    }
    return 0;
}

int32_t artery_sys_file_exists(const char *path) {
    if (!path || !path[0]) return 0;
    struct stat st;
    return stat(path, &st) == 0 ? 1 : 0;
}

int32_t artery_sys_write_file(const char *path, const uint8_t *buf, size_t len) {
    if (!path || !path[0]) return -EINVAL;
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (fd < 0) return -errno;
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            int err = errno;
            close(fd);
            return -err;
        }
        off += (size_t)n;
    }
    close(fd);
    return 0;
}

void artery_sys_blit_surface_alpha(
    uint8_t *dst,
    size_t dst_len,
    int32_t fw,
    int32_t fh,
    const uint8_t *src,
    size_t src_len,
    int32_t sw,
    int32_t sh,
    uint32_t stride,
    uint32_t fmt,
    int32_t dst_x,
    int32_t dst_y,
    int32_t src_x,
    int32_t src_y,
    uint8_t alpha
) {
    if (!dst || !src || fw <= 0 || fh <= 0 || sw <= 0 || sh <= 0 || alpha == 0u) return;
    int opaque = (fmt == 1u);
    uint32_t ga = (uint32_t)alpha;
    int32_t y0 = dst_y < 0 ? -dst_y : 0;
    int32_t y1 = sh;
    if (dst_y + y1 > fh) y1 = fh - dst_y;
    int32_t x0 = dst_x < 0 ? -dst_x : 0;
    int32_t x1 = sw;
    if (dst_x + x1 > fw) x1 = fw - dst_x;
    if (x0 >= x1 || y0 >= y1) return;

    for (int32_t row = y0; row < y1; row++) {
        int32_t ry = src_y + row;
        if (ry < 0) continue;
        size_t srow = (size_t)ry * (size_t)stride + (size_t)(src_x + x0) * 4u;
        size_t drow = ((size_t)(dst_y + row) * (size_t)fw + (size_t)(dst_x + x0)) * 4u;
        size_t count = (size_t)(x1 - x0);
        if (srow + count * 4u > src_len || drow + count * 4u > dst_len) continue;
        if (opaque && ga == 255u) {
            memcpy(dst + drow, src + srow, count * 4u);
        } else if (opaque) {
            const uint8_t *sp = src + srow;
            uint8_t *dp = dst + drow;
            uint32_t inv = 255u - ga;
            for (size_t i = 0; i < count; i++) {
                uint32_t b = (sp[i * 4u + 0u] * ga + dp[i * 4u + 0u] * inv) / 255u;
                uint32_t g = (sp[i * 4u + 1u] * ga + dp[i * 4u + 1u] * inv) / 255u;
                uint32_t r = (sp[i * 4u + 2u] * ga + dp[i * 4u + 2u] * inv) / 255u;
                dp[i * 4u + 0u] = b > 255u ? 255u : (uint8_t)b;
                dp[i * 4u + 1u] = g > 255u ? 255u : (uint8_t)g;
                dp[i * 4u + 2u] = r > 255u ? 255u : (uint8_t)r;
                dp[i * 4u + 3u] = 0xffu;
            }
        } else if (ga == 255u) {
            const uint8_t *sp = src + srow;
            uint8_t *dp = dst + drow;
            for (size_t i = 0; i < count; i++) {
                uint32_t sa = sp[i * 4u + 3u];
                if (sa == 255u) {
                    dp[i * 4u + 0u] = sp[i * 4u + 0u];
                    dp[i * 4u + 1u] = sp[i * 4u + 1u];
                    dp[i * 4u + 2u] = sp[i * 4u + 2u];
                    dp[i * 4u + 3u] = 0xffu;
                } else if (sa > 0u) {
                    uint32_t inv = 255u - sa;
                    uint32_t b = sp[i * 4u + 0u] + (dp[i * 4u + 0u] * inv) / 255u;
                    uint32_t g = sp[i * 4u + 1u] + (dp[i * 4u + 1u] * inv) / 255u;
                    uint32_t r = sp[i * 4u + 2u] + (dp[i * 4u + 2u] * inv) / 255u;
                    dp[i * 4u + 0u] = b > 255u ? 255u : (uint8_t)b;
                    dp[i * 4u + 1u] = g > 255u ? 255u : (uint8_t)g;
                    dp[i * 4u + 2u] = r > 255u ? 255u : (uint8_t)r;
                    dp[i * 4u + 3u] = 0xffu;
                }
            }
        } else {
            const uint8_t *sp = src + srow;
            uint8_t *dp = dst + drow;
            for (size_t i = 0; i < count; i++) {
                uint32_t sp_a = sp[i * 4u + 3u];
                if (sp_a > 0u) {
                    uint32_t sa = (sp_a * ga) / 255u;
                    uint32_t inv = 255u - sa;
                    uint32_t b = (sp[i * 4u + 0u] * ga + dp[i * 4u + 0u] * inv) / 255u;
                    uint32_t g = (sp[i * 4u + 1u] * ga + dp[i * 4u + 1u] * inv) / 255u;
                    uint32_t r = (sp[i * 4u + 2u] * ga + dp[i * 4u + 2u] * inv) / 255u;
                    dp[i * 4u + 0u] = b > 255u ? 255u : (uint8_t)b;
                    dp[i * 4u + 1u] = g > 255u ? 255u : (uint8_t)g;
                    dp[i * 4u + 2u] = r > 255u ? 255u : (uint8_t)r;
                    dp[i * 4u + 3u] = 0xffu;
                }
            }
        }
    }
}

void artery_sys_blit_surface(
    uint8_t *dst,
    size_t dst_len,
    int32_t fw,
    int32_t fh,
    const uint8_t *src,
    size_t src_len,
    int32_t sw,
    int32_t sh,
    uint32_t stride,
    uint32_t fmt,
    int32_t dst_x,
    int32_t dst_y,
    int32_t src_x,
    int32_t src_y
) {
    artery_sys_blit_surface_alpha(
        dst, dst_len, fw, fh, src, src_len, sw, sh, stride, fmt, dst_x, dst_y, src_x, src_y, 255u
    );
}

void artery_sys_blit_surface_scaled(
    uint8_t *dst,
    size_t dst_len,
    int32_t fw,
    int32_t fh,
    const uint8_t *src,
    size_t src_len,
    int32_t sw,
    int32_t sh,
    uint32_t stride,
    uint32_t fmt,
    int32_t dst_x,
    int32_t dst_y,
    int32_t dst_w,
    int32_t dst_h,
    int32_t src_x,
    int32_t src_y,
    int32_t src_w,
    int32_t src_h,
    uint8_t alpha
) {
    if (!dst || !src || fw <= 0 || fh <= 0 || sw <= 0 || sh <= 0 ||
        dst_w <= 0 || dst_h <= 0 || src_w <= 0 || src_h <= 0 ||
        stride < 4u || alpha == 0u) {
        return;
    }

    int swap_rb = (fmt == 0x34324258u || fmt == 0x34324241u); /* XBGR8888 / ABGR8888 */
    int opaque  = (fmt == 1u || fmt == 0x34324258u);          /* XRGB8888 / XBGR8888 */

    if (!swap_rb && dst_w == src_w && dst_h == src_h &&
        src_x >= 0 && src_y >= 0 && src_x + src_w <= sw && src_y + src_h <= sh) {
        artery_sys_blit_surface_alpha(
            dst, dst_len, fw, fh, src, src_len,
            src_w, src_h, stride, fmt, dst_x, dst_y, src_x, src_y, alpha
        );
        return;
    }

    int32_t dx0 = dst_x < 0 ? 0 : dst_x;
    int32_t dy0 = dst_y < 0 ? 0 : dst_y;
    int32_t dx1 = (int64_t)dst_x + (int64_t)dst_w > (int64_t)fw ? fw : dst_x + dst_w;
    int32_t dy1 = (int64_t)dst_y + (int64_t)dst_h > (int64_t)fh ? fh : dst_y + dst_h;
    if (dx0 >= dx1 || dy0 >= dy1) return;

    uint64_t dx_step = ((uint64_t)(uint32_t)src_w << 16) / (uint64_t)(uint32_t)dst_w;
    uint64_t dy_step = ((uint64_t)(uint32_t)src_h << 16) / (uint64_t)(uint32_t)dst_h;
    uint64_t sy_fp = (uint64_t)(uint32_t)(dy0 - dst_y) * dy_step;
    uint32_t ga = (uint32_t)alpha;

    for (int32_t dy = dy0; dy < dy1; dy++) {
        int32_t sy = src_y + (int32_t)(sy_fp >> 16);
        sy_fp += dy_step;
        if (sy < 0) sy = 0;
        if (sy >= sh) sy = sh - 1;

        size_t srow_off = (size_t)sy * (size_t)stride;
        size_t drow_off = (size_t)dy * (size_t)fw * 4u;
        if (srow_off >= src_len || drow_off >= dst_len) continue;

        uint64_t sx_fp = (uint64_t)(uint32_t)(dx0 - dst_x) * dx_step;
        for (int32_t dx = dx0; dx < dx1; dx++) {
            int32_t sx = src_x + (int32_t)(sx_fp >> 16);
            sx_fp += dx_step;
            if (sx < 0) sx = 0;
            if (sx >= sw) sx = sw - 1;

            size_t soff = srow_off + (size_t)sx * 4u;
            size_t doff = drow_off + (size_t)dx * 4u;
            if (soff + 4u > src_len || doff + 4u > dst_len) continue;

            uint32_t sb, sg, sr;
            if (swap_rb) {
                sr = src[soff + 0u];
                sg = src[soff + 1u];
                sb = src[soff + 2u];
            } else {
                sb = src[soff + 0u];
                sg = src[soff + 1u];
                sr = src[soff + 2u];
            }
            uint32_t sa = opaque ? 255u : (uint32_t)src[soff + 3u];
            uint8_t *dp = dst + doff;

            if (opaque && ga == 255u) {
                dp[0] = (uint8_t)sb;
                dp[1] = (uint8_t)sg;
                dp[2] = (uint8_t)sr;
                dp[3] = 0xffu;
            } else if (opaque) {
                uint32_t inv = 255u - ga;
                uint32_t b = (sb * ga + (uint32_t)dp[0] * inv) / 255u;
                uint32_t g = (sg * ga + (uint32_t)dp[1] * inv) / 255u;
                uint32_t r = (sr * ga + (uint32_t)dp[2] * inv) / 255u;
                dp[0] = b > 255u ? 255u : (uint8_t)b;
                dp[1] = g > 255u ? 255u : (uint8_t)g;
                dp[2] = r > 255u ? 255u : (uint8_t)r;
                dp[3] = 0xffu;
            } else if (ga == 255u) {
                if (sa == 255u) {
                    dp[0] = (uint8_t)sb;
                    dp[1] = (uint8_t)sg;
                    dp[2] = (uint8_t)sr;
                    dp[3] = 0xffu;
                } else if (sa > 0u) {
                    uint32_t inv = 255u - sa;
                    uint32_t b = sb + ((uint32_t)dp[0] * inv) / 255u;
                    uint32_t g = sg + ((uint32_t)dp[1] * inv) / 255u;
                    uint32_t r = sr + ((uint32_t)dp[2] * inv) / 255u;
                    dp[0] = b > 255u ? 255u : (uint8_t)b;
                    dp[1] = g > 255u ? 255u : (uint8_t)g;
                    dp[2] = r > 255u ? 255u : (uint8_t)r;
                    dp[3] = 0xffu;
                }
            } else if (sa > 0u) {
                uint32_t eff_a = (sa * ga) / 255u;
                uint32_t inv = 255u - eff_a;
                uint32_t b = (sb * ga + (uint32_t)dp[0] * inv) / 255u;
                uint32_t g = (sg * ga + (uint32_t)dp[1] * inv) / 255u;
                uint32_t r = (sr * ga + (uint32_t)dp[2] * inv) / 255u;
                dp[0] = b > 255u ? 255u : (uint8_t)b;
                dp[1] = g > 255u ? 255u : (uint8_t)g;
                dp[2] = r > 255u ? 255u : (uint8_t)r;
                dp[3] = 0xffu;
            }
        }
    }
}

void artery_sys_fill_rect_alpha(
    uint8_t *dst,
    size_t dst_len,
    int32_t fw,
    int32_t fh,
    int32_t x,
    int32_t y,
    int32_t w,
    int32_t h,
    uint8_t b,
    uint8_t g,
    uint8_t r,
    uint8_t a
) {
    if (!dst || fw <= 0 || fh <= 0 || w <= 0 || h <= 0 || a == 0u) return;
    int32_t x0 = x < 0 ? 0 : x;
    int32_t y0 = y < 0 ? 0 : y;
    int32_t x1 = (int64_t)x + (int64_t)w > (int64_t)fw ? fw : x + w;
    int32_t y1 = (int64_t)y + (int64_t)h > (int64_t)fh ? fh : y + h;
    if (x0 >= x1 || y0 >= y1) return;

    if (a == 255u) {
        uint32_t px = (uint32_t)b | ((uint32_t)g << 8) | ((uint32_t)r << 16) | (0xffu << 24);
        for (int32_t dy = y0; dy < y1; dy++) {
            size_t row_off = (size_t)dy * (size_t)fw * 4u;
            size_t end_off = row_off + (size_t)x1 * 4u;
            if (row_off >= dst_len) break;
            if (end_off <= dst_len) {
                uint32_t *dp = (uint32_t *)(dst + row_off);
                for (int32_t dx = x0; dx < x1; dx++) {
                    dp[dx] = px;
                }
            } else {
                for (int32_t dx = x0; dx < x1; dx++) {
                    size_t off = row_off + (size_t)dx * 4u;
                    if (off + 4u > dst_len) break;
                    dst[off + 0u] = b;
                    dst[off + 1u] = g;
                    dst[off + 2u] = r;
                    dst[off + 3u] = 0xffu;
                }
            }
        }
        return;
    }

    uint32_t sa = (uint32_t)a;
    uint32_t inv = 255u - sa;
    uint32_t sb = (uint32_t)b * sa;
    uint32_t sg = (uint32_t)g * sa;
    uint32_t sr = (uint32_t)r * sa;
    for (int32_t dy = y0; dy < y1; dy++) {
        size_t row_off = (size_t)dy * (size_t)fw * 4u;
        if (row_off >= dst_len) break;
        for (int32_t dx = x0; dx < x1; dx++) {
            size_t off = row_off + (size_t)dx * 4u;
            if (off + 4u > dst_len) break;
            dst[off + 0u] = (uint8_t)((sb + (uint32_t)dst[off + 0u] * inv) / 255u);
            dst[off + 1u] = (uint8_t)((sg + (uint32_t)dst[off + 1u] * inv) / 255u);
            dst[off + 2u] = (uint8_t)((sr + (uint32_t)dst[off + 2u] * inv) / 255u);
            dst[off + 3u] = 0xffu;
        }
    }
}

void artery_sys_rgba_to_bgra_region(
    uint8_t *dst_bgra,
    size_t dst_len,
    int32_t fb_w,
    int32_t fb_h,
    const uint8_t *src_rgba,
    size_t src_len,
    int32_t dst_x,
    int32_t dst_y,
    int32_t w,
    int32_t h,
    int32_t flip_y
) {
    if (!dst_bgra || !src_rgba || fb_w <= 0 || fb_h <= 0 || w <= 0 || h <= 0) return;
    int64_t dx0 = dst_x < 0 ? 0 : (int64_t)dst_x;
    int64_t dy0 = dst_y < 0 ? 0 : (int64_t)dst_y;
    int64_t dx1 = (int64_t)dst_x + (int64_t)w > (int64_t)fb_w ? (int64_t)fb_w : (int64_t)dst_x + (int64_t)w;
    int64_t dy1 = (int64_t)dst_y + (int64_t)h > (int64_t)fb_h ? (int64_t)fb_h : (int64_t)dst_y + (int64_t)h;
    if (dx0 >= dx1 || dy0 >= dy1) return;

    size_t src_stride = (size_t)w * 4u;
    size_t dst_stride = (size_t)fb_w * 4u;
    for (int64_t dy = dy0; dy < dy1; dy++) {
        int64_t rel_y = dy - (int64_t)dst_y;
        int64_t sy = flip_y != 0 ? ((int64_t)h - 1 - rel_y) : rel_y;
        if (sy < 0 || sy >= (int64_t)h) continue;
        size_t srow_off = (size_t)sy * src_stride;
        size_t drow_off = (size_t)dy * dst_stride;
        if (srow_off >= src_len || drow_off >= dst_len) continue;
        for (int64_t dx = dx0; dx < dx1; dx++) {
            int64_t sx = dx - (int64_t)dst_x;
            size_t soff = srow_off + (size_t)sx * 4u;
            size_t doff = drow_off + (size_t)dx * 4u;
            if (soff + 4u > src_len || doff + 4u > dst_len) break;
            dst_bgra[doff + 0u] = src_rgba[soff + 2u];
            dst_bgra[doff + 1u] = src_rgba[soff + 1u];
            dst_bgra[doff + 2u] = src_rgba[soff + 0u];
            dst_bgra[doff + 3u] = 0xffu;
        }
    }
}

void artery_sys_draw_border_alpha(
    uint8_t *dst,
    size_t dst_len,
    int32_t fw,
    int32_t fh,
    int32_t x,
    int32_t y,
    int32_t w,
    int32_t h,
    int32_t thickness,
    uint8_t b,
    uint8_t g,
    uint8_t r,
    uint8_t a
) {
    if (!dst || fw <= 0 || fh <= 0 || w <= 0 || h <= 0 || thickness <= 0 || a == 0u) return;
    if ((int64_t)thickness * 2 >= (int64_t)w || (int64_t)thickness * 2 >= (int64_t)h) {
        artery_sys_fill_rect_alpha(dst, dst_len, fw, fh, x, y, w, h, b, g, r, a);
        return;
    }
    int32_t inner_h = h - 2 * thickness;
    int64_t bot_y = (int64_t)y + (int64_t)(h - thickness);
    int64_t right_x = (int64_t)x + (int64_t)(w - thickness);
    int64_t inner_y = (int64_t)y + (int64_t)thickness;

    artery_sys_fill_rect_alpha(dst, dst_len, fw, fh, x, y, w, thickness, b, g, r, a);
    if (bot_y >= INT32_MIN && bot_y <= INT32_MAX) {
        artery_sys_fill_rect_alpha(dst, dst_len, fw, fh, x, (int32_t)bot_y, w, thickness, b, g, r, a);
    }
    if (inner_y >= INT32_MIN && inner_y <= INT32_MAX) {
        artery_sys_fill_rect_alpha(dst, dst_len, fw, fh, x, (int32_t)inner_y, thickness, inner_h, b, g, r, a);
        if (right_x >= INT32_MIN && right_x <= INT32_MAX) {
            artery_sys_fill_rect_alpha(dst, dst_len, fw, fh, (int32_t)right_x, (int32_t)inner_y, thickness, inner_h, b, g, r, a);
        }
    }
}

static int str_contains_ci(const char *hay, const char *needle) {
    if (!needle || !needle[0]) return 1;
    if (!hay || !hay[0]) return 0;
    size_t nlen = strlen(needle);
    for (const char *p = hay; *p; p++) {
        size_t i = 0;
        while (i < nlen && p[i] && tolower((unsigned char)p[i]) == tolower((unsigned char)needle[i])) {
            i++;
        }
        if (i == nlen) return 1;
    }
    return 0;
}

static size_t json_esc_append(char *dst, size_t cap, size_t pos, const char *s) {
    if (!s) return pos;
    for (const char *p = s; *p && pos + 2 < cap; p++) {
        unsigned char c = (unsigned char)*p;
        if (c == '"' || c == '\\') {
            if (pos + 3 >= cap) break;
            dst[pos++] = '\\';
            dst[pos++] = (char)c;
        } else if (c >= 0x20) {
            dst[pos++] = (char)c;
        }
    }
    return pos;
}

static int parse_desktop_file(
    const char *path,
    char *name_out, size_t name_cap,
    char *detail_out, size_t detail_cap,
    char *exec_out, size_t exec_cap,
    char *icon_out, size_t icon_cap
) {
    FILE *f = fopen(path, "r");
    if (!f) return -1;
    char line[1024];
    int in_entry = 0;
    int no_display = 0;
    int hidden = 0;
    int is_app = 0;
    name_out[0] = '\0';
    detail_out[0] = '\0';
    exec_out[0] = '\0';
    if (icon_out && icon_cap > 0) icon_out[0] = '\0';
    while (fgets(line, sizeof(line), f)) {
        size_t len = strlen(line);
        while (len > 0 && (line[len - 1] == '\n' || line[len - 1] == '\r')) line[--len] = '\0';
        if (len == 0 || line[0] == '#') continue;
        if (line[0] == '[') {
            in_entry = (strcmp(line, "[Desktop Entry]") == 0);
            continue;
        }
        if (!in_entry) continue;
        if (strncmp(line, "Type=", 5) == 0) {
            is_app = (strcmp(line + 5, "Application") == 0);
        } else if (strncmp(line, "NoDisplay=", 10) == 0) {
            no_display = (strcmp(line + 10, "true") == 0);
        } else if (strncmp(line, "Hidden=", 7) == 0) {
            hidden = (strcmp(line + 7, "true") == 0);
        } else if (strncmp(line, "Name=", 5) == 0 && !name_out[0]) {
            snprintf(name_out, name_cap, "%s", line + 5);
        } else if (strncmp(line, "Comment=", 8) == 0 && !detail_out[0]) {
            snprintf(detail_out, detail_cap, "%s", line + 8);
        } else if (strncmp(line, "GenericName=", 12) == 0 && !detail_out[0]) {
            snprintf(detail_out, detail_cap, "%s", line + 12);
        } else if (strncmp(line, "Exec=", 5) == 0 && !exec_out[0]) {
            snprintf(exec_out, exec_cap, "%s", line + 5);
        } else if (icon_out && icon_cap > 0 && strncmp(line, "Icon=", 5) == 0 && !icon_out[0]) {
            snprintf(icon_out, icon_cap, "%s", line + 5);
        }
    }
    fclose(f);
    if (!is_app || no_display || hidden || !name_out[0] || !exec_out[0]) return -1;
    return 0;
}

static int encode_icon_file_data_url(const char *path, char *out_url, size_t out_cap) {
    struct stat st;
    if (!path || stat(path, &st) != 0 || !S_ISREG(st.st_mode)) return -1;
    if (st.st_size <= 0 || st.st_size > 16384) return -1;
    size_t plen = strlen(path);
    const char *mime = NULL;
    if (plen >= 4 && strcasecmp(path + plen - 4, ".png") == 0) {
        mime = "image/png";
    } else if (plen >= 4 && strcasecmp(path + plen - 4, ".svg") == 0) {
        mime = "image/svg+xml";
    } else if (plen >= 5 && strcasecmp(path + plen - 5, ".webp") == 0) {
        mime = "image/webp";
    } else {
        return -1;
    }
    size_t raw_len = (size_t)st.st_size;
    size_t b64_len = ((raw_len + 2u) / 3u) * 4u;
    size_t prefix_len = 5u + strlen(mime) + 8u; /* "data:" + mime + ";base64," */
    if (prefix_len + b64_len + 1u > out_cap) return -1;
    FILE *f = fopen(path, "rb");
    if (!f) return -1;
    uint8_t raw[16384];
    size_t got = fread(raw, 1, raw_len, f);
    fclose(f);
    if (got != raw_len) return -1;
    static const char k_b64[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    size_t pos = (size_t)snprintf(out_url, out_cap, "data:%s;base64,", mime);
    size_t i = 0;
    while (i + 3u <= raw_len) {
        uint32_t v = ((uint32_t)raw[i] << 16) | ((uint32_t)raw[i + 1u] << 8) | (uint32_t)raw[i + 2u];
        out_url[pos++] = k_b64[(v >> 18) & 0x3fu];
        out_url[pos++] = k_b64[(v >> 12) & 0x3fu];
        out_url[pos++] = k_b64[(v >> 6) & 0x3fu];
        out_url[pos++] = k_b64[v & 0x3fu];
        i += 3u;
    }
    if (i < raw_len) {
        uint32_t v = (uint32_t)raw[i] << 16;
        if (i + 1u < raw_len) v |= (uint32_t)raw[i + 1u] << 8;
        out_url[pos++] = k_b64[(v >> 18) & 0x3fu];
        out_url[pos++] = k_b64[(v >> 12) & 0x3fu];
        out_url[pos++] = (i + 1u < raw_len) ? k_b64[(v >> 6) & 0x3fu] : '=';
        out_url[pos++] = '=';
    }
    out_url[pos] = '\0';
    return 0;
}

static void resolve_icon_url(const char *icon_name, char *out_url, size_t out_cap) {
    out_url[0] = '\0';
    if (!icon_name || !icon_name[0]) return;
    if (icon_name[0] == '/') {
        (void)encode_icon_file_data_url(icon_name, out_url, out_cap);
        return;
    }
    static const char *themes[] = { "hicolor", "Adwaita", "Papirus", "breeze", "gnome" };
    static const char *sizes[]  = { "48x48", "64x64", "32x32", "128x128", "scalable", "256x256" };
    static const char *exts[]   = { "png", "svg" };
    char bases[16][512];
    size_t nb = 0;
    const char *home = getenv("HOME");
    if (home && home[0] && nb < 16) snprintf(bases[nb++], 512, "%s/.local/share", home);
    const char *user = getenv("USER");
    if (user && user[0] && nb < 16) snprintf(bases[nb++], 512, "/etc/profiles/per-user/%s/share", user);
    const char *xdg = getenv("XDG_DATA_DIRS");
    if (xdg && xdg[0]) {
        const char *p = xdg;
        while (*p && nb < 16) {
            const char *c = strchr(p, ':');
            size_t len = c ? (size_t)(c - p) : strlen(p);
            if (len > 0 && len < 480) snprintf(bases[nb++], 512, "%.*s", (int)len, p);
            if (!c) break;
            p = c + 1;
        }
    }
    if (nb < 16) snprintf(bases[nb++], 512, "/run/current-system/sw/share");
    char cand[1024];
    for (size_t bi = 0; bi < nb; bi++) {
        for (size_t ti = 0; ti < 5; ti++) {
            for (size_t si = 0; si < 6; si++) {
                for (size_t ei = 0; ei < 2; ei++) {
                    snprintf(cand, sizeof(cand), "%s/icons/%s/%s/apps/%s.%s", bases[bi], themes[ti], sizes[si], icon_name, exts[ei]);
                    if (encode_icon_file_data_url(cand, out_url, out_cap) == 0) {
                        return;
                    }
                }
            }
        }
        for (size_t ei = 0; ei < 2; ei++) {
            snprintf(cand, sizeof(cand), "%s/pixmaps/%s.%s", bases[bi], icon_name, exts[ei]);
            if (encode_icon_file_data_url(cand, out_url, out_cap) == 0) {
                return;
            }
        }
    }
}

static size_t collect_app_dirs(char dirs[16][512]) {
    size_t n = 0;
    const char *home = getenv("HOME");
    if (home && home[0] && n < 16) {
        snprintf(dirs[n++], 512, "%s/.local/share/applications", home);
    }
    const char *user = getenv("USER");
    if (user && user[0] && n < 16) {
        snprintf(dirs[n++], 512, "/etc/profiles/per-user/%s/share/applications", user);
    }
    const char *xdg = getenv("XDG_DATA_DIRS");
    if (xdg && xdg[0]) {
        const char *p = xdg;
        while (*p && n < 16) {
            const char *c = strchr(p, ':');
            size_t len = c ? (size_t)(c - p) : strlen(p);
            if (len > 0 && len < 480) {
                snprintf(dirs[n++], 512, "%.*s/applications", (int)len, p);
            }
            if (!c) break;
            p = c + 1;
        }
    }
    if (n < 16) snprintf(dirs[n++], 512, "/run/current-system/sw/share/applications");
    if (n < 16) snprintf(dirs[n++], 512, "/usr/share/applications");
    return n;
}

int32_t artery_sys_scan_desktop_apps(const char *filter, uint8_t *out_buf, size_t out_cap) {
    if (!out_buf || out_cap < 4) return -EINVAL;
    char *dst = (char *)out_buf;
    size_t pos = 0;
    dst[pos++] = '[';

    char *icon_url = (char *)malloc(24576u);
    if (!icon_url) return -ENOMEM;

    char dirs[16][512];
    size_t ndirs = collect_app_dirs(dirs);
    char seen[128][128];
    size_t nseen = 0;
    size_t emitted = 0;

    for (size_t di = 0; di < ndirs && emitted < 64; di++) {
        DIR *d = opendir(dirs[di]);
        if (!d) continue;
        struct dirent *ent;
        while ((ent = readdir(d)) != NULL && emitted < 64) {
            size_t nlen = strlen(ent->d_name);
            if (nlen < 9 || strcmp(ent->d_name + nlen - 8, ".desktop") != 0) continue;
            int dup = 0;
            for (size_t si = 0; si < nseen; si++) {
                if (strcmp(seen[si], ent->d_name) == 0) { dup = 1; break; }
            }
            if (dup) continue;
            char full[1024];
            snprintf(full, sizeof(full), "%s/%s", dirs[di], ent->d_name);
            char name[256], detail[256], exec_cmd[512], icon_name[256];
            if (parse_desktop_file(full, name, sizeof(name), detail, sizeof(detail), exec_cmd, sizeof(exec_cmd), icon_name, sizeof(icon_name)) != 0) {
                continue;
            }
            if (nseen < 128) {
                snprintf(seen[nseen++], sizeof(seen[0]), "%s", ent->d_name);
            }
            if (filter && filter[0]) {
                if (!str_contains_ci(name, filter) && !str_contains_ci(detail, filter) && !str_contains_ci(ent->d_name, filter)) {
                    continue;
                }
            }
            icon_url[0] = '\0';
            resolve_icon_url(icon_name, icon_url, 24576u);
            size_t ilen = strlen(icon_url);
            size_t need = strlen(ent->d_name) + strlen(name) + strlen(detail) + 128u;
            if (pos + need + ilen + 32u >= out_cap) {
                icon_url[0] = '\0';
                ilen = 0u;
                if (pos + need + 32u >= out_cap) break;
            }
            if (emitted > 0) dst[pos++] = ',';
            pos += (size_t)snprintf(dst + pos, out_cap - pos, "{\"id\":\"");
            pos = json_esc_append(dst, out_cap, pos, ent->d_name);
            pos += (size_t)snprintf(dst + pos, out_cap - pos, "\",\"name\":\"");
            pos = json_esc_append(dst, out_cap, pos, name);
            pos += (size_t)snprintf(dst + pos, out_cap - pos, "\",\"detail\":\"");
            pos = json_esc_append(dst, out_cap, pos, detail);
            if (ilen > 0u) {
                pos += (size_t)snprintf(dst + pos, out_cap - pos, "\",\"icon\":\"");
                pos = json_esc_append(dst, out_cap, pos, icon_url);
            }
            pos += (size_t)snprintf(dst + pos, out_cap - pos, "\"}");
            emitted++;
        }
        closedir(d);
    }

    free(icon_url);
    if (pos + 2 <= out_cap) {
        dst[pos++] = ']';
        dst[pos] = '\0';
    }
    return (int32_t)pos;
}

int32_t artery_sys_launch_desktop_app(const char *app_id) {
    if (!app_id || !app_id[0]) return -EINVAL;
    char dirs[16][512];
    size_t ndirs = collect_app_dirs(dirs);
    for (size_t di = 0; di < ndirs; di++) {
        char full[1024];
        snprintf(full, sizeof(full), "%s/%s", dirs[di], app_id);
        char name[256], detail[256], exec_cmd[512];
        if (parse_desktop_file(full, name, sizeof(name), detail, sizeof(detail), exec_cmd, sizeof(exec_cmd), NULL, 0) == 0) {
            /* Strip desktop entry % field codes (%f, %F, %u, %U, %i, %c, %k, etc.) */
            char clean[512];
            size_t ci = 0;
            for (size_t i = 0; exec_cmd[i] && ci + 1 < sizeof(clean); i++) {
                if (exec_cmd[i] == '%' && exec_cmd[i + 1]) {
                    if (exec_cmd[i + 1] == '%') {
                        clean[ci++] = '%';
                    }
                    i++;
                    continue;
                }
                clean[ci++] = exec_cmd[i];
            }
            clean[ci] = '\0';
            int32_t pid = -1;
            return artery_sys_spawn_sh(clean, &pid);
        }
    }
    return -ENOENT;
}

void artery_sys_fill_bg(uint8_t *dst, size_t dst_len, uint8_t b, uint8_t g, uint8_t r) {
    if (!dst || dst_len < 4) return;
    uint32_t px = (uint32_t)b | ((uint32_t)g << 8) | ((uint32_t)r << 16) | (0xffu << 24);
    uint32_t *p = (uint32_t *)dst;
    size_t n = dst_len / 4u;
    for (size_t i = 0; i < n; i++) {
        p[i] = px;
    }
}

/* ---- Status bar telemetry & PipeWire volume control ---- */

static int run_cmd_capture_timeout(const char *const argv[], char *out, size_t cap, int timeout_ms) {
    int fds[2] = { -1, -1 };
    if (pipe2(fds, O_CLOEXEC | O_NONBLOCK) != 0) {
        return -errno;
    }
    pid_t pid = fork();
    if (pid < 0) {
        int err = errno;
        close(fds[0]);
        close(fds[1]);
        return -err;
    }
    if (pid == 0) {
        sigset_t empty_mask;
        sigemptyset(&empty_mask);
        sigprocmask(SIG_SETMASK, &empty_mask, NULL);
        int devnull = open("/dev/null", O_WRONLY | O_CLOEXEC);
        if (devnull >= 0) {
            dup2(devnull, STDERR_FILENO);
            close(devnull);
        }
        dup2(fds[1], STDOUT_FILENO);
        close(fds[0]);
        close(fds[1]);
        execvp(argv[0], (char *const *)argv);
        _exit(127);
    }
    close(fds[1]);

    size_t pos = 0;
    if (out && cap > 0) out[0] = '\0';
    uint64_t deadline_ns = artery_sys_monotonic_ns() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 250) * 1000000ULL;
    for (;;) {
        uint64_t now_ns = artery_sys_monotonic_ns();
        if (now_ns >= deadline_ns) {
            kill(pid, SIGKILL);
            break;
        }
        int rem_ms = (int)((deadline_ns - now_ns) / 1000000ULL);
        if (rem_ms < 1) rem_ms = 1;
        struct pollfd pfd = { .fd = fds[0], .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, rem_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pr == 0) {
            kill(pid, SIGKILL);
            break;
        }
        if (pfd.revents & (POLLIN | POLLHUP | POLLERR)) {
            char tmp[256];
            ssize_t n = read(fds[0], tmp, sizeof(tmp));
            if (n > 0) {
                if (out && cap > 1 && pos < cap - 1) {
                    size_t take = (size_t)n;
                    if (take > cap - 1 - pos) take = cap - 1 - pos;
                    memcpy(out + pos, tmp, take);
                    pos += take;
                    out[pos] = '\0';
                }
                continue;
            }
            if (n == 0) break;
            if (errno == EAGAIN || errno == EWOULDBLOCK) continue;
            if (errno == EINTR) continue;
            break;
        }
    }
    close(fds[0]);
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    if (WIFEXITED(status) && WEXITSTATUS(status) == 0) {
        return 0;
    }
    return -EIO;
}

static void read_wpctl_volume(const char *node, double *out_vol, int *out_muted) {
    *out_vol = -1.0;
    *out_muted = 0;
    const char *argv[] = { "wpctl", "get-volume", node, NULL };
    char buf[256];
    if (run_cmd_capture_timeout(argv, buf, sizeof(buf), 250) != 0) {
        return;
    }
    const char *vp = strstr(buf, "Volume:");
    if (!vp) return;
    double v = strtod(vp + 7, NULL);
    if (v >= 0.0) {
        *out_vol = v;
    }
    if (strstr(buf, "[MUTED]") != NULL) {
        *out_muted = 1;
    }
}

static double sample_cpu_pct(void) {
    static int s_has_prev = 0;
    static uint64_t s_prev_total = 0;
    static uint64_t s_prev_idle = 0;

    FILE *f = fopen("/proc/stat", "r");
    if (!f) return -1.0;
    char line[512];
    int ok = (fgets(line, sizeof(line), f) != NULL);
    fclose(f);
    if (!ok) return -1.0;

    unsigned long long user = 0, nice = 0, sys = 0, idle = 0, iowait = 0, irq = 0, softirq = 0, steal = 0;
    int parsed = sscanf(line, "cpu %llu %llu %llu %llu %llu %llu %llu %llu",
                        &user, &nice, &sys, &idle, &iowait, &irq, &softirq, &steal);
    if (parsed < 4) return -1.0;

    uint64_t idle_all = (uint64_t)idle + (uint64_t)iowait;
    uint64_t total = (uint64_t)user + (uint64_t)nice + (uint64_t)sys + idle_all
                     + (uint64_t)irq + (uint64_t)softirq + (uint64_t)steal;
    if (!s_has_prev) {
        s_has_prev = 1;
        s_prev_total = total;
        s_prev_idle = idle_all;
        return -1.0;
    }
    uint64_t dt = (total >= s_prev_total) ? (total - s_prev_total) : 0;
    uint64_t di = (idle_all >= s_prev_idle) ? (idle_all - s_prev_idle) : 0;
    s_prev_total = total;
    s_prev_idle = idle_all;
    if (dt == 0) return 0.0;
    uint64_t busy = (dt >= di) ? (dt - di) : 0;
    double pct = (double)busy * 100.0 / (double)dt;
    if (pct < 0.0) pct = 0.0;
    if (pct > 100.0) pct = 100.0;
    return pct;
}

static void sample_meminfo(double *out_pct, double *out_used_mib, double *out_total_mib) {
    *out_pct = -1.0;
    *out_used_mib = 0.0;
    *out_total_mib = 0.0;
    FILE *f = fopen("/proc/meminfo", "r");
    if (!f) return;
    unsigned long long mem_total = 0, mem_avail = 0, mem_free = 0;
    int have_avail = 0;
    char line[256];
    while (fgets(line, sizeof(line), f)) {
        unsigned long long val = 0;
        if (sscanf(line, "MemTotal: %llu kB", &val) == 1) {
            mem_total = val;
        } else if (sscanf(line, "MemAvailable: %llu kB", &val) == 1) {
            mem_avail = val;
            have_avail = 1;
        } else if (sscanf(line, "MemFree: %llu kB", &val) == 1) {
            mem_free = val;
        }
    }
    fclose(f);
    if (mem_total == 0) return;
    unsigned long long avail = have_avail ? mem_avail : mem_free;
    unsigned long long used = (mem_total >= avail) ? (mem_total - avail) : 0;
    *out_pct = (double)used * 100.0 / (double)mem_total;
    *out_used_mib = (double)used / 1024.0;
    *out_total_mib = (double)mem_total / 1024.0;
}

static void sample_loadavg(double *out_1m, double *out_5m, double *out_15m) {
    *out_1m = 0.0;
    *out_5m = 0.0;
    *out_15m = 0.0;
    FILE *f = fopen("/proc/loadavg", "r");
    if (!f) return;
    char line[128];
    if (fgets(line, sizeof(line), f)) {
        (void)sscanf(line, "%lf %lf %lf", out_1m, out_5m, out_15m);
    }
    fclose(f);
}

static void sample_net_rates(double *out_rx, double *out_tx) {
    static int s_has_prev = 0;
    static uint64_t s_prev_rx = 0;
    static uint64_t s_prev_tx = 0;
    static uint64_t s_prev_ns = 0;

    *out_rx = 0.0;
    *out_tx = 0.0;
    FILE *f = fopen("/proc/net/dev", "r");
    if (!f) return;
    char line[512];
    int line_no = 0;
    uint64_t sum_rx = 0, sum_tx = 0;
    while (fgets(line, sizeof(line), f)) {
        line_no++;
        if (line_no <= 2) continue;
        char *colon = strchr(line, ':');
        if (!colon) continue;
        *colon = '\0';
        char *iface = line;
        while (*iface == ' ' || *iface == '\t') iface++;
        char *end = iface + strlen(iface);
        while (end > iface && (end[-1] == ' ' || end[-1] == '\t')) *--end = '\0';
        if (strcmp(iface, "lo") == 0 || iface[0] == '\0') continue;
        unsigned long long rx = 0, tx = 0, d = 0;
        if (sscanf(colon + 1, "%llu %llu %llu %llu %llu %llu %llu %llu %llu",
                   &rx, &d, &d, &d, &d, &d, &d, &d, &tx) == 9) {
            sum_rx += (uint64_t)rx;
            sum_tx += (uint64_t)tx;
        }
    }
    fclose(f);

    uint64_t now_ns = artery_sys_monotonic_ns();
    if (s_has_prev && now_ns > s_prev_ns) {
        double dt = (double)(now_ns - s_prev_ns) / 1000000000.0;
        if (dt > 0.0) {
            *out_rx = (sum_rx >= s_prev_rx) ? (double)(sum_rx - s_prev_rx) / dt : 0.0;
            *out_tx = (sum_tx >= s_prev_tx) ? (double)(sum_tx - s_prev_tx) / dt : 0.0;
        }
    }
    s_prev_rx = sum_rx;
    s_prev_tx = sum_tx;
    s_prev_ns = now_ns;
    s_has_prev = 1;
}

int32_t artery_sys_sample_status(uint8_t *out_buf, size_t out_cap) {
    if (!out_buf || out_cap < 32) return -EINVAL;

    double cpu = sample_cpu_pct();
    double mem_pct = -1.0, mem_used_mib = 0.0, mem_total_mib = 0.0;
    sample_meminfo(&mem_pct, &mem_used_mib, &mem_total_mib);
    double load1 = 0.0, load5 = 0.0, load15 = 0.0;
    sample_loadavg(&load1, &load5, &load15);
    double net_rx = 0.0, net_tx = 0.0;
    sample_net_rates(&net_rx, &net_tx);

    struct stat st_root;
    struct statvfs vfs_root;
    int have_root = (stat("/", &st_root) == 0 && statvfs("/", &vfs_root) == 0);
    long long root_free = -1;
    long long root_total = -1;
    double root_used_pct = 0.0;
    if (have_root) {
        unsigned long long tot = (unsigned long long)vfs_root.f_blocks * (unsigned long long)vfs_root.f_frsize;
        unsigned long long avail = (unsigned long long)vfs_root.f_bavail * (unsigned long long)vfs_root.f_frsize;
        root_free = (long long)avail;
        root_total = (long long)tot;
        root_used_pct = tot > 0 ? (double)(tot - avail) * 100.0 / (double)tot : 0.0;
    }

    struct stat st_games;
    struct statvfs vfs_games;
    int have_games = (have_root && stat("/games", &st_games) == 0
                      && st_games.st_dev != st_root.st_dev
                      && statvfs("/games", &vfs_games) == 0);
    long long games_free = 0;
    long long games_total = 0;
    double games_used_pct = 0.0;
    if (have_games) {
        unsigned long long tot = (unsigned long long)vfs_games.f_blocks * (unsigned long long)vfs_games.f_frsize;
        unsigned long long avail = (unsigned long long)vfs_games.f_bavail * (unsigned long long)vfs_games.f_frsize;
        games_free = (long long)avail;
        games_total = (long long)tot;
        games_used_pct = tot > 0 ? (double)(tot - avail) * 100.0 / (double)tot : 0.0;
    }

    double vol = -1.0, mic_vol = -1.0;
    int muted = 0, mic_muted = 0;
    read_wpctl_volume("@DEFAULT_AUDIO_SINK@", &vol, &muted);
    read_wpctl_volume("@DEFAULT_AUDIO_SOURCE@", &mic_vol, &mic_muted);

    char *dst = (char *)out_buf;
    size_t pos = 0;
    int w = snprintf(
        dst + pos, out_cap - pos,
        "{\"type\":\"status.update\",\"cpu\":%.1f,\"memory\":%.1f,"
        "\"memory_used_mib\":%.1f,\"memory_total_mib\":%.1f,"
        "\"load\":%.2f,\"load_5m\":%.2f,\"load_15m\":%.2f,"
        "\"net_rx\":%.0f,\"net_tx\":%.0f,"
        "\"disk_free\":%lld,\"disk_total\":%lld,\"disks\":[",
        cpu, mem_pct, mem_used_mib, mem_total_mib,
        load1, load5, load15, net_rx, net_tx,
        root_free, root_total
    );
    if (w < 0 || (size_t)w >= out_cap - pos) return -ENOSPC;
    pos += (size_t)w;

    if (have_root) {
        w = snprintf(dst + pos, out_cap - pos,
                     "{\"path\":\"/\",\"used_pct\":%.1f,\"free\":%lld,\"total\":%lld}",
                     root_used_pct, root_free, root_total);
        if (w < 0 || (size_t)w >= out_cap - pos) return -ENOSPC;
        pos += (size_t)w;
    }
    if (have_games) {
        w = snprintf(dst + pos, out_cap - pos,
                     "%s{\"path\":\"/games\",\"used_pct\":%.1f,\"free\":%lld,\"total\":%lld}",
                     have_root ? "," : "", games_used_pct, games_free, games_total);
        if (w < 0 || (size_t)w >= out_cap - pos) return -ENOSPC;
        pos += (size_t)w;
    }
    w = snprintf(dst + pos, out_cap - pos, "],\"mounts\":[");
    if (w < 0 || (size_t)w >= out_cap - pos) return -ENOSPC;
    pos += (size_t)w;
    if (have_root) {
        w = snprintf(dst + pos, out_cap - pos,
                     "{\"path\":\"/\",\"free\":%lld,\"total\":%lld}",
                     root_free, root_total);
        if (w < 0 || (size_t)w >= out_cap - pos) return -ENOSPC;
        pos += (size_t)w;
    }
    if (have_games) {
        w = snprintf(dst + pos, out_cap - pos,
                     "%s{\"path\":\"/games\",\"free\":%lld,\"total\":%lld}",
                     have_root ? "," : "", games_free, games_total);
        if (w < 0 || (size_t)w >= out_cap - pos) return -ENOSPC;
        pos += (size_t)w;
    }
    w = snprintf(
        dst + pos, out_cap - pos,
        "],\"volume\":%.2f,\"muted\":%s,\"volume_muted\":%s,"
        "\"mic_volume\":%.2f,\"mic_muted\":%s}",
        vol, muted ? "true" : "false", muted ? "true" : "false",
        mic_vol, mic_muted ? "true" : "false"
    );
    if (w < 0 || (size_t)w >= out_cap - pos) return -ENOSPC;
    pos += (size_t)w;
    return (int32_t)pos;
}

int32_t artery_sys_set_volume(const char *target, int32_t delta_pct, int32_t mute_toggle) {
    if (!target) return -EINVAL;
    const char *node = NULL;
    if (strcmp(target, "sink") == 0) {
        node = "@DEFAULT_AUDIO_SINK@";
    } else if (strcmp(target, "source") == 0 || strcmp(target, "mic") == 0) {
        node = "@DEFAULT_AUDIO_SOURCE@";
    } else {
        return -EINVAL;
    }
    if (mute_toggle != 0) {
        const char *argv[] = { "wpctl", "set-mute", node, "toggle", NULL };
        return run_cmd_capture_timeout(argv, NULL, 0, 500);
    }
    if (delta_pct != 0) {
        int64_t mag = delta_pct < 0 ? -(int64_t)delta_pct : (int64_t)delta_pct;
        if (mag > 100) mag = 100;
        char step[32];
        snprintf(step, sizeof(step), "%lld%%%c", (long long)mag, delta_pct > 0 ? '+' : '-');
        const char *argv[] = { "wpctl", "set-volume", "-l", "1.0", node, step, NULL };
        return run_cmd_capture_timeout(argv, NULL, 0, 500);
    }
    return 0;
}
