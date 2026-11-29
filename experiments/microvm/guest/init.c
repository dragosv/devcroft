/* SPDX-License-Identifier: Apache-2.0
 * Experimental PID 1 and a bounded, non-shell administrative control protocol.
 * ENABLE_KEEPER adds the actual devcroft keeper as a separately confined child.
 * No host paths or command strings are accepted from the wire.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/fs.h>
#include <linux/landlock.h>
#include <linux/vm_sockets.h>
#include <net/if.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/reboot.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static void fail(const char *what) {
    dprintf(2, "guest: %s: %s\n", what, strerror(errno));
    sync();
    reboot(RB_POWER_OFF);
    for (;;) pause();
}

static int64_t monotonic_ms(void) {
    struct timespec ts = {0};
    if (clock_gettime(CLOCK_MONOTONIC, &ts) < 0) fail("clock_gettime");
    return (int64_t)ts.tv_sec * 1000 + (int64_t)(ts.tv_nsec / 1000000);
}

static void drain_and_finish(int fd) {
    char drain[64];
    (void)shutdown(fd, SHUT_WR);
    while (recv(fd, drain, sizeof(drain), MSG_DONTWAIT) > 0) {}
}

static int terminate_all_children(void) {
    signal(SIGCHLD, SIG_DFL);
    (void)kill(-1, SIGTERM);
    int64_t term_deadline = monotonic_ms() + 500;
    for (;;) {
        while (waitpid(-1, NULL, WNOHANG) > 0) {}
        if (waitpid(-1, NULL, WNOHANG) < 0 && errno == ECHILD) return 1;
        if (monotonic_ms() >= term_deadline) break;
        usleep(10000);
    }
    (void)kill(-1, SIGKILL);
    int64_t kill_deadline = monotonic_ms() + 1000;
    for (;;) {
        while (waitpid(-1, NULL, WNOHANG) > 0) {}
        if (waitpid(-1, NULL, WNOHANG) < 0 && errno == ECHILD) return 1;
        if (monotonic_ms() >= kill_deadline) break;
        usleep(10000);
    }
    while (waitpid(-1, NULL, WNOHANG) > 0) {}
    return waitpid(-1, NULL, WNOHANG) < 0 && errno == ECHILD;
}

static int unmount_verified(const char *target) {
    for (unsigned int i = 0; i < 50; ++i) {
        if (umount(target) == 0) return 1;
        if (errno != EBUSY && errno != EAGAIN && errno != EINTR) break;
        usleep(10000);
    }
    dprintf(2, "guest: umount %s failed: %s\n", target, strerror(errno));
    return 0;
}

#define SHARE_MAX 3
static char share_mounts[SHARE_MAX][513];
static unsigned int share_count;
static int store_prep_mounted;
static int store_nix_mounted;
#ifdef ENABLE_WORKLOAD
static int workspace_disk_mounted;
#endif

static int quiesce_and_unmount(void) {
    if (!terminate_all_children()) {
        dprintf(2, "guest: shutdown child termination incomplete\n");
        return 0;
    }
    sync();
#ifdef ENABLE_AGENT_PROBE
    (void)umount("/etc/hosts");
#endif
    for (unsigned int i = share_count; i > 0; --i)
        if (!unmount_verified(share_mounts[i - 1])) return 0;
    if (store_nix_mounted && !unmount_verified("/nix")) return 0;
    if (store_prep_mounted && !unmount_verified("/prep")) return 0;
#ifdef ENABLE_WORKLOAD
    if (workspace_disk_mounted && !unmount_verified("/workspace")) return 0;
#ifdef ENABLE_ADAPTABLE
    if (!unmount_verified("/private-base")) return 0;
#endif
    if (!unmount_verified("/toolchain")) return 0;
    sync();
    dprintf(2, "guest: shutdown quiesced=1 umount=1\n");
#else
    dprintf(2, "guest: shutdown quiesced=1\n");
#endif
    return 1;
}

static void reap(int unused) {
    (void)unused;
    while (waitpid(-1, NULL, WNOHANG) > 0) {}
}

static void mount_required(const char *type, const char *target) {
    if (mount(type, target, type, MS_NOSUID | MS_NODEV, NULL) < 0) fail(target);
}

/* Host directories the trusted helper shares through virtio-fs, named on the
 * kernel command line as `dcshare=<tag>,<hex host path>,<role>`. Each is
 * mounted at its host path, so paths mean the same on both sides. The
 * command line comes from the confined helper, never from the wire. */
#define SHARE_PATH_MAX 512
static char share_home[SHARE_PATH_MAX + 1];
static char share_temp[SHARE_PATH_MAX + 1];
#ifdef ENABLE_KEEPER
static char env_home[SHARE_PATH_MAX + 8];
static char env_tmpdir[SHARE_PATH_MAX + 8];
static char env_tmp[SHARE_PATH_MAX + 8];
static char env_temp[SHARE_PATH_MAX + 8];
#endif

