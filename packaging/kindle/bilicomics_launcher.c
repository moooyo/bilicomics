/* Static ARMv7 musl native launcher and lifecycle supervisor for BiliComics on Kindle.
 *
 * Delegates core supervision (dirfd-pinned 0700 lock directory, shared in-process
 * D-Bus power observer + startup snapshot, display ownership, cooperative
 * managed-sleep / cover-sleep / wake-calibration, ext3 multi-file mirror +
 * async KHOT0001 prefetch) to `kindle_supervisor_run()` from `kindle-dev-kit`,
 * while preserving BiliComics-specific preflight, font-cache preparation,
 * admission modes (`--detached` / `--library` / default non-blocking fork),
 * and bounded `kindle-launcher-helper --serve-logs` FIFO log routing.
 */

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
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
#include <unistd.h>

#include "kindle_hot_pages.h"
#include "kindle_launcher.h"
#include "kindle_supervisor_runner.h"

#define LOCK_DIR_DEFAULT "/tmp/bilicomics-launcher.lock"
#define READY_TIMEOUT_MS 3000ULL
#define HOT_FALLBACK_BYTES (4ULL * 1024ULL * 1024ULL)
#define HOT_SQLITE_BYTES (4ULL * 1024ULL * 1024ULL)
#define HOT_HELPER_BYTES (4ULL * 1024ULL * 1024ULL)

struct launcher {
    char home_dir[PATH_MAX];
    char app_dir[PATH_MAX];
    char data_dir[PATH_MAX];
    char lock_dir[PATH_MAX];
    char cache_dir[PATH_MAX];
    char helper_bin[PATH_MAX];
    char allowlist_path[PATH_MAX];
    char firmware_file[PATH_MAX];
    char profile[32];
    char firmware[64];

    char log_pipe_dir[PATH_MAX];
    char log_header[64];
    int log_launcher_fd;
    int log_app_fd;
    pid_t log_sink_pid;
    uint64_t log_sink_birth;
    uint64_t log_sink_next_retry_ms;
};

static volatile sig_atomic_t g_lib_cancel_sig = 0;

static void library_signal_handler(int sig) {
    if (!g_lib_cancel_sig) {
        g_lib_cancel_sig = sig;
    }
}

static void fail_msg(const char *msg) {
    fprintf(stderr, "bilicomics: %s\n", msg);
    exit(1);
}

static bool join_path(char out[PATH_MAX], const char *a, const char *b) {
    return kindle_join_path(out, a, b);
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
    if (!is_regular_no_symlink(path)) {
        return false;
    }
    int fd = open(path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) {
        return false;
    }
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n <= 0) {
        return false;
    }
    buf[n] = '\0';
    char *nl = strchr(buf, '\n');
    if (nl) {
        *nl = '\0';
    }
    size_t len = strlen(buf);
    if (len > 0 && buf[len - 1] == '\r') {
        buf[len - 1] = '\0';
    }
    return true;
}

static bool mkdir_p_0700(const char *path) {
    return kindle_mkdir_p(path, 0700) && is_dir_no_symlink(path);
}

static void remove_dir_contents_and_rmdir(const char *dir_path) {
    if (!dir_path || !dir_path[0]) {
        return;
    }
    DIR *d = opendir(dir_path);
    if (d) {
        struct dirent *e;
        while ((e = readdir(d)) != NULL) {
            if (strcmp(e->d_name, ".") == 0 || strcmp(e->d_name, "..") == 0) {
                continue;
            }
            char p[PATH_MAX];
            if (join_path(p, dir_path, e->d_name)) {
                if (unlink(p) != 0) {
                    (void)rmdir(p);
                }
            }
        }
        closedir(d);
    }
    (void)rmdir(dir_path);
}

