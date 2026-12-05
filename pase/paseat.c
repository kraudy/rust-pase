#define _ALL_SOURCE 1
#define _THREAD_SAFE 1

#include <sys/types.h>
/* Fix GCC AIX 7.1 fixincludes vs IBM i 7.5 /usr/include/sys/time.h sigset_t clash */
#ifndef _SIGSET_T
#define _SIGSET_T 1
#endif
/* Hide stale int readlinkat() prototype in GCC fixincludes unistd.h */
#define readlinkat __aix_header_readlinkat

#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
/* Use IBM i native PASE /usr/include/iconv.h (links /usr/lib/libiconv.a, not GNU /QOpenSys/pkgs) */
#include </usr/include/iconv.h>
#include <limits.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#undef readlinkat

#include <as400_types.h>
#include <as400_protos.h>

#ifndef PATH_MAX
#define PATH_MAX 4096
#endif

#ifndef AT_FDCWD
#define AT_FDCWD (-2)
#endif

#ifndef AT_SYMLINK_NOFOLLOW
#define AT_SYMLINK_NOFOLLOW 1
#endif

#ifndef AT_REMOVEDIR
#define AT_REMOVEDIR 1
#endif

#ifndef F_DUPFD_CLOEXEC
#define F_DUPFD_CLOEXEC 16
#endif

/* --- Bounded Directory-FD Path Table (never evicts still-open directories) --- */

#define FD_CACHE_SLOTS 256

struct fd_slot {
    int fd;
    dev_t dev;
    ino_t ino;
    char *path;
};

struct fd_cache_table {
    pthread_mutex_t lock;
    struct fd_slot slots[FD_CACHE_SLOTS];
};

static struct fd_cache_table dir_cache = {
    .lock = PTHREAD_MUTEX_INITIALIZER
};

/* --- Bounded LRU iconv Descriptor Cache (avoids repeated NLS table loads) --- */

#define ICONV_CACHE_SLOTS 4

struct iconv_slot {
    int in_use;
    int from_ccsid;
    int to_ccsid;
    uint64_t lru;
    iconv_t cd;
};

struct iconv_cache_table {
    pthread_mutex_t lock;
    uint64_t clock;
    struct iconv_slot slots[ICONV_CACHE_SLOTS];
};

static struct iconv_cache_table conv_cache = {
    .lock = PTHREAD_MUTEX_INITIALIZER,
    .clock = 0
};

/* --- Real libc symbols resolved once before multithreading --- */

static int (*real_fcntl)(int, int, ...);
static ssize_t (*real_read)(int, void *, size_t);
static DIR *(*real_opendir)(const char *);
static int (*real_closedir)(DIR *);
static pthread_once_t init_once = PTHREAD_ONCE_INIT;

static void init_libc_symbols(void) {
    void *h = dlopen("libc.a(shr_64.o)", RTLD_NOW | RTLD_MEMBER);
    if (h != NULL) {
        real_fcntl = (int (*)(int, int, ...))dlsym(h, "fcntl");
        real_read = (ssize_t (*)(int, void *, size_t))dlsym(h, "read");
        real_opendir = (DIR *(*)(const char *))dlsym(h, "opendir");
        real_closedir = (int (*)(DIR *))dlsym(h, "closedir");
    }
}

/* Call early in main() before spawning threads to resolve libc symbols eagerly. */
void pase_shim_init(void) {
    pthread_once(&init_once, init_libc_symbols);
}

static int join_path(const char *dir, const char *name, char *buf, size_t cap) {
    size_t dlen = strlen(dir);
    size_t nlen = strlen(name);
    if (nlen == 0) {
        errno = ENOENT;
        return -1;
    }
    int slash = (dlen == 0 || dir[dlen - 1] != '/') ? 1 : 0;
    if (dlen + (size_t)slash + nlen + 1 > cap) {
        errno = ENAMETOOLONG;
        return -1;
    }
    memcpy(buf, dir, dlen);
    if (slash) buf[dlen++] = '/';
    memcpy(buf + dlen, name, nlen + 1);
    return 0;
}