static int unhex_path(const char *hex, size_t len, char *out) {
    if (len == 0 || len % 2 || len / 2 > SHARE_PATH_MAX) return -1;
    for (size_t i = 0; i < len / 2; ++i) {
        unsigned int byte;
        if (sscanf(hex + 2 * i, "%2x", &byte) != 1 || byte == 0) return -1;
        out[i] = (char)byte;
    }
    out[len / 2] = 0;
    return out[0] == '/' ? 0 : -1;
}

static void mkdir_parents(const char *path) {
    char buf[SHARE_PATH_MAX + 1];
    snprintf(buf, sizeof(buf), "%s", path);
    for (char *p = buf + 1; *p; ++p) {
        if (*p != '/') continue;
        *p = 0;
        if (mkdir(buf, 0755) && errno != EEXIST) fail("share parent");
        *p = '/';
    }
    if (mkdir(buf, 0755) && errno != EEXIST) fail("share mountpoint");
}

static void mount_shares(void) {
    char cmdline[4096];
    int fd = open("/proc/cmdline", O_RDONLY | O_CLOEXEC);
    if (fd < 0) fail("read cmdline");
    ssize_t n = read(fd, cmdline, sizeof(cmdline) - 1);
    close(fd);
    if (n <= 0) fail("read cmdline");
    cmdline[n] = 0;
    char *save = NULL;
    for (char *tok = strtok_r(cmdline, " \n", &save); tok; tok = strtok_r(NULL, " \n", &save)) {
        if (strncmp(tok, "dcshare=", 8)) continue;
        char *tag = tok + 8, *hex = strchr(tag, ',');
        char *role = hex ? strchr(hex + 1, ',') : NULL;
        if (!hex || !role) fail("malformed dcshare");
        *hex++ = 0;
        *role = 0;
        role++;
        char path[SHARE_PATH_MAX + 1];
        if (unhex_path(hex, (size_t)(role - 1 - hex), path)) fail("malformed share path");
        mkdir_parents(path);
        if (share_count == SHARE_MAX) fail("too many shares");
        if (mount(tag, path, "virtiofs", MS_NOSUID | MS_NODEV, NULL)) fail("mount share");
        snprintf(share_mounts[share_count++], sizeof(share_mounts[0]), "%s", path);
        if (!strcmp(role, "home")) snprintf(share_home, sizeof(share_home), "%s", path);
        else if (!strcmp(role, "temp")) snprintf(share_temp, sizeof(share_temp), "%s", path);
        else if (strcmp(role, "workspace")) fail("unknown share role");
        dprintf(1, "guest: share %s mounted at %s\n", role, path);
    }
}

/* A project's Nix store from the trusted helper (`dcstore=` on the kernel
 * command line). In `prep` mode the bundle's preparation image is /dev/vdc
 * (read-only, at /prep) and the project's store disk is /dev/vdd, mounted
 * read-write at /nix so the pinned Nix can fill it. In `run` mode the
 * finished store is /dev/vdc, mounted read-only at /nix. */
static void replace_with_dir(const char *path) {
    struct stat st;
    if (!lstat(path, &st) && S_ISLNK(st.st_mode) && unlink(path)) fail("replace store link");
    if (mkdir(path, 0755) && errno != EEXIST) fail("store mountpoint");
}

static void mount_store(void) {
    char cmdline[4096];
    int fd = open("/proc/cmdline", O_RDONLY | O_CLOEXEC);
    if (fd < 0) fail("read cmdline");
    ssize_t n = read(fd, cmdline, sizeof(cmdline) - 1);
    close(fd);
    if (n <= 0) fail("read cmdline");
    cmdline[n] = 0;
    const char *mode = NULL;
    char *save = NULL;
    for (char *tok = strtok_r(cmdline, " \n", &save); tok; tok = strtok_r(NULL, " \n", &save))
        if (!strncmp(tok, "dcstore=", 8)) mode = tok + 8;
    if (!mode) return;
    replace_with_dir("/nix");
    if (!strcmp(mode, "prep")) {
        replace_with_dir("/prep");
        if (mount("/dev/vdc", "/prep", "ext4", MS_RDONLY | MS_NOSUID | MS_NODEV, NULL))
            fail("mount preparation image");
        store_prep_mounted = 1;
        if (mount("/dev/vdd", "/nix", "ext4", MS_NOSUID | MS_NODEV, NULL))
            fail("mount store for preparation");
    } else if (!strcmp(mode, "run")) {
        if (mount("/dev/vdc", "/nix", "ext4", MS_RDONLY | MS_NOSUID | MS_NODEV, NULL))
            fail("mount project store");
    } else {
        fail("unknown dcstore mode");
    }
    store_nix_mounted = 1;
    dprintf(1, "guest: store %s mounted\n", mode);
}

