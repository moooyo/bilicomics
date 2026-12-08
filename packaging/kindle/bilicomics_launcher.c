/* Static ARMv7 musl native launcher and lifecycle supervisor for BiliComics on Kindle.
 *
 * Delegates single-instance locking, ext3 cache mirroring, KHOT0001 hot-pages
 * prefetch, shared in-process D-Bus power observer + startup snapshot, KIPC v2
 * SCM_RIGHTS device FD passing (`fb0`, touch, EMR stylus), cover-sleep, and
 * built-in bounded FIFO log rotation directly to `kindle_supervisor_run()`.
 */

#define _POSIX_C_SOURCE 200809L
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#endif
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
#define HOT_SQLITE_BYTES (4ULL * 1024ULL * 1024ULL)
#define LOG_MAX_BYTES_DEFAULT (256U * 1024U)

struct launcher {
    char home_dir[PATH_MAX];
    char app_dir[PATH_MAX];
    char data_dir[PATH_MAX];
    char lock_dir[PATH_MAX];
    char cache_dir[PATH_MAX];
    char allowlist_path[PATH_MAX];
    char firmware_file[PATH_MAX];
    char profile[32];
    char firmware[64];
};

static volatile sig_atomic_t g_lib_cancel_sig = 0;

static void library_signal_handler(int sig) {
    if (!g_lib_cancel_sig) g_lib_cancel_sig = sig;
}