/*
 * Record an open directory FD -> absolute path.
 * Never evicts a live open directory FD: if full, sweeps closed/reused FDs
 * first via fstat(); returns -1 (EMFILE) only if all FD_CACHE_SLOTS are live.
 */
static int fd_cache_put(int fd, const char *path) {
    if (fd < 0 || !path || path[0] == '\0') return 0;
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISDIR(st.st_mode)) return 0;

    char abs_buf[PATH_MAX];
    const char *abs_path = path;
    if (path[0] != '/') {
        char cwd[PATH_MAX];
        if (getcwd(cwd, sizeof(cwd)) == NULL) return -1;
        if (join_path(cwd, path, abs_buf, sizeof(abs_buf)) != 0) return -1;
        abs_path = abs_buf;
    }

    char *copy = strdup(abs_path);
    if (!copy) {
        errno = ENOMEM;
        return -1;
    }

    pthread_mutex_lock(&dir_cache.lock);
    int target = -1;
    int empty = -1;

    for (int i = 0; i < FD_CACHE_SLOTS; i++) {
        if (dir_cache.slots[i].path != NULL && dir_cache.slots[i].fd == fd) {
            target = i;
            break;
        }
        if (dir_cache.slots[i].path == NULL && empty < 0) {
            empty = i;
        }
    }

    /* If full, reclaim any slots whose FDs were closed or reused for another inode */
    if (target < 0 && empty < 0) {
        for (int i = 0; i < FD_CACHE_SLOTS; i++) {
            struct fd_slot *s = &dir_cache.slots[i];
            struct stat cur;
            if (fstat(s->fd, &cur) != 0 || !S_ISDIR(cur.st_mode) ||
                cur.st_dev != s->dev || cur.st_ino != s->ino) {
                free(s->path);
                s->path = NULL;
                s->fd = -1;
                if (empty < 0) empty = i;
            }
        }
    }

    int idx = (target >= 0) ? target : empty;
    if (idx < 0) {
        pthread_mutex_unlock(&dir_cache.lock);
        free(copy);
        errno = EMFILE;
        return -1;
    }

    free(dir_cache.slots[idx].path);
    dir_cache.slots[idx].fd = fd;
    dir_cache.slots[idx].dev = st.st_dev;
    dir_cache.slots[idx].ino = st.st_ino;
    dir_cache.slots[idx].path = copy;
    pthread_mutex_unlock(&dir_cache.lock);
    return 0;
}

static void fd_cache_del(int fd) {
    if (fd < 0) return;
    pthread_mutex_lock(&dir_cache.lock);
    for (int i = 0; i < FD_CACHE_SLOTS; i++) {
        if (dir_cache.slots[i].path != NULL && dir_cache.slots[i].fd == fd) {
            free(dir_cache.slots[i].path);
            dir_cache.slots[i].path = NULL;
            dir_cache.slots[i].fd = -1;
            break;
        }
    }
    pthread_mutex_unlock(&dir_cache.lock);
}

static int fd_cache_get(int dirfd, char *buf, size_t cap) {
    if (dirfd == AT_FDCWD) {
        return getcwd(buf, cap) != NULL ? 0 : -1;
    }
    if (dirfd < 0) {
        errno = EBADF;
        return -1;
    }
    struct stat st;
    if (fstat(dirfd, &st) != 0) return -1;
    if (!S_ISDIR(st.st_mode)) {
        errno = ENOTDIR;
        return -1;
    }

    int ok = -1;
    int err = ENOSYS;
    pthread_mutex_lock(&dir_cache.lock);
    for (int i = 0; i < FD_CACHE_SLOTS; i++) {
        struct fd_slot *s = &dir_cache.slots[i];
        if (s->path != NULL && s->fd == dirfd) {
            if (s->dev == st.st_dev && s->ino == st.st_ino) {
                size_t len = strlen(s->path);
                if (len < cap) {
                    memcpy(buf, s->path, len + 1);
                    ok = 0;
                    err = 0;
                } else {
                    err = ENAMETOOLONG;
                }
            } else {
                /* Stale entry from a reused FD: evict and free immediately */
                free(s->path);
                s->path = NULL;
                s->fd = -1;
            }
            break;
        }
    }
    pthread_mutex_unlock(&dir_cache.lock);
    if (ok != 0) errno = err;
    return ok;
}