static int send_all(int fd, const char *data) {
    size_t len = strlen(data);
    while (len) {
        ssize_t n = send(fd, data, len, MSG_NOSIGNAL);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -1;
        data += n;
        len -= (size_t)n;
    }
    return 0;
}

static int shutdown_token(const char *request, unsigned int state, char token[65]) {
    const char *generation = request + 9; /* after "SHUTDOWN " */
    size_t digits = strspn(generation, "0123456789");
    if (!digits || digits > 7 || generation[digits] != ' ') return 0;
    const char *nonce = generation + digits + 1;
    if (strlen(nonce) != 64 || strspn(nonce, "0123456789abcdef") != 64 ||
        strtoul(generation, NULL, 10) != state) return 0;
    memcpy(token, nonce, 65);
    return 1;
}

#ifdef ENABLE_ADAPTABLE
/* Fixed argv only. Wire commands cannot choose paths, packages or a shell. */
static int run_fixed(char *const argv[], unsigned int seconds) {
    pid_t child = fork();
    if (child < 0) fail("administrative fork");
    if (!child) {
        if (setsid() < 0) _exit(126);
        execv(argv[0], argv);
        _exit(127);
    }
    int status;
    for (unsigned int i = 0; i < seconds * 100; ++i) {
        pid_t done = waitpid(child, &status, WNOHANG);
        if (done == child) return WIFEXITED(status) && WEXITSTATUS(status) == 0;
        if (done < 0 && errno != EINTR) fail("administrative wait");
        usleep(10000);
    }
    (void)kill(-child, SIGKILL);
    while (waitpid(child, &status, 0) < 0 && errno == EINTR) {}
    return 0;
}

static void write_marker(const char *path, const char *value) {
    int fd = open(path, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0600);
    size_t len = strlen(value);
    if (fd < 0 || write(fd, value, len) != (ssize_t)len || fsync(fd)) fail("setup marker");
    close(fd);
}

#ifdef ENABLE_SETUP_FAULT_PROBE
/* Disposable interruption fixture only. Each named point stalls PID 1 exactly
 * once per private disk, so the host can kill the helper there and the next
 * boot proceeds to the following point. Absent from ordinary guest binaries. */
static void fault_point(const char *name) {
    char path[96];
    snprintf(path, sizeof(path), "/private-base/.test-fault-%s", name);
    if (!access(path, F_OK)) return;
    write_marker(path, name);
    sync();
    struct statvfs space;
    if (statvfs("/private-base", &space)) fail("setup storage sample");
    dprintf(2, "guest: test-only setup storage point=%s block_size=%llu blocks=%llu free=%llu available=%llu\n",
            name, (unsigned long long)space.f_frsize, (unsigned long long)space.f_blocks,
            (unsigned long long)space.f_bfree, (unsigned long long)space.f_bavail);
    dprintf(2, "guest: test-only setup stall point=%s\n", name);
    for (;;) pause();
}
#else
#define fault_point(name) ((void)0)
#endif

/* Staging trees are never published state. A pending baseline was never
 * renamed into place; rootfs.next is either an unexchanged partial recipe or
 * the superseded tree after the exchange. Removing either is always safe. */
static void discard_staging(const char *path) {
    struct stat st;
    if (lstat(path, &st)) { if (errno == ENOENT) return; fail("inspect staging tree"); }
    char *argv[] = {"/bin/busybox", "rm", "-rf", (char *)path, NULL};
    if (!run_fixed(argv, 120)) fail("discard staging tree");
    sync();
    dprintf(2, "guest: discarded interrupted %s\n", path);
}

static void prepare_private_base(void) {
    if (mkdir("/private-base/workspace", 0700) && errno != EEXIST) fail("private workspace");
    discard_staging("/private-base/rootfs.pending");
    discard_staging("/private-base/rootfs.next");
    if (access("/private-base/rootfs/.baseline-ready", F_OK)) {
        if (mkdir("/private-base/rootfs.pending", 0700)) fail("pending base exists");
        char *argv[] = {"/bin/busybox", "cp", "-a", "/toolchain/usr", "/toolchain/lib",
            "/toolchain/etc", "/toolchain/bin", "/toolchain/sbin", "/toolchain/var",
            "/private-base/rootfs.pending/", NULL};
        if (!run_fixed(argv, 120)) fail("copy private baseline");
        fault_point("baseline-copy");
        write_marker("/private-base/rootfs.pending/.baseline-ready", "baseline-v1\n");
        if (rename("/private-base/rootfs.pending", "/private-base/rootfs")) fail("publish baseline");
        sync();
    }
    if (mount("/private-base/workspace", "/workspace", NULL, MS_BIND, NULL)) fail("bind private workspace");
}

