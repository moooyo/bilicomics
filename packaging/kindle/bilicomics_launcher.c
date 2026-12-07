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

#include "kindle_cover_sleep.h"
#include "kindle_dbus.h"
#include "kindle_display_ctl.h"
#include "kindle_hot_pages.h"
#include "kindle_launcher.h"
#include "kindle_power_observer.h"
#include "kindle_startup_snapshot.h"
#include "kindle_supervisor.h"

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
    struct kindle_power_observer power_obs;
    bool use_power_obs;
    bool inproc_native_barrier_pending;
    uint64_t inproc_native_barrier_sleep_gen;
    uint64_t inproc_native_barrier_seq;
    pid_t log_sink_pid;
    uint64_t log_sink_birth;
    pid_t app_pid;
    int app_status;
    bool app_exited;

    struct kindle_display_ctl disp;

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
    if (!content) return false;
    size_t len = strlen(content);
    if (len > 0 && content[len - 1] == '\n') {
        char buf[PATH_MAX];
        if (len >= sizeof(buf)) return false;
        memcpy(buf, content, len - 1);
        buf[len - 1] = '\0';
        return kindle_write_record_atomic(dir, name, buf);
    }
    return kindle_write_record_atomic(dir, name, content);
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
    if (!kindle_read_uptime_str(upbuf, sizeof(upbuf))) return;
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