static const char *resolve_at_path(int dirfd, const char *name, char *buf, size_t cap) {
    if (!name) {
        errno = EFAULT;
        return NULL;
    }
    if (name[0] == '\0') {
        errno = ENOENT;
        return NULL;
    }
    if (name[0] == '/' || dirfd == AT_FDCWD) return name;
    char dir[PATH_MAX];
    if (fd_cache_get(dirfd, dir, sizeof(dir)) != 0) return NULL;
    if (join_path(dir, name, buf, cap) != 0) return NULL;
    return buf;
}

/* --- POSIX *at / opendir / closedir / fcntl / read Shims --- */

static int open_at_impl(int dirfd, const char *name, int flags, mode_t mode, int is64) {
    pthread_once(&init_once, init_libc_symbols);
    char buf[PATH_MAX];
    const char *p = resolve_at_path(dirfd, name, buf, sizeof(buf));
    if (!p) return -1;

#ifdef O_NOFOLLOW
    if (flags & O_NOFOLLOW) {
        struct stat lst;
        if (lstat(p, &lst) == 0 && S_ISLNK(lst.st_mode)) {
            errno = ELOOP;
            return -1;
        }
    }
#endif

#ifdef O_DIRECTORY
    if (flags & O_DIRECTORY) {
        struct stat dst;
        int sr =
#ifdef O_NOFOLLOW
            (flags & O_NOFOLLOW) ? lstat(p, &dst) : stat(p, &dst);
#else
            stat(p, &dst);
#endif
        if (sr == 0 && !S_ISDIR(dst.st_mode)) {
            errno = ENOTDIR;
            return -1;
        }
    }
#endif

    int open_flags = flags;
#ifdef O_DIRECTORY
    open_flags &= ~O_DIRECTORY;
#endif
    int fd = is64 ? open64(p, open_flags, mode) : open(p, open_flags, mode);
    if (fd < 0) return -1;

#ifdef O_DIRECTORY
    if (flags & O_DIRECTORY) {
        struct stat fst;
        if (fstat(fd, &fst) != 0 || !S_ISDIR(fst.st_mode)) {
            close(fd);
            errno = ENOTDIR;
            return -1;
        }
    }
#endif

#ifdef O_CLOEXEC
    if ((flags & O_CLOEXEC) && real_fcntl) {
        (void)real_fcntl(fd, F_SETFD, (int)FD_CLOEXEC);
    }
#endif
    if (fd_cache_put(fd, p) != 0) {
        int e = errno;
        close(fd);
        errno = e;
        return -1;
    }
    return fd;
}

DIR *opendir(const char *name) {
    pthread_once(&init_once, init_libc_symbols);
    if (!real_opendir) {
        errno = ENOSYS;
        return NULL;
    }
    DIR *d = real_opendir(name);
    if (d != NULL) {
        int dfd = dirfd(d);
        if (dfd >= 0 && fd_cache_put(dfd, name) != 0) {
            int e = errno;
            if (real_closedir) (void)real_closedir(d);
            errno = e;
            return NULL;
        }
    }
    return d;
}

int closedir(DIR *d) {
    pthread_once(&init_once, init_libc_symbols);
    if (!real_closedir) {
        errno = ENOSYS;
        return -1;
    }
    if (d != NULL) {
        int dfd = dirfd(d);
        if (dfd >= 0) fd_cache_del(dfd);
    }
    return real_closedir(d);
}

int openat(int dirfd, const char *name, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    return open_at_impl(dirfd, name, flags, mode, 0);
}

int openat64(int dirfd, const char *name, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list ap;
        va_start(ap, flags);
        mode = (mode_t)va_arg(ap, int);
        va_end(ap);
    }
    return open_at_impl(dirfd, name, flags, mode, 1);
}