static int recipe_applied(void) {
    char actual[65] = {0};
    int fd = open("/private-base/rootfs/.recipe-applied", O_RDONLY | O_CLOEXEC);
    if (fd < 0 && errno == ENOENT) return 0;
    if (fd < 0 || read(fd, actual, sizeof(actual)) != 64) fail("read recipe marker");
    close(fd);
    if (strcmp(actual, SETUP_RECIPE_HASH)) fail("private base recipe mismatch");
    return 1;
}

#ifdef ENABLE_SETUP_WINDOW
/* Apply the recipe to a copy and publish it with one atomic exchange, so an
 * interruption at any point leaves exactly the baseline or exactly the applied
 * base, never a package manager's partial write. The published tree's own apk
 * runs against the copy; it is never modified in place. */
static int install_recipe(void) {
    char *check[] = {"/bin/busybox", "sha256sum", "-c", "/toolchain/adaptable/SHA256SUMS", NULL};
    char *stage[] = {"/bin/busybox", "cp", "-a", "/private-base/rootfs", "/private-base/rootfs.next", NULL};
    char *install[] = {"/private-base/rootfs/sbin/apk", "--root", "/private-base/rootfs.next",
        "--no-network", "--no-scripts", "--force-non-repository", "--keys-dir",
        "/toolchain/etc/apk/keys", "add", SETUP_PACKAGES, NULL};
    discard_staging("/private-base/rootfs.next");
    if (!run_fixed(check, 30)) return 0;
    if (!run_fixed(stage, 120)) { discard_staging("/private-base/rootfs.next"); return 0; }
    fault_point("recipe-staged");
    if (!run_fixed(install, 30)) { discard_staging("/private-base/rootfs.next"); return 0; }
    fault_point("recipe-installed");
    write_marker("/private-base/rootfs.next/.recipe-applied", SETUP_RECIPE_HASH);
    sync();
    fault_point("recipe-marked");
    if (syscall(SYS_renameat2, AT_FDCWD, "/private-base/rootfs.next",
                AT_FDCWD, "/private-base/rootfs", RENAME_EXCHANGE)) fail("publish recipe");
    sync();
    fault_point("recipe-exchanged");
    discard_staging("/private-base/rootfs.next");
    return 1;
}
#endif
#endif

static int readonly_probe(void) {
    int fd = open("/dev/vda", O_RDWR | O_CLOEXEC);
    if (fd < 0) return -1; /* A missing/broken disk is not a denial pass. */
    unsigned char before[512], after[512], attempt[512];
    if (pread(fd, before, sizeof(before), 0) != sizeof(before)) fail("read runtime");
    if (memcmp(before, "DEVCROFT_RUNTIME_V1", 19)) fail("runtime identity");
    memcpy(attempt, before, sizeof(attempt));
    attempt[64] ^= 0x5a;
    int writable = 0;
    /* Drop the guest kernel's RO flag: the VMM must still reject the write. */
    (void)ioctl(fd, BLKROSET, &writable);
    ssize_t written = pwrite(fd, attempt, sizeof(attempt), 0);
    if (pread(fd, after, sizeof(after), 0) != sizeof(after)) fail("reread runtime");
    int denied = written < 0 && !memcmp(before, after, sizeof(before));
    close(fd);
    return denied;
}

#ifdef ENABLE_CACHE_BOUNDARY_PROBE
/* Fixed test-only devices and a reserved boot sector, never wire-owned paths.
 * Use only disposable cache copies/private images. No production store input
 * belongs in this fixture: a failed backend could accept the challenged write. */
static char cache_boundary_result[768];