static bool run_cmd_capture(const char *exe, char *const argv[], char *out_buf, size_t out_cap,
                            uint64_t timeout_ms, int *exit_code_out) {
    int code = -1;
    bool ok = kindle_run_cmd_capture(exe, argv, out_buf, out_cap, (unsigned)timeout_ms, &code);
    if (exit_code_out) *exit_code_out = ok ? code : 128;
    return ok && code == 0;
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
    return kindle_generate_nonce_hex32(out);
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

static const char *resolve_power_dbus_socket(bool *allow_dbus_out) {
    const char *test_sock = getenv("BILICOMICS_TEST_DBUS_SOCKET");
    if (test_sock && *test_sock) {
        if (strcmp(test_sock, "none") == 0) {
            *allow_dbus_out = false;
            return NULL;
        }
        *allow_dbus_out = true;
        return test_sock;
    }
#ifdef BILICOMICS_NATIVE_LAUNCHER_TEST
    *allow_dbus_out = false;
    return NULL;
#else
    *allow_dbus_out = true;
    return NULL;
#endif
}

static bool capture_native_display_in_process(struct launcher *st, bool with_cover_sleep, bool *not_active_out) {
    *not_active_out = false;
    uint64_t deadline = kindle_dbus_monotonic_ms() + BOUNDED_CMD_TIMEOUT_MS;

    struct kindle_dbus_client temp_dbus;
    memset(&temp_dbus, 0, sizeof(temp_dbus));
    temp_dbus.fd = -1;
    struct kindle_dbus_client *dbus = NULL;
    bool own_dbus = false;

    if (st->use_power_obs) {
        dbus = kindle_power_observer_dbus(&st->power_obs);
    }
    if (!dbus) {
        bool allow_dbus = false;
        const char *sock = resolve_power_dbus_socket(&allow_dbus);
        if (!allow_dbus || !kindle_dbus_connect(&temp_dbus, sock, deadline)) {
            return false;
        }
        dbus = &temp_dbus;
        own_dbus = true;
    }

    const char *dev_input = getenv("BILICOMICS_TEST_DEV_INPUT");
    const char *sysfs_input = getenv("BILICOMICS_TEST_SYSFS_INPUT");
    const char *mock_evdev = getenv("BILICOMICS_TEST_MOCK_EVDEV");
    const char *fb_rot_env = getenv("BILICOMICS_TEST_FB_ROTATE");

    struct kindle_startup_snapshot_opts opts;
    memset(&opts, 0, sizeof(opts));
    opts.profile = st->profile;
    opts.with_cover_sleep = with_cover_sleep;
    opts.with_native_theme = true;
    opts.skip_wm_scan = true;
    opts.verify_epdc_stable = true;
    opts.dev_input_root = (dev_input && *dev_input) ? dev_input : NULL;
    opts.sysfs_input_root = (sysfs_input && *sysfs_input) ? sysfs_input : NULL;
    opts.allow_mock_evdev = (mock_evdev && strcmp(mock_evdev, "1") == 0);
    opts.fb_rotate_override = (fb_rot_env && *fb_rot_env) ? atoi(fb_rot_env) : -1;

    struct kindle_startup_snapshot_result snap;
    bool ok = kindle_startup_snapshot_run(dbus, &opts, deadline, &snap);
    if (own_dbus) {
        kindle_dbus_close(&temp_dbus);
    }
    if (!ok) {
        return false;
    }
    if (with_cover_sleep && snap.cover_sleep >= 0) {
        st->cover_sleep_supported = (snap.cover_sleep == 1);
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
    size_t before = st->disp.wm_list.count;
    (void)kindle_display_pause_wm_comm(&st->disp, "awesome", false);
    if (st->disp.wm_list.count > before) {
        launch_trace(st, "awesome_paused");
    }
}

static void take_display(struct launcher *st, bool framebuffer_first) {
    if (st->disp.display_owned) return;
    st->disp.display_owned = true;
    launch_trace(st, "native_take_begin");
    if (framebuffer_first) pause_window_manager(st);
    (void)kindle_display_statusbar_quiesce(&st->disp, NULL, BOUNDED_CMD_TIMEOUT_MS, false, true);
    if (!framebuffer_first) pause_window_manager(st);
    launch_trace(st, "native_take_done");
}

static void release_display(struct launcher *st) {
    if (!st->disp.display_owned) return;
    (void)kindle_display_resume_wm(&st->disp);
    (void)kindle_display_statusbar_restore(&st->disp, BOUNDED_CMD_TIMEOUT_MS);
    (void)kindle_display_xrefresh(NULL, BOUNDED_CMD_TIMEOUT_MS);
    st->disp.display_owned = false;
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

static bool cache_mirror_is_current(const struct launcher *st) {
    char src_app[PATH_MAX], src_launcher[PATH_MAX], src_helper[PATH_MAX];
    if (!join_path(src_app, st->app_dir, "bilicomics") ||
        !join_path(src_launcher, st->app_dir, "bilicomics-launcher") ||
        !join_path(src_helper, st->app_dir, "kindle-launcher-helper")) {
        return false;
    }
    struct kindle_sup_mirror_file files[3] = {
        { .src_path = src_app, .dst_leaf = "bilicomics", .mode = 0755, .required = true },
        { .src_path = src_launcher, .dst_leaf = "bilicomics-launcher", .mode = 0755, .required = false },
        { .src_path = src_helper, .dst_leaf = "kindle-launcher-helper", .mode = 0755, .required = false },
    };
    if (!kindle_sup_cache_is_current(st->cache_dir, files, 3)) {
        return false;
    }
    char src_fonts[PATH_MAX], dst_fonts[PATH_MAX];
    if (join_path(src_fonts, st->home_dir, "assets/fonts") && is_dir_no_symlink(src_fonts)) {
        if (!join_path(dst_fonts, st->cache_dir, "fonts") || !is_dir_no_symlink(dst_fonts)) {
            return false;
        }
    }
    return true;
}

static pid_t spawn_native_prefetch_child(const struct launcher *st) {
    char db_path[PATH_MAX], exe_path[PATH_MAX], hot_path[PATH_MAX];
    struct kindle_sup_prefetch_plan plan;
    memset(&plan, 0, sizeof(plan));
    plan.ioprio = KINDLE_HP_IOPRIO_BE4;
    plan.filter_non_resident = true;
    plan.fallback_prefix_bytes = HOT_FALLBACK_BYTES;

    if (st->helper_bin[0]) {
        plan.prefixes[plan.prefix_count++] = (struct kindle_sup_prefix_item){
            .path = st->helper_bin, .max_bytes = HOT_HELPER_BYTES, .use_mincore = true
        };
    }
    if (join_path(db_path, st->data_dir, "state.sqlite3")) {
        plan.prefixes[plan.prefix_count++] = (struct kindle_sup_prefix_item){
            .path = db_path, .max_bytes = HOT_SQLITE_BYTES, .use_mincore = true
        };
    }
    if (join_path(exe_path, st->cache_dir, "bilicomics")) {
        plan.exe_path = exe_path;
    }
    if (join_path(hot_path, st->cache_dir, "hot-pages.v1")) {
        plan.hot_pages_path = hot_path;
    }
    return kindle_sup_prefetch_spawn(&plan);
}

static void launch_cache_warmer(struct launcher *st) {
    if (!st->cache_dir[0]) return;
    char ready_path[PATH_MAX];
    if (!join_path(ready_path, st->lock_dir, "app-cache-exe")) return;

    /* Fast path: when ext3 mirror is already up-to-date, publish readiness
     * immediately in-process and run sequential cold-page prefetch via shared
     * `kindle_sup_prefetch_spawn` without cold-loading the Rust helper binary. */
    if (cache_mirror_is_current(st)) {
        char cached_exe[PATH_MAX], line[PATH_MAX + 2];
        if (join_path(cached_exe, st->cache_dir, "bilicomics") &&
            snprintf(line, sizeof(line), "%s\n", cached_exe) < (int)sizeof(line)) {
            write_file_atomic(st->lock_dir, "app-cache-exe", line);
        }
        pid_t pid = spawn_native_prefetch_child(st);
        if (pid > 0) st->cache_warm_pid = pid;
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
    return kindle_cover_sleep_can_own_display(st->cover_sleep_supported, &st->disp, PASSCODE_MARKER);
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

static bool cover_wake_power_active(struct launcher *st) {
    if (st->use_power_obs) {
        struct kindle_dbus_client *dbus = kindle_power_observer_dbus(&st->power_obs);
        if (dbus) {
            uint64_t deadline = kindle_dbus_monotonic_ms() + BOUNDED_CMD_TIMEOUT_MS;
            char val[64] = {0};
            size_t len = 0;
            if (kindle_dbus_lipc_get_string(dbus, "com.lab126.powerd", "state",
                                            true, deadline, val, sizeof(val), &len)) {
                return strcmp(val, "active") == 0;
            }
        }
    }
    return kindle_cover_wake_power_is_active(
        getenv("BILICOMICS_TEST_DBUS_SOCKET"), BOUNDED_CMD_TIMEOUT_MS, true);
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
    if (st->disp.display_owned && !st->sleep_cover_active) return;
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
    if (st->use_power_obs) {
        st->inproc_native_barrier_pending = true;
        st->inproc_native_barrier_sleep_gen = st->sleep_generation;
        st->inproc_native_barrier_seq = st->native_mode_seq;
        return;
    }
    char msg[160];
    int len = snprintf(msg, sizeof(msg), "_bilicomics_native_mode_ready %llu %s %llu %llu\n",
                       (unsigned long long)st->app_generation, st->launch_token,
                       (unsigned long long)st->sleep_generation,
                       (unsigned long long)st->native_mode_seq);
    if (len > 0) (void)write_all(st->control_fd, msg, (size_t)len);
}

static void try_resume_application(struct launcher *st) {
    if (strcmp(st->app_phase, "sleeping") != 0 || !st->wake_pending || st->native_mode_pending) return;
    if (st->sleep_cover_active && st->disp.display_owned) {
        if (!cover_sleep_can_own_display(st) || !fb_capability_current(st) || !sleep_cover_records_match(st)) {
            st->sleep_cover_active = false;
            st->wake_confirmed = false;
            st->wake_dismiss_generation = 0;
            st->wake_fallback_allowed = false;
            release_display(st);
            launch_trace(st, "cover_sleep_fallback");
        } else if (cover_wake_power_active(st)) {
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
    if (st->disp.display_owned) return;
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
    bool ok = capture_native_display_in_process(st, false, &not_active);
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
    if (st->use_power_obs) {
        kindle_power_observer_close(&st->power_obs);
        st->use_power_obs = false;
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

static void handle_start_ready_barrier(struct launcher *st) {
    if (strcmp(st->app_phase, "none") != 0) return;
    if (st->sleep_requested) cleanup_all(st, 1);
    take_display(st, false);
    if (!launch_application(st)) cleanup_all(st, 1);
}

static void handle_native_mode_ready_barrier(struct launcher *st) {
    if (!st->native_mode_pending || strcmp(st->app_phase, "sleeping") != 0 ||
        !st->wake_pending || (st->disp.display_owned && !st->sleep_cover_active)) {
        return;
    }
    st->native_mode_pending = false;
    bool fb_mode = (strcmp(st->native_resume_pres, "framebuffer") == 0);
    if (st->wake_confirmed) {
        if (!st->disp.display_owned) take_display(st, fb_mode);
        st->sleep_requested = false;
        strcpy(st->app_phase, "resuming");
        start_lifecycle_request(st, "resume");
    } else {
        retry_native_dismissal(st);
    }
}

static void handle_power_event(struct launcher *st, enum kindle_power_event ev) {
    switch (ev) {
    case KINDLE_POWER_EVENT_GOING_TO_SCREEN_SAVER:
        st->sleep_generation++;
        st->sleep_requested = true;
        st->wake_pending = false;
        st->wake_confirmed = false;
        st->wake_dismiss_generation = 0;
        st->wake_fallback_allowed = false;
        st->wake_fast_probes = 0;
        st->wake_timer_active = false;
        st->native_mode_pending = false;
        st->inproc_native_barrier_pending = false;
        launch_trace(st, "sleep_event");
        if (strcmp(st->app_phase, "running") == 0) {
            strcpy(st->app_phase, "suspending");
            start_lifecycle_request(st, "suspend");
        }
        break;
    case KINDLE_POWER_EVENT_OUT_OF_SCREEN_SAVER:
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
        break;
    case KINDLE_POWER_EVENT_EXITING_SCREEN_SAVER:
        launch_trace(st, "wake_exit");
        if (st->sleep_generation > 0 && st->wake_dismiss_generation != st->sleep_generation &&
            (strcmp(st->app_phase, "suspending") == 0 ||
             strcmp(st->app_phase, "sleeping") == 0 ||
             strcmp(st->app_phase, "resuming") == 0)) {
            st->wake_dismiss_generation = st->sleep_generation;
            st->wake_confirmed = true;
            try_resume_application(st);
        }
        break;
    case KINDLE_POWER_EVENT_USB_CONFIGURED:
        launch_trace(st, "usb_takeover");
        cleanup_all(st, 143);
        break;
    case KINDLE_POWER_EVENT_WAKEUP_FROM_SUSPEND:
    case KINDLE_POWER_EVENT_NONE:
        break;
    }
}

static void drain_in_process_power_events(struct launcher *st) {
    if (!st->use_power_obs) return;
    for (;;) {
        enum kindle_power_event ev = KINDLE_POWER_EVENT_NONE;
        int r = kindle_power_observer_poll(&st->power_obs, 0, &ev);
        if (r == 1) {
            handle_power_event(st, ev);
        } else if (r < 0) {
            fprintf(stderr, "bilicomics: Power event observation ended unexpectedly.\n");
            cleanup_all(st, 1);
        } else {
            break;
        }
    }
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
    if (!launch_log_sinks(st)) cleanup_all(st, 1);
    launch_cache_warmer(st);

    bool allow_dbus = false;
    const char *dbus_sock = resolve_power_dbus_socket(&allow_dbus);
    if (allow_dbus) {
        uint64_t obs_deadline = kindle_dbus_monotonic_ms() + BOUNDED_CMD_TIMEOUT_MS;
        if (kindle_power_observer_connect(&st->power_obs, dbus_sock,
                                          KINDLE_POWER_MASK_ALL, obs_deadline)) {
            st->use_power_obs = true;
        }
    }
    if (!st->use_power_obs) {
        if (!launch_observer(st)) cleanup_all(st, 1);
    }
    if (!wait_logs_and_observer(st, !st->use_power_obs)) {
        fprintf(stderr, "bilicomics: Startup logging or power event subscription did not complete.\n");
        cleanup_all(st, 1);
    }

    launch_trace(st, "startup_sample_begin");
    bool not_active = false;
    bool cap_ok = capture_native_display_in_process(st, st->use_power_obs, &not_active);
    if (cap_ok) {
        if (st->observer_pid > 0) {
            char stale_cap[PATH_MAX];
            int sn = snprintf(stale_cap, sizeof(stale_cap), "%s/observer-startup-capture.%llu.%s.%d",
                              st->lock_dir, (unsigned long long)st->app_generation,
                              st->launch_token, (int)st->observer_pid);
            if (sn > 0 && sn < (int)sizeof(stale_cap)) unlink(stale_cap);
        }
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

    if (st->use_power_obs) {
        drain_in_process_power_events(st);
        handle_start_ready_barrier(st);
    } else {
        char start_msg[128];
        int slen = snprintf(start_msg, sizeof(start_msg), "_bilicomics_start_ready %llu %s\n",
                            (unsigned long long)st->app_generation, st->launch_token);
        if (slen <= 0 || !write_all(st->control_fd, start_msg, (size_t)slen)) cleanup_all(st, 1);
    }

    /* Main event loop multiplexing power-events FIFO, in-process D-Bus observer, signals, and timers. */
    char ev_buf[2048];
    size_t ev_len = 0;
    int exit_code = 0;
    for (;;) {
        if (!ensure_log_sink_alive(st)) cleanup_all(st, 1);
        if (st->use_power_obs && kindle_power_observer_has_queued(&st->power_obs)) {
            drain_in_process_power_events(st);
        }
        if (st->use_power_obs && st->inproc_native_barrier_pending) {
            drain_in_process_power_events(st);
            bool barrier_valid = st->inproc_native_barrier_pending &&
                                 st->inproc_native_barrier_sleep_gen == st->sleep_generation &&
                                 st->inproc_native_barrier_seq == st->native_mode_seq;
            st->inproc_native_barrier_pending = false;
            if (barrier_valid) {
                handle_native_mode_ready_barrier(st);
            }
        }
        int timeout_ms = -1;
        uint64_t now = mono_ms();
        if (st->lifecycle_waiting) {
            timeout_ms = 20;
        }
        if (st->wake_timer_active) {
            int rem = (st->wake_timer_deadline_ms > now) ? (int)(st->wake_timer_deadline_ms - now) : 0;
            if (timeout_ms < 0 || rem < timeout_ms) timeout_ms = rem;
        }
        struct pollfd fds[3];
        nfds_t nfds = 0;
        fds[nfds++] = (struct pollfd){ st->event_fd, POLLIN, 0 };
        fds[nfds++] = (struct pollfd){ g_sig_pipe[0], POLLIN, 0 };
        int idx_dbus = -1;
        if (st->use_power_obs) {
            int dfd = kindle_power_observer_fd(&st->power_obs);
            if (dfd >= 0) {
                idx_dbus = (int)nfds;
                fds[nfds++] = (struct pollfd){ dfd, POLLIN, 0 };
            }
        }
        int pr = poll(fds, nfds, timeout_ms);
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

        if (idx_dbus >= 0 && (fds[idx_dbus].revents & (POLLIN | POLLHUP | POLLERR))) {
            drain_in_process_power_events(st);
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
                            if (strcmp(start, expected) == 0) {
                                handle_start_ready_barrier(st);
                            }
                        } else if (strncmp(start, "goingToScreenSaver", 18) == 0) {
                            handle_power_event(st, KINDLE_POWER_EVENT_GOING_TO_SCREEN_SAVER);
                        } else if (strncmp(start, "outOfScreenSaver", 16) == 0) {
                            handle_power_event(st, KINDLE_POWER_EVENT_OUT_OF_SCREEN_SAVER);
                        } else if (strncmp(start, "exitingScreenSaver", 18) == 0) {
                            handle_power_event(st, KINDLE_POWER_EVENT_EXITING_SCREEN_SAVER);
                        } else if (strncmp(start, "usbConfigured", 13) == 0) {
                            handle_power_event(st, KINDLE_POWER_EVENT_USB_CONFIGURED);
                        } else if (strncmp(start, "_bilicomics_native_mode_ready ", 30) == 0) {
                            char expected[160];
                            snprintf(expected, sizeof(expected), "_bilicomics_native_mode_ready %llu %s %llu %llu",
                                     (unsigned long long)st->app_generation, st->launch_token,
                                     (unsigned long long)st->sleep_generation,
                                     (unsigned long long)st->native_mode_seq);
                            if (strcmp(start, expected) == 0) {
                                handle_native_mode_ready_barrier(st);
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
    kindle_power_observer_init(&st.power_obs);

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