int fstatat(int d, const char *n, struct stat *s, int f) {
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? ((f & AT_SYMLINK_NOFOLLOW) ? lstat(p, s) : stat(p, s)) : -1;
}

int fstatat64(int d, const char *n, struct stat64 *s, int f) {
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? ((f & AT_SYMLINK_NOFOLLOW) ? lstat64(p, s) : stat64(p, s)) : -1;
}

int unlinkat(int d, const char *n, int f) {
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? ((f & AT_REMOVEDIR) ? rmdir(p) : unlink(p)) : -1;
}

int mkdirat(int d, const char *n, mode_t m) {
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? mkdir(p, m) : -1;
}

int renameat(int od, const char *on, int nd, const char *nn) {
    char b1[PATH_MAX], b2[PATH_MAX];
    const char *p1 = resolve_at_path(od, on, b1, sizeof(b1));
    const char *p2 = resolve_at_path(nd, nn, b2, sizeof(b2));
    return (p1 && p2) ? rename(p1, p2) : -1;
}

int linkat(int od, const char *on, int nd, const char *nn, int f) {
    if (f != 0) {
        errno = ENOTSUP;
        return -1;
    }
    char b1[PATH_MAX], b2[PATH_MAX];
    const char *p1 = resolve_at_path(od, on, b1, sizeof(b1));
    const char *p2 = resolve_at_path(nd, nn, b2, sizeof(b2));
    return (p1 && p2) ? link(p1, p2) : -1;
}

int symlinkat(const char *t, int d, const char *n) {
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? symlink(t, p) : -1;
}

ssize_t readlinkat(int d, const char *n, char *dst, size_t cap) {
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? readlink(p, dst, cap) : -1;
}

ssize_t __readlink64at(int d, const char *n, char *dst, size_t cap) {
    return readlinkat(d, n, dst, cap);
}

int fchmodat(int d, const char *n, mode_t m, int f) {
    if (f & AT_SYMLINK_NOFOLLOW) {
        errno = ENOTSUP;
        return -1;
    }
    if (f != 0) {
        errno = EINVAL;
        return -1;
    }
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? chmod(p, m) : -1;
}

int fchownat(int d, const char *n, uid_t o, gid_t g, int f) {
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? ((f & AT_SYMLINK_NOFOLLOW) ? lchown(p, o, g) : chown(p, o, g)) : -1;
}

int faccessat(int d, const char *n, int m, int f) {
    if (f != 0) {
        errno = ENOTSUP;
        return -1;
    }
    char b[PATH_MAX];
    const char *p = resolve_at_path(d, n, b, sizeof(b));
    return p ? access(p, m) : -1;
}

/*
 * Explicit variadic dispatch for AIX/PASE fcntl on 64-bit Big-Endian PowerPC.
 * Avoids reading va_arg for unknown or no-arg commands (e.g. F_CLOSEM).
 */
int fcntl(int fd, int cmd, ...) {
    pthread_once(&init_once, init_libc_symbols);
    if (!real_fcntl) {
        errno = ENOSYS;
        return -1;
    }

    switch (cmd) {
        case F_GETFD:
        case F_GETFL:
        case F_GETOWN:
#ifdef F_CLOSEM
        case F_CLOSEM:
#endif
            return real_fcntl(fd, cmd);

        case F_DUPFD_CLOEXEC: {
            va_list ap;
            va_start(ap, cmd);
            int minfd = va_arg(ap, int);
            va_end(ap);
            int nfd = real_fcntl(fd, F_DUPFD, minfd);
            if (nfd >= 0 && real_fcntl(nfd, F_SETFD, (int)FD_CLOEXEC) < 0) {
                int e = errno;
                close(nfd);
                errno = e;
                return -1;
            }
            return nfd;
        }

        case F_DUPFD:
        case F_SETFD:
        case F_SETFL:
        case F_SETOWN:
#ifdef F_DUP2FD
        case F_DUP2FD:
#endif
        {
            va_list ap;
            va_start(ap, cmd);
            int iarg = va_arg(ap, int);
            va_end(ap);
            return real_fcntl(fd, cmd, iarg);
        }

        case F_GETLK:
        case F_SETLK:
        case F_SETLKW:
#if defined(F_GETLK64) && (F_GETLK64 != F_GETLK)
        case F_GETLK64:
#endif
#if defined(F_SETLK64) && (F_SETLK64 != F_SETLK)
        case F_SETLK64:
#endif
#if defined(F_SETLKW64) && (F_SETLKW64 != F_SETLKW)
        case F_SETLKW64:
#endif
        {
            va_list ap;
            va_start(ap, cmd);
            void *parg = va_arg(ap, void *);
            va_end(ap);
            return real_fcntl(fd, cmd, parg);
        }

        default:
            errno = EINVAL;
            return -1;
    }
}