static void run_preflight(struct launcher *st) {
    const char *home = getenv("BILICOMICS_HOME");
    if (!home || !*home) {
        home = "/mnt/us/bilicomics";
    }
    if (home[0] != '/' || strlen(home) >= PATH_MAX) {
        fail_msg("BILICOMICS_HOME must be an absolute path.");
    }
    strcpy(st->home_dir, home);
    if (!join_path(st->app_dir, st->home_dir, "app") ||
        !join_path(st->data_dir, st->home_dir, "data")) {
        fail_msg("Configured paths are too long.");
    }

    const char *lock_env = getenv("BILICOMICS_LOCK_DIR");
    if (!lock_env || !*lock_env) {
        lock_env = LOCK_DIR_DEFAULT;
    }
    if (strlen(lock_env) >= PATH_MAX) {
        fail_msg("Lock directory path is too long.");
    }
    strcpy(st->lock_dir, lock_env);

    char exe_path[PATH_MAX], helper_path[PATH_MAX], profile_path[PATH_MAX];
    if (!join_path(exe_path, st->app_dir, "bilicomics") ||
        !kindle_hp_is_fuse_executable(exe_path)) {
        fail_msg("The application executable is missing.");
    }
    if (!join_path(helper_path, st->app_dir, "kindle-launcher-helper") ||
        !kindle_hp_is_fuse_executable(helper_path)) {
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
    if (!join_path(st->allowlist_path, st->data_dir, "device-allowlist") ||
        !is_regular_no_symlink(st->allowlist_path)) {
        fail_msg("Configure data/device-allowlist before launching.");
    }

    const char *fw_env = getenv("BILICOMICS_FIRMWARE_FILE");
    if (!fw_env || !*fw_env) {
        fw_env = "/etc/prettyversion.txt";
    }
    if (strlen(fw_env) >= PATH_MAX) {
        fail_msg("Firmware version file path is too long.");
    }
    strcpy(st->firmware_file, fw_env);

    if (!kindle_parse_prettyversion_file(st->firmware_file, st->firmware, sizeof(st->firmware))) {
        fail_msg("The firmware version could not be determined.");
    }
    if (!kindle_check_allowlist_file(st->allowlist_path, st->profile, st->firmware)) {
        fprintf(stderr,
                "bilicomics: The configured profile/firmware combination has not been accepted: %s %s.\n",
                st->profile, st->firmware);
        exit(1);
    }

    const char *fb_path = getenv("BILICOMICS_FRAMEBUFFER");
    if (!fb_path || !*fb_path) {
        fb_path = "/dev/fb0";
    }
    struct stat fbst;
    if (stat(fb_path, &fbst) != 0 || !S_ISCHR(fbst.st_mode)) {
        fail_msg("The framebuffer is unavailable.");
    }
    if (access(fb_path, R_OK | W_OK) != 0) {
        fail_msg("Framebuffer read/write access is required.");
    }

    char logs_dir[PATH_MAX], fonts_dir[PATH_MAX];
    if (!join_path(logs_dir, st->data_dir, "logs") ||
        !join_path(fonts_dir, st->data_dir, "fonts") ||
        !mkdir_p_0700(logs_dir) || !mkdir_p_0700(fonts_dir)) {
        fail_msg("Failed to prepare data directories.");
    }

    setenv("BILICOMICS_HOME", st->home_dir, 1);
    setenv("BILICOMICS_APPROVED_PROFILE", st->profile, 1);
    setenv("BILICOMICS_APPROVED_FIRMWARE", st->firmware, 1);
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

    (void)join_path(st->helper_bin, st->app_dir, "kindle-launcher-helper");
    if (st->cache_dir[0]) {
        char cached_helper[PATH_MAX];
        if (join_path(cached_helper, st->cache_dir, "kindle-launcher-helper") &&
            is_regular_no_symlink(cached_helper) && access(cached_helper, X_OK) == 0) {
            struct stat s_src, s_dst;
            if (stat(st->helper_bin, &s_src) == 0 && stat(cached_helper, &s_dst) == 0 &&
                s_src.st_size == s_dst.st_size && s_src.st_mtim.tv_sec == s_dst.st_mtim.tv_sec) {
                strcpy(st->helper_bin, cached_helper);
            }
        }
    }
}

static void prepare_font_cache_if_needed(const struct launcher *st) {
    if (!st->cache_dir[0]) {
        return;
    }
    char src_fonts[PATH_MAX], dst_fonts[PATH_MAX];
    if (!join_path(src_fonts, st->home_dir, "assets/fonts") ||
        !is_dir_no_symlink(src_fonts)) {
        return;
    }
    if (!join_path(dst_fonts, st->cache_dir, "fonts")) {
        return;
    }
    if (!is_dir_no_symlink(dst_fonts)) {
        char ready_tmp[PATH_MAX];
        int n = snprintf(ready_tmp, sizeof(ready_tmp), "%s/.warm-ready.%d",
                         st->cache_dir, (int)getpid());
        if (n > 0 && n < (int)sizeof(ready_tmp)) {
            (void)mkdir_p_0700(st->cache_dir);
            pid_t pid = fork();
            if (pid == 0) {
                int devnull = open("/dev/null", O_RDWR);
                if (devnull >= 0) {
                    dup2(devnull, 0);
                    dup2(devnull, 1);
                    dup2(devnull, 2);
                    if (devnull > 2) {
                        close(devnull);
                    }
                }
                char *argv[] = {
                    (char *)st->helper_bin, "--warm-app-cache",
                    (char *)st->home_dir, (char *)st->data_dir,
                    (char *)st->cache_dir, ready_tmp, NULL
                };
                execv(st->helper_bin, argv);
                _exit(127);
            } else if (pid > 0) {
                uint64_t deadline = kindle_monotonic_ms() + 10000ULL;
                while (kindle_monotonic_ms() < deadline) {
                    int wstatus = 0;
                    if (waitpid(pid, &wstatus, WNOHANG) == pid) {
                        break;
                    }
                    kindle_sleep_ms(10U);
                }
                (void)unlink(ready_tmp);
            }
        }
    }
    if (is_dir_no_symlink(dst_fonts)) {
        setenv("BILICOMICS_APP_CACHE_DIR", st->cache_dir, 1);
        setenv("BILICOMICS_FONT_CACHE_DIR", dst_fonts, 1);
    }
}

static bool log_ready_matches(const struct launcher *st, const char *name) {
    char path[PATH_MAX], line[160], exp_ok[160], exp_disc[160];
    int n = snprintf(path, sizeof(path), "%s/log-%s-ready", st->log_pipe_dir, name);
    if (n <= 0 || n >= (int)sizeof(path)) {
        return false;
    }
    if (!read_first_line(path, line, sizeof(line))) {
        return false;
    }
    snprintf(exp_ok, sizeof(exp_ok), "%s:%d:ok", st->log_header, (int)st->log_sink_pid);
    snprintf(exp_disc, sizeof(exp_disc), "%s:%d:discard", st->log_header, (int)st->log_sink_pid);
    return strcmp(line, exp_ok) == 0 || strcmp(line, exp_disc) == 0;
}

static void stop_log_sinks(struct launcher *st) {
    if (st->log_pipe_dir[0] && st->log_header[0]) {
        char stop_line[80];
        snprintf(stop_line, sizeof(stop_line), "%s\n", st->log_header);
        (void)kindle_write_record_atomic(st->log_pipe_dir, "log-stopping", st->log_header);
        (void)stop_line;
    }

    int devnull = open("/dev/null", O_WRONLY);
    if (devnull >= 0) {
        dup2(devnull, 1);
        dup2(devnull, 2);
        if (devnull > 2) {
            close(devnull);
        }
    }

    if (st->log_launcher_fd >= 0) {
        close(st->log_launcher_fd);
        st->log_launcher_fd = -1;
    }
    if (st->log_app_fd >= 0) {
        close(st->log_app_fd);
        st->log_app_fd = -1;
    }

    if (st->log_sink_pid > 0) {
        uint64_t deadline = kindle_monotonic_ms() + 300ULL;
        bool reaped = false;
        while (kindle_monotonic_ms() < deadline) {
            if (waitpid(st->log_sink_pid, NULL, WNOHANG) == st->log_sink_pid) {
                reaped = true;
                break;
            }
            kindle_sleep_ms(10U);
        }
        if (!reaped) {
            (void)kill(-st->log_sink_pid, SIGKILL);
            (void)kill(st->log_sink_pid, SIGKILL);
            (void)waitpid(st->log_sink_pid, NULL, 0);
        }
        st->log_sink_pid = 0;
        st->log_sink_birth = 0;
    }

    if (st->log_pipe_dir[0]) {
        remove_dir_contents_and_rmdir(st->log_pipe_dir);
        st->log_pipe_dir[0] = '\0';
    }
}

static bool spawn_log_sink_helper(struct launcher *st, uint64_t timeout_ms) {
    char logs_dir[PATH_MAX], r_ll[PATH_MAX], r_la[PATH_MAX];
    if (!join_path(logs_dir, st->data_dir, "logs")) {
        return false;
    }
    if (join_path(r_ll, st->log_pipe_dir, "log-launcher-ready")) {
        (void)unlink(r_ll);
    }
    if (join_path(r_la, st->log_pipe_dir, "log-application-ready")) {
        (void)unlink(r_la);
    }

    pid_t pid = fork();
    if (pid < 0) {
        return false;
    }
    if (pid == 0) {
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 1);
            dup2(devnull, 2);
            if (devnull > 2) {
                close(devnull);
            }
        }
        char *argv[] = {
            st->helper_bin, "--serve-logs",
            st->log_pipe_dir, logs_dir, st->log_header, NULL
        };
        execv(st->helper_bin, argv);
        _exit(127);
    }
    st->log_sink_pid = pid;
    st->log_sink_birth = 0;

    uint64_t deadline = kindle_monotonic_ms() + timeout_ms;
    while (kindle_monotonic_ms() < deadline) {
        struct kindle_proc_info info;
        if (!kindle_read_proc_info(pid, &info) || info.ppid != getpid() ||
            info.state == 'Z' || info.state == 'X') {
            (void)waitpid(pid, NULL, WNOHANG);
            st->log_sink_pid = 0;
            st->log_sink_birth = 0;
            return false;
        }
        if (st->log_sink_birth == 0) {
            st->log_sink_birth = info.birth;
        }
        if (log_ready_matches(st, "launcher") && log_ready_matches(st, "application")) {
            return true;
        }
        kindle_sleep_ms(5U);
    }

    (void)kill(-pid, SIGKILL);
    (void)kill(pid, SIGKILL);
    (void)waitpid(pid, NULL, 0);
    st->log_sink_pid = 0;
    st->log_sink_birth = 0;
    return false;
}

