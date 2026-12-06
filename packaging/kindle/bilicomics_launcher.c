/* Static ARMv7 musl native launcher and lifecycle supervisor for BiliComics on Kindle.
 *
 * Replaces the multi-process shell fan-out in `launch.sh` with a single static
 * C binary while preserving the exact lock-directory protocol, D-Bus power
 * observer supervision, cover-sleep / wake-calibration guarantees, unified
 * bounded log sink helper, and ext3 app-cache + async hot-pages.v1 readahead.
 */

#define _GNU_SOURCE
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "kindle_dbus.h"
#include "kindle_hot_pages.h"
#include "kindle_launcher.h"
#include "kindle_startup_snapshot.h"

#define LOCK_DIR_DEFAULT "/tmp/bilicomics-launcher.lock"
#define MAX_PAUSED_WM KINDLE_LAUNCHER_MAX_PAUSED_WM
#define MAX_LINE_BYTES 512
#define LIFECYCLE_TIMEOUT_MS 8000ULL
#define READY_TIMEOUT_MS 3000ULL
#define BOUNDED_CMD_TIMEOUT_MS 2000ULL
#define APP_STOP_TIMEOUT_MS 5000ULL
#define PASSCODE_MARKER "/var/local/system/userpasswdenabled"

#define proc_info kindle_proc_info
#define wm_entry kindle_wm_entry

struct launcher {
    char home_dir[PATH_MAX];
    char app_dir[PATH_MAX];
    char data_dir[PATH_MAX];
    char lock_dir[PATH_MAX];
    char cache_dir[PATH_MAX];
    char helper_bin[PATH_MAX];
    char profile[32];
    char firmware[64];

    bool trace_enabled;
    bool lock_owned;
    int event_fd;
    int control_fd;
    int log_launcher_fd;
    int log_app_fd;
    bool log_output_open;
    bool log_closing;

    uint64_t app_generation;
    char launch_token[33];
    char app_phase[24];

    pid_t cache_warm_pid;
    pid_t observer_pid;
    uint64_t observer_birth;
    pid_t log_sink_pid;
    uint64_t log_sink_birth;
    pid_t app_pid;
    int app_status;
    bool app_exited;

    bool display_owned;
    bool statusbar_stopped;
    bool statusbar_quiesced;
    struct wm_entry paused_wm[MAX_PAUSED_WM];
    size_t paused_wm_count;

    bool cover_sleep_supported;
    bool sleep_cover_active;
    uint64_t sleep_cover_sequence;
    bool fb_capability_valid;
    pid_t fb_capability_app;

    uint64_t sleep_generation;
    bool sleep_requested;
    bool wake_pending;
    bool wake_confirmed;
    uint64_t wake_dismiss_generation;
    bool wake_fallback_allowed;
    int wake_fast_probes;
    int wake_normal_probes;
    bool wake_timer_active;
    uint64_t wake_timer_deadline_ms;
    uint64_t wake_probe_seq;

    bool native_mode_pending;
    uint64_t native_mode_seq;
    char native_resume_pres[24];
    char native_epdc_mode[16];
    char native_portrait_dir[16];
    char native_portrait_rot[8];

    uint64_t lifecycle_seq;
    char lifecycle_action[16];
    bool lifecycle_waiting;
    bool lifecycle_signaled;
    uint64_t lifecycle_deadline_ms;
};

static int g_sig_pipe[2] = {-1, -1};
static volatile sig_atomic_t g_lib_cancel_sig = 0;

static void detached_signal_handler(int sig) {
    int saved = errno;
    unsigned char b = (unsigned char)sig;
    if (g_sig_pipe[1] >= 0) {
        ssize_t r = write(g_sig_pipe[1], &b, 1);
        (void)r;
    }
    errno = saved;
}

static void library_signal_handler(int sig) {
    if (!g_lib_cancel_sig) g_lib_cancel_sig = sig;
}

static void fail_msg(const char *msg) {
    fprintf(stderr, "bilicomics: %s\n", msg);
    exit(1);
}

static uint64_t mono_ms(void) { return kindle_monotonic_ms(); }

static void sleep_us(unsigned us) { kindle_sleep_us(us); }

static bool join_path(char out[PATH_MAX], const char *a, const char *b) {
    return kindle_join_path(out, a, b);
}

static bool write_all(int fd, const void *buf, size_t len) {
    return kindle_write_all_fd(fd, buf, len);
}

static bool is_regular_no_symlink(const char *path) {
    struct stat st;
    return lstat(path, &st) == 0 && S_ISREG(st.st_mode);
}

static bool is_dir_no_symlink(const char *path) {
    struct stat st;
    return lstat(path, &st) == 0 && S_ISDIR(st.st_mode);
}

static bool read_first_line(const char *path, char *buf, size_t cap) {
    if (!is_regular_no_symlink(path)) return false;
    int fd = open(path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return false;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n <= 0) return false;
    buf[n] = '\0';
    char *nl = strchr(buf, '\n');
    if (nl) *nl = '\0';
    size_t len = strlen(buf);
    if (len > 0 && buf[len - 1] == '\r') buf[len - 1] = '\0';
    return true;
}

static bool write_file_atomic(const char *dir, const char *name, const char *content) {
    char pending[PATH_MAX], target[PATH_MAX];
    if (snprintf(pending, sizeof(pending), "%s/%s.pending", dir, name) >= (int)sizeof(pending)) return false;
    if (snprintf(target, sizeof(target), "%s/%s", dir, name) >= (int)sizeof(target)) return false;
    int fd = open(pending, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (fd < 0) return false;
    bool ok = write_all(fd, content, strlen(content));
    if (close(fd) != 0) ok = false;
    if (!ok || rename(pending, target) != 0) {
        unlink(pending);
        return false;
    }
    return true;
}

static bool write_file_direct(const char *dir, const char *name, const char *content) {
    char target[PATH_MAX];
    if (!join_path(target, dir, name)) return false;
    int fd = open(target, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (fd < 0) return false;
    bool ok = write_all(fd, content, strlen(content));
    if (close(fd) != 0) ok = false;
    return ok;
}

static void unlink_lock_file(const struct launcher *st, const char *name) {
    char path[PATH_MAX];
    if (join_path(path, st->lock_dir, name)) unlink(path);
}

static bool read_proc_stat(pid_t pid, struct proc_info *out) {
    return kindle_read_proc_info(pid, out);
}

static bool owned_session_child(pid_t pid, uint64_t birth, struct proc_info *info_out) {
    if (pid <= 0 || birth == 0) return false;
    struct proc_info info;
    if (!read_proc_stat(pid, &info)) return false;
    if (info.ppid != getpid() || info.birth != birth) return false;
    if (info.pgrp != pid || info.session != pid) return false;
    if (info_out) *info_out = info;
    return true;
}

static void launch_trace(const struct launcher *st, const char *event) {
    if (!st->trace_enabled) return;
    char path[PATH_MAX];
    if (!join_path(path, st->data_dir, "logs/launcher-timing.tsv")) return;
    struct stat sb;
    if (lstat(path, &sb) == 0 && !S_ISREG(sb.st_mode)) return;
    char upbuf[64] = {0};
    int ufd = open("/proc/uptime", O_RDONLY | O_CLOEXEC);
    if (ufd < 0) return;
    ssize_t n = read(ufd, upbuf, sizeof(upbuf) - 1);
    close(ufd);
    if (n <= 0) return;
    char *sp = strchr(upbuf, ' ');
    if (sp) *sp = '\0';
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (fd < 0) return;
    char line[384];
    int len = snprintf(line, sizeof(line),
        "%s\t%s\tpid=%d\tphase=%s\tsleep=%llu\tcapture=%llu\tprobe=%llu\tlifecycle=%llu\tmode=%s\tread_sequence=0\n",
        upbuf, event, (int)getpid(), st->app_phase,
        (unsigned long long)st->sleep_generation,
        (unsigned long long)st->native_mode_seq,
        (unsigned long long)st->wake_probe_seq,
        (unsigned long long)st->lifecycle_seq,
        st->native_epdc_mode[0] ? st->native_epdc_mode : "unknown");
    if (len > 0 && len < (int)sizeof(line)) {
        (void)write_all(fd, line, (size_t)len);
    }
    close(fd);
}

static bool mkdir_p_0700(const char *path) {
    return kindle_mkdir_p(path, 0700) && is_dir_no_symlink(path);
}

static bool find_in_path(const char *cmd, char out[PATH_MAX]) {
    if (strchr(cmd, '/')) {
        if (access(cmd, X_OK) == 0 && strlen(cmd) < PATH_MAX) {
            strcpy(out, cmd);
            return true;
        }
        return false;
    }
    const char *path_env = getenv("PATH");
    if (!path_env || !*path_env) path_env = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    const char *p = path_env;
    while (*p) {
        const char *colon = strchr(p, ':');
        size_t len = colon ? (size_t)(colon - p) : strlen(p);
        if (len > 0 && len + 1 + strlen(cmd) < PATH_MAX) {
            memcpy(out, p, len);
            out[len] = '/';
            strcpy(out + len + 1, cmd);
            if (access(out, X_OK) == 0) return true;
        }
        if (!colon) break;
        p = colon + 1;
    }
    return false;
}

static bool run_cmd_capture(const char *exe, char *const argv[], char *out_buf, size_t out_cap,
                            uint64_t timeout_ms, int *exit_code_out) {
    int pipefd[2];
    if (pipe2(pipefd, O_CLOEXEC) != 0) return false;
    pid_t pid = fork();
    if (pid < 0) {
        close(pipefd[0]);
        close(pipefd[1]);
        return false;
    }
    if (pid == 0) {
        setsid();
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 2);
            if (devnull > 2) close(devnull);
        }
        dup2(pipefd[1], 1);
        close(pipefd[0]);
        close(pipefd[1]);
        execv(exe, argv);
        _exit(127);
    }
    close(pipefd[1]);
    int flags = fcntl(pipefd[0], F_GETFL, 0);
    if (flags >= 0) fcntl(pipefd[0], F_SETFL, flags | O_NONBLOCK);

    size_t used = 0;
    if (out_buf && out_cap > 0) out_buf[0] = '\0';
    uint64_t deadline = mono_ms() + timeout_ms;
    bool eof = false;
    int status = -1;
    bool reaped = false;
    while (!reaped) {
        uint64_t now = mono_ms();
        if (now >= deadline) {
            kill(-pid, SIGKILL);
            kill(pid, SIGKILL);
            waitpid(pid, &status, 0);
            reaped = true;
            close(pipefd[0]);
            return false;
        }
        if (!eof) {
            struct pollfd pfd = { pipefd[0], POLLIN, 0 };
            int wait_ms = (int)(deadline - now);
            if (wait_ms > 50) wait_ms = 50;
            int pr = poll(&pfd, 1, wait_ms);
            if (pr > 0) {
                char tmp[256];
                for (;;) {
                    ssize_t r = read(pipefd[0], tmp, sizeof(tmp));
                    if (r > 0) {
                        if (out_buf && used + 1 < out_cap) {
                            size_t take = (size_t)r;
                            if (take > out_cap - 1 - used) take = out_cap - 1 - used;
                            memcpy(out_buf + used, tmp, take);
                            used += take;
                            out_buf[used] = '\0';
                        }
                    } else if (r == 0) {
                        eof = true;
                        break;
                    } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
                        break;
                    } else if (errno == EINTR) {
                        continue;
                    } else {
                        eof = true;
                        break;
                    }
                }
            }
        } else {
            sleep_us(5000);
        }
        pid_t wr = waitpid(pid, &status, WNOHANG);
        if (wr == pid) reaped = true;
    }
    /* Drain any trailing bytes before closing. */
    if (!eof) {
        char tmp[256];
        ssize_t r;
        while ((r = read(pipefd[0], tmp, sizeof(tmp))) > 0) {
            if (out_buf && used + 1 < out_cap) {
                size_t take = (size_t)r;
                if (take > out_cap - 1 - used) take = out_cap - 1 - used;
                memcpy(out_buf + used, tmp, take);
                used += take;
                out_buf[used] = '\0';
            }
        }
    }
    close(pipefd[0]);
    kill(-pid, SIGKILL);
    if (exit_code_out) {
        *exit_code_out = WIFEXITED(status) ? WEXITSTATUS(status) : 128;
    }
    return WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