ssize_t read(int fd, void *buf, size_t n) {
    pthread_once(&init_once, init_libc_symbols);
    if (!real_read) {
        errno = ENOSYS;
        return -1;
    }
    ssize_t r = real_read(fd, buf, n);
    if (r < 0 && errno == EOPNOTSUPP) {
        struct stat st;
        if (fstat(fd, &st) == 0 && S_ISDIR(st.st_mode)) {
            errno = EISDIR;
        }
    }
    return r;
}

/* --- PASE CCSID & Cached Native libiconv Conversion --- */

int pase_job_ccsid(void) {
    return Qp2jobCCSID();
}

int pase_pase_ccsid(void) {
    return Qp2paseCCSID();
}

static void format_iconv_ccsid(int ccsid, char *buf, size_t cap, int pad3) {
    if (ccsid == 1208) {
        snprintf(buf, cap, "UTF-8");
    } else if (ccsid == 819) {
        snprintf(buf, cap, "ISO8859-1");
    } else if (pad3) {
        snprintf(buf, cap, "IBM-%03d", ccsid);
    } else {
        snprintf(buf, cap, "IBM-%d", ccsid);
    }
}

static iconv_t open_iconv_pair(int from_ccsid, int to_ccsid) {
    char from_name[32], to_name[32];
    iconv_t cd = (iconv_t)-1;
    for (int attempt = 0; attempt < 2 && cd == (iconv_t)-1; attempt++) {
        format_iconv_ccsid(from_ccsid, from_name, sizeof(from_name), attempt == 0);
        format_iconv_ccsid(to_ccsid, to_name, sizeof(to_name), attempt == 0);
        cd = iconv_open(to_name, from_name);
    }
    return cd;
}

/*
 * Convert bytes between IBM i CCSIDs using a bounded 4-slot cached PASE libiconv
 * descriptor (holds conv_cache.lock during conversion; iconv_t is not thread-safe).
 */