static bool start_log_sinks(struct launcher *st) {
    char nonce[33];
    if (!kindle_generate_nonce_hex32(nonce)) {
        return false;
    }
    int n = snprintf(st->log_pipe_dir, sizeof(st->log_pipe_dir), "%s.logs.%d",
                     st->lock_dir, (int)getpid());
    if (n <= 0 || n >= (int)sizeof(st->log_pipe_dir)) {
        st->log_pipe_dir[0] = '\0';
        return false;
    }
    if (mkdir(st->log_pipe_dir, 0700) != 0) {
        st->log_pipe_dir[0] = '\0';
        return false;
    }

    char p_ll[PATH_MAX], p_la[PATH_MAX];
    if (!join_path(p_ll, st->log_pipe_dir, "log-launcher-pipe") ||
        !join_path(p_la, st->log_pipe_dir, "log-application-pipe")) {
        stop_log_sinks(st);
        return false;
    }
    if (mkfifo(p_ll, 0600) != 0 || mkfifo(p_la, 0600) != 0) {
        stop_log_sinks(st);
        return false;
    }
    st->log_launcher_fd = open(p_ll, O_RDWR | O_CLOEXEC);
    st->log_app_fd = open(p_la, O_RDWR | O_CLOEXEC);
    if (st->log_launcher_fd < 0 || st->log_app_fd < 0) {
        stop_log_sinks(st);
        return false;
    }

    snprintf(st->log_header, sizeof(st->log_header), "1:%s", nonce);
    if (!spawn_log_sink_helper(st, READY_TIMEOUT_MS)) {
        stop_log_sinks(st);
        return false;
    }

    /* Route supervisor stdout/stderr to log-launcher-pipe; application output is
     * routed separately to log-application-pipe via cfg.app_stdout_fd / app_stderr_fd. */
    dup2(st->log_launcher_fd, 1);
    dup2(st->log_launcher_fd, 2);
    return true;
}