static bool parse_firmware_version(char out[64]) {
    const char *path = getenv("BILICOMICS_FIRMWARE_FILE");
    if (!path || !*path) path = "/etc/prettyversion.txt";
    return kindle_parse_prettyversion_file(path, out, 64);
}

static bool check_allowlist(const char *file, const char *profile, const char *firmware) {
    return kindle_check_allowlist_file(file, profile, firmware);
}

static void run_preflight(struct launcher *st) {
    const char *home = getenv("BILICOMICS_HOME");
    if (!home || !*home) home = "/mnt/us/bilicomics";
    if (home[0] != '/' || strlen(home) >= PATH_MAX) fail_msg("BILICOMICS_HOME must be an absolute path.");
    strcpy(st->home_dir, home);
    if (!join_path(st->app_dir, st->home_dir, "app") || !join_path(st->data_dir, st->home_dir, "data")) {
        fail_msg("Configured paths are too long.");
    }
    const char *lock_env = getenv("BILICOMICS_LOCK_DIR");
    if (!lock_env || !*lock_env) lock_env = LOCK_DIR_DEFAULT;
    if (strlen(lock_env) >= PATH_MAX) fail_msg("Lock directory path is too long.");
    strcpy(st->lock_dir, lock_env);

    char exe_path[PATH_MAX], helper_path[PATH_MAX], profile_path[PATH_MAX], allow_path[PATH_MAX];
    if (!join_path(exe_path, st->app_dir, "bilicomics") || !kindle_hp_is_fuse_executable(exe_path)) {
        fail_msg("The application executable is missing.");
    }
    if (!join_path(helper_path, st->app_dir, "kindle-launcher-helper") || !kindle_hp_is_fuse_executable(helper_path)) {
        fail_msg("The launcher helper executable is missing.");
    }
    if (!join_path(profile_path, st->data_dir, "device-profile") ||
        !read_first_line(profile_path, st->profile, sizeof(st->profile))) {
        fail_msg("Configure data/device-profile before launching.");
    }
    if (strcmp(st->profile, "pw5") != 0 && strcmp(st->profile, "pw6") != 0 &&
        strcmp(st->profile, "scribe") != 0 && strcmp(st->profile, "scribe2025") != 0) {
        fail_msg("Unknown configured device profile.");
    }
    if (!join_path(allow_path, st->data_dir, "device-allowlist") || !is_regular_no_symlink(allow_path)) {
        fail_msg("Configure data/device-allowlist before launching.");
    }
    if (!parse_firmware_version(st->firmware)) {
        fail_msg("The firmware version could not be determined.");
    }
    if (!check_allowlist(allow_path, st->profile, st->firmware)) {
        fprintf(stderr, "bilicomics: The configured profile/firmware combination has not been accepted: %s %s.\n",
                st->profile, st->firmware);
        exit(1);
    }

    const char *fb_path = getenv("BILICOMICS_FRAMEBUFFER");
    if (!fb_path || !*fb_path) fb_path = "/dev/fb0";
    struct stat fbst;
    if (stat(fb_path, &fbst) != 0 || !S_ISCHR(fbst.st_mode)) {
        fail_msg("The framebuffer is unavailable.");
    }
    if (access(fb_path, R_OK | W_OK) != 0) {
        fail_msg("Framebuffer read/write access is required.");
    }

    char logs_dir[PATH_MAX], fonts_dir[PATH_MAX];
    if (!join_path(logs_dir, st->data_dir, "logs") || !join_path(fonts_dir, st->data_dir, "fonts") ||
        !mkdir_p_0700(logs_dir) || !mkdir_p_0700(fonts_dir)) {
        fail_msg("Failed to prepare data directories.");
    }

    setenv("BILICOMICS_HOME", st->home_dir, 1);
    setenv("BILICOMICS_APPROVED_PROFILE", st->profile, 1);
    setenv("BILICOMICS_APPROVED_FIRMWARE", st->firmware, 1);
    const char *trace_env = getenv("BILICOMICS_LAUNCH_TRACE");
    st->trace_enabled = (trace_env && strcmp(trace_env, "1") == 0);
}

static bool generate_launch_token(char out[33]) {
    unsigned char raw[16];
    int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;
    size_t got = 0;
    while (got < sizeof(raw)) {
        ssize_t r = read(fd, raw + got, sizeof(raw) - got);
        if (r <= 0) {
            if (r < 0 && errno == EINTR) continue;
            close(fd);
            return false;
        }
        got += (size_t)r;
    }
    close(fd);
    static const char hex[] = "0123456789abcdef";
    for (size_t i = 0; i < 16; i++) {
        out[i * 2] = hex[raw[i] >> 4];
        out[i * 2 + 1] = hex[raw[i] & 0x0f];
    }
    out[32] = '\0';
    return true;
}

static void resolve_cache_and_helper(struct launcher *st) {
    st->cache_dir[0] = '\0';
    const char *env_cache = getenv("BILICOMICS_APP_CACHE_DIR");
    if (env_cache && *env_cache && strlen(env_cache) < PATH_MAX) {
        strcpy(st->cache_dir, env_cache);
    } else if (strcmp(st->home_dir, "/mnt/us/bilicomics") == 0 &&
               is_dir_no_symlink("/var/local") && access("/var/local", W_OK) == 0) {
        strcpy(st->cache_dir, "/var/local/bilicomics-app-cache");
    }

    join_path(st->helper_bin, st->app_dir, "kindle-launcher-helper");
    if (st->cache_dir[0]) {
        char cached_helper[PATH_MAX];
        if (join_path(cached_helper, st->cache_dir, "kindle-launcher-helper") &&
            is_regular_no_symlink(cached_helper) && access(cached_helper, X_OK) == 0) {
            /* Validate size/mtime against source so an upgrade never runs a stale cached helper. */
            struct stat s_src, s_dst;
            if (stat(st->helper_bin, &s_src) == 0 && stat(cached_helper, &s_dst) == 0 &&
                s_src.st_size == s_dst.st_size && s_src.st_mtim.tv_sec == s_dst.st_mtim.tv_sec) {
                strcpy(st->helper_bin, cached_helper);
            }
        }
    }
}

static bool parse_native_capture_line(const char *line, char mode[16], char dir[16], char rot[8],
                                      bool *is_not_active) {
    *is_not_active = false;
    mode[0] = dir[0] = rot[0] = '\0';
    if (strcmp(line, "not-active") == 0) {
        *is_not_active = true;
        return true;
    }
    const char *rest = NULL;
    if (strncmp(line, "ready:Y8:", 9) == 0) {
        strcpy(mode, "Y8");
        rest = line + 9;
    } else if (strncmp(line, "ready:Y8INV:", 12) == 0) {
        strcpy(mode, "Y8INV");
        rest = line + 12;
    } else {
        return false;
    }
    if ((rest[0] == 'U' || rest[0] == 'D') && rest[1] == ':' && rest[2] >= '0' && rest[2] <= '3' && rest[3] == '\0') {
        dir[0] = rest[0];
        dir[1] = '\0';
        rot[0] = rest[2];
        rot[1] = '\0';
        return true;
    }
    if (strncmp(rest, "FIXED:", 6) == 0 && rest[6] >= '0' && rest[6] <= '3' && rest[7] == '\0') {
        strcpy(dir, "FIXED");
        rot[0] = rest[6];
        rot[1] = '\0';
        return true;
    }
    return false;
}