int pase_ccsid_convert(
    int from_ccsid,
    int to_ccsid,
    const char *in_buf,
    size_t in_len,
    char *out_buf,
    size_t out_cap,
    size_t *out_len
) {
    if (!out_len) {
        errno = EINVAL;
        return -1;
    }
    *out_len = 0;
    if (in_len == 0) return 0;
    if (!in_buf || !out_buf) {
        errno = EINVAL;
        return -1;
    }
    if (from_ccsid == to_ccsid) {
        if (in_len > out_cap) {
            errno = E2BIG;
            return -1;
        }
        memcpy(out_buf, in_buf, in_len);
        *out_len = in_len;
        return 0;
    }

    pthread_mutex_lock(&conv_cache.lock);

    int slot = -1;
    int empty = -1;
    int oldest = 0;
    uint64_t oldest_lru = UINT64_MAX;
    for (int i = 0; i < ICONV_CACHE_SLOTS; i++) {
        if (conv_cache.slots[i].in_use &&
            conv_cache.slots[i].from_ccsid == from_ccsid &&
            conv_cache.slots[i].to_ccsid == to_ccsid) {
            slot = i;
            break;
        }
        if (!conv_cache.slots[i].in_use && empty < 0) {
            empty = i;
        } else if (conv_cache.slots[i].in_use && conv_cache.slots[i].lru < oldest_lru) {
            oldest_lru = conv_cache.slots[i].lru;
            oldest = i;
        }
    }

    if (slot < 0) {
        iconv_t cd = open_iconv_pair(from_ccsid, to_ccsid);
        if (cd == (iconv_t)-1) {
            int e = errno;
            pthread_mutex_unlock(&conv_cache.lock);
            errno = e;
            return -1;
        }
        slot = (empty >= 0) ? empty : oldest;
        if (conv_cache.slots[slot].in_use) {
            iconv_close(conv_cache.slots[slot].cd);
        }
        conv_cache.slots[slot].in_use = 1;
        conv_cache.slots[slot].from_ccsid = from_ccsid;
        conv_cache.slots[slot].to_ccsid = to_ccsid;
        conv_cache.slots[slot].cd = cd;
    }

    conv_cache.slots[slot].lru = ++conv_cache.clock;
    iconv_t cd = conv_cache.slots[slot].cd;

    /* Reset shift state cleanly before each conversion */
    char reset_buf[16];
    char *rp = reset_buf;
    size_t rleft = sizeof(reset_buf);
    (void)iconv(cd, NULL, NULL, &rp, &rleft);

    char *in_ptr = (char *)in_buf;
    size_t in_left = in_len;
    char *out_ptr = out_buf;
    size_t out_left = out_cap;

    size_t rc = iconv(cd, &in_ptr, &in_left, &out_ptr, &out_left);
    if (rc == (size_t)-1) {
        int e = errno;
        pthread_mutex_unlock(&conv_cache.lock);
        errno = e;
        return -1;
    }
    if (rc > 0 || in_left != 0) {
        /* Native IBM i/AIX libiconv returns >0 for substituted (non-reversible) chars. */
        pthread_mutex_unlock(&conv_cache.lock);
        errno = EILSEQ;
        return -1;
    }

    rc = iconv(cd, NULL, NULL, &out_ptr, &out_left);
    if (rc == (size_t)-1) {
        int e = errno;
        pthread_mutex_unlock(&conv_cache.lock);
        errno = e;
        return -1;
    }

    *out_len = out_cap - out_left;
    pthread_mutex_unlock(&conv_cache.lock);
    return 0;
}

/* --- Direct PASE -> ILE *PGM Bridge --- */

int pase_isolate_stdio(int *in_fd, int *out_fd) {
    pthread_once(&init_once, init_libc_symbols);
    int dup_in = dup(0);
    int dup_out = dup(1);
    if (dup_in < 0 || dup_out < 0) {
        int e = errno;
        if (dup_in >= 0) close(dup_in);
        if (dup_out >= 0) close(dup_out);
        errno = e;
        return -1;
    }
    if (real_fcntl) {
        (void)real_fcntl(dup_in, F_SETFD, (int)FD_CLOEXEC);
        (void)real_fcntl(dup_out, F_SETFD, (int)FD_CLOEXEC);
    }
    int devnull = open("/dev/null", O_RDONLY);
    if (devnull >= 0) {
        (void)dup2(devnull, 0);
        if (devnull > 2) close(devnull);
    }
    (void)dup2(2, 1); /* redirect fd 1 -> stderr so ILE printf/DSPLY never corrupts IPC */
    *in_fd = dup_in;
    *out_fd = dup_out;
    return 0;
}

int pase_qcmdexc(const void *cmd_ebcdic, int cmd_len) {
    if (!cmd_ebcdic || cmd_len <= 0 || cmd_len > 32702) {
        errno = EINVAL;
        return -1;
    }
    ILEpointer qcmd_ptr __attribute__((aligned(16)));
    unsigned char packed_len[8];
    memset(&qcmd_ptr, 0, sizeof(qcmd_ptr));
    memset(packed_len, 0, sizeof(packed_len));

    packed_len[2] = (unsigned char)((cmd_len / 10000) % 10);
    packed_len[3] = (unsigned char)((((cmd_len / 1000) % 10) << 4) | ((cmd_len / 100) % 10));
    packed_len[4] = (unsigned char)((((cmd_len / 10) % 10) << 4) | (cmd_len % 10));
    packed_len[7] = 0x0F;

    if (_RSLOBJ2(&qcmd_ptr, RSLOBJ_TS_PGM, "QCMDEXC", "QSYS") != 0) {
        return -1000 - errno;
    }
    void *argv[3] = { (void *)cmd_ebcdic, (void *)packed_len, NULL };
    return _PGMCALL(&qcmd_ptr, argv, PGMCALL_EXCP_NOSIGNAL);
}