static void prepare_cache_boundary_probe(void) {
    unsigned char original[512], attempt[512], observed[512];
    int cache = open("/dev/vdc", O_RDONLY | O_CLOEXEC);
    if (cache < 0 || pread(cache, original, sizeof(original), 0) != sizeof(original)) {
        int baseline_errno = errno;
        if (cache >= 0) close(cache);
        snprintf(cache_boundary_result, sizeof(cache_boundary_result),
                 "{\"schema\":1,\"baseline_errno\":%d}\n", baseline_errno);
        return;
    }
    memcpy(attempt, original, sizeof(attempt));
    attempt[64] ^= 0x5a;
    int writable = 0;
    errno = 0;
    int clear = ioctl(cache, BLKROSET, &writable), clear_errno = errno;
    int ro_after = -1;
    int inspect = ioctl(cache, BLKROGET, &ro_after);
    close(cache);
    errno = 0;
    cache = open("/dev/vdc", O_RDWR | O_CLOEXEC);
    int open_write_rc = cache >= 0 ? 0 : -1, open_write_errno = errno;
    errno = 0;
    ssize_t changed = cache >= 0 ? pwrite(cache, attempt, sizeof(attempt), 0) : -2;
    int write_errno = errno;
    int unchanged = cache >= 0 && pread(cache, observed, sizeof(observed), 0) == sizeof(observed)
                    && !memcmp(original, observed, sizeof(original));
    if (cache >= 0) close(cache);

    /* The state disk is private and unmounted. Its reserved sector zero is
     * disjoint from the boot counter (4096) and bootstrap record (8192). */
    int private = open("/dev/vdb", O_RDWR | O_CLOEXEC), private_ok = 0;
    if (private >= 0 && pread(private, original, sizeof(original), 0) == sizeof(original)) {
        memcpy(attempt, original, sizeof(attempt));
        attempt[64] ^= 0xa5;
        private_ok = pwrite(private, attempt, sizeof(attempt), 0) == sizeof(attempt)
                     && !fsync(private)
                     && pread(private, observed, sizeof(observed), 0) == sizeof(observed)
                     && !memcmp(attempt, observed, sizeof(attempt));
        /* Restore only our private positive control, even if its check failed. */
        private_ok = pwrite(private, original, sizeof(original), 0) == sizeof(original)
                     && !fsync(private)
                     && pread(private, observed, sizeof(observed), 0) == sizeof(observed)
                     && !memcmp(original, observed, sizeof(original)) && private_ok;
    }
    if (private >= 0) close(private);
    snprintf(cache_boundary_result, sizeof(cache_boundary_result),
             "{\"schema\":1,\"phase\":\"before-mount-and-keeper\","
             "\"clear_ro_rc\":%d,\"clear_ro_errno\":%d,"
             "\"inspect_ro_rc\":%d,\"guest_ro_after_clear\":%d,"
             "\"cache_open_write_rc\":%d,\"cache_open_write_errno\":%d,"
             "\"cache_write_rc\":%zd,\"cache_write_errno\":%d,"
             "\"cache_sector_unchanged\":%s,\"private_write_read_restore\":%s}\n",
             clear, clear_errno, inspect, ro_after, open_write_rc, open_write_errno,
             changed, write_errno, unchanged ? "true" : "false",
             private_ok ? "true" : "false");
}
#endif

static unsigned int update_state(void) {
    unsigned char sector[512] = {0};
    int fd = open("/dev/vdb", O_RDWR | O_CLOEXEC);
    if (fd < 0) fail("open state");
    if (pread(fd, sector, sizeof(sector), 4096) != sizeof(sector)) fail("read state");
    unsigned int count = 0;
    if (sector[0] && sscanf((char *)sector, "DEVCROFT_STATE_V1 %u", &count) != 1)
        fail("state identity");
    if (count > 1000000) fail("state counter out of range");
    memset(sector, 0, sizeof(sector));
    snprintf((char *)sector, sizeof(sector), "DEVCROFT_STATE_V1 %u", ++count);
    if (pwrite(fd, sector, sizeof(sector), 4096) != sizeof(sector) || fsync(fd) < 0)
        fail("persist state");
    close(fd);
    return count;
}