static bool capture_native_display_in_process(struct launcher *st, bool *not_active_out) {
    *not_active_out = false;
    const char *test_sock = getenv("BILICOMICS_TEST_DBUS_SOCKET");
    const char *sock = (test_sock && *test_sock) ? test_sock : KINDLE_DBUS_DEFAULT_SOCKET;
    uint64_t deadline = kindle_dbus_monotonic_ms() + BOUNDED_CMD_TIMEOUT_MS;

    struct kindle_dbus_client dbus;
    memset(&dbus, 0, sizeof(dbus));
    dbus.fd = -1;
    if (!kindle_dbus_connect(&dbus, sock, deadline)) {
        return false;
    }

    const char *dev_input = getenv("BILICOMICS_TEST_DEV_INPUT");
    const char *sysfs_input = getenv("BILICOMICS_TEST_SYSFS_INPUT");
    const char *mock_evdev = getenv("BILICOMICS_TEST_MOCK_EVDEV");
    const char *fb_rot_env = getenv("BILICOMICS_TEST_FB_ROTATE");

    struct kindle_startup_snapshot_opts opts;
    memset(&opts, 0, sizeof(opts));
    opts.profile = st->profile;
    opts.with_cover_sleep = false;
    opts.with_native_theme = true;
    opts.skip_wm_scan = true;
    opts.verify_epdc_stable = true;
    opts.dev_input_root = (dev_input && *dev_input) ? dev_input : NULL;
    opts.sysfs_input_root = (sysfs_input && *sysfs_input) ? sysfs_input : NULL;
    opts.allow_mock_evdev = (mock_evdev && strcmp(mock_evdev, "1") == 0);
    opts.fb_rotate_override = (fb_rot_env && *fb_rot_env) ? atoi(fb_rot_env) : -1;

    struct kindle_startup_snapshot_result snap;
    bool ok = kindle_startup_snapshot_run(&dbus, &opts, deadline, &snap);
    kindle_dbus_close(&dbus);
    if (!ok) {
        return false;
    }
    if (snap.power_active == 0) {
        st->native_epdc_mode[0] = '\0';
        st->native_portrait_dir[0] = '\0';
        st->native_portrait_rot[0] = '\0';
        *not_active_out = true;
        return true;
    }
    if (snap.power_active != 1 || !snap.epdc[0] || !snap.portrait[0]) {
        return false;
    }
    char line[64];
    int n = snprintf(line, sizeof(line), "ready:%s:%s", snap.epdc, snap.portrait);
    if (n <= 0 || n >= (int)sizeof(line)) {
        return false;
    }
    return parse_native_capture_line(line, st->native_epdc_mode, st->native_portrait_dir,
                                     st->native_portrait_rot, not_active_out);
}

static bool capture_native_display_fallback(struct launcher *st, bool *not_active_out) {
    char *argv[] = { st->helper_bin, "--capture-native-display", "--kindle", "--device", st->profile, NULL };
    char out[256];
    int code = -1;
    if (!run_cmd_capture(st->helper_bin, argv, out, sizeof(out), BOUNDED_CMD_TIMEOUT_MS, &code)) {
        return false;
    }
    char *nl = strchr(out, '\n');
    if (!nl || nl[1] != '\0') return false;
    *nl = '\0';
    return parse_native_capture_line(out, st->native_epdc_mode, st->native_portrait_dir,
                                     st->native_portrait_rot, not_active_out);
}

static bool consume_observer_startup_capture(struct launcher *st, bool *not_active_out) {
    char path[PATH_MAX], line[160];
    int n = snprintf(path, sizeof(path), "%s/observer-startup-capture.%llu.%s.%d",
                     st->lock_dir, (unsigned long long)st->app_generation, st->launch_token, (int)st->observer_pid);
    if (n <= 0 || n >= (int)sizeof(path)) return false;
    if (!read_first_line(path, line, sizeof(line))) return false;
    unlink(path);
    return parse_native_capture_line(line, st->native_epdc_mode, st->native_portrait_dir,
                                     st->native_portrait_rot, not_active_out);
}

static bool publish_native_epdc_mode(const struct launcher *st, bool is_resume) {
    const char *mode = st->native_epdc_mode;
    if (is_resume && strcmp(st->native_resume_pres, "framebuffer") == 0) {
        mode = "FRAMEBUFFER";
    }
    if (strcmp(mode, "Y8") != 0 && strcmp(mode, "Y8INV") != 0 &&
        !(is_resume && strcmp(mode, "FRAMEBUFFER") == 0)) {
        return false;
    }
    char rec[160];
    if (is_resume) {
        snprintf(rec, sizeof(rec), "%llu:%s:%llu:%s\n",
                 (unsigned long long)st->app_generation, st->launch_token,
                 (unsigned long long)st->lifecycle_seq, mode);
        return write_file_atomic(st->lock_dir, "resume-native-epdc-mode", rec);
    }
    snprintf(rec, sizeof(rec), "%llu:%s:%s\n",
             (unsigned long long)st->app_generation, st->launch_token, mode);
    return write_file_atomic(st->lock_dir, "native-epdc-mode", rec);
}

static bool publish_native_portrait(const struct launcher *st, bool is_resume) {
    char rec[160];
    if (is_resume) {
        snprintf(rec, sizeof(rec), "%llu:%s:%llu:CALIBRATED\n",
                 (unsigned long long)st->app_generation, st->launch_token,
                 (unsigned long long)st->lifecycle_seq);
        return write_file_atomic(st->lock_dir, "resume-native-portrait-orientation", rec);
    }
    if (!st->native_portrait_dir[0] || !st->native_portrait_rot[0]) return false;
    snprintf(rec, sizeof(rec), "%llu:%s:%s:%s\n",
             (unsigned long long)st->app_generation, st->launch_token,
             st->native_portrait_dir, st->native_portrait_rot);
    return write_file_atomic(st->lock_dir, "native-portrait-orientation", rec);
}

static void pause_window_manager(struct launcher *st) {
    DIR *proc = opendir("/proc");
    if (!proc) return;
    struct dirent *ent;
    while ((ent = readdir(proc)) != NULL && st->paused_wm_count < MAX_PAUSED_WM) {
        if (!isdigit((unsigned char)ent->d_name[0])) continue;
        char *end = NULL;
        long pid_l = strtol(ent->d_name, &end, 10);
        if (!end || *end != '\0' || pid_l <= 1) continue;
        char comm_path[64], comm[64];
        snprintf(comm_path, sizeof(comm_path), "/proc/%ld/comm", pid_l);
        if (!read_first_line(comm_path, comm, sizeof(comm)) || strcmp(comm, "awesome") != 0) continue;
        struct proc_info info;
        if (!read_proc_stat((pid_t)pid_l, &info)) continue;
        if (info.state == 'T' || info.state == 't') continue;
        if (kill((pid_t)pid_l, SIGSTOP) == 0) {
            struct proc_info after;
            uint64_t birth = (read_proc_stat((pid_t)pid_l, &after) && after.birth == info.birth) ? info.birth : 0;
            st->paused_wm[st->paused_wm_count].pid = (pid_t)pid_l;
            st->paused_wm[st->paused_wm_count].birth = birth;
            st->paused_wm_count++;
            launch_trace(st, "awesome_paused");
        }
    }
    closedir(proc);
}

static void take_display(struct launcher *st, bool framebuffer_first) {
    if (st->display_owned) return;
    st->display_owned = true;
    launch_trace(st, "native_take_begin");
    if (framebuffer_first) pause_window_manager(st);

    char status_bin[PATH_MAX], stop_bin[PATH_MAX], start_bin[PATH_MAX];
    if (find_in_path("status", status_bin) && find_in_path("stop", stop_bin) && find_in_path("start", start_bin)) {
        char out[256];
        char *st_argv[] = { status_bin, "statusbar", NULL };
        if (run_cmd_capture(status_bin, st_argv, out, sizeof(out), BOUNDED_CMD_TIMEOUT_MS, NULL)) {
            if (strstr(out, "start/running")) {
                char stop_out[256];
                char *sp_argv[] = { stop_bin, "statusbar", NULL };
                if (run_cmd_capture(stop_bin, sp_argv, stop_out, sizeof(stop_out), BOUNDED_CMD_TIMEOUT_MS, NULL)) {
                    st->statusbar_stopped = true;
                    if (strstr(stop_out, "stop/waiting")) {
                        st->statusbar_quiesced = true;
                    } else if (run_cmd_capture(status_bin, st_argv, out, sizeof(out), BOUNDED_CMD_TIMEOUT_MS, NULL) &&
                               strstr(out, "stop/waiting")) {
                        st->statusbar_quiesced = true;
                    }
                }
            } else if (strstr(out, "stop/waiting")) {
                st->statusbar_quiesced = true;
            }
        }
    }

    if (!framebuffer_first) pause_window_manager(st);
    launch_trace(st, "native_take_done");
}

static void release_display(struct launcher *st) {
    if (!st->display_owned) return;
    for (size_t i = 0; i < st->paused_wm_count; i++) {
        kill(st->paused_wm[i].pid, SIGCONT);
    }
    st->paused_wm_count = 0;
    if (st->statusbar_stopped) {
        char start_bin[PATH_MAX];
        if (find_in_path("start", start_bin)) {
            char *argv[] = { start_bin, "statusbar", NULL };
            (void)run_cmd_capture(start_bin, argv, NULL, 0, BOUNDED_CMD_TIMEOUT_MS, NULL);
        }
    }
    st->statusbar_stopped = false;
    st->statusbar_quiesced = false;
    char xrefresh_bin[PATH_MAX];
    if (find_in_path("xrefresh", xrefresh_bin)) {
        char *argv[] = { xrefresh_bin, NULL };
        (void)run_cmd_capture(xrefresh_bin, argv, NULL, 0, BOUNDED_CMD_TIMEOUT_MS, NULL);
    }
    st->display_owned = false;
    launch_trace(st, "native_released");
}

static bool launch_log_sinks(struct launcher *st) {
    unlink_lock_file(st, "log-launcher-ready");
    unlink_lock_file(st, "log-launcher-ready.pending");
    unlink_lock_file(st, "log-application-ready");
    unlink_lock_file(st, "log-application-ready.pending");
    char logs_dir[PATH_MAX], header[64];
    if (!join_path(logs_dir, st->data_dir, "logs")) return false;
    snprintf(header, sizeof(header), "%llu:%s", (unsigned long long)st->app_generation, st->launch_token);
    pid_t pid = fork();
    if (pid < 0) return false;
    if (pid == 0) {
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 1);
            dup2(devnull, 2);
            if (devnull > 2) close(devnull);
        }
        char *argv[] = { st->helper_bin, "--serve-logs", st->lock_dir, logs_dir, header, NULL };
        execv(st->helper_bin, argv);
        _exit(127);
    }
    st->log_sink_pid = pid;
    st->log_sink_birth = 0;
    return true;
}