int pase_pgmcall(const char *lib, const char *pgm, void **params, int argc) {
    if (!lib || !pgm || argc < 0 || argc > 32) {
        errno = EINVAL;
        return -1;
    }
    ILEpointer pgm_ptr __attribute__((aligned(16)));
    memset(&pgm_ptr, 0, sizeof(pgm_ptr));
    if (_RSLOBJ2(&pgm_ptr, RSLOBJ_TS_PGM, pgm, lib) != 0) {
        return -1000 - errno;
    }
    void *argv[33];
    for (int i = 0; i < argc; i++) {
        argv[i] = params[i];
    }
    argv[argc] = NULL;
    return _PGMCALL(&pgm_ptr, argv, PGMCALL_EXCP_NOSIGNAL);
}

static size_t align_up(size_t off, size_t align) {
    return (off + (align - 1)) & ~(align - 1);
}

/*
 * Direct ILE *SRVPGM exported procedure call via _RSLOBJ2 + _ILELOADX + _ILESYMX + _ILECALLX.
 * - arg_types[i]: ARG_MEMPTR (-11), ARG_INT32 (-5), ARG_UINT32 (-6), ARG_INT64 (-7),
 *   ARG_UINT64 (-8), ARG_FLOAT32 (-9), ARG_FLOAT64 (-10).
 * - arg_ptrs[i]: pointer to parameter buffer (ARG_MEMPTR) or scalar bytes (value args).
 * - result_type: RESULT_VOID (0), RESULT_INT32 (-5), RESULT_UINT32 (-6), RESULT_INT64 (-7),
 *   RESULT_UINT64 (-8), RESULT_FLOAT64 (-10), RESULT_PACKED15 (-19), RESULT_PACKED31 (-20),
 *   or >0 for aggregate result byte length written directly into ret_buf.
 */