static void on_supervisor_poll_tick(struct kindle_supervisor_ctx *ctx, void *user_data) {
    (void)ctx;
    struct launcher *st = (struct launcher *)user_data;
    if (!st || !st->log_pipe_dir[0] || st->log_launcher_fd < 0 || st->log_app_fd < 0) {
        return;
    }
    if (st->log_sink_pid > 0) {
        int status = 0;
        pid_t r = waitpid(st->log_sink_pid, &status, WNOHANG);
        if (r == 0) {
            return;
        }
        if (r == st->log_sink_pid || (r < 0 && errno == ECHILD)) {
            st->log_sink_pid = 0;
            st->log_sink_birth = 0;
        }
    }
    if (st->log_sink_pid == 0) {
        uint64_t now = kindle_monotonic_ms();
        if (now < st->log_sink_next_retry_ms) {
            return;
        }
        if (!spawn_log_sink_helper(st, 1000ULL)) {
            st->log_sink_next_retry_ms = kindle_monotonic_ms() + 1000ULL;
        } else {
            st->log_sink_next_retry_ms = 0;
        }
    }
}

static int run_detached(struct launcher *st) {
    /* Boost launcher startup priority over native background tasks. */
    (void)setpriority(PRIO_PROCESS, 0, -5);

    resolve_cache_and_helper(st);
    prepare_font_cache_if_needed(st);
    (void)start_log_sinks(st);

    char src_app[PATH_MAX], src_launcher[PATH_MAX], src_helper[PATH_MAX];
    char cached_exe[PATH_MAX], hot_path[PATH_MAX], db_path[PATH_MAX];
    if (!join_path(src_app, st->app_dir, "bilicomics") ||
        !join_path(src_launcher, st->app_dir, "bilicomics-launcher") ||
        !join_path(src_helper, st->app_dir, "kindle-launcher-helper")) {
        stop_log_sinks(st);
        return 1;
    }

    struct kindle_sup_mirror_file mirror_files[3] = {
        { .src_path = src_app, .dst_leaf = "bilicomics", .mode = 0755, .required = true },
        { .src_path = src_launcher, .dst_leaf = "bilicomics-launcher", .mode = 0755, .required = false },
        { .src_path = src_helper, .dst_leaf = "kindle-launcher-helper", .mode = 0755, .required = false },
    };

    struct kindle_sup_prefetch_plan prefetch_plan;
    memset(&prefetch_plan, 0, sizeof(prefetch_plan));
    bool has_prefetch = false;
    if (st->cache_dir[0] &&
        join_path(cached_exe, st->cache_dir, "bilicomics") &&
        join_path(hot_path, st->cache_dir, "hot-pages.v1")) {
        prefetch_plan.ioprio = KINDLE_HP_IOPRIO_BE4;
        prefetch_plan.filter_non_resident = true;
        prefetch_plan.fallback_prefix_bytes = HOT_FALLBACK_BYTES;
        prefetch_plan.exe_path = cached_exe;
        prefetch_plan.hot_pages_path = hot_path;
        if (st->helper_bin[0]) {
            prefetch_plan.prefixes[prefetch_plan.prefix_count++] = (struct kindle_sup_prefix_item){
                .path = st->helper_bin,
                .max_bytes = HOT_HELPER_BYTES,
                .use_mincore = true,
            };
        }
        if (join_path(db_path, st->data_dir, "state.sqlite3")) {
            prefetch_plan.prefixes[prefetch_plan.prefix_count++] = (struct kindle_sup_prefix_item){
                .path = db_path,
                .max_bytes = HOT_SQLITE_BYTES,
                .use_mincore = true,
            };
        }
        has_prefetch = true;
    }

    char *app_argv[] = {
        src_app, "--kindle", "--device", st->profile, "--data-dir", st->data_dir, NULL
    };

    struct kindle_supervisor_config cfg;
    kindle_supervisor_config_init(&cfg);
    cfg.app_id = "bilicomics";
    cfg.lock_dir = st->lock_dir;
    cfg.exe_path = src_app;
    cfg.app_argv = app_argv;
    cfg.data_dir = st->data_dir;
    cfg.device_profile = st->profile;
    cfg.allowlist_path = st->allowlist_path;
    cfg.prettyversion_path = st->firmware_file;
    if (st->cache_dir[0]) {
        cfg.cache_dir = st->cache_dir;
        cfg.cache_exe_leaf = "bilicomics";
        cfg.mirror_files = mirror_files;
        cfg.mirror_file_count = 3;
    }
    if (has_prefetch) {
        cfg.prefetch_plan = &prefetch_plan;
    }
    cfg.manage_statusbar = true;
    cfg.cover_sleep_enabled = true;
    cfg.verify_epdc_stable = true;
    cfg.park_with_sigstop = true;
    cfg.cold_restart_on_sleep_timeout = true;
    cfg.suspend_timeout_ms = 8000U;
    cfg.cover_suspend_timeout_ms = 10000U;
    cfg.resume_timeout_ms = 8000U;
    cfg.user_data = st;
    if (st->log_app_fd >= 0) {
        cfg.app_stdout_fd = st->log_app_fd;
        cfg.app_stderr_fd = st->log_app_fd;
    }
    cfg.on_poll_tick = on_supervisor_poll_tick;

    const char *test_sock = getenv("BILICOMICS_TEST_DBUS_SOCKET");
    if (test_sock && *test_sock && strcmp(test_sock, "none") != 0) {
        cfg.dbus_socket = test_sock;
    }
    const char *dev_input = getenv("BILICOMICS_TEST_DEV_INPUT");
    if (dev_input && *dev_input) {
        cfg.dev_input_root = dev_input;
    }
    const char *sysfs_input = getenv("BILICOMICS_TEST_SYSFS_INPUT");
    if (sysfs_input && *sysfs_input) {
        cfg.sysfs_input_root = sysfs_input;
    }
    const char *fb_rot_env = getenv("BILICOMICS_TEST_FB_ROTATE");
    if (fb_rot_env && *fb_rot_env) {
        cfg.fb_rotate_override = atoi(fb_rot_env);
    }
    const char *fb_path = getenv("BILICOMICS_FRAMEBUFFER");
    if (fb_path && *fb_path) {
        cfg.fb_path = fb_path;
    }
#ifdef BILICOMICS_NATIVE_LAUNCHER_TEST
    cfg.skip_display_takeover = true;
    cfg.skip_wake_power_check = true;
    cfg.park_with_sigstop = false;
#endif

    int rc = kindle_supervisor_run(&cfg);
    stop_log_sinks(st);
    return rc;
}