static bool launch_observer(struct launcher *st) {
    char events_path[PATH_MAX], control_path[PATH_MAX];
    if (!join_path(events_path, st->lock_dir, "power-events") ||
        !join_path(control_path, st->lock_dir, "power-control")) {
        return false;
    }
    pid_t pid = fork();
    if (pid < 0) return false;
    if (pid == 0) {
        setsid();
        if (chdir(st->lock_dir) != 0) _exit(97);
        int ev_w = open(events_path, O_WRONLY);
        int ctrl_r = open(control_path, O_RDONLY);
        int devnull = open("/dev/null", O_RDWR);
        if (ev_w < 0 || ctrl_r < 0 || devnull < 0) _exit(97);
        dup2(devnull, 0);
        dup2(ev_w, 1);
        dup2(devnull, 2);
        if (ctrl_r != 3) dup2(ctrl_r, 3);
        if (ev_w > 3) close(ev_w);
        if (ctrl_r > 3) close(ctrl_r);
        if (devnull > 3) close(devnull);
        /* Clear CLOEXEC on fd 3 so kindle-launcher-helper inherits power-control. */
        int fl = fcntl(3, F_GETFD, 0);
        if (fl >= 0) fcntl(3, F_SETFD, fl & ~FD_CLOEXEC);

        char gen_s[32], leader_s[32];
        snprintf(gen_s, sizeof(gen_s), "%llu", (unsigned long long)st->app_generation);
        snprintf(leader_s, sizeof(leader_s), "%d", (int)getpid());
        setenv("BILICOMICS_POWER_RELAY_GENERATION", gen_s, 1);
        setenv("BILICOMICS_POWER_RELAY_TOKEN", st->launch_token, 1);
        setenv("BILICOMICS_POWER_OBSERVER_LEADER", leader_s, 1);
        setenv("BILICOMICS_STARTUP_CAPTURE_PROFILE", st->profile, 1);

        char *argv[] = { st->helper_bin, "--relay-power-events", NULL };
        execv(st->helper_bin, argv);
        _exit(127);
    }
    st->observer_pid = pid;
    struct proc_info info;
    st->observer_birth = (read_proc_stat(pid, &info) && info.ppid == getpid()) ? info.birth : 0;
    char rec[160], pid_s[32];
    snprintf(rec, sizeof(rec), "%llu:%s:%d:%llu\n",
             (unsigned long long)st->app_generation, st->launch_token,
             (int)pid, (unsigned long long)st->observer_birth);
    write_file_atomic(st->lock_dir, "observer-owned", rec);
    snprintf(pid_s, sizeof(pid_s), "%d\n", (int)pid);
    write_file_atomic(st->lock_dir, "observer-relay-pid", pid_s);
    return true;
}

#define HOT_FALLBACK_BYTES (4ULL * 1024ULL * 1024ULL)
#define HOT_SQLITE_BYTES (4ULL * 1024ULL * 1024ULL)
#define HOT_HELPER_BYTES (4ULL * 1024ULL * 1024ULL)

static bool stamp_matches_file(const char *src, const char *dst) {
    struct stat lst;
    struct kindle_hp_stamp a, b;
    if (lstat(dst, &lst) != 0 || !S_ISREG(lst.st_mode)) return false;
    return kindle_hp_stat_file(src, &a) &&
           kindle_hp_stat_file(dst, &b) &&
           kindle_hp_stamp_matches(&a, &b, true);
}

static bool cache_mirror_is_current(const struct launcher *st) {
    char src[PATH_MAX], dst[PATH_MAX];
    if (!join_path(src, st->app_dir, "bilicomics") ||
        !join_path(dst, st->cache_dir, "bilicomics") ||
        !stamp_matches_file(src, dst) || access(dst, X_OK) != 0) {
        return false;
    }
    const char *aux[] = { "bilicomics-launcher", "kindle-launcher-helper" };
    for (size_t i = 0; i < 2; i++) {
        if (join_path(src, st->app_dir, aux[i]) && is_regular_no_symlink(src)) {
            if (!join_path(dst, st->cache_dir, aux[i]) || !stamp_matches_file(src, dst)) {
                return false;
            }
        }
    }
    char src_fonts[PATH_MAX], dst_fonts[PATH_MAX];
    if (join_path(src_fonts, st->home_dir, "assets/fonts") && is_dir_no_symlink(src_fonts)) {
        if (!join_path(dst_fonts, st->cache_dir, "fonts") || !is_dir_no_symlink(dst_fonts)) {
            return false;
        }
    }
    return true;
}

static void run_native_prefetch_child(const struct launcher *st) {
    /* Stay in Best-Effort (BE/4) so nice -5 helper (--serve-logs / --relay-power-events)
     * and foreground bilicomics (both CFQ BE/2) always preempt background readahead
     * while idle eMMC windows still run full 512 KiB sequential bursts. */
    kindle_hp_set_ioprio(KINDLE_HP_IOPRIO_BE4);

    /* 1. Warm the helper binary first so --serve-logs and --relay-power-events
     *    stop faulting randomly on cold start. */
    if (st->helper_bin[0]) {
        (void)kindle_hp_prefetch_prefix(
            st->helper_bin, HOT_HELPER_BYTES, KINDLE_HP_DEFAULT_CHUNK_BYTES, true);
    }

    /* 2. Warm SQLite state database so shelf metadata reads hit RAM. */
    char db_path[PATH_MAX];
    if (join_path(db_path, st->data_dir, "state.sqlite3")) {
        (void)kindle_hp_prefetch_prefix(
            db_path, HOT_SQLITE_BYTES, KINDLE_HP_DEFAULT_CHUNK_BYTES, true);
    }

    /* 3. Warm recorded KHOT0001 hot pages (or 4 MiB prefix fallback) of bilicomics. */
    char exe_path[PATH_MAX], hot_path[PATH_MAX];
    if (join_path(exe_path, st->cache_dir, "bilicomics") &&
        join_path(hot_path, st->cache_dir, "hot-pages.v1")) {
        struct kindle_hp_stamp exe_stamp;
        if (kindle_hp_stat_file(exe_path, &exe_stamp) && exe_stamp.size > 0) {
            struct kindle_hp_run *runs = (struct kindle_hp_run *)malloc(
                KINDLE_HP_MAX_RUNS * sizeof(struct kindle_hp_run));
            struct kindle_hp_run *cold = (struct kindle_hp_run *)malloc(
                KINDLE_HP_MAX_RUNS * sizeof(struct kindle_hp_run));
            if (runs && cold) {
                size_t n_runs = 0;
                if (kindle_hp_load_file(hot_path, &exe_stamp, true, NULL,
                                        runs, KINDLE_HP_MAX_RUNS, &n_runs) &&
                    n_runs > 0) {
                    n_runs = kindle_hp_coalesce_runs(
                        runs, n_runs,
                        KINDLE_HP_DEFAULT_COALESCE_GAP,
                        KINDLE_HP_DEFAULT_MAX_BYTES);
                } else {
                    uint64_t fb = exe_stamp.size < HOT_FALLBACK_BYTES
                                      ? exe_stamp.size
                                      : HOT_FALLBACK_BYTES;
                    runs[0].offset = 0;
                    runs[0].len = (uint32_t)fb;
                    n_runs = (fb > 0) ? 1U : 0U;
                }
                if (n_runs > 0) {
                    size_t n_cold = kindle_hp_filter_non_resident(
                        exe_path, runs, n_runs, cold, KINDLE_HP_MAX_RUNS);
                    if (n_cold > 0) {
                        n_cold = kindle_hp_coalesce_runs(
                            cold, n_cold,
                            KINDLE_HP_DEFAULT_COALESCE_GAP,
                            KINDLE_HP_DEFAULT_MAX_BYTES);
                        (void)kindle_hp_pread_runs(
                            exe_path, cold, n_cold,
                            KINDLE_HP_DEFAULT_CHUNK_BYTES);
                    }
                }
            }
            free(cold);
            free(runs);
        }
    }
    _exit(0);
}

static void launch_cache_warmer(struct launcher *st) {
    if (!st->cache_dir[0]) return;
    char ready_path[PATH_MAX];
    if (!join_path(ready_path, st->lock_dir, "app-cache-exe")) return;

    /* Fast path: when ext3 mirror is already up-to-date, publish readiness
     * immediately in-process and run sequential cold-page prefetch directly in
     * C without cold-loading the 486 KiB Rust helper binary. */
    if (cache_mirror_is_current(st)) {
        char cached_exe[PATH_MAX], line[PATH_MAX + 2];
        if (join_path(cached_exe, st->cache_dir, "bilicomics") &&
            snprintf(line, sizeof(line), "%s\n", cached_exe) < (int)sizeof(line)) {
            write_file_atomic(st->lock_dir, "app-cache-exe", line);
        }
        pid_t pid = fork();
        if (pid == 0) {
            (void)setpriority(PRIO_PROCESS, 0, 0);
            run_native_prefetch_child(st);
        } else if (pid > 0) {
            st->cache_warm_pid = pid;
        }
        return;
    }

    pid_t pid = fork();
    if (pid < 0) return;
    if (pid == 0) {
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 1);
            dup2(devnull, 2);
            if (devnull > 2) close(devnull);
        }
        char *argv[] = { st->helper_bin, "--warm-app-cache", st->home_dir, st->data_dir,
                         st->cache_dir, ready_path, NULL };
        execv(st->helper_bin, argv);
        _exit(127);
    }
    st->cache_warm_pid = pid;
}