int pase_srvpgm_call(
    const char *lib,
    const char *srvpgm,
    const char *proc_name,
    const short *arg_types,
    void **arg_ptrs,
    int argc,
    short result_type,
    void *ret_buf,
    size_t ret_cap
) {
    if (!lib || !srvpgm || !proc_name || argc < 0 || argc > 32) {
        errno = EINVAL;
        return -1;
    }
    if (argc > 0 && (!arg_types || !arg_ptrs)) {
        errno = EINVAL;
        return -1;
    }

    size_t need_ret = 0;
    switch (result_type) {
        case RESULT_VOID:     need_ret = 0; break;
        case RESULT_INT32:
        case RESULT_UINT32:   need_ret = 4; break;
        case RESULT_INT64:
        case RESULT_UINT64:
        case RESULT_FLOAT64:
        case RESULT_PACKED15: need_ret = 8; break;
        case RESULT_PACKED31: need_ret = 16; break;
        default:
            if (result_type > 0) {
                need_ret = (size_t)result_type;
            } else {
                errno = EINVAL;
                return -1;
            }
            break;
    }
    if (need_ret > 0 && (!ret_buf || ret_cap < need_ret)) {
        errno = EINVAL;
        return -1;
    }

    ILEpointer srv_ptr __attribute__((aligned(16)));
    ILEpointer proc_ptr __attribute__((aligned(16)));
    memset(&srv_ptr, 0, sizeof(srv_ptr));
    memset(&proc_ptr, 0, sizeof(proc_ptr));

    if (_RSLOBJ2(&srv_ptr, RSLOBJ_TS_SRVPGM, srvpgm, lib) != 0) {
        return -1000 - errno;
    }

    unsigned long long actmark = _ILELOADX(&srv_ptr, ILELOAD_PGMPTR);
    if (actmark == (unsigned long long)-1) {
        return -2000 - errno;
    }

    int sym_type = _ILESYMX(&proc_ptr, actmark, proc_name);
    if (sym_type != ILESYM_PROCEDURE) {
        return (sym_type < 0) ? (-3000 - errno) : -3999;
    }

    arg_type_t sig[33];
    for (int i = 0; i < argc; i++) {
        sig[i] = (arg_type_t)arg_types[i];
    }
    sig[argc] = ARG_END;

    size_t arglist_size = size_ILEarglist(sig);
    if (arglist_size < sizeof(ILEarglist_base)) {
        arglist_size = sizeof(ILEarglist_base);
    }

    unsigned char stack_buf[1024] __attribute__((aligned(16)));
    unsigned char *raw = stack_buf;
    int heap_alloc = 0;
    if (arglist_size > sizeof(stack_buf)) {
        void *mem = NULL;
        if (posix_memalign(&mem, 16, arglist_size) != 0 || !mem) {
            errno = ENOMEM;
            return -1;
        }
        raw = (unsigned char *)mem;
        heap_alloc = 1;
    }
    memset(raw, 0, arglist_size);

    ILEarglist_base *base = (ILEarglist_base *)raw;
    if (result_type > 0) {
        base->result.r_aggregate.s.addr = (address64_t)(uintptr_t)ret_buf;
    }

    size_t off = sizeof(ILEarglist_base);
    for (int i = 0; i < argc; i++) {
        switch (arg_types[i]) {
            case ARG_MEMPTR: {
                off = align_up(off, 16);
                if (off + sizeof(ILEpointer) > arglist_size) goto bad_layout;
                ILEpointer *p = (ILEpointer *)(raw + off);
                memset(p, 0, sizeof(*p));
                p->s.addr = (address64_t)(uintptr_t)arg_ptrs[i];
                off += sizeof(ILEpointer);
                break;
            }
            case ARG_INT32:
            case ARG_UINT32:
            case ARG_FLOAT32: {
                off = align_up(off, 4);
                if (off + 4 > arglist_size) goto bad_layout;
                memcpy(raw + off, arg_ptrs[i], 4);
                off += 4;
                break;
            }
            case ARG_INT64:
            case ARG_UINT64:
            case ARG_FLOAT64: {
                off = align_up(off, 8);
                if (off + 8 > arglist_size) goto bad_layout;
                memcpy(raw + off, arg_ptrs[i], 8);
                off += 8;
                break;
            }
            default:
                goto bad_layout;
        }
    }

    int rc = _ILECALLX(&proc_ptr, base, sig, (result_type_t)result_type, ILECALL_EXCP_NOSIGNAL);
    if (rc == ILECALL_NOERROR && need_ret > 0) {
        switch (result_type) {
            case RESULT_INT32:
                memcpy(ret_buf, &base->result.s_int32.r_int32, 4);
                break;
            case RESULT_UINT32:
                memcpy(ret_buf, &base->result.s_uint32.r_uint32, 4);
                break;
            case RESULT_INT64:
                memcpy(ret_buf, &base->result.r_int64, 8);
                break;
            case RESULT_UINT64:
                memcpy(ret_buf, &base->result.r_uint64, 8);
                break;
            case RESULT_FLOAT64:
                memcpy(ret_buf, &base->result.r_float64, 8);
                break;
            case RESULT_PACKED15:
                memcpy(ret_buf, &base->result, 8);
                break;
            case RESULT_PACKED31:
                memcpy(ret_buf, &base->result, 16);
                break;
            default:
                /* Aggregate result (> 0) was written directly into ret_buf by _ILECALLX */
                break;
        }
    }

    if (heap_alloc) free(raw);
    return rc;

bad_layout:
    if (heap_alloc) free(raw);
    errno = EINVAL;
    return -4000;
}