static int run_library_admission(struct launcher *st) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = library_signal_handler;
    sigaction(SIGHUP, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);

    pid_t child = fork();
    if (child < 0) {
        fail_msg("Failed to fork detached launcher worker.");
    }
    if (child == 0) {
        setsid();
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 1);
            dup2(devnull, 2);
            if (devnull > 2) {
                close(devnull);
            }
        }
        return run_detached(st);
    }

    bool cancel_sent = false;
    int status = 0;
    for (;;) {
        if (g_lib_cancel_sig && !cancel_sent) {
            char gen_path[PATH_MAX];
            if (join_path(gen_path, st->lock_dir, KINDLE_SUP_REC_GENERATION) &&
                is_regular_no_symlink(gen_path)) {
                kill(child, SIGTERM);
                cancel_sent = true;
            } else {
                kindle_sleep_ms(10U);
            }
        }
        pid_t wr = waitpid(child, &status, g_lib_cancel_sig && !cancel_sent ? WNOHANG : 0);
        if (wr == child) {
            break;
        }
        if (wr < 0 && errno != EINTR) {
            break;
        }
    }
    if (WIFEXITED(status)) {
        return WEXITSTATUS(status);
    }
    if (WIFSIGNALED(status)) {
        return 128 + WTERMSIG(status);
    }
    return 1;
}

int main(int argc, char **argv) {
    umask(077);
    struct launcher st;
    memset(&st, 0, sizeof(st));
    st.log_launcher_fd = -1;
    st.log_app_fd = -1;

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
    if (is_detached) {
        return run_detached(&st);
    }
    if (is_library) {
        return run_library_admission(&st);
    }

    /* Default non-blocking admission returns immediately while detached worker takes display. */
    pid_t child = fork();
    if (child < 0) {
        fail_msg("Failed to fork detached launcher worker.");
    }
    if (child == 0) {
        setsid();
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, 0);
            dup2(devnull, 1);
            dup2(devnull, 2);
            if (devnull > 2) {
                close(devnull);
            }
        }
        return run_detached(&st);
    }
    return 0;
}