static bool log_ready_matches(const struct launcher *st, const char *name) {
    char path[PATH_MAX], line[160], exp_ok[160], exp_disc[160];
    int n = snprintf(path, sizeof(path), "%s/log-%s-ready", st->lock_dir, name);
    if (n <= 0 || n >= (int)sizeof(path)) return false;
    if (!read_first_line(path, line, sizeof(line))) return false;
    snprintf(exp_ok, sizeof(exp_ok), "%llu:%s:%d:ok",
             (unsigned long long)st->app_generation, st->launch_token, (int)st->log_sink_pid);
    snprintf(exp_disc, sizeof(exp_disc), "%llu:%s:%d:discard",
             (unsigned long long)st->app_generation, st->launch_token, (int)st->log_sink_pid);
    return strcmp(line, exp_ok) == 0 || strcmp(line, exp_disc) == 0;
}

static bool publish_log_owned(const struct launcher *st) {
    char rec[160];
    snprintf(rec, sizeof(rec), "%llu:%s:%d:%llu\n",
             (unsigned long long)st->app_generation, st->launch_token,
             (int)st->log_sink_pid, (unsigned long long)st->log_sink_birth);
    return write_file_atomic(st->lock_dir, "log-launcher-owned", rec) &&
           write_file_atomic(st->lock_dir, "log-application-owned", rec);
}

static void cleanup_all(struct launcher *st, int exit_code);

static bool wait_logs_and_observer(struct launcher *st, bool need_observer) {
    uint64_t deadline = mono_ms() + READY_TIMEOUT_MS;
    bool logs_ready = st->log_output_open;
    bool obs_settled = !need_observer;

    char ok_path[PATH_MAX], ok_cover_path[PATH_MAX], fail_path[PATH_MAX];
    int n1 = snprintf(ok_path, sizeof(ok_path), "%s/observer-settled.%llu.%s.%d.ok",
                      st->lock_dir, (unsigned long long)st->app_generation, st->launch_token, (int)st->observer_pid);
    int n2 = snprintf(ok_cover_path, sizeof(ok_cover_path), "%s/observer-settled.%llu.%s.%d.ok-cover",
                      st->lock_dir, (unsigned long long)st->app_generation, st->launch_token, (int)st->observer_pid);
    int n3 = snprintf(fail_path, sizeof(fail_path), "%s/observer-settled.%llu.%s.%d.failed",
                      st->lock_dir, (unsigned long long)st->app_generation, st->launch_token, (int)st->observer_pid);
    if (n1 <= 0 || n1 >= (int)sizeof(ok_path) || n2 <= 0 || n2 >= (int)sizeof(ok_cover_path) ||
        n3 <= 0 || n3 >= (int)sizeof(fail_path)) {
        return false;
    }

    while ((!logs_ready || !obs_settled) && mono_ms() < deadline) {
        /* Check termination signals via self-pipe. */
        struct pollfd sp = { g_sig_pipe[0], POLLIN, 0 };
        if (poll(&sp, 1, 0) > 0) {
            unsigned char sigb;
            ssize_t r = read(g_sig_pipe[0], &sigb, 1);
            if (r == 1 && (sigb == SIGHUP || sigb == SIGINT || sigb == SIGTERM)) {
                cleanup_all(st, 128 + (int)sigb);
            }
        }

        if (!logs_ready) {
            struct proc_info info;
            if (!read_proc_stat(st->log_sink_pid, &info) || info.ppid != getpid() ||
                info.state == 'Z' || info.state == 'X') {
                return false;
            }
            if (st->log_sink_birth == 0) st->log_sink_birth = info.birth;
            if (info.pgrp == st->log_sink_pid && info.session == st->log_sink_pid &&
                log_ready_matches(st, "launcher") && log_ready_matches(st, "application")) {
                if (!publish_log_owned(st)) return false;
                dup2(st->log_launcher_fd, 1);
                dup2(st->log_launcher_fd, 2);
                st->log_output_open = true;
                logs_ready = true;
                launch_trace(st, "startup_logging_ready");
            }
        }

        if (!obs_settled) {
            struct proc_info oinfo;
            if (!read_proc_stat(st->observer_pid, &oinfo) || oinfo.ppid != getpid() ||
                oinfo.state == 'Z' || oinfo.state == 'X') {
                return false;
            }
            if (st->observer_birth == 0) {
                st->observer_birth = oinfo.birth;
                char rec[160];
                snprintf(rec, sizeof(rec), "%llu:%s:%d:%llu\n",
                         (unsigned long long)st->app_generation, st->launch_token,
                         (int)st->observer_pid, (unsigned long long)st->observer_birth);
                write_file_atomic(st->lock_dir, "observer-owned", rec);
            }
            struct stat sb;
            if (lstat(fail_path, &sb) == 0) return false;
            if (lstat(ok_cover_path, &sb) == 0) {
                if (!S_ISDIR(sb.st_mode) || rmdir(ok_cover_path) != 0) return false;
                st->cover_sleep_supported = true;
                obs_settled = true;
            } else if (lstat(ok_path, &sb) == 0) {
                if (!S_ISDIR(sb.st_mode) || rmdir(ok_path) != 0) return false;
                st->cover_sleep_supported = false;
                obs_settled = true;
            }
        }

        if (!logs_ready || !obs_settled) sleep_us(2000);
    }
    return logs_ready && obs_settled;
}

static void stop_log_sink(struct launcher *st) {
    if (st->log_sink_pid <= 0) return;
    pid_t pid = st->log_sink_pid;
    uint64_t birth = st->log_sink_birth;
    if (birth == 0) {
        struct proc_info info;
        if (read_proc_stat(pid, &info) && info.ppid == getpid()) birth = info.birth;
    }
    for (int i = 0; i < 20; i++) {
        struct proc_info info;
        if (!owned_session_child(pid, birth, &info) || info.state == 'Z' || info.state == 'X') break;
        sleep_us(10000);
    }
    struct proc_info info;
    if (owned_session_child(pid, birth, &info)) {
        kill(-pid, SIGKILL);
    } else if (read_proc_stat(pid, &info) && info.ppid == getpid() && (birth == 0 || info.birth == birth)) {
        kill(pid, SIGKILL);
    }
    waitpid(pid, NULL, 0);
    st->log_sink_pid = 0;
    st->log_sink_birth = 0;
}

static bool ensure_log_sink_alive(struct launcher *st) {
    if (!st->log_output_open || st->log_closing) return true;
    struct proc_info info;
    if (owned_session_child(st->log_sink_pid, st->log_sink_birth, &info) &&
        info.state != 'Z' && info.state != 'X') {
        return true;
    }
    stop_log_sink(st);
    st->log_output_open = false;
    return launch_log_sinks(st) && wait_logs_and_observer(st, false);
}