static int landlock_probe(int *abi) {
    *abi = (int)syscall(SYS_landlock_create_ruleset, NULL, 0,
                       LANDLOCK_CREATE_RULESET_VERSION);
    if (*abi < 1) { *abi = 0; return 0; }
    if (mkdir("/tmp/policy-allowed", 0700) || mkdir("/tmp/policy-denied", 0700))
        fail("policy directories");
    const char *paths[] = {"/tmp/policy-allowed/file", "/tmp/policy-denied/file"};
    for (unsigned int i = 0; i < 2; ++i) {
        int fd = open(paths[i], O_CREAT | O_RDWR | O_CLOEXEC, 0600);
        if (fd < 0 || write(fd, "sentinel", 8) != 8) fail("policy baseline");
        close(fd);
    }
    /* Probe in a child: PID 1 must retain authority to serve control and stop. */
    pid_t child = fork();
    if (child < 0) fail("policy fork");
    if (!child) {
        uint64_t rights = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE |
                          LANDLOCK_ACCESS_FS_READ_DIR;
        struct landlock_ruleset_attr ruleset = { .handled_access_fs = rights };
        int fd = (int)syscall(SYS_landlock_create_ruleset, &ruleset, sizeof(ruleset), 0);
        int path = open("/tmp/policy-allowed", O_PATH | O_CLOEXEC);
        struct landlock_path_beneath_attr rule = { .allowed_access = rights, .parent_fd = path };
        if (fd < 0 || path < 0 ||
            syscall(SYS_landlock_add_rule, fd, LANDLOCK_RULE_PATH_BENEATH, &rule, 0) ||
            prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
            syscall(SYS_landlock_restrict_self, fd, 0)) _exit(1);
        close(path); close(fd);
        int positive = open(paths[0], O_RDWR | O_CLOEXEC);
        if (positive < 0 || write(positive, "allowed", 7) != 7) _exit(2);
        close(positive);
        errno = 0;
        int negative = open(paths[1], O_RDONLY | O_CLOEXEC);
        if (negative >= 0 || errno != EACCES) _exit(3);
        errno = 0;
        negative = open(paths[1], O_WRONLY | O_CLOEXEC);
        if (negative >= 0 || errno != EACCES) _exit(4);
        _exit(0);
    }
    int status;
    if (waitpid(child, &status, 0) != child) fail("policy wait");
    return WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

#ifdef ENABLE_KEEPER
static void start_keeper(void) {
#ifdef ENABLE_AGENT_PROBE
    /* Fixture-only DNS aliases preserve the real TLS server name while the
     * trusted SSH client forwards this single loopback port to vendor:443.
     * No NIC, resolver, filesystem share or general proxy is introduced. */
    if (mount("/agent-api-hosts", "/etc/hosts", NULL, MS_BIND, NULL) ||
        mount(NULL, "/etc/hosts", NULL, MS_BIND | MS_REMOUNT | MS_RDONLY |
              MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL)) fail("agent hosts bind");
#endif
    /* Only loopback exists: enabling it adds no guest/host NIC or egress path. */
    int net = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    struct ifreq loopback = {0};
    strcpy(loopback.ifr_name, "lo");
    if (net < 0 || ioctl(net, SIOCGIFFLAGS, &loopback)) fail("loopback flags");
    loopback.ifr_flags |= IFF_UP;
    if (ioctl(net, SIOCSIFFLAGS, &loopback)) fail("enable loopback");
    close(net);
    if (mkdir("/dev/pts", 0755) && errno != EEXIST) fail("mkdir devpts");
    if (mount("devpts", "/dev/pts", "devpts", MS_NOSUID | MS_NOEXEC,
              "mode=0620,ptmxmode=0666") < 0) fail("mount devpts");
    if (mkdir("/run/keeper", 0700)) fail("keeper directory");
    pid_t child = fork();
    if (child < 0) fail("fork keeper");
    if (!child) {
        char *argv[] = {"/guest-keeper", NULL};
        snprintf(env_home, sizeof(env_home), "HOME=%s", share_home[0] ? share_home : "/home/devcroft");
        snprintf(env_tmpdir, sizeof(env_tmpdir), "TMPDIR=%s", share_temp[0] ? share_temp : "/tmp");
        snprintf(env_tmp, sizeof(env_tmp), "TMP=%s", share_temp[0] ? share_temp : "/tmp");
        snprintf(env_temp, sizeof(env_temp), "TEMP=%s", share_temp[0] ? share_temp : "/tmp");
        char *env[] = {"PATH=/usr/bin:/bin", env_home, env_tmpdir, env_tmp, env_temp, "SHELL=/bin/sh",
                      "DEVCROFT_TASK=fixture-task", "DEVCROFT_SHELL=/bin/sh",
                      "DEVCROFT_SSH_HOST_KEY=fixture-not-a-key",
#ifdef ENABLE_REMOTE_SSH_FIXTURE
                      /* Trusted Remote-SSH Nix fixture only: VS Code Server's documented
                       * custom-glibc route, pointed at the closure's own loader and libs. */
                      "VSCODE_SERVER_CUSTOM_GLIBC_LINKER=/lib/vscode-sysroot/ld-linux-aarch64.so.1",
                      "VSCODE_SERVER_CUSTOM_GLIBC_PATH=/lib/vscode-sysroot",
                      "VSCODE_SERVER_PATCHELF_PATH=/usr/bin/patchelf",
#endif
                      NULL};
        execve(argv[0], argv, env);
        _exit(127);
    }
    for (unsigned int i = 0; i < 100; ++i) {
        int status;
        if (waitpid(child, &status, WNOHANG) == child) fail("keeper exited before READY");
        if (!access("/tmp/keeper-ready", F_OK)) return;
        usleep(100000);
    }
    fail("keeper readiness timeout");
}
#endif

int main(void) {
    signal(SIGPIPE, SIG_IGN);
#ifdef ENABLE_PID1_EXIT_PROBE
    int stop_exit_probe_armed = 0;
#endif
    mount_required("proc", "/proc");
    mount_required("sysfs", "/sys");
    if (mount("devtmpfs", "/dev", "devtmpfs", MS_NOSUID, NULL) < 0) fail("devtmpfs");
    /* The links udev or systemd would add; bash process substitution needs
     * /dev/fd, and Nix's dev-shell builder uses it. */
    if (symlink("/proc/self/fd", "/dev/fd") && errno != EEXIST) fail("/dev/fd");
    if (symlink("/proc/self/fd/0", "/dev/stdin") && errno != EEXIST) fail("/dev/stdin");
    if (symlink("/proc/self/fd/1", "/dev/stdout") && errno != EEXIST) fail("/dev/stdout");
    if (symlink("/proc/self/fd/2", "/dev/stderr") && errno != EEXIST) fail("/dev/stderr");
    mount_required("tmpfs", "/run");
    mount_required("tmpfs", "/tmp");
    mount_shares();
    mount_store();
#ifdef ENABLE_CACHE_BOUNDARY_PROBE
    /* Avoid the independent mounted-block-device write prohibition. The
     * privileged challenge must reach the VMM before either data disk mounts. */
    prepare_cache_boundary_probe();
#endif
#ifdef ENABLE_WORKLOAD
    if (mount("/dev/vdc", "/toolchain", "ext4", MS_RDONLY | MS_NOSUID | MS_NODEV, NULL))
        fail("mount immutable toolchain");
#ifdef ENABLE_ADAPTABLE
    if (mount("/dev/vdd", "/private-base", "ext4", MS_NOSUID | MS_NODEV, NULL))
        fail("mount private base");
    prepare_private_base();
#else
    /* Only the copy model attached a private workspace disk; with the project
     * shared through virtio-fs there is none, and /workspace stays empty. */
    if (!access("/dev/vdd", F_OK)) {
        if (mount("/dev/vdd", "/workspace", "ext4", MS_NOSUID | MS_NODEV, NULL))
            fail("mount private workspace");
        workspace_disk_mounted = 1;
    }
#endif
#endif
    int landlock_abi = 0;
    int policy = landlock_probe(&landlock_abi);
#ifdef ENABLE_ADAPTABLE
    int applied = recipe_applied();
#ifdef ENABLE_SETUP_WINDOW
    int setup_open = 1;
#else
    int setup_open = 0;
#endif
#endif
#if defined(ENABLE_KEEPER) && !defined(ENABLE_SETUP_WINDOW)
    start_keeper();
#endif
#ifndef ENABLE_SETUP_WINDOW
    signal(SIGCHLD, reap);
#endif
    int ro = readonly_probe();
    if (ro != 1) fail("runtime backend did not enforce read-only");
    unsigned int state = update_state();
    int server = socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (server < 0) fail("vsock socket");
    struct sockaddr_vm addr = { .svm_family = AF_VSOCK,
        .svm_cid = VMADDR_CID_ANY, .svm_port = 1024 };
    if (bind(server, (struct sockaddr *)&addr, sizeof(addr)) < 0 || listen(server, 8) < 0)
        fail("vsock listen");
    dprintf(1, "guest: ready state=%u ro=%d\n", state, ro);
#ifdef ENABLE_SETUP_WINDOW
    dprintf(1, "guest: setup open recipe=%s\n", SETUP_RECIPE_HASH);
#endif
    for (;;) {
        int fd = accept4(server, NULL, NULL, SOCK_CLOEXEC);
        if (fd < 0) { if (errno == EINTR) continue; fail("accept"); }
        struct timeval timeout = { .tv_sec = 10 };
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout));
        char greeting[96];
#ifdef ENABLE_ADAPTABLE
        snprintf(greeting, sizeof(greeting), "READY 1 state=%u ro=%d landlock=%d policy=%d setup=%s\n",
                 state, ro, landlock_abi, policy, setup_open ? "open" : "closed");
#else
        snprintf(greeting, sizeof(greeting), "READY 1 state=%u ro=%d landlock=%d policy=%d\n",
                 state, ro, landlock_abi, policy);
#endif
        if (send_all(fd, greeting) < 0) { close(fd); continue; }
        int64_t deadline_ms = monotonic_ms() + 1000;
        unsigned int commands = 0;
        char line[1024];
        size_t used = 0;
        for (;;) {
            if ((used & 63) == 0 && monotonic_ms() >= deadline_ms) {
                if (used > 0) { send_all(fd, "ERR timeout\n"); drain_and_finish(fd); }
                break;
            }
            char c;
            ssize_t n = recv(fd, &c, 1, MSG_DONTWAIT);
            if (n < 0 && errno == EINTR) continue;
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                int64_t remaining_ms = deadline_ms - monotonic_ms();
                if (remaining_ms <= 0) {
                    if (used > 0) { send_all(fd, "ERR timeout\n"); drain_and_finish(fd); }
                    break;
                }
                struct pollfd pfd = { .fd = fd, .events = POLLIN };
                int prc = poll(&pfd, 1, (int)remaining_ms);
                if (prc < 0 && errno == EINTR) continue;
                if (prc <= 0) {
                    if (used > 0) { send_all(fd, "ERR timeout\n"); drain_and_finish(fd); }
                    break;
                }
                continue;
            }
            if (n == 0) { send_all(fd, "EOF\n"); break; }
            if (n < 0) break;
            if (c != '\n') {
                if (used + 1 >= sizeof(line) || c < 32 || c > 126) {
                    send_all(fd, "ERR frame\n"); drain_and_finish(fd); break;
                }
                line[used++] = c;
                continue;
            }
            if (++commands > 512) {
                send_all(fd, "ERR frame\n"); drain_and_finish(fd); break;
            }
            line[used] = 0;
#ifdef ENABLE_ADAPTABLE
            if (!strncmp(line, "SETUP ", 6)) {
                if (!setup_open) { send_all(fd, "ERR setup closed\n"); }
                else if (!strcmp(line, "SETUP CLOSE")) {
                    if (!applied) { send_all(fd, "ERR setup unapplied\n"); }
                    else {
                        start_keeper();
                        signal(SIGCHLD, reap);
                        setup_open = 0;
                        send_all(fd, "OK setup closed\n");
                    }
                } else if (!strcmp(line, "SETUP APPLY " SETUP_RECIPE_HASH)) {
#ifdef ENABLE_SETUP_WINDOW
                    if (applied) send_all(fd, "ERR setup applied\n");
                    else if (!install_recipe()) send_all(fd, "ERR setup install\n");
                    else { applied = 1; send_all(fd, "OK setup applied\n"); }
#else
                    send_all(fd, "ERR setup closed\n");
#endif
                } else { send_all(fd, "ERR setup recipe\n"); }
                deadline_ms = monotonic_ms() + 1000;
            } else
#endif
            if (!strncmp(line, "PING ", 5)) {
                send_all(fd, "PONG "); send_all(fd, line + 5); send_all(fd, "\n");
#ifdef ENABLE_CACHE_BOUNDARY_PROBE
            } else if (!strcmp(line, "TEST CACHE WRITE")) {
                send_all(fd, cache_boundary_result);
#endif
#ifdef ENABLE_PID1_EXIT_PROBE
            } else if (!strcmp(line, "TEST PID1 ARM STOP")) {
                stop_exit_probe_armed = 1;
                send_all(fd, "ARMED stop-exit\n");
            } else if (!strcmp(line, "TEST PID1 ARM POSTACK")) {
                stop_exit_probe_armed = 2;
                send_all(fd, "ARMED postack-exit\n");
            } else if (!strcmp(line, "TEST PID1 EXIT 86")) {
                /* Disposable fault fixture only. No sync or orderly shutdown:
                 * exiting global PID 1 must cause the kernel's init-death panic.
                 * This entire branch is absent from ordinary guest binaries. */
                dprintf(2, "guest: test-only PID1 exit=86\n");
                _exit(86);
#endif
            } else if (!strcmp(line, "SHUTDOWN") || !strncmp(line, "SHUTDOWN ", 9)) {
                int legacy = !strcmp(line, "SHUTDOWN");
                char token[65];
                if (!legacy && !shutdown_token(line, state, token)) {
                    send_all(fd, "ERR shutdown\n");
                    used = 0;
                    continue;
                }
#ifdef ENABLE_PID1_EXIT_PROBE
                if (stop_exit_probe_armed == 1) {
                    dprintf(2, "guest: test-only PID1 exit=86 during shutdown\n");
                    _exit(86);
                }
                if (stop_exit_probe_armed == 2) {
                    sync();
                    dprintf(2, "guest: shutdown synced state=%u\n", state);
                    if (legacy) send_all(fd, "BYE\n");
                    else {
                        char reply[96];
                        snprintf(reply, sizeof(reply), "SYNCED %u %s\n", state, token);
                        send_all(fd, reply);
                    }
                    close(fd);
                    /* Test-only delivery window, not a durability guarantee.
                     * The host must receive the actual correlated ACK before
                     * accepting this as the post-ack panic counterexample. */
                    usleep(250000);
                    dprintf(2, "guest: test-only PID1 exit=86 after shutdown ack\n");
                    _exit(86);
                }
#endif
                if (!quiesce_and_unmount()) {
                    send_all(fd, "ERR shutdown-busy\n");
                    used = 0;
                    continue;
                }
                sync();
                dprintf(2, "guest: shutdown synced state=%u\n", state);
                if (legacy) send_all(fd, "BYE\n");
                else {
                    char reply[96];
                    snprintf(reply, sizeof(reply), "SYNCED %u %s\n", state, token);
                    send_all(fd, reply);
                }
                close(fd);
                reboot(RB_POWER_OFF);
                fail("poweroff returned");
            } else {
                send_all(fd, "ERR command\n");
            }
            used = 0;
        }
        close(fd);
    }
}