static void fail_msg(const char *msg) {
    fprintf(stderr, "bilicomics: %s\n", msg);
    exit(1);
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

static void run_preflight(struct launcher *st) {
    const char *home = getenv("BILICOMICS_HOME");
    if (!home || !*home) home = "/mnt/us/bilicomics";
    if (home[0] != '/' || strlen(home) >= PATH_MAX) fail_msg("BILICOMICS_HOME must be an absolute path.");
    strcpy(st->home_dir, home);
    if (!kindle_join_path(st->app_dir, st->home_dir, "app") ||
        !kindle_join_path(st->data_dir, st->home_dir, "data")) {
        fail_msg("Configured paths are too long.");
    }

    const char *lock_env = getenv("BILICOMICS_LOCK_DIR");
    if (!lock_env || !*lock_env) lock_env = LOCK_DIR_DEFAULT;
    if (strlen(lock_env) >= PATH_MAX) fail_msg("Lock directory path is too long.");
    strcpy(st->lock_dir, lock_env);

    char exe_path[PATH_MAX], profile_path[PATH_MAX], logs_dir[PATH_MAX];
    if (!kindle_join_path(exe_path, st->app_dir, "bilicomics") ||
        !kindle_hp_is_fuse_executable(exe_path)) {
        fail_msg("The application executable is missing.");
    }
    if (!kindle_join_path(profile_path, st->data_dir, "device-profile") ||
        !read_first_line(profile_path, st->profile, sizeof(st->profile))) {
        fail_msg("Configure data/device-profile before launching.");
    }
    if (strcmp(st->profile, "pw5") != 0 && strcmp(st->profile, "pw6") != 0 &&
        strcmp(st->profile, "scribe") != 0 && strcmp(st->profile, "scribe2025") != 0) {
        fail_msg("Unknown configured device profile.");
    }
    if (!kindle_join_path(st->allowlist_path, st->data_dir, "device-allowlist") ||
        !is_regular_no_symlink(st->allowlist_path)) {
        fail_msg("Configure data/device-allowlist before launching.");
    }

    const char *fw_env = getenv("BILICOMICS_FIRMWARE_FILE");
    if (!fw_env || !*fw_env) fw_env = "/etc/prettyversion.txt";
    if (strlen(fw_env) >= PATH_MAX) fail_msg("Firmware version file path is too long.");
    strcpy(st->firmware_file, fw_env);
    if (!kindle_parse_prettyversion_file(st->firmware_file, st->firmware, sizeof(st->firmware))) {
        fail_msg("The firmware version could not be determined.");
    }
    if (!kindle_check_allowlist_file(st->allowlist_path, st->profile, st->firmware)) {
        fprintf(stderr, "bilicomics: Rejected profile/firmware: %s %s.\n", st->profile, st->firmware);
        exit(1);
    }

    const char *fb_path = getenv("BILICOMICS_FRAMEBUFFER");
    if (!fb_path || !*fb_path) fb_path = "/dev/fb0";
    struct stat fbst;
    if (stat(fb_path, &fbst) != 0 || !S_ISCHR(fbst.st_mode) || access(fb_path, R_OK | W_OK) != 0) {
        fail_msg("Framebuffer read/write access is required.");
    }
    if (!kindle_join_path(logs_dir, st->data_dir, "logs") ||
        !kindle_mkdir_p(logs_dir, 0700) || !is_dir_no_symlink(logs_dir)) {
        fail_msg("Failed to prepare data/logs directory.");
    }

    const char *env_cache = getenv("BILICOMICS_APP_CACHE_DIR");
    if (env_cache && *env_cache && strlen(env_cache) < PATH_MAX) {
        strcpy(st->cache_dir, env_cache);
    } else if (strcmp(st->home_dir, "/mnt/us/bilicomics") == 0 &&
               is_dir_no_symlink("/var/local") && access("/var/local", W_OK) == 0) {
        strcpy(st->cache_dir, "/var/local/bilicomics-app-cache");
    }

    setenv("BILICOMICS_HOME", st->home_dir, 1);
    setenv("BILICOMICS_APPROVED_PROFILE", st->profile, 1);
    setenv("BILICOMICS_APPROVED_FIRMWARE", st->firmware, 1);
    if (st->cache_dir[0]) setenv("BILICOMICS_APP_CACHE_DIR", st->cache_dir, 1);
}

static int run_detached(struct launcher *st) {
    (void)setpriority(PRIO_PROCESS, 0, -5);

    char src_app[PATH_MAX], src_launcher[PATH_MAX], cached_exe[PATH_MAX];
    char hot_path[PATH_MAX], db_path[PATH_MAX], log_file[PATH_MAX];
    if (!kindle_join_path(src_app, st->app_dir, "bilicomics") ||
        !kindle_join_path(src_launcher, st->app_dir, "bilicomics-launcher") ||
        !kindle_join_path(log_file, st->data_dir, "logs/bilicomics.log")) {
        return 1;
    }

    struct kindle_sup_mirror_file mirror_files[2] = {
        { .src_path = src_app, .dst_leaf = "bilicomics", .mode = 0755, .required = true },
        { .src_path = src_launcher, .dst_leaf = "bilicomics-launcher", .mode = 0755, .required = false },
    };

    struct kindle_sup_prefetch_plan prefetch_plan;
    memset(&prefetch_plan, 0, sizeof(prefetch_plan));
    bool has_prefetch = false;
    if (st->cache_dir[0] &&
        kindle_join_path(cached_exe, st->cache_dir, "bilicomics") &&
        kindle_join_path(hot_path, st->cache_dir, "hot-pages.v1")) {
        prefetch_plan.ioprio = KINDLE_HP_IOPRIO_RT0;
        prefetch_plan.filter_non_resident = true;
        prefetch_plan.exe_path = cached_exe;
        prefetch_plan.hot_pages_path = hot_path;
        if (kindle_join_path(db_path, st->data_dir, "state.sqlite3")) {
            prefetch_plan.prefixes[prefetch_plan.prefix_count++] = (struct kindle_sup_prefix_item){
                .path = db_path, .max_bytes = HOT_SQLITE_BYTES, .use_mincore = true,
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
        cfg.mirror_file_count = 2;
    }
    if (has_prefetch) cfg.prefetch_plan = &prefetch_plan;
    cfg.manage_statusbar = true;
    cfg.cover_sleep_enabled = true;
    cfg.verify_epdc_stable = true;
    cfg.park_with_sigstop = true;
    cfg.cold_restart_on_sleep_timeout = true;
    cfg.pass_device_fds = true;
    cfg.log_fifo_path = "/tmp/bilicomics-log.fifo";
    cfg.log_file_path = log_file;
    cfg.log_max_bytes = LOG_MAX_BYTES_DEFAULT;
    cfg.suspend_timeout_ms = 8000U;
    cfg.cover_suspend_timeout_ms = 10000U;
    cfg.resume_timeout_ms = 8000U;

    const char *test_sock = getenv("BILICOMICS_TEST_DBUS_SOCKET");
    if (test_sock && *test_sock && strcmp(test_sock, "none") != 0) cfg.dbus_socket = test_sock;
    const char *dev_input = getenv("BILICOMICS_TEST_DEV_INPUT");
    if (dev_input && *dev_input) cfg.dev_input_root = dev_input;
    const char *sysfs_input = getenv("BILICOMICS_TEST_SYSFS_INPUT");
    if (sysfs_input && *sysfs_input) cfg.sysfs_input_root = sysfs_input;
    const char *fb_rot_env = getenv("BILICOMICS_TEST_FB_ROTATE");
    if (fb_rot_env && *fb_rot_env) cfg.fb_rotate_override = atoi(fb_rot_env);
    const char *fb_path = getenv("BILICOMICS_FRAMEBUFFER");
    if (fb_path && *fb_path) cfg.fb_path = fb_path;
#ifdef BILICOMICS_NATIVE_LAUNCHER_TEST
    cfg.skip_display_takeover = true;
    cfg.skip_wake_power_check = true;
    cfg.park_with_sigstop = false;
#endif
    return kindle_supervisor_run(&cfg);
}

static void redirect_stdio_devnull(void) {
    int devnull = open("/dev/null", O_RDWR);
    if (devnull >= 0) {
        dup2(devnull, 0);
        dup2(devnull, 1);
        dup2(devnull, 2);
        if (devnull > 2) close(devnull);
    }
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
        redirect_stdio_devnull();
        return run_detached(st);
    }

    bool cancel_sent = false;
    int status = 0;
    for (;;) {
        if (g_lib_cancel_sig && !cancel_sent) {
            char gen_path[PATH_MAX];
            if (kindle_join_path(gen_path, st->lock_dir, KINDLE_SUP_REC_GENERATION) &&
                is_regular_no_symlink(gen_path)) {
                kill(child, SIGTERM);
                cancel_sent = true;
            } else {
                kindle_sleep_ms(10U);
            }
        }
        pid_t wr = waitpid(child, &status, g_lib_cancel_sig && !cancel_sent ? WNOHANG : 0);
        if (wr == child || (wr < 0 && errno != EINTR)) break;
    }
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return 1;
}

int main(int argc, char **argv) {
    umask(077);
    struct launcher st;
    memset(&st, 0, sizeof(st));

    bool is_detached = (argc == 2 && strcmp(argv[1], "--detached") == 0);
    bool is_library = (argc == 2 && strcmp(argv[1], "--library") == 0);
    if (argc > 2 || (argc == 2 && !is_detached && !is_library)) {
        fail_msg("Unsupported launcher arguments.");
    }

    run_preflight(&st);
    if (argv[0] && strncmp(argv[0], "/var/local/", 11) == 0) {
        char src_launcher[PATH_MAX];
        struct stat s_src, s_self;
        if (kindle_join_path(src_launcher, st.app_dir, "bilicomics-launcher") &&
            stat(src_launcher, &s_src) == 0 && stat(argv[0], &s_self) == 0 &&
            (s_src.st_size != s_self.st_size || s_src.st_mtime != s_self.st_mtime)) {
            execv(src_launcher, argv);
        }
    }
    if (is_detached) return run_detached(&st);
    if (is_library) return run_library_admission(&st);

    pid_t child = fork();
    if (child < 0) fail_msg("Failed to fork detached launcher worker.");
    if (child == 0) {
        setsid();
        redirect_stdio_devnull();
        return run_detached(&st);
    }
    return 0;
}