static bool launch_application(struct launcher *st) {
    /* Wait only until ext3 mirror path is atomically published (typically already done -> 0 ms). */
    if (st->cache_warm_pid > 0) {
        char ready_path[PATH_MAX];
        if (join_path(ready_path, st->lock_dir, "app-cache-exe")) {
            uint64_t deadline = mono_ms() + 10000ULL;
            while (!is_regular_no_symlink(ready_path) && mono_ms() < deadline) {
                int wstatus;
                if (waitpid(st->cache_warm_pid, &wstatus, WNOHANG) == st->cache_warm_pid) {
                    st->cache_warm_pid = 0;
                    break;
                }
                sleep_us(2000);
            }
        }
    }

    char exec_bin[PATH_MAX];
    if (!join_path(exec_bin, st->app_dir, "bilicomics")) return false;
    bool using_cache = false;
    if (st->cache_dir[0]) {
        char ready_path[PATH_MAX], expected_exe[PATH_MAX], line[PATH_MAX];
        if (join_path(ready_path, st->lock_dir, "app-cache-exe") &&
            join_path(expected_exe, st->cache_dir, "bilicomics") &&
            read_first_line(ready_path, line, sizeof(line)) &&
            strcmp(line, expected_exe) == 0 &&
            is_regular_no_symlink(expected_exe) && access(expected_exe, X_OK) == 0) {
            strcpy(exec_bin, expected_exe);
            using_cache = true;
        }
    }

    pid_t pid = fork();
    if (pid < 0) return false;
    if (pid == 0) {
        signal(SIGHUP, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        dup2(st->log_app_fd, 1);
        dup2(st->log_app_fd, 2);
        char gen_s[32];
        snprintf(gen_s, sizeof(gen_s), "%llu", (unsigned long long)st->app_generation);
        setenv("BILICOMICS_LIFECYCLE_DIR", st->lock_dir, 1);
        setenv("BILICOMICS_LAUNCH_GENERATION", gen_s, 1);
        setenv("BILICOMICS_LAUNCH_TOKEN", st->launch_token, 1);
        if (using_cache) {
            char font_cache[PATH_MAX];
            join_path(font_cache, st->cache_dir, "fonts");
            setenv("BILICOMICS_APP_CACHE_DIR", st->cache_dir, 1);
            setenv("BILICOMICS_FONT_CACHE_DIR", font_cache, 1);
        }
        char *argv[] = { exec_bin, "--kindle", "--device", st->profile, "--data-dir", st->data_dir, NULL };
        execv(exec_bin, argv);
        _exit(127);
    }
    st->app_pid = pid;
    char pid_s[32];
    snprintf(pid_s, sizeof(pid_s), "%d\n", (int)pid);
    write_file_atomic(st->lock_dir, "application-pid", pid_s);
    strcpy(st->app_phase, "running");
    return true;
}

static bool fb_capability_current(struct launcher *st) {
    if (!st->fb_capability_valid || st->app_pid <= 0) return false;
    char cap_path[PATH_MAX], line[160], exp[160];
    if (!join_path(cap_path, st->lock_dir, "native-output-capability")) return false;
    if (!read_first_line(cap_path, line, sizeof(line))) return false;
    snprintf(exp, sizeof(exp), "%llu:%s:%d:framebuffer8",
             (unsigned long long)st->app_generation, st->launch_token, (int)st->app_pid);
    return strcmp(line, exp) == 0;
}

static void cache_fb_capability(struct launcher *st) {
    st->fb_capability_valid = false;
    if (st->app_pid <= 0) return;
    char cap_path[PATH_MAX], line[160], exp[160];
    if (!join_path(cap_path, st->lock_dir, "native-output-capability")) return;
    if (!read_first_line(cap_path, line, sizeof(line))) return;
    snprintf(exp, sizeof(exp), "%llu:%s:%d:framebuffer8",
             (unsigned long long)st->app_generation, st->launch_token, (int)st->app_pid);
    if (strcmp(line, exp) == 0) {
        st->fb_capability_valid = true;
        st->fb_capability_app = st->app_pid;
        launch_trace(st, "native_capability_framebuffer");
    }
}

static bool cover_sleep_can_own_display(const struct launcher *st) {
    if (!st->cover_sleep_supported || !st->display_owned ||
        !st->statusbar_quiesced || st->paused_wm_count == 0) {
        return false;
    }
    struct stat sb;
    if (lstat(PASSCODE_MARKER, &sb) == 0) return false;
    for (size_t i = 0; i < st->paused_wm_count; i++) {
        struct proc_info info;
        if (st->paused_wm[i].birth == 0 || !read_proc_stat(st->paused_wm[i].pid, &info)) return false;
        if (info.birth != st->paused_wm[i].birth) return false;
        if (info.state != 'T' && info.state != 't') return false;
    }
    return true;
}

static bool sleep_cover_records_match(const struct launcher *st) {
    char exp[160], req_path[PATH_MAX], rdy_path[PATH_MAX], line[160];
    snprintf(exp, sizeof(exp), "%llu:%s:%llu:suspend",
             (unsigned long long)st->app_generation, st->launch_token,
             (unsigned long long)st->sleep_cover_sequence);
    if (!join_path(req_path, st->lock_dir, "sleep-cover-request") ||
        !join_path(rdy_path, st->lock_dir, "sleep-cover-ready")) return false;
    return read_first_line(req_path, line, sizeof(line)) && strcmp(line, exp) == 0 &&
           read_first_line(rdy_path, line, sizeof(line)) && strcmp(line, exp) == 0;
}

static bool cover_wake_power_active(void) {
    const char *test_sock = getenv("BILICOMICS_TEST_DBUS_SOCKET");
    const char *sock = (test_sock && *test_sock) ? test_sock : KINDLE_DBUS_DEFAULT_SOCKET;
    uint64_t deadline = kindle_dbus_monotonic_ms() + BOUNDED_CMD_TIMEOUT_MS;
    struct kindle_dbus_client dbus;
    memset(&dbus, 0, sizeof(dbus));
    dbus.fd = -1;
    if (kindle_dbus_connect(&dbus, sock, deadline)) {
        char state[64];
        size_t len = 0;
        bool ok = kindle_dbus_lipc_get_string(&dbus, "com.lab126.powerd", "state",
                                              true, deadline, state, sizeof(state), &len);
        kindle_dbus_close(&dbus);
        if (ok) return strcmp(state, "active") == 0;
    }

    char lipc_bin[PATH_MAX], out[128];
    if (!find_in_path("lipc-get-prop", lipc_bin)) return false;
    char *argv[] = { lipc_bin, "-s", "com.lab126.powerd", "state", NULL };
    if (!run_cmd_capture(lipc_bin, argv, out, sizeof(out), BOUNDED_CMD_TIMEOUT_MS, NULL)) return false;
    char *nl = strchr(out, '\n');
    if (nl) *nl = '\0';
    return strcmp(out, "active") == 0;
}

static void start_lifecycle_request(struct launcher *st, const char *action) {
    st->lifecycle_seq++;
    strcpy(st->lifecycle_action, action);
    st->lifecycle_waiting = true;
    st->lifecycle_signaled = false;
    st->lifecycle_deadline_ms = mono_ms() + LIFECYCLE_TIMEOUT_MS;
    if (strcmp(action, "resume") == 0) {
        launch_trace(st, "lifecycle_request_resume");
        publish_native_epdc_mode(st, true);
        publish_native_portrait(st, true);
    } else {
        launch_trace(st, "lifecycle_request_suspend");
        unlink_lock_file(st, "resume-native-epdc-mode");
        unlink_lock_file(st, "resume-native-portrait-orientation");
        st->sleep_cover_active = false;
        st->sleep_cover_sequence = st->lifecycle_seq;
        unlink_lock_file(st, "sleep-cover-request");
        unlink_lock_file(st, "sleep-cover-ready");
        if (cover_sleep_can_own_display(st)) {
            char rec[160];
            snprintf(rec, sizeof(rec), "%llu:%s:%llu:suspend\n",
                     (unsigned long long)st->app_generation, st->launch_token,
                     (unsigned long long)st->lifecycle_seq);
            write_file_atomic(st->lock_dir, "sleep-cover-request", rec);
        }
    }
    char req[160];
    snprintf(req, sizeof(req), "%llu:%s:%llu:%s\n",
             (unsigned long long)st->app_generation, st->launch_token,
             (unsigned long long)st->lifecycle_seq, action);
    write_file_atomic(st->lock_dir, "lifecycle-request", req);
}

static void schedule_wake_probe(struct launcher *st, uint64_t delay_ms) {
    if (strcmp(st->app_phase, "sleeping") != 0 || !st->wake_pending || st->native_mode_pending) return;
    if (st->display_owned && !st->sleep_cover_active) return;
    st->wake_probe_seq++;
    st->wake_timer_active = true;
    st->wake_timer_deadline_ms = mono_ms() + delay_ms;
}

static void retry_native_dismissal(struct launcher *st) {
    uint64_t delay_ms = 2000ULL;
    if (st->wake_fast_probes > 0) {
        st->wake_fast_probes--;
        delay_ms = 100ULL;
    } else if (st->wake_normal_probes > 0) {
        st->wake_normal_probes--;
        if (st->wake_normal_probes == 0) {
            fprintf(stderr, "bilicomics: Waiting for native unlock or screen-saver dismissal.\n");
        }
    } else {
        delay_ms = 10000ULL;
    }
    schedule_wake_probe(st, delay_ms);
}

static void send_native_mode_barrier(struct launcher *st) {
    char msg[160];
    int len = snprintf(msg, sizeof(msg), "_bilicomics_native_mode_ready %llu %s %llu %llu\n",
                       (unsigned long long)st->app_generation, st->launch_token,
                       (unsigned long long)st->sleep_generation,
                       (unsigned long long)st->native_mode_seq);
    if (len > 0) (void)write_all(st->control_fd, msg, (size_t)len);
}

static void try_resume_application(struct launcher *st) {
    if (strcmp(st->app_phase, "sleeping") != 0 || !st->wake_pending || st->native_mode_pending) return;
    if (st->sleep_cover_active && st->display_owned) {
        if (!cover_sleep_can_own_display(st) || !fb_capability_current(st) || !sleep_cover_records_match(st)) {
            st->sleep_cover_active = false;
            st->wake_confirmed = false;
            st->wake_dismiss_generation = 0;
            st->wake_fallback_allowed = false;
            release_display(st);
            launch_trace(st, "cover_sleep_fallback");
        } else if (cover_wake_power_active()) {
            st->wake_timer_active = false;
            st->native_mode_seq++;
            st->native_mode_pending = true;
            strcpy(st->native_resume_pres, "framebuffer");
            st->native_epdc_mode[0] = '\0';
            st->wake_confirmed = true;
            launch_trace(st, "cover_wake_barrier");
            send_native_mode_barrier(st);
            return;
        } else {
            launch_trace(st, "cover_wake_inactive");
            retry_native_dismissal(st);
            return;
        }
    }
    if (st->display_owned) return;
    if (st->wake_dismiss_generation != st->sleep_generation && !st->wake_fallback_allowed) {
        if (!st->wake_timer_active) schedule_wake_probe(st, 2000ULL);
        return;
    }
    st->native_mode_seq++;
    st->native_mode_pending = true;
    st->native_resume_pres[0] = '\0';
    if (st->wake_dismiss_generation == st->sleep_generation && fb_capability_current(st)) {
        strcpy(st->native_resume_pres, "framebuffer");
        st->native_epdc_mode[0] = '\0';
        st->wake_confirmed = true;
        launch_trace(st, "wake_framebuffer_barrier");
        send_native_mode_barrier(st);
        return;
    }
    st->wake_timer_active = false;
    strcpy(st->native_resume_pres, "observed");
    launch_trace(st, "wake_sample_begin");
    bool not_active = false;
    bool ok = capture_native_display_in_process(st, &not_active);
    if (!ok) ok = capture_native_display_fallback(st, &not_active);
    if (ok && not_active) {
        launch_trace(st, "wake_sample_inactive");
        st->native_mode_pending = false;
        retry_native_dismissal(st);
        return;
    }
    if (ok) {
        st->wake_confirmed = true;
        launch_trace(st, "wake_sample_ready");
    } else {
        st->native_epdc_mode[0] = '\0';
        launch_trace(st, "wake_sample_unknown");
    }
    send_native_mode_barrier(st);
}

static bool poll_lifecycle_progress(struct launcher *st, bool *timed_out) {
    *timed_out = false;
    if (!st->lifecycle_waiting) return false;
    if (!st->lifecycle_signaled && st->app_pid > 0) {
        char rdy_path[PATH_MAX], line[160], exp[160];
        if (!join_path(rdy_path, st->lock_dir, "lifecycle-ready")) return false;
        snprintf(exp, sizeof(exp), "%llu:%s", (unsigned long long)st->app_generation, st->launch_token);
        if (read_first_line(rdy_path, line, sizeof(line)) && strcmp(line, exp) == 0) {
            int sig = (strcmp(st->lifecycle_action, "suspend") == 0) ? SIGUSR1 : SIGUSR2;
            if (kill(st->app_pid, sig) == 0) {
                st->lifecycle_signaled = true;
                launch_trace(st, strcmp(st->lifecycle_action, "suspend") == 0 ? "signal_suspend" : "signal_resume");
            }
        }
    }
    char ack_path[PATH_MAX], ack_line[160], exp[160], exp_ok[176], exp_err[192];
    if (!join_path(ack_path, st->lock_dir, "lifecycle-ack")) return false;
    snprintf(exp, sizeof(exp), "%llu:%s:%llu:%s",
             (unsigned long long)st->app_generation, st->launch_token,
             (unsigned long long)st->lifecycle_seq, st->lifecycle_action);
    snprintf(exp_ok, sizeof(exp_ok), "%s:ok", exp);
    snprintf(exp_err, sizeof(exp_err), "%s:checkpoint-error", exp);
    if (read_first_line(ack_path, ack_line, sizeof(ack_line)) &&
        (strcmp(ack_line, exp) == 0 || strcmp(ack_line, exp_ok) == 0 || strcmp(ack_line, exp_err) == 0)) {
        st->lifecycle_waiting = false;
        if (strcmp(st->lifecycle_action, "suspend") == 0 && strcmp(st->app_phase, "suspending") == 0) {
            strcpy(st->app_phase, "sleeping");
            cache_fb_capability(st);
            if (cover_sleep_can_own_display(st) && fb_capability_current(st) && sleep_cover_records_match(st)) {
                st->sleep_cover_active = true;
                launch_trace(st, "sleep_cover_retained");
            } else {
                release_display(st);
            }
            if (st->wake_pending) try_resume_application(st);
        } else if (strcmp(st->lifecycle_action, "resume") == 0 && strcmp(st->app_phase, "resuming") == 0) {
            bool pending_sleep = st->sleep_requested;
            strcpy(st->app_phase, "running");
            st->sleep_cover_active = false;
            st->sleep_requested = false;
            st->wake_pending = false;
            st->wake_confirmed = false;
            st->wake_dismiss_generation = 0;
            st->wake_fallback_allowed = false;
            if (pending_sleep) {
                strcpy(st->app_phase, "suspending");
                start_lifecycle_request(st, "suspend");
            }
        }
        return true;
    }
    if (mono_ms() >= st->lifecycle_deadline_ms) {
        st->lifecycle_waiting = false;
        *timed_out = true;
    }
    return false;
}

static void stop_application(struct launcher *st) {
    if (st->app_pid <= 0 || st->app_exited) return;
    kill(st->app_pid, SIGTERM);
    uint64_t deadline = mono_ms() + APP_STOP_TIMEOUT_MS;
    int wstatus = 0;
    while (mono_ms() < deadline) {
        pid_t wr = waitpid(st->app_pid, &wstatus, WNOHANG);
        if (wr == st->app_pid) {
            st->app_exited = true;
            st->app_status = WIFEXITED(wstatus) ? WEXITSTATUS(wstatus) : (128 + WTERMSIG(wstatus));
            st->app_pid = 0;
            return;
        }
        sleep_us(20000);
    }
    kill(st->app_pid, SIGKILL);
    if (waitpid(st->app_pid, &wstatus, 0) == st->app_pid) {
        st->app_exited = true;
        st->app_status = WIFEXITED(wstatus) ? WEXITSTATUS(wstatus) : (128 + WTERMSIG(wstatus));
    }
    st->app_pid = 0;
}

static void cleanup_all(struct launcher *st, int exit_code) {
    signal(SIGHUP, SIG_IGN);
    signal(SIGINT, SIG_IGN);
    signal(SIGTERM, SIG_IGN);
    st->log_closing = true;
    char header[64];
    snprintf(header, sizeof(header), "%llu:%s\n", (unsigned long long)st->app_generation, st->launch_token);
    if (st->lock_owned) write_file_direct(st->lock_dir, "log-stopping", header);

    if (st->cache_warm_pid > 0) {
        kill(st->cache_warm_pid, SIGKILL);
        waitpid(st->cache_warm_pid, NULL, 0);
        st->cache_warm_pid = 0;
    }
    if (st->observer_pid > 0) {
        kill(-st->observer_pid, SIGKILL);
        kill(st->observer_pid, SIGKILL);
        waitpid(st->observer_pid, NULL, 0);
        st->observer_pid = 0;
    }
    stop_application(st);
    release_display(st);

    if (st->event_fd >= 0) { close(st->event_fd); st->event_fd = -1; }
    if (st->control_fd >= 0) { close(st->control_fd); st->control_fd = -1; }
    int devnull = open("/dev/null", O_WRONLY);
    if (devnull >= 0) {
        dup2(devnull, 1);
        dup2(devnull, 2);
        if (devnull > 2) close(devnull);
    }
    if (st->log_launcher_fd >= 0) { close(st->log_launcher_fd); st->log_launcher_fd = -1; }
    if (st->log_app_fd >= 0) { close(st->log_app_fd); st->log_app_fd = -1; }
    st->log_output_open = false;
    stop_log_sink(st);

    if (st->lock_owned) {
        DIR *d = opendir(st->lock_dir);
        if (d) {
            struct dirent *e;
            while ((e = readdir(d)) != NULL) {
                if (strcmp(e->d_name, ".") == 0 || strcmp(e->d_name, "..") == 0) continue;
                char p[PATH_MAX];
                if (join_path(p, st->lock_dir, e->d_name)) {
                    if (unlink(p) != 0) rmdir(p);
                }
            }
            closedir(d);
        }
        rmdir(st->lock_dir);
        st->lock_owned = false;
    }
    if (g_sig_pipe[0] >= 0) close(g_sig_pipe[0]);
    if (g_sig_pipe[1] >= 0) close(g_sig_pipe[1]);
    exit(exit_code);
}

static int run_detached(struct launcher *st) {
    /* Boost launcher startup priority over native background tasks. */
    (void)setpriority(PRIO_PROCESS, 0, -5);

    if (mkdir(st->lock_dir, 0700) != 0) {
        fail_msg("Another launcher owns the display lock.");
    }
    st->lock_owned = true;

    char pid_s[32];
    snprintf(pid_s, sizeof(pid_s), "%d\n", (int)getpid());
    write_file_direct(st->lock_dir, "pid", pid_s);

    if (pipe2(g_sig_pipe, O_NONBLOCK | O_CLOEXEC) != 0) cleanup_all(st, 1);
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = detached_signal_handler;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGHUP, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGCHLD, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);

    st->app_generation = 1;
    strcpy(st->app_phase, "none");
    if (!generate_launch_token(st->launch_token)) cleanup_all(st, 1);

    char nonce_s[40], gen_s[64];
    snprintf(nonce_s, sizeof(nonce_s), "%s\n", st->launch_token);
    snprintf(gen_s, sizeof(gen_s), "%llu:%s\n", (unsigned long long)st->app_generation, st->launch_token);
    write_file_direct(st->lock_dir, "nonce", nonce_s);
    write_file_direct(st->lock_dir, "generation", gen_s);

    char p_ev[PATH_MAX], p_ctrl[PATH_MAX], p_ll[PATH_MAX], p_la[PATH_MAX];
    if (!join_path(p_ev, st->lock_dir, "power-events") ||
        !join_path(p_ctrl, st->lock_dir, "power-control") ||
        !join_path(p_ll, st->lock_dir, "log-launcher-pipe") ||
        !join_path(p_la, st->lock_dir, "log-application-pipe")) {
        cleanup_all(st, 1);
    }
    if (mkfifo(p_ev, 0600) != 0 || mkfifo(p_ctrl, 0600) != 0 ||
        mkfifo(p_ll, 0600) != 0 || mkfifo(p_la, 0600) != 0) {
        cleanup_all(st, 1);
    }
    st->event_fd = open(p_ev, O_RDWR | O_NONBLOCK | O_CLOEXEC);
    st->control_fd = open(p_ctrl, O_RDWR | O_CLOEXEC);
    st->log_launcher_fd = open(p_ll, O_RDWR | O_CLOEXEC);
    st->log_app_fd = open(p_la, O_RDWR | O_CLOEXEC);
    if (st->event_fd < 0 || st->control_fd < 0 || st->log_launcher_fd < 0 || st->log_app_fd < 0) {
        cleanup_all(st, 1);
    }

    resolve_cache_and_helper(st);
    if (!launch_observer(st) || !launch_log_sinks(st)) cleanup_all(st, 1);
    launch_cache_warmer(st);
    if (!wait_logs_and_observer(st, true)) {
        fprintf(stderr, "bilicomics: Startup logging or power event subscription did not complete.\n");
        cleanup_all(st, 1);
    }

    launch_trace(st, "startup_sample_begin");
    bool not_active = false;
    bool cap_ok = capture_native_display_in_process(st, &not_active);
    if (cap_ok) {
        char stale_cap[PATH_MAX];
        int sn = snprintf(stale_cap, sizeof(stale_cap), "%s/observer-startup-capture.%llu.%s.%d",
                          st->lock_dir, (unsigned long long)st->app_generation,
                          st->launch_token, (int)st->observer_pid);
        if (sn > 0 && sn < (int)sizeof(stale_cap)) unlink(stale_cap);
    } else {
        cap_ok = consume_observer_startup_capture(st, &not_active);
        if (!cap_ok) cap_ok = capture_native_display_fallback(st, &not_active);
    }
    if (!cap_ok || not_active || !st->native_epdc_mode[0]) {
        fprintf(stderr, "bilicomics: The native display mode could not be read before startup.\n");
        cleanup_all(st, 1);
    }
    launch_trace(st, "startup_sample_ready");
    if (!publish_native_epdc_mode(st, false) || !publish_native_portrait(st, false)) {
        fprintf(stderr, "bilicomics: The startup display snapshot is unavailable.\n");
        cleanup_all(st, 1);
    }

    char start_msg[128];
    int slen = snprintf(start_msg, sizeof(start_msg), "_bilicomics_start_ready %llu %s\n",
                        (unsigned long long)st->app_generation, st->launch_token);
    if (slen <= 0 || !write_all(st->control_fd, start_msg, (size_t)slen)) cleanup_all(st, 1);

    /* Main event loop multiplexing power-events FIFO, signals, and timers. */
    char ev_buf[2048];
    size_t ev_len = 0;
    int exit_code = 0;
    for (;;) {
        if (!ensure_log_sink_alive(st)) cleanup_all(st, 1);
        int timeout_ms = -1;
        uint64_t now = mono_ms();
        if (st->lifecycle_waiting) {
            timeout_ms = 20;
        }
        if (st->wake_timer_active) {
            int rem = (st->wake_timer_deadline_ms > now) ? (int)(st->wake_timer_deadline_ms - now) : 0;
            if (timeout_ms < 0 || rem < timeout_ms) timeout_ms = rem;
        }
        struct pollfd fds[2] = {
            { st->event_fd, POLLIN, 0 },
            { g_sig_pipe[0], POLLIN, 0 },
        };
        int pr = poll(fds, 2, timeout_ms);
        if (pr < 0 && errno != EINTR) cleanup_all(st, 1);

        if (fds[1].revents & POLLIN) {
            unsigned char sb;
            while (read(g_sig_pipe[0], &sb, 1) == 1) {
                if (sb == SIGHUP || sb == SIGINT || sb == SIGTERM) {
                    cleanup_all(st, 128 + (int)sb);
                }
                if (sb == SIGCHLD) {
                    int wstatus;
                    pid_t dead;
                    while ((dead = waitpid(-1, &wstatus, WNOHANG)) > 0) {
                        if (dead == st->app_pid) {
                            st->app_exited = true;
                            st->app_pid = 0;
                            exit_code = WIFEXITED(wstatus) ? WEXITSTATUS(wstatus) : (128 + WTERMSIG(wstatus));
                            char exrec[96];
                            snprintf(exrec, sizeof(exrec), "%llu:%s:%d\n",
                                     (unsigned long long)st->app_generation, st->launch_token, exit_code);
                            write_file_atomic(st->lock_dir, "application-exit", exrec);
                            cleanup_all(st, exit_code);
                        } else if (dead == st->cache_warm_pid) {
                            st->cache_warm_pid = 0;
                        } else if (dead == st->observer_pid) {
                            st->observer_pid = 0;
                            cleanup_all(st, 1);
                        } else if (dead == st->log_sink_pid) {
                            st->log_sink_pid = 0;
                            st->log_sink_birth = 0;
                        }
                    }
                }
            }
        }

        if (st->lifecycle_waiting) {
            bool timed_out = false;
            poll_lifecycle_progress(st, &timed_out);
            if (timed_out) {
                fprintf(stderr, "bilicomics: Application lifecycle acknowledgement deadline expired.\n");
                cleanup_all(st, 1);
            }
        }

        if (st->wake_timer_active && mono_ms() >= st->wake_timer_deadline_ms) {
            st->wake_timer_active = false;
            st->wake_fallback_allowed = true;
            try_resume_application(st);
        }

        if (fds[0].revents & POLLIN) {
            for (;;) {
                ssize_t r = read(st->event_fd, ev_buf + ev_len, sizeof(ev_buf) - 1 - ev_len);
                if (r > 0) {
                    ev_len += (size_t)r;
                    ev_buf[ev_len] = '\0';
                    char *start = ev_buf;
                    char *nl;
                    while ((nl = strchr(start, '\n')) != NULL) {
                        *nl = '\0';
                        if (strncmp(start, "_bilicomics_start_ready ", 24) == 0) {
                            char expected[128];
                            snprintf(expected, sizeof(expected), "_bilicomics_start_ready %llu %s",
                                     (unsigned long long)st->app_generation, st->launch_token);
                            if (strcmp(start, expected) == 0 && strcmp(st->app_phase, "none") == 0) {
                                if (st->sleep_requested) cleanup_all(st, 1);
                                take_display(st, false);
                                if (!launch_application(st)) cleanup_all(st, 1);
                            }
                        } else if (strncmp(start, "goingToScreenSaver", 18) == 0) {
                            st->sleep_generation++;
                            st->sleep_requested = true;
                            st->wake_pending = false;
                            st->wake_confirmed = false;
                            st->wake_dismiss_generation = 0;
                            st->wake_fallback_allowed = false;
                            st->wake_fast_probes = 0;
                            st->wake_timer_active = false;
                            st->native_mode_pending = false;
                            launch_trace(st, "sleep_event");
                            if (strcmp(st->app_phase, "running") == 0) {
                                strcpy(st->app_phase, "suspending");
                                start_lifecycle_request(st, "suspend");
                            }
                        } else if (strncmp(start, "outOfScreenSaver", 16) == 0) {
                            launch_trace(st, "wake_out");
                            if (strcmp(st->app_phase, "suspending") == 0 ||
                                strcmp(st->app_phase, "sleeping") == 0 ||
                                strcmp(st->app_phase, "resuming") == 0) {
                                if ((strcmp(st->app_phase, "resuming") != 0 || st->sleep_requested) && !st->wake_pending) {
                                    st->wake_pending = true;
                                    st->wake_fallback_allowed = false;
                                    st->wake_fast_probes = 3;
                                    st->wake_normal_probes = 3;
                                    if (st->sleep_cover_active || st->wake_dismiss_generation == st->sleep_generation) {
                                        try_resume_application(st);
                                    } else {
                                        schedule_wake_probe(st, 2000ULL);
                                    }
                                }
                            }
                        } else if (strncmp(start, "exitingScreenSaver", 18) == 0) {
                            launch_trace(st, "wake_exit");
                            if (st->sleep_generation > 0 && st->wake_dismiss_generation != st->sleep_generation &&
                                (strcmp(st->app_phase, "suspending") == 0 ||
                                 strcmp(st->app_phase, "sleeping") == 0 ||
                                 strcmp(st->app_phase, "resuming") == 0)) {
                                st->wake_dismiss_generation = st->sleep_generation;
                                st->wake_confirmed = true;
                                try_resume_application(st);
                            }
                        } else if (strncmp(start, "usbConfigured", 13) == 0) {
                            launch_trace(st, "usb_takeover");
                            cleanup_all(st, 143);
                        } else if (strncmp(start, "_bilicomics_native_mode_ready ", 30) == 0) {
                            char expected[160];
                            snprintf(expected, sizeof(expected), "_bilicomics_native_mode_ready %llu %s %llu %llu",
                                     (unsigned long long)st->app_generation, st->launch_token,
                                     (unsigned long long)st->sleep_generation,
                                     (unsigned long long)st->native_mode_seq);
                            if (strcmp(start, expected) == 0 && st->native_mode_pending &&
                                strcmp(st->app_phase, "sleeping") == 0 && st->wake_pending &&
                                (!st->display_owned || st->sleep_cover_active)) {
                                st->native_mode_pending = false;
                                bool fb_mode = (strcmp(st->native_resume_pres, "framebuffer") == 0);
                                if (st->wake_confirmed) {
                                    if (!st->display_owned) take_display(st, fb_mode);
                                    st->sleep_requested = false;
                                    strcpy(st->app_phase, "resuming");
                                    start_lifecycle_request(st, "resume");
                                } else {
                                    retry_native_dismissal(st);
                                }
                            }
                        } else if (strncmp(start, "_bilicomics_log_sink_exit ", 26) == 0) {
                            stop_log_sink(st);
                            st->log_output_open = false;
                            if (!launch_log_sinks(st) || !wait_logs_and_observer(st, false)) cleanup_all(st, 1);
                        }
                        start = nl + 1;
                    }
                    size_t rem = (size_t)((ev_buf + ev_len) - start);
                    if (rem > 0 && start != ev_buf) memmove(ev_buf, start, rem);
                    ev_len = rem;
                    if (ev_len >= sizeof(ev_buf) - 1) ev_len = 0;
                } else {
                    break;
                }
            }
        }
    }
    return exit_code;
}

static int run_library_admission(struct launcher *st) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = library_signal_handler;
    sigaction(SIGHUP, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);

    pid_t child = fork();
    if (child < 0) fail_msg("Failed to fork detached launcher worker.");
    if (child == 0) {
        setsid();
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 1);
            dup2(devnull, 2);
            if (devnull > 2) close(devnull);
        }
        return run_detached(st);
    }

    bool cancel_sent = false;
    int status = 0;
    for (;;) {
        if (g_lib_cancel_sig && !cancel_sent) {
            char gen_path[PATH_MAX];
            join_path(gen_path, st->lock_dir, "generation");
            if (is_regular_no_symlink(gen_path)) {
                kill(child, SIGTERM);
                cancel_sent = true;
            } else {
                sleep_us(10000);
            }
        }
        pid_t wr = waitpid(child, &status, g_lib_cancel_sig && !cancel_sent ? WNOHANG : 0);
        if (wr == child) break;
        if (wr < 0 && errno != EINTR) break;
    }
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return 1;
}

int main(int argc, char **argv) {
    umask(077);
    struct launcher st;
    memset(&st, 0, sizeof(st));
    st.event_fd = st.control_fd = st.log_launcher_fd = st.log_app_fd = -1;

    bool is_detached = (argc == 2 && strcmp(argv[1], "--detached") == 0);
    bool is_library = (argc == 2 && strcmp(argv[1], "--library") == 0);
    if (argc > 2 || (argc == 2 && !is_detached && !is_library)) {
        fail_msg("Unsupported launcher arguments.");
    }

    run_preflight(&st);
    /* If launched from the ext3 cache mirror and the source launcher changed,
     * transparently re-exec the updated source launcher so upgrades take effect immediately. */
    if (argv[0] && strncmp(argv[0], "/var/local/", 11) == 0) {
        char src_launcher[PATH_MAX];
        struct stat s_src, s_self;
        if (join_path(src_launcher, st.app_dir, "bilicomics-launcher") &&
            stat(src_launcher, &s_src) == 0 && stat(argv[0], &s_self) == 0 &&
            (s_src.st_size != s_self.st_size || s_src.st_mtim.tv_sec != s_self.st_mtim.tv_sec)) {
            execv(src_launcher, argv);
        }
    }
    if (is_detached) return run_detached(&st);
    if (is_library) return run_library_admission(&st);

    /* Default non-blocking admission returns immediately while detached worker takes display. */
    pid_t child = fork();
    if (child < 0) fail_msg("Failed to fork detached launcher worker.");
    if (child == 0) {
        setsid();
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 1);
            dup2(devnull, 2);
            if (devnull > 2) close(devnull);
        }
        return run_detached(&st);
    }
    return 0;
}
