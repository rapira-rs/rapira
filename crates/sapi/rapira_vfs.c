#include "rapira_sapi.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

#include <Zend/zend_system_id.h>
#include <ext/spl/spl_directory.h>
#include <ext/spl/spl_exceptions.h>
#include <ext/standard/file.h>
#include <ext/standard/php_filestat.h>
#include <main/fopen_wrappers.h>
#include <main/php_glob.h>
#include <main/php_network.h>
#include <main/php_streams.h>

// Status codes returned by the Rust VFS bridge (crates/sapi/src/vfs.rs).
enum {
    RAPIRA_VFS_OUTSIDE = 0,
    RAPIRA_VFS_FOUND = 1,
    RAPIRA_GLOB_NATIVE = 2,
    RAPIRA_VFS_NOT_FOUND = -1,
    RAPIRA_VFS_LOOP = -2,
    RAPIRA_VFS_NOT_DIR = -3,
    RAPIRA_VFS_NOT_LINK = -5,
    RAPIRA_VFS_TOO_LONG = -6,
};

// Canonical glob flags matching rapira_bundle::vfs::GLOB_*.
enum {
    RAPIRA_GLOB_MARK = 1U << 0U,
    RAPIRA_GLOB_NOSORT = 1U << 1U,
    RAPIRA_GLOB_NOCHECK = 1U << 2U,
    RAPIRA_GLOB_NOESCAPE = 1U << 3U,
    RAPIRA_GLOB_BRACE = 1U << 4U,
    RAPIRA_GLOB_ONLYDIR = 1U << 5U,
};

typedef struct {
    uint64_t size;
    uint64_t mtime;
    uint64_t ino;
    uint32_t mode;
    bool is_dir;
    bool is_symlink;
} rapira_vfs_stat_t;

typedef struct {
    const char *data;
    size_t len;
    rapira_vfs_stat_t stat;
    const char *canonical;
    size_t canonical_len;
} rapira_vfs_file_t;

typedef struct {
    void *list;
    size_t count;
    size_t remaining_visits;
    bool blocked;
} rapira_vfs_glob_t;

extern bool rapira_rs_vfs_active(void);
extern bool rapira_rs_vfs_bundle_id(const char **out_ptr, size_t *out_len);
extern bool rapira_rs_vfs_has_non_file_scheme(const char *path, size_t len);
extern bool rapira_rs_vfs_is_under_root(const char *path, size_t len,
                                        const char *cwd, size_t cwd_len);
extern bool rapira_rs_vfs_check_open_basedir(const char *path, size_t len,
                                             const char *open_basedir,
                                             size_t obd_len, const char *cwd,
                                             size_t cwd_len);
extern int rapira_rs_vfs_stat(const char *path, size_t len, const char *cwd,
                              size_t cwd_len, bool follow_links,
                              rapira_vfs_stat_t *out_stat, char *canon_buf,
                              size_t canon_cap, size_t *canon_len);
extern int rapira_rs_vfs_readlink(const char *path, size_t len, const char *cwd,
                                  size_t cwd_len, char *out_buf, size_t out_cap,
                                  size_t *out_len);
extern int rapira_rs_vfs_open(const char *path, size_t len, const char *cwd,
                              size_t cwd_len, rapira_vfs_file_t *out_file,
                              size_t path_max);
extern int rapira_rs_vfs_opendir(const char *path, size_t len, const char *cwd,
                                 size_t cwd_len, const void **out_entries,
                                 size_t *out_count, char *canon_buf,
                                 size_t canon_cap, size_t *canon_len);
extern bool rapira_rs_vfs_dir_entry(const void *entries, size_t count,
                                    size_t index, const char **out_name,
                                    size_t *out_len, bool *is_dir,
                                    bool *is_symlink);
extern int rapira_rs_vfs_glob(const char *pattern, size_t len, const char *cwd,
                              size_t cwd_len, uint32_t flags,
                              const char *open_basedir, size_t obd_len,
                              size_t path_max, rapira_vfs_glob_t *out);
extern int rapira_rs_vfs_glob_get(const void *list, size_t index,
                                  const char **out_ptr, size_t *out_len);
extern void rapira_rs_vfs_glob_free(void *list);

// Process uid and gid cached once in rapira_vfs_minit().
static uid_t rapira_vfs_uid = 0;
static gid_t rapira_vfs_gid = 0;

// Only a virtual directory needs a saved length. PHP owns the host cwd.
ZEND_TLS char rapira_vfs_cwd[MAXPATHLEN];
ZEND_TLS size_t rapira_vfs_cwd_len = 0;
ZEND_TLS zend_stat_t rapira_vfs_script_stat;

const char *rapira_vfs_get_cwd(size_t *len) {
    *len = rapira_vfs_cwd_len;
    if (*len) {
        return rapira_vfs_cwd;
    }
    if (rapira_rs_vfs_active() &&
        VCWD_GETCWD(rapira_vfs_cwd, sizeof(rapira_vfs_cwd))) {
        *len = strlen(rapira_vfs_cwd);
        return rapira_vfs_cwd;
    }
    return NULL;
}

void rapira_vfs_set_cwd_from_script(const char *script_path) {
    if (!rapira_rs_vfs_active() || script_path == NULL ||
        !rapira_rs_vfs_is_under_root(script_path, strlen(script_path), NULL,
                                     0)) {
        rapira_vfs_cwd_len = 0;
        return;
    }
    const char *slash = strrchr(script_path, '/');
    size_t dir_len = (slash != NULL && slash > script_path)
                         ? (size_t)(slash - script_path)
                         : 0;
    if (dir_len == 0 || dir_len >= sizeof(rapira_vfs_cwd)) {
        memcpy(rapira_vfs_cwd, "/app", 5);
        rapira_vfs_cwd_len = 4;
    } else {
        memcpy(rapira_vfs_cwd, script_path, dir_len);
        rapira_vfs_cwd[dir_len] = '\0';
        rapira_vfs_cwd_len = dir_len;
    }
    // Prevent php_execute_script_ex from calling VCWD_CHDIR_FILE on the virtual
    // path.
    SG(options) |= SAPI_OPTION_NO_CHDIR;
}

static inline bool rapira_copy_path(const char *src, size_t len, char *out,
                                    size_t cap, size_t *out_len) {
    if (len == 0 || len + 1 > cap) {
        return false;
    }
    memcpy(out, src, len);
    out[len] = '\0';
    *out_len = len;
    return true;
}

static int rapira_vfs_errno(int rc) {
    switch (rc) {
    case RAPIRA_VFS_LOOP:
        return ELOOP;
    case RAPIRA_VFS_NOT_DIR:
        return ENOTDIR;
    case RAPIRA_VFS_NOT_LINK:
        return EINVAL;
    case RAPIRA_VFS_TOO_LONG:
        return ENAMETOOLONG;
    default:
        return ENOENT;
    }
}

// Thread-safe descriptions for the fixed errno values that VFS operations emit.
static const char *rapira_vfs_strerror(int err) {
    switch (err) {
    case EROFS:
        return "Read-only file system";
    case ELOOP:
        return "Too many levels of symbolic links";
    case ENOTDIR:
        return "Not a directory";
    case EISDIR:
        return "Is a directory";
    case EINVAL:
        return "Invalid argument";
    case ENAMETOOLONG:
        return "File name too long";
    default:
        return "No such file or directory";
    }
}

static void rapira_vfs_fill_stat(const rapira_vfs_stat_t *src,
                                 zend_stat_t *sb) {
    memset(sb, 0, sizeof(*sb));
    sb->st_dev = 0x524150;
    sb->st_ino = (ino_t)src->ino;
    sb->st_nlink = 1;
    sb->st_uid = rapira_vfs_uid;
    sb->st_gid = rapira_vfs_gid;
    sb->st_size = (off_t)src->size;
    sb->st_mtime = (time_t)src->mtime;
    sb->st_ctime = (time_t)src->mtime;
    sb->st_atime = (time_t)src->mtime;
    sb->st_blksize = 4096;
    sb->st_blocks = (blkcnt_t)((src->size + 511) / 512);
    mode_t perms = (mode_t)(src->mode & 0555);
    sb->st_mode = src->is_symlink ? (S_IFLNK | 0777)
                                  : ((src->is_dir ? S_IFDIR : S_IFREG) | perms);
}

static bool rapira_mode_is_write(const char *mode) {
    if (mode == NULL) {
        return false;
    }
    for (const char *p = mode; *p != '\0'; p++) {
        if (*p == 'w' || *p == 'a' || *p == 'x' || *p == 'c' || *p == '+') {
            return true;
        }
    }
    return false;
}

// ============================================================================
// SAPI get_stat callback
// ============================================================================

zend_stat_t *rapira_vfs_get_stat(void) {
    const char *path = SG(request_info).path_translated;
    if (path == NULL || *path == '\0') {
        return NULL;
    }
    rapira_vfs_stat_t st;
    int rc = rapira_rs_vfs_stat(path, strlen(path), NULL, 0, true, &st, NULL, 0,
                                NULL);
    if (rc == RAPIRA_VFS_FOUND) {
        rapira_vfs_fill_stat(&st, &rapira_vfs_script_stat);
        return &rapira_vfs_script_stat;
    }
    if (rc != RAPIRA_VFS_OUTSIDE || VCWD_STAT(path, &SG(global_stat)) == -1) {
        return NULL;
    }
    return &SG(global_stat);
}

// ============================================================================
// In-memory VFS file & directory stream ops
// ============================================================================

typedef struct {
    const char *data;
    size_t len;
    size_t pos;
    rapira_vfs_stat_t stat;
} rapira_vfs_file_handle_t;

typedef struct {
    const void *entries;
    size_t count;
    // 0 => ".", 1 => "..", 2.. => entries[pos - 2].
    size_t pos;
} rapira_vfs_dir_handle_t;

static ssize_t rapira_vfs_file_write(php_stream *stream, const char *buf,
                                     size_t count) {
    (void)stream;
    (void)buf;
    (void)count;
    errno = EROFS;
    return -1;
}

static ssize_t rapira_vfs_file_read(php_stream *stream, char *buf,
                                    size_t count) {
    rapira_vfs_file_handle_t *h = (rapira_vfs_file_handle_t *)stream->abstract;
    if (h->stat.is_dir) {
        errno = EISDIR;
        if (!(stream->flags & (uint32_t)PHP_STREAM_FLAG_SUPPRESS_ERRORS)) {
#if PHP_VERSION_ID >= 80600
            php_stream_notice(stream, ReadFailed,
                              "Read of %zu bytes failed with errno=%d %s",
                              count, EISDIR, rapira_vfs_strerror(EISDIR));
#else
            php_error_docref(NULL, E_NOTICE,
                             "Read of %zu bytes failed with errno=%d %s", count,
                             EISDIR, rapira_vfs_strerror(EISDIR));
#endif
        }
        stream->eof = 1;
        return -1;
    }
    size_t avail = h->pos < h->len ? h->len - h->pos : 0;
    size_t to_copy = avail < count ? avail : count;
    if (to_copy > 0 && buf != NULL) {
        memcpy(buf, h->data + h->pos, to_copy);
        h->pos += to_copy;
    }
    if (to_copy == 0 && count > 0) {
        stream->eof = 1;
    }
    return (ssize_t)to_copy;
}

static int rapira_vfs_file_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    if (stream->abstract != NULL) {
        pefree(stream->abstract, stream->is_persistent);
        stream->abstract = NULL;
    }
    return 0;
}

static int rapira_vfs_file_flush(php_stream *stream) {
    (void)stream;
    return 0;
}

static int rapira_vfs_file_seek(php_stream *stream, zend_off_t offset,
                                int whence, zend_off_t *newoffs) {
    rapira_vfs_file_handle_t *h = (rapira_vfs_file_handle_t *)stream->abstract;
    int64_t base;
    switch (whence) {
    case SEEK_SET:
        base = 0;
        break;
    case SEEK_CUR:
        if (h->pos > (size_t)INT64_MAX) {
            return -1;
        }
        base = (int64_t)h->pos;
        break;
    case SEEK_END:
        if (h->len > (size_t)INT64_MAX) {
            return -1;
        }
        base = (int64_t)h->len;
        break;
    default:
        return -1;
    }
    int64_t next;
    if (__builtin_add_overflow(base, (int64_t)offset, &next) || next < 0 ||
        (uint64_t)next > (uint64_t)SIZE_MAX) {
        return -1;
    }
    h->pos = (size_t)next;
    if (newoffs != NULL) {
        *newoffs = (zend_off_t)h->pos;
    }
    stream->eof = 0;
    stream->fatal_error = 0;
    return 0;
}

static int rapira_vfs_file_stat(php_stream *stream, php_stream_statbuf *ssb) {
    rapira_vfs_file_handle_t *h = (rapira_vfs_file_handle_t *)stream->abstract;
    rapira_vfs_fill_stat(&h->stat, &ssb->sb);
    return 0;
}

static int rapira_vfs_file_set_option(php_stream *stream, int option, int value,
                                      void *ptrparam) {
    (void)stream;
    if (option == PHP_STREAM_OPTION_LOCKING) {
        if ((uintptr_t)ptrparam == PHP_STREAM_LOCK_SUPPORTED) {
            return PHP_STREAM_OPTION_RETURN_OK;
        }
        if (ptrparam == NULL) {
            int op = value & ~LOCK_NB;
            if (op == LOCK_SH || op == LOCK_UN) {
                return PHP_STREAM_OPTION_RETURN_OK;
            }
            errno = EROFS;
            return PHP_STREAM_OPTION_RETURN_ERR;
        }
        errno = EINVAL;
        return PHP_STREAM_OPTION_RETURN_ERR;
    }
    return PHP_STREAM_OPTION_RETURN_NOTIMPL;
}

static const php_stream_ops rapira_vfs_file_stream_ops = {
    rapira_vfs_file_write,
    rapira_vfs_file_read,
    rapira_vfs_file_close,
    rapira_vfs_file_flush,
    "rapira_vfs",
    rapira_vfs_file_seek,
    NULL,
    /* stat */ rapira_vfs_file_stat,
    rapira_vfs_file_set_option,
};

static bool rapira_vfs_dir_next(rapira_vfs_dir_handle_t *h, const char **name,
                                size_t *len, unsigned char *type) {
    bool is_dir = true;
    bool is_symlink = false;
    if (h->pos < 2) {
        *name = "..";
        *len = h->pos + 1;
    } else if (!rapira_rs_vfs_dir_entry(h->entries, h->count, h->pos - 2, name,
                                        len, &is_dir, &is_symlink)) {
        return false;
    }
    h->pos++;
    *type = is_dir ? DT_DIR : DT_REG;
    if (is_symlink) {
        *type = DT_LNK;
    }
    return true;
}

static ssize_t rapira_vfs_dir_read(php_stream *stream, char *buf,
                                   size_t count) {
    if (count != sizeof(php_stream_dirent)) {
        return -1;
    }
    php_stream_dirent *ent = (php_stream_dirent *)buf;
    memset(ent, 0, sizeof(*ent));
    const char *name;
    size_t name_len;
    if (!rapira_vfs_dir_next(stream->abstract, &name, &name_len,
                             &ent->d_type) ||
        name_len >= sizeof(ent->d_name)) {
        stream->eof = 1;
        return 0;
    }
    memcpy(ent->d_name, name, name_len);
    return (ssize_t)sizeof(php_stream_dirent);
}

static int rapira_vfs_dir_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    if (stream->abstract != NULL) {
        efree(stream->abstract);
        stream->abstract = NULL;
    }
    return 0;
}

static int rapira_vfs_dir_seek(php_stream *stream, zend_off_t offset,
                               int whence, zend_off_t *newoffs) {
    if (offset == 0 && whence == SEEK_SET) {
        rapira_vfs_dir_handle_t *h =
            (rapira_vfs_dir_handle_t *)stream->abstract;
        h->pos = 0;
        stream->eof = 0;
        if (newoffs != NULL) {
            *newoffs = 0;
        }
        return 0;
    }
    return -1;
}

static const php_stream_ops rapira_vfs_dir_stream_ops = {
    NULL,
    rapira_vfs_dir_read,
    rapira_vfs_dir_close,
    NULL,
    "rapira_vfs_dir",
    rapira_vfs_dir_seek,
    NULL,
    NULL,
    NULL,
};

// ============================================================================
// In-memory VFS glob:// stream ops (for opendir('glob://...') and GlobIterator)
// ============================================================================

typedef struct {
    zval paths;
    size_t pos;
    zend_string *current; // Borrows from paths until the stream closes.
    size_t dir_len;
} rapira_vfs_glob_ctx;

static int rapira_vfs_check_open_basedir(const char *path, size_t path_len,
                                         const char *cwd, size_t cwd_len,
                                         bool warn) {
    const char *obd = PG(open_basedir);
    if (obd == NULL || *obd == '\0' ||
        rapira_rs_vfs_check_open_basedir(path, path_len, obd, strlen(obd), cwd,
                                         cwd_len)) {
        return 0;
    }
    if (warn) {
        php_error_docref(
            NULL, E_WARNING,
            "open_basedir restriction in effect. File(%.*s) is not within the "
            "allowed path(s): (%s)",
            (int)path_len, path, obd);
    }
    errno = EPERM;
    return -1;
}

// PHP gets the directory entries and stat data from the same namespace as SPL.
typedef struct {
    DIR *host;
    rapira_vfs_dir_handle_t dir;
    bool root;
    struct dirent entry;
} rapira_glob_dir;

// PHP passes no caller context to its directory callbacks.
ZEND_TLS zend_long rapira_glob_visits;

static bool rapira_glob_visit(void) { return --rapira_glob_visits >= 0; }

static const char *rapira_vfs_skip_root_dots(const char *path) {
    while (path[0] == '/' && (path[1] == '/' || strncmp(path, "/./", 3) == 0 ||
                              strncmp(path, "/../", 4) == 0)) {
        path = strchr(path + 1, '/');
    }
    return path;
}

// Checks whether a literal filesystem path resolves under /app without
// stripping or skipping stream URL prefixes such as file:// or a://.
static bool rapira_vfs_is_under_root_literal(const char *path, size_t len,
                                             const char *cwd, size_t cwd_len) {
    if (len == 0 || !php_is_stream_path(path)) {
        return rapira_rs_vfs_is_under_root(path, len, cwd, cwd_len);
    }
    char stack_buf[MAXPATHLEN + 2];
    char *buf = len + 2 <= sizeof(stack_buf) ? stack_buf : emalloc(len + 2);
    buf[0] = '.';
    buf[1] = '/';
    memcpy(buf + 2, path, len);
    bool under = rapira_rs_vfs_is_under_root(buf, len + 2, cwd, cwd_len);
    if (buf != stack_buf) {
        efree(buf);
    }
    return under;
}

// A virtual symlink can lead to /app. Its parent is the host root, even
// when PHP still has a different host working directory.
static const char *rapira_vfs_mount_exit_ex(const char *path, bool glob,
                                            bool literal) {
    if (*path == '/') {
        if (strncmp(rapira_vfs_skip_root_dots(path), "/app/", 5) != 0) {
            return path;
        }
    } else if (!rapira_vfs_cwd_len || (!literal && php_is_stream_path(path))) {
        return path;
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);
    for (const char *p = path; (p = strstr(p, "..")) != NULL; p += 2) {
        if ((p != path && p[-1] != '/') || (p[2] && p[2] != '/')) {
            continue;
        }
        if (glob && !rapira_glob_visit()) {
            return NULL;
        }
        size_t prefix_len = (size_t)(p - path) + 2;
        bool under =
            literal
                ? rapira_vfs_is_under_root_literal(path, prefix_len, cwd,
                                                   cwd_len)
                : rapira_rs_vfs_is_under_root(path, prefix_len, cwd, cwd_len);
        if (!under) {
            return p[2] ? p + 2 : "/";
        }
    }
    return path;
}

static const char *rapira_vfs_mount_exit(const char *path, bool glob) {
    return rapira_vfs_mount_exit_ex(path, glob, false);
}

static const char *rapira_vfs_strip_file_url(const char *path) {
    if (strncasecmp(path, "file://", 7) != 0) {
        return path;
    }
    const char *rest = path + 7;
    if (*rest == '/') {
        return rest;
    }
    if (strncasecmp(rest, "localhost/", 10) == 0) {
        return rest + 9;
    }
    return path;
}

static const char *rapira_vfs_mount_exit_url(const char *raw) {
    const char *local = rapira_vfs_strip_file_url(raw);
    const char *host = rapira_vfs_mount_exit(local, false);
    return host == local ? raw : host;
}

// Resolve each parent in the file system that owns its directory.
// Keep the original path for the result.
static const char *rapira_glob_lookup_path(const char *path,
                                           char expanded[MAXPATHLEN],
                                           bool count_visits) {
    if (*path != '/' && !rapira_vfs_cwd_len) {
        if (!VCWD_GETCWD(expanded, MAXPATHLEN)) {
            return NULL;
        }
        size_t base = strlen(expanded);
        size_t len = strlen(path);
        if (base + 1 + len >= MAXPATHLEN - 1) {
            return NULL;
        }
        // PHP opens "." for a leading wildcard. Keep "/" as the root path.
        if (len == 1 && path[0] == '.') {
            return expanded;
        }
        expanded[base] = '/';
        memcpy(expanded + base + 1, path, len + 1);
        path = expanded;
    }
    for (;;) {
        path = rapira_vfs_skip_root_dots(path);
        if (*path != '/' || strncmp(path, "/app/", 5) == 0) {
            const char *next = rapira_vfs_mount_exit(path, count_visits);
            if (!next || next == path) {
                return next;
            }
            path = next;
            continue;
        }
        const char *parent = strstr(path, "/../");
        if (!parent) {
            return path;
        }
        char prefix[MAXPATHLEN];
        char resolved[MAXPATHLEN];
        size_t len;
        if ((count_visits && !rapira_glob_visit()) ||
            !rapira_copy_path(path, (size_t)(parent - path) + 3, prefix,
                              sizeof(prefix), &len) ||
            !VCWD_REALPATH(prefix, resolved)) {
            return NULL;
        }
        const char *rest = parent + 3;
        if (strcmp(resolved, "/") == 0) {
            path = rest;
            continue;
        }
        // The suffix can already be in expanded. Join it in the other buffer.
        size_t resolved_len = strlen(resolved);
        size_t rest_len = strlen(rest);
        if (rest_len >= sizeof(resolved) - resolved_len) {
            return NULL;
        }
        memcpy(resolved + resolved_len, rest, rest_len + 1);
        memcpy(expanded, resolved, resolved_len + rest_len + 1);
        path = expanded;
    }
}

static void *rapira_glob_opendir(const char *path) {
    if (!rapira_glob_visit()) {
        return NULL;
    }
    char expanded[MAXPATHLEN];
    path = rapira_glob_lookup_path(path, expanded, true);
    if (!path) {
        return NULL;
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);
    rapira_glob_dir *dir = calloc(1, sizeof(*dir));
    if (!dir) {
        rapira_glob_visits = -1;
        return NULL;
    }
    int rc = rapira_rs_vfs_opendir(path, strlen(path), cwd, cwd_len,
                                   &dir->dir.entries, &dir->dir.count, NULL, 0,
                                   NULL);
    if (rc == RAPIRA_VFS_FOUND) {
        return dir;
    }
    if (rc == RAPIRA_VFS_OUTSIDE) {
        dir->host = *path == '/' ? opendir(path) : VCWD_OPENDIR(path);
        dir->root = strcmp(path, "/") == 0;
        if (dir->host) {
            return dir;
        }
    }
    free(dir);
    return NULL;
}

static void rapira_glob_closedir(void *opaque) {
    rapira_glob_dir *dir = opaque;
    if (dir->host) {
        closedir(dir->host);
    }
    free(dir);
}

static struct dirent *rapira_glob_readdir(void *opaque) {
    rapira_glob_dir *dir = opaque;
    if (!rapira_glob_visit()) {
        return NULL;
    }
    const char *name;
    size_t len;
    if (dir->host) {
        // Each glob call owns its directory streams.
        struct dirent *ent = readdir(dir->host);
        if (!dir->root) {
            return ent;
        }
        if (ent) {
            if (strcmp(ent->d_name, "app") == 0) {
                dir->root = false;
            }
            return ent;
        }
        dir->root = false;
        name = "app";
        len = 3;
        dir->entry.d_type = DT_DIR;
    } else if (!rapira_vfs_dir_next(&dir->dir, &name, &len,
                                    &dir->entry.d_type)) {
        return NULL;
    }
    if (len >= sizeof(dir->entry.d_name)) {
        rapira_glob_visits = -1;
        return NULL;
    }
    memcpy(dir->entry.d_name, name, len);
    dir->entry.d_name[len] = '\0';
    return &dir->entry;
}

static int rapira_glob_stat_path(const char *path, zend_stat_t *sb, bool follow,
                                 bool count_visits) {
    if (count_visits && !rapira_glob_visit()) {
        return -1;
    }
    char expanded[MAXPATHLEN];
    path = rapira_glob_lookup_path(path, expanded, count_visits);
    if (!path) {
        return -1;
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);
    rapira_vfs_stat_t st;
    int rc = rapira_rs_vfs_stat(path, strlen(path), cwd, cwd_len, follow, &st,
                                NULL, 0, NULL);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        if (*path == '/') {
            return follow ? stat(path, sb) : lstat(path, sb);
        }
        return follow ? VCWD_STAT(path, sb) : VCWD_LSTAT(path, sb);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        return -1;
    }
    rapira_vfs_fill_stat(&st, sb);
    return 0;
}

static int rapira_glob_stat(const char *path, zend_stat_t *sb) {
    return rapira_glob_stat_path(path, sb, true, true);
}

static int rapira_glob_lstat(const char *path, zend_stat_t *sb) {
    return rapira_glob_stat_path(path, sb, false, true);
}

static int rapira_glob_vcwd_lstat(const char *path, zend_stat_t *sb) {
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);
    char expanded[MAXPATHLEN];
    path = expand_filepath_with_mode(path, expanded, cwd, cwd_len, CWD_EXPAND);
    return path ? rapira_glob_lstat(path, sb) : -1;
}

// virtual_file_ex checks the length before it removes repeated separators.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/Zend/zend_virtual_cwd.c#L1079-L1086
static bool rapira_glob_vcwd_fits(const char *path) {
    size_t base =
        *path != '/' && rapira_vfs_cwd_len ? rapira_vfs_cwd_len + 1 : 0;
    return base + strlen(path) < MAXPATHLEN - 1;
}

static void *rapira_glob_vcwd_opendir(const char *path) {
    return rapira_glob_vcwd_fits(path) ? rapira_glob_opendir(path) : NULL;
}

static int rapira_glob_vcwd_stat(const char *path, zend_stat_t *sb) {
    return rapira_glob_vcwd_fits(path) ? rapira_glob_stat(path, sb) : -1;
}

// PHP sorts host and virtual matches together for each alternative.
static bool rapira_glob_native(const char *pattern, unsigned flags, bool vcwd,
                               bool restrict_paths, zval *out, bool *blocked) {
    php_glob_t matches = {
        .gl_opendir = vcwd ? rapira_glob_vcwd_opendir : rapira_glob_opendir,
        .gl_readdir = rapira_glob_readdir,
        .gl_closedir = rapira_glob_closedir,
        .gl_lstat = vcwd ? rapira_glob_vcwd_lstat : rapira_glob_lstat,
        .gl_stat = vcwd ? rapira_glob_vcwd_stat : rapira_glob_stat,
    };
    // Rust expands braces. Apply the directory filter after the access check.
    unsigned native_flags =
        flags & ~((unsigned)PHP_GLOB_BRACE | (unsigned)PHP_GLOB_ONLYDIR);
    int rc = php_glob(pattern, (int)(native_flags | PHP_GLOB_ALTDIRFUNC), NULL,
                      &matches);
    if ((rc && rc != PHP_GLOB_NOMATCH) || rapira_glob_visits < 0) {
        php_globfree(&matches);
        return false;
    }
    zend_try {
        for (size_t i = 0; i < matches.gl_pathc; ++i) {
            const char *path = matches.gl_pathv[i];
            size_t len = strlen(path);
            if (restrict_paths) {
                char expanded[MAXPATHLEN];
                const char *target =
                    rapira_glob_lookup_path(path, expanded, false);
                if (!target) {
                    // GLOB_NOCHECK can return a path with a missing directory.
                    target = path;
                }
                size_t cwd_len;
                const char *cwd = rapira_vfs_get_cwd(&cwd_len);
                size_t target_len = strlen(target);
                bool under = rapira_rs_vfs_is_under_root(target, target_len,
                                                         cwd, cwd_len);
                if (under ? rapira_vfs_check_open_basedir(target, target_len,
                                                          cwd, cwd_len, false)
                          : php_check_open_basedir_ex(target, 0)) {
                    *blocked = true;
                    continue;
                }
            }
            zend_stat_t sb;
            if ((flags & (unsigned)PHP_GLOB_ONLYDIR) &&
                (!rapira_glob_vcwd_fits(path) ||
                 rapira_glob_stat_path(path, &sb, true, false) ||
                 !S_ISDIR(sb.st_mode))) {
                continue;
            }
            add_next_index_stringl(out, path, len);
        }
    }
    zend_catch {
        php_globfree(&matches);
        zend_bailout();
    }
    zend_end_try();
    php_globfree(&matches);
    return true;
}

static uint32_t rapira_translate_glob_flags(unsigned php_flags) {
    uint32_t out = 0;
    if (php_flags & PHP_GLOB_MARK) {
        out |= RAPIRA_GLOB_MARK;
    }
    if (php_flags & PHP_GLOB_NOSORT) {
        out |= RAPIRA_GLOB_NOSORT;
    }
    if (php_flags & PHP_GLOB_NOCHECK) {
        out |= RAPIRA_GLOB_NOCHECK;
    }
    if (php_flags & PHP_GLOB_NOESCAPE) {
        out |= RAPIRA_GLOB_NOESCAPE;
    }
    if (php_flags & PHP_GLOB_BRACE) {
        out |= RAPIRA_GLOB_BRACE;
    }
    if (php_flags & (unsigned)PHP_GLOB_ONLYDIR) {
        out |= RAPIRA_GLOB_ONLYDIR;
    }
    return out;
}

static bool rapira_vfs_plain_host(const char *path, size_t len) {
    return path[0] == '/' && (len < 4 || memcmp(path, "/app", 4) != 0) &&
           path[1] != '/' && !strstr(path, "/.");
}

static int rapira_glob_paths(const char *pattern, size_t pattern_len,
                             unsigned flags, unsigned options,
                             zval *return_value) {
    if (rapira_vfs_plain_host(pattern, pattern_len) &&
        !strpbrk(pattern, "\\*?[{")) {
        return RAPIRA_VFS_OUTSIDE;
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    const char *obd = (!(options & STREAM_DISABLE_OPEN_BASEDIR) &&
                       PG(open_basedir) != NULL && *PG(open_basedir) != '\0')
                          ? PG(open_basedir)
                          : NULL;
    size_t obd_len = obd != NULL ? strlen(obd) : 0;

    rapira_vfs_glob_t glob;
    int rc = rapira_rs_vfs_glob(pattern, pattern_len, cwd, cwd_len,
                                rapira_translate_glob_flags(flags), obd,
                                obd_len, MAXPATHLEN, &glob);
    if (rc != RAPIRA_VFS_FOUND) {
        return rc;
    }
    bool stream = (options & STREAM_USE_GLOB_DIR_OPEN) != 0;
    // ZTS glob() selects the callbacks before it expands braces.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/standard/dir.c#L459-L474
    bool vcwd = !stream && !IS_ABSOLUTE_PATH(pattern, pattern_len);
    bool blocked = glob.blocked;
    rapira_glob_visits = (zend_long)glob.remaining_visits;
    zend_try {
        array_init_size(return_value, (uint32_t)glob.count);
        for (size_t i = 0; i < glob.count; i++) {
            const char *item = NULL;
            size_t item_len = 0;
            int kind = rapira_rs_vfs_glob_get(glob.list, i, &item, &item_len);
            if (kind == RAPIRA_VFS_FOUND) {
                add_next_index_stringl(return_value, item, item_len);
            } else if (kind == RAPIRA_GLOB_NATIVE) {
                char path[MAXPATHLEN];
                if (item_len >= sizeof(path)) {
                    rc = RAPIRA_VFS_TOO_LONG;
                    break;
                }
                memcpy(path, item, item_len);
                path[item_len] = '\0';
                if (!rapira_glob_native(path, flags, vcwd, obd != NULL,
                                        return_value, &blocked)) {
                    rc = RAPIRA_VFS_TOO_LONG;
                    break;
                }
            }
        }
    }
    zend_catch {
        rapira_rs_vfs_glob_free(glob.list);
        zend_bailout();
    }
    zend_end_try();
    rapira_rs_vfs_glob_free(glob.list);
    if (rc != RAPIRA_VFS_FOUND ||
        (!stream && blocked &&
         !zend_hash_num_elements(Z_ARRVAL_P(return_value)))) {
        zval_ptr_dtor(return_value);
        return RAPIRA_VFS_NOT_FOUND;
    }
    return RAPIRA_VFS_FOUND;
}

static ssize_t rapira_vfs_glob_read(php_stream *stream, char *buf,
                                    size_t count) {
    if (count != sizeof(php_stream_dirent)) {
        return -1;
    }
    rapira_vfs_glob_ctx *ctx = (rapira_vfs_glob_ctx *)stream->abstract;
    php_stream_dirent *ent = (php_stream_dirent *)buf;
    zval *item = zend_hash_index_find(Z_ARRVAL(ctx->paths), ctx->pos);
    if (!item) {
        ctx->current = NULL;
        ctx->dir_len = 0;
        stream->eof = 1;
        return 0;
    }
    ctx->pos++;
    ctx->current = Z_STR_P(item);
    const char *path = ZSTR_VAL(ctx->current);
    const char *slash = strrchr(path, '/');
    const char *base = slash ? slash + 1 : path;
    size_t offset = (size_t)(base - path);
    ctx->dir_len = offset > 1 ? offset - 1 : offset;
    PHP_STRLCPY(ent->d_name, base, sizeof(ent->d_name),
                ZSTR_LEN(ctx->current) - offset);
    ent->d_type = DT_UNKNOWN;
    return (ssize_t)sizeof(php_stream_dirent);
}

static int rapira_vfs_glob_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    rapira_vfs_glob_ctx *ctx = (rapira_vfs_glob_ctx *)stream->abstract;
    if (ctx != NULL) {
        zval_ptr_dtor(&ctx->paths);
        efree(ctx);
        stream->abstract = NULL;
    }
    return 0;
}

static int rapira_vfs_glob_seek(php_stream *stream, zend_off_t offset,
                                int whence, zend_off_t *newoffs) {
    if (offset == 0 && whence == SEEK_SET) {
        rapira_vfs_glob_ctx *ctx = (rapira_vfs_glob_ctx *)stream->abstract;
        ctx->pos = 0;
        ctx->current = NULL;
        ctx->dir_len = 0;
        stream->eof = 0;
        if (newoffs != NULL) {
            *newoffs = 0;
        }
        return 0;
    }
    return -1;
}

static const php_stream_ops rapira_vfs_glob_stream_ops = {
    NULL,
    rapira_vfs_glob_read,
    rapira_vfs_glob_close,
    NULL,
    "rapira_vfs_glob",
    rapira_vfs_glob_seek,
    NULL,
    NULL,
    NULL,
};

static const php_stream_wrapper *rapira_orig_glob_wrapper = NULL;

static php_stream *
rapira_vfs_glob_dir_opener(php_stream_wrapper *wrapper, const char *path,
                           const char *mode, int options,
                           zend_string **opened_path,
                           php_stream_context *context STREAMS_DC) {
    zval paths;
    int rc = rapira_glob_paths(path, strlen(path), 0,
                               options | STREAM_USE_GLOB_DIR_OPEN, &paths);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return rapira_orig_glob_wrapper->wops->dir_opener(
            wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        return NULL;
    }
    rapira_vfs_glob_ctx *ctx = ecalloc(1, sizeof(*ctx));
    ZVAL_COPY_VALUE(&ctx->paths, &paths);
    php_stream *stream =
        php_stream_alloc_rel(&rapira_vfs_glob_stream_ops, ctx, NULL, mode);
    if (stream == NULL) {
        zval_ptr_dtor(&ctx->paths);
        efree(ctx);
        return NULL;
    }
    return stream;
}

static const php_stream_wrapper_ops rapira_vfs_glob_wops = {
    NULL, NULL, NULL, NULL, rapira_vfs_glob_dir_opener, "glob", NULL,
    NULL, NULL, NULL, NULL,
};

static const php_stream_wrapper rapira_vfs_glob_wrapper = {
    &rapira_vfs_glob_wops,
    NULL,
    0,
};

// ============================================================================
// include_path resolution helper for VFS
// ============================================================================

static bool rapira_vfs_try_include(const char *dir, size_t dir_len,
                                   const char *filename, size_t flen,
                                   bool check_wrapper, char canon[MAXPATHLEN],
                                   size_t *canon_len) {
    char trypath[MAXPATHLEN];
    if (flen >= MAXPATHLEN - 2 || dir_len >= MAXPATHLEN - 2 - flen) {
        return false;
    }
    memcpy(trypath, dir, dir_len);
    trypath[dir_len] = '/';
    memcpy(trypath + dir_len + 1, filename, flen);
    trypath[dir_len + 1 + flen] = '\0';
    const char *local = trypath;
    if (php_is_stream_path(trypath)) {
        php_stream_wrapper *wrapper = php_stream_locate_url_wrapper(
            trypath, &local, STREAM_OPEN_FOR_INCLUDE);
        if (wrapper != &php_plain_files_wrapper) {
            php_stream_statbuf stat;
            return check_wrapper && wrapper && wrapper->wops->url_stat &&
                   wrapper->wops->url_stat(wrapper, trypath,
                                           PHP_STREAM_URL_STAT_QUIET, &stat,
                                           NULL) == SUCCESS &&
                   rapira_copy_path(trypath, dir_len + 1 + flen, canon,
                                    MAXPATHLEN, canon_len);
        }
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);
    int rc = rapira_rs_vfs_stat(local, strlen(local), cwd, cwd_len, true, NULL,
                                canon, MAXPATHLEN, canon_len);
    if (rc != RAPIRA_VFS_OUTSIDE) {
        return rc == RAPIRA_VFS_FOUND;
    }
    // Keep the first match. A second search would use the host cwd for ".".
    if (tsrm_realpath(rapira_vfs_mount_exit(local, false), canon) == NULL) {
        return false;
    }
    *canon_len = strlen(canon);
    return true;
}

static bool rapira_vfs_resolve_in_include_path(const char *filename,
                                               size_t flen, bool check_wrapper,
                                               char canon[MAXPATHLEN],
                                               size_t *canon_len) {
    // A wrapper can change the include path during url_stat.
    const char *path = PG(include_path);
    char *saved = strstr(path, "://") ? estrdup(path) : NULL;
    bool found = false;
    for (const char *ptr = saved ? saved : path; ptr && *ptr;) {
        const char *sep = strchr(ptr, DEFAULT_DIR_SEPARATOR);
        if (sep && sep - ptr > 1 && php_is_stream_path(ptr) &&
            !(sep - ptr == 2 && ptr[0] == '.' && ptr[1] == '.')) {
            sep = strchr(sep + 3, DEFAULT_DIR_SEPARATOR);
        }
        size_t entry_len = sep ? (size_t)(sep - ptr) : strlen(ptr);
        found = rapira_vfs_try_include(ptr, entry_len, filename, flen,
                                       check_wrapper, canon, canon_len);
        if (found || EG(exception)) {
            break;
        }
        ptr = sep ? sep + 1 : NULL;
    }
    if (saved) {
        efree(saved);
    }
    if (found || EG(exception)) {
        return found;
    }

    // Fallback: directory of the executing script.
    if (zend_is_executing()) {
        zend_string *exec_filename = zend_get_executed_filename_ex();
        if (exec_filename != NULL) {
            const char *slash = strrchr(ZSTR_VAL(exec_filename), '/');
            return slash != NULL && slash != ZSTR_VAL(exec_filename) &&
                   rapira_vfs_try_include(
                       ZSTR_VAL(exec_filename),
                       (size_t)(slash - ZSTR_VAL(exec_filename)), filename,
                       flen, check_wrapper, canon, canon_len);
        }
    }
    return false;
}

// ============================================================================
// Patched php_plain_files_wrapper.wops & zend_resolve_path
// ============================================================================

static const php_stream_wrapper_ops *rapira_orig_plain_wops = NULL;
static php_stream_wrapper_ops rapira_vfs_plain_wops;
static zend_string *(*rapira_orig_resolve_path)(zend_string *filename) = NULL;

// SPL checks the original name before it opens the selected include path.
typedef struct {
    zend_execute_data *frame;
    char *open_basedir;
    bool search;
    char *selected;
    size_t length;
    php_stream_wrapper *wrapper;
} rapira_spl_open_t;

ZEND_TLS rapira_spl_open_t *rapira_spl_pending = NULL;

static void rapira_vfs_wrapper_error(php_stream_wrapper *wrapper,
                                     php_stream_context *context, int options,
                                     int err) {
#if PHP_VERSION_ID >= 80600
    php_stream_wrapper_log_error(wrapper, context, options, E_WARNING, true,
                                 PHP_STREAM_EC(OpenFailed), "%s",
                                 rapira_vfs_strerror(err));
#else
    (void)context;
    php_stream_wrapper_log_error(wrapper, options, "%s",
                                 rapira_vfs_strerror(err));
#endif
}

static bool rapira_vfs_deny_write_ex(const char *url, const char *url2,
                                     int report_flags, bool literal) {
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);
    bool under =
        literal ? rapira_vfs_is_under_root_literal(url, strlen(url), cwd,
                                                   cwd_len) ||
                      (url2 != NULL && rapira_vfs_is_under_root_literal(
                                           url2, strlen(url2), cwd, cwd_len))
                : rapira_rs_vfs_is_under_root(url, strlen(url), cwd, cwd_len) ||
                      (url2 != NULL && rapira_rs_vfs_is_under_root(
                                           url2, strlen(url2), cwd, cwd_len));
    if (!under) {
        return false;
    }
    errno = EROFS;
    if (report_flags & REPORT_ERRORS) {
        if (url2 != NULL) {
            php_error_docref(NULL, E_WARNING, "%s,%s: %s", url, url2,
                             rapira_vfs_strerror(EROFS));
        } else {
            php_error_docref(NULL, E_WARNING, "%s: %s", url,
                             rapira_vfs_strerror(EROFS));
        }
    }
    return true;
}

static bool rapira_vfs_deny_write(const char *url, const char *url2,
                                  int report_flags) {
    return rapira_vfs_deny_write_ex(url, url2, report_flags, false);
}

static bool rapira_vfs_file_url(const char *path, size_t len) {
    return len >= 7 && path[0] != '/' && strncasecmp(path, "file://", 7) == 0;
}

static bool rapira_vfs_can_use_include_path(const char *path, size_t len) {
    if (len == 0 || path[0] == '/' || rapira_vfs_file_url(path, len) ||
        !PG(include_path) || !*PG(include_path)) {
        return false;
    }
    bool explicit_dot =
        len >= 2 && path[0] == '.' &&
        (path[1] == '/' || (len >= 3 && path[1] == '.' && path[2] == '/'));
    return !explicit_dot && !rapira_rs_vfs_has_non_file_scheme(path, len);
}

static php_stream *
rapira_vfs_stream_opener(php_stream_wrapper *wrapper, const char *path,
                         const char *mode, int options,
                         zend_string **opened_path,
                         php_stream_context *context STREAMS_DC) {
    char included[MAXPATHLEN];
    rapira_spl_open_t *spl = rapira_spl_pending;
    if (spl && spl->frame != EG(current_execute_data)) {
        spl = NULL;
    }
    if (spl) {
        PG(open_basedir) = spl->open_basedir;
        rapira_spl_pending = NULL;
        // SPL has checked the original path. Wrapper callbacks can now run.
        if (spl->search &&
            !rapira_vfs_resolve_in_include_path(path, strlen(path), true,
                                                spl->selected, &spl->length)) {
            if (EG(exception)) {
                return NULL;
            }
            spl->length = 0;
        }
        if (spl->length) {
            path = spl->selected;
            if (php_is_stream_path(path)) {
                php_stream *stream = php_stream_open_wrapper_ex_rel(
                    path, mode,
                    options | REPORT_ERRORS | STREAM_ASSUME_REALPATH,
                    opened_path, context);
                if (stream) {
                    spl->wrapper = stream->wrapper;
                }
                return stream;
            }
        }
    }
    size_t path_len = strlen(path);
    unsigned int flags = (unsigned int)options;
    if ((flags & (unsigned int)USE_PATH) &&
        rapira_vfs_can_use_include_path(path, path_len) &&
        rapira_vfs_resolve_in_include_path(path, path_len, false, included,
                                           &path_len)) {
        path = included;
        options = (int)(flags & ~(unsigned int)USE_PATH);
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    rapira_vfs_file_t file;
    int rc =
        rapira_rs_vfs_open(path, path_len, cwd, cwd_len, &file, MAXPATHLEN);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        path = rapira_vfs_mount_exit_url(path);
        return rapira_orig_plain_wops->stream_opener(
            wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
    }
    if (!(flags & (unsigned int)STREAM_DISABLE_OPEN_BASEDIR) &&
        rapira_vfs_check_open_basedir(
            rc == RAPIRA_VFS_FOUND ? file.canonical : path,
            rc == RAPIRA_VFS_FOUND ? file.canonical_len : path_len, cwd,
            cwd_len, true)) {
        return NULL;
    }
    // SPL can select a directory after its check of the original path.
    int err = 0;
    if (rapira_mode_is_write(mode)) {
        err = EROFS;
    } else if (rc != RAPIRA_VFS_FOUND || (file.stat.is_dir && !spl)) {
        err = rc == RAPIRA_VFS_FOUND ? EISDIR : rapira_vfs_errno(rc);
    }
    if (err) {
        errno = err;
        rapira_vfs_wrapper_error(wrapper, context, options, err);
        return NULL;
    }

    bool persistent = (flags & (unsigned int)STREAM_OPEN_PERSISTENT) != 0;
    char *persistent_id = NULL;
    if (persistent) {
        int open_flags = 0;
        if (php_stream_parse_fopen_modes(mode, &open_flags) == FAILURE) {
            open_flags = 0;
        }
        spprintf(&persistent_id, 0, "rapira_vfs_%d_%.*s", open_flags,
                 (int)file.canonical_len, file.canonical);
        php_stream *reused = NULL;
        switch (php_stream_from_persistent_id(persistent_id, &reused)) {
        case PHP_STREAM_PERSISTENT_SUCCESS:
            if (opened_path != NULL) {
                *opened_path =
                    zend_string_init(file.canonical, file.canonical_len, false);
            }
            efree(persistent_id);
            return reused;
        case PHP_STREAM_PERSISTENT_FAILURE:
            efree(persistent_id);
            return NULL;
        default:
            break;
        }
    }
    rapira_vfs_file_handle_t *h = pemalloc(sizeof(*h), persistent);
    h->data = file.data;
    h->len = file.len;
    h->pos = 0;
    h->stat = file.stat;

    php_stream *stream = php_stream_alloc_rel(&rapira_vfs_file_stream_ops, h,
                                              persistent_id, mode);
    if (persistent_id != NULL) {
        efree(persistent_id);
    }
    if (stream == NULL) {
        pefree(h, persistent);
        return NULL;
    }
    if (!file.stat.is_dir) {
        stream->flags |= (uint32_t)PHP_STREAM_FLAG_NO_BUFFER;
    }
    if (opened_path != NULL) {
        *opened_path =
            zend_string_init(file.canonical, file.canonical_len, false);
    }
    return stream;
}

static int rapira_vfs_url_stat(php_stream_wrapper *wrapper, const char *url,
                               int flags, php_stream_statbuf *ssb,
                               php_stream_context *context) {
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    size_t url_len = strlen(url);
    int rc = rapira_rs_vfs_stat(url, url_len, cwd, cwd_len,
                                (flags & PHP_STREAM_URL_STAT_LINK) == 0, &st,
                                canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        url = rapira_vfs_mount_exit_url(url);
        return rapira_orig_plain_wops->url_stat(wrapper, url, flags, ssb,
                                                context);
    }
    if ((flags & PHP_STREAM_URL_STAT_IGNORE_OPEN_BASEDIR) == 0 &&
        rapira_vfs_check_open_basedir(
            rc == RAPIRA_VFS_FOUND ? canon : url,
            rc == RAPIRA_VFS_FOUND ? canon_len : url_len, cwd, cwd_len,
            (flags & PHP_STREAM_URL_STAT_QUIET) == 0)) {
        return -1;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        errno = rapira_vfs_errno(rc);
        return -1;
    }
    rapira_vfs_fill_stat(&st, &ssb->sb);
    return 0;
}

static php_stream *
rapira_vfs_dir_opener(php_stream_wrapper *wrapper, const char *path,
                      const char *mode, int options, zend_string **opened_path,
                      php_stream_context *context STREAMS_DC) {
    if ((options & STREAM_USE_GLOB_DIR_OPEN) &&
        rapira_orig_glob_wrapper != NULL) {
        return rapira_vfs_glob_dir_opener(wrapper, path, mode, options,
                                          opened_path, context STREAMS_REL_CC);
    }

    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    const void *entries = NULL;
    size_t count = 0;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    size_t path_len = strlen(path);
    int rc = rapira_rs_vfs_opendir(path, path_len, cwd, cwd_len, &entries,
                                   &count, canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        path = rapira_vfs_mount_exit_url(path);
        return rapira_orig_plain_wops->dir_opener(
            wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
    }
    if (!(options & STREAM_DISABLE_OPEN_BASEDIR) &&
        rapira_vfs_check_open_basedir(rc == RAPIRA_VFS_FOUND ? canon : path,
                                      rc == RAPIRA_VFS_FOUND ? canon_len
                                                             : path_len,
                                      cwd, cwd_len, true)) {
        return NULL;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        int err = rapira_vfs_errno(rc);
        errno = err;
        rapira_vfs_wrapper_error(wrapper, context, options, err);
        return NULL;
    }
    rapira_vfs_dir_handle_t *h = emalloc(sizeof(*h));
    h->entries = entries;
    h->count = count;
    h->pos = 0;
    php_stream *stream =
        php_stream_alloc_rel(&rapira_vfs_dir_stream_ops, h, NULL, mode);
    if (stream == NULL) {
        efree(h);
        return NULL;
    }
    return stream;
}

static int rapira_vfs_unlink(php_stream_wrapper *wrapper, const char *url,
                             int options, php_stream_context *context) {
    if (rapira_vfs_deny_write(url, NULL, options)) {
        return 0;
    }
    return rapira_orig_plain_wops->unlink(
        wrapper, rapira_vfs_mount_exit_url(url), options, context);
}

static int rapira_vfs_rename(php_stream_wrapper *wrapper, const char *url_from,
                             const char *url_to, int options,
                             php_stream_context *context) {
    if (rapira_vfs_deny_write(url_from, url_to, options)) {
        return 0;
    }
    return rapira_orig_plain_wops->rename(
        wrapper, rapira_vfs_mount_exit_url(url_from),
        rapira_vfs_mount_exit_url(url_to), options, context);
}

static int rapira_vfs_mkdir(php_stream_wrapper *wrapper, const char *url,
                            int mode, int options,
                            php_stream_context *context) {
    if (rapira_vfs_deny_write(url, NULL, options)) {
        return 0;
    }
    return rapira_orig_plain_wops->stream_mkdir(
        wrapper, rapira_vfs_mount_exit_url(url), mode, options, context);
}

static int rapira_vfs_rmdir(php_stream_wrapper *wrapper, const char *url,
                            int options, php_stream_context *context) {
    if (rapira_vfs_deny_write(url, NULL, options)) {
        return 0;
    }
    return rapira_orig_plain_wops->stream_rmdir(
        wrapper, rapira_vfs_mount_exit_url(url), options, context);
}

static int rapira_vfs_metadata(php_stream_wrapper *wrapper, const char *url,
                               int options, void *value,
                               php_stream_context *context) {
    if (rapira_vfs_deny_write(url, NULL, 0)) {
        return 0;
    }
    return rapira_orig_plain_wops->stream_metadata(
        wrapper, rapira_vfs_mount_exit_url(url), options, value, context);
}

static zend_string *rapira_vfs_resolve_path(zend_string *filename) {
    if (filename == NULL || ZSTR_LEN(filename) == 0 ||
        zend_str_has_nul_byte(filename)) {
        return NULL;
    }
    const char *fn = ZSTR_VAL(filename);
    size_t flen = ZSTR_LEN(filename);

    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    if (!rapira_vfs_can_use_include_path(fn, flen)) {
        int rc = rapira_rs_vfs_stat(fn, flen, cwd, cwd_len, true, NULL, canon,
                                    sizeof(canon), &canon_len);
        if (rc == RAPIRA_VFS_FOUND) {
            return zend_string_init(canon, canon_len, false);
        }
        if (rc != RAPIRA_VFS_OUTSIDE) {
            return NULL;
        }
        const char *host = rapira_vfs_mount_exit(fn, false);
        return host == fn ? rapira_orig_resolve_path(filename)
                          : php_resolve_path(host, strlen(host), NULL);
    }

    if (rapira_vfs_resolve_in_include_path(fn, flen, true, canon, &canon_len)) {
        return zend_string_init(canon, canon_len, false);
    }
    return NULL;
}

// ============================================================================
// CG(function_table) hooks (installed after php_module_startup / OPcache)
// ============================================================================

static zif_handler orig_file_exists = NULL;
static zif_handler orig_is_readable = NULL;
static zif_handler orig_is_writable = NULL;
static zif_handler orig_is_writeable = NULL;
static zif_handler orig_is_executable = NULL;
static zif_handler orig_is_file = NULL;
static zif_handler orig_is_dir = NULL;
static zif_handler orig_is_link = NULL;
static zif_handler orig_filesize = NULL;
static zif_handler orig_filemtime = NULL;
static zif_handler orig_fileatime = NULL;
static zif_handler orig_filectime = NULL;
static zif_handler orig_fileperms = NULL;
static zif_handler orig_fileinode = NULL;
static zif_handler orig_fileowner = NULL;
static zif_handler orig_filegroup = NULL;
static zif_handler orig_filetype = NULL;
static zif_handler orig_stat = NULL;
static zif_handler orig_lstat = NULL;
static zif_handler orig_copy = NULL;
static zif_handler orig_linkinfo = NULL;
static zif_handler orig_realpath = NULL;
static zif_handler orig_readlink = NULL;
static zif_handler orig_glob = NULL;
static zif_handler orig_chdir = NULL;
static zif_handler orig_getcwd = NULL;
static zif_handler orig_touch = NULL;
static zif_handler orig_chmod = NULL;
static zif_handler orig_chown = NULL;
static zif_handler orig_lchown = NULL;
static zif_handler orig_chgrp = NULL;
static zif_handler orig_lchgrp = NULL;
static zif_handler orig_symlink = NULL;
static zif_handler orig_link = NULL;

static void rapira_vfs_fill_stat_array(const zend_stat_t *sb,
                                       zval *return_value) {
    static const char *const keys[13] = {
        "dev",  "ino",   "mode",  "nlink", "uid",     "gid",    "rdev",
        "size", "atime", "mtime", "ctime", "blksize", "blocks",
    };
    zend_long vals[13] = {
        (zend_long)sb->st_dev,    (zend_long)sb->st_ino,
        (zend_long)sb->st_mode,   (zend_long)sb->st_nlink,
        (zend_long)sb->st_uid,    (zend_long)sb->st_gid,
        (zend_long)sb->st_rdev,   (zend_long)sb->st_size,
        (zend_long)sb->st_atime,  (zend_long)sb->st_mtime,
        (zend_long)sb->st_ctime,  (zend_long)sb->st_blksize,
        (zend_long)sb->st_blocks,
    };
    array_init_size(return_value, 26);
    for (size_t i = 0; i < 13; i++) {
        add_index_long(return_value, (zend_ulong)i, vals[i]);
    }
    for (size_t i = 0; i < 13; i++) {
        add_assoc_long(return_value, keys[i], vals[i]);
    }
}

static bool rapira_vfs_eval_stat(const char *path, size_t path_len, int type,
                                 bool throw_spl, zval *return_value) {
    // PHP sends host metadata requests to the plain wrapper. Avoid a second
    // lookup for absolute paths that cannot reach the mount.
    if (rapira_vfs_plain_host(path, path_len)) {
        return false;
    }

    bool follow_links = type != FS_IS_LINK && type != FS_LSTAT &&
                        type != FS_TYPE && type != FS_LPERMS;
    rapira_vfs_stat_t st;
    const char *local = path;
    // A replacement file wrapper also handles paths without a scheme.
    bool custom = php_stream_get_url_stream_wrappers_hash() !=
                  php_stream_get_url_stream_wrappers_hash_global();
    if ((custom || rapira_vfs_file_url(path, path_len)) &&
        ((path[0] != '/' &&
          rapira_rs_vfs_has_non_file_scheme(path, path_len)) ||
         php_stream_locate_url_wrapper(path, &local, 0) !=
             &php_plain_files_wrapper)) {
        return false;
    }
    size_t local_len = path_len - (size_t)(local - path);
    // A relative open_basedir entry needs the working directory even for an
    // absolute name.
    size_t cwd_len = 0;
    const char *cwd = local[0] != '/' || PG(open_basedir)
                          ? rapira_vfs_get_cwd(&cwd_len)
                          : NULL;
    int rc = rapira_rs_vfs_stat(local, local_len, cwd, cwd_len, follow_links,
                                &st, NULL, 0, NULL);
    bool access_check = type == FS_EXISTS || type == FS_IS_R ||
                        type == FS_IS_W || type == FS_IS_X;
    const char *host = NULL;
    if (rc == RAPIRA_VFS_OUTSIDE) {
        // PHP checks access and open_basedir before it calls the wrapper.
        // Otherwise let PHP keep the original name for diagnostics.
        if (!access_check && !PG(open_basedir)) {
            return false;
        }
        host = rapira_vfs_mount_exit(local, false);
        if (host == local) {
            return false;
        }
    }

    zend_error_handling err_handling;
    if (throw_spl) {
        zend_replace_error_handling(EH_THROW, spl_ce_RuntimeException,
                                    &err_handling);
    }
    if (host) {
        zend_string *target = zend_string_init(host, strlen(host), false);
        php_stat(target, type, return_value);
        zend_string_release(target);
        if (throw_spl) {
            zend_restore_error_handling(&err_handling);
        }
        return true;
    }
    bool obd_blocked = rapira_vfs_check_open_basedir(local, local_len, cwd,
                                                     cwd_len, true) != 0;
    // php_stat reports missing metadata, but existence checks return false.
    bool quiet = access_check || type == FS_IS_FILE || type == FS_IS_DIR ||
                 type == FS_IS_LINK || type == FS_LPERMS;
    if (!obd_blocked && rc != RAPIRA_VFS_FOUND && !quiet) {
        php_error_docref(NULL, E_WARNING, "%s failed for %.*s",
                         follow_links ? "stat" : "Lstat", (int)path_len, path);
    }
    if (throw_spl) {
        zend_restore_error_handling(&err_handling);
    }
    if (obd_blocked || rc != RAPIRA_VFS_FOUND) {
        RETVAL_FALSE;
        return true;
    }

    zend_stat_t sb;
    rapira_vfs_fill_stat(&st, &sb);
    switch (type) {
    case FS_EXISTS:
    case FS_IS_R:
        RETVAL_TRUE;
        break;
    case FS_IS_W:
        RETVAL_FALSE;
        break;
    case FS_IS_X:
        RETVAL_BOOL((sb.st_mode & 0111) != 0);
        break;
    case FS_PERMS:
    case FS_LPERMS:
        RETVAL_LONG((zend_long)sb.st_mode);
        break;
    case FS_INODE:
        RETVAL_LONG((zend_long)sb.st_ino);
        break;
    case FS_SIZE:
        RETVAL_LONG((zend_long)sb.st_size);
        break;
    case FS_OWNER:
        RETVAL_LONG((zend_long)sb.st_uid);
        break;
    case FS_GROUP:
        RETVAL_LONG((zend_long)sb.st_gid);
        break;
    case FS_ATIME:
        RETVAL_LONG((zend_long)sb.st_atime);
        break;
    case FS_MTIME:
        RETVAL_LONG((zend_long)sb.st_mtime);
        break;
    case FS_CTIME:
        RETVAL_LONG((zend_long)sb.st_ctime);
        break;
    case FS_TYPE:
        RETVAL_STRING(S_ISLNK(sb.st_mode)
                          ? "link"
                          : (S_ISDIR(sb.st_mode) ? "dir" : "file"));
        break;
    case FS_IS_FILE:
        RETVAL_BOOL(S_ISREG(sb.st_mode));
        break;
    case FS_IS_DIR:
        RETVAL_BOOL(S_ISDIR(sb.st_mode));
        break;
    case FS_IS_LINK:
        RETVAL_BOOL(S_ISLNK(sb.st_mode));
        break;
    case FS_STAT:
    case FS_LSTAT:
        rapira_vfs_fill_stat_array(&sb, return_value);
        break;
    default:
        RETVAL_FALSE;
        break;
    }
    return true;
}

static void rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAMETERS,
                                  zif_handler orig, int type) {
    zend_string *filename = NULL;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH_STR(filename)
    ZEND_PARSE_PARAMETERS_END();

    if (ZSTR_LEN(filename) == 0 ||
        !rapira_vfs_eval_stat(ZSTR_VAL(filename), ZSTR_LEN(filename), type,
                              false, return_value)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
    }
}

static ZEND_NAMED_FUNCTION(rapira_vfs_is_file) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_file,
                          FS_IS_FILE);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_dir) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_dir,
                          FS_IS_DIR);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_link) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_link,
                          FS_IS_LINK);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_filesize) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_filesize,
                          FS_SIZE);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_filemtime) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_filemtime,
                          FS_MTIME);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_fileatime) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_fileatime,
                          FS_ATIME);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_filectime) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_filectime,
                          FS_CTIME);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_fileperms) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_fileperms,
                          FS_PERMS);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_fileinode) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_fileinode,
                          FS_INODE);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_fileowner) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_fileowner,
                          FS_OWNER);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_filegroup) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_filegroup,
                          FS_GROUP);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_filetype) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_filetype,
                          FS_TYPE);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_stat) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_stat, FS_STAT);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_lstat) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_lstat,
                          FS_LSTAT);
}

// Keep saved frame arguments and pending state outside the setjmp frame.
static bool rapira_vfs_try_call(INTERNAL_FUNCTION_PARAMETERS,
                                zif_handler orig) {
    zend_try { orig(INTERNAL_FUNCTION_PARAM_PASSTHRU); }
    zend_catch { return false; }
    zend_end_try();
    return true;
}

static const char *rapira_vfs_resolve_host_arg(const char *path,
                                               bool allow_file_url) {
    if (!path) {
        return NULL;
    }
    return allow_file_url ? rapira_vfs_mount_exit_url(path)
                          : rapira_vfs_mount_exit_ex(path, false, true);
}

// Forward an escaping mount path to a PHP hook without using the host cwd.
static void rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAMETERS,
                                       zif_handler orig, uint32_t arg1,
                                       const char *orig1, uint32_t arg2,
                                       const char *orig2, bool allow_file_url) {
    const char *host1 = rapira_vfs_resolve_host_arg(orig1, allow_file_url);
    const char *host2 = rapira_vfs_resolve_host_arg(orig2, allow_file_url);
    bool swap1 = host1 != orig1;
    bool swap2 = host2 != orig2;
    if (!swap1 && !swap2) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    zend_string *str1 =
        swap1 ? zend_string_init(host1, strlen(host1), false) : NULL;
    zend_string *str2 =
        swap2 ? zend_string_init(host2, strlen(host2), false) : NULL;
    zval *slot1 = swap1 ? ZEND_CALL_ARG(execute_data, arg1) : NULL;
    zval *slot2 = swap2 ? ZEND_CALL_ARG(execute_data, arg2) : NULL;
    zval saved1;
    zval saved2;
    if (slot1) {
        saved1 = *slot1;
        ZVAL_STR(slot1, str1);
    }
    if (slot2) {
        saved2 = *slot2;
        ZVAL_STR(slot2, str2);
    }
    bool completed =
        rapira_vfs_try_call(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig);
    if (slot2) {
        *slot2 = saved2;
        zend_string_release(str2);
    }
    if (slot1) {
        *slot1 = saved1;
        zend_string_release(str1);
    }
    if (!completed) {
        zend_bailout();
    }
}

static ZEND_NAMED_FUNCTION(rapira_vfs_copy) {
    char *src = NULL;
    size_t src_len = 0;
    char *dst = NULL;
    size_t dst_len = 0;
    zval *zcontext = NULL;

    ZEND_PARSE_PARAMETERS_START(2, 3)
    Z_PARAM_PATH(src, src_len)
    Z_PARAM_PATH(dst, dst_len)
    Z_PARAM_OPTIONAL
    Z_PARAM_RESOURCE_OR_NULL(zcontext)
    ZEND_PARSE_PARAMETERS_END();
    (void)dst_len;

    if (rapira_vfs_deny_write(dst, NULL, REPORT_ERRORS)) {
        RETURN_FALSE;
    }

    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(src, src_len, cwd, cwd_len, true, &st, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_copy,
                                   1, src, 2, dst, true);
        return;
    }
    if (rapira_vfs_check_open_basedir(
            rc == RAPIRA_VFS_FOUND ? canon : src,
            rc == RAPIRA_VFS_FOUND ? canon_len : src_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        php_error_docref(NULL, E_WARNING, "Failed to open stream: %s",
                         rapira_vfs_strerror(rapira_vfs_errno(rc)));
        RETURN_FALSE;
    }
    if (st.is_dir) {
        php_error_docref(
            NULL, E_WARNING,
            "The first argument to copy() function cannot be a directory");
        RETURN_FALSE;
    }
    php_stream_context *ctx = php_stream_context_from_zval(zcontext, false);
    RETURN_BOOL(php_copy_file_ctx(canon, rapira_vfs_mount_exit_url(dst),
                                  STREAM_DISABLE_OPEN_BASEDIR, ctx) == SUCCESS);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_linkinfo) {
    char *path = NULL;
    size_t path_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(path, path_len)
    ZEND_PARSE_PARAMETERS_END();

    if (php_is_stream_path(path)) {
        orig_linkinfo(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(path, path_len, cwd, cwd_len, false, &st, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                   orig_linkinfo, 1, path, 0, NULL, false);
        return;
    }
    if (rapira_vfs_check_open_basedir(rc == RAPIRA_VFS_FOUND ? canon : path,
                                      rc == RAPIRA_VFS_FOUND ? canon_len
                                                             : path_len,
                                      cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        php_error_docref(NULL, E_WARNING, "%s",
                         rapira_vfs_strerror(rapira_vfs_errno(rc)));
        RETURN_LONG(-1);
    }
    zend_stat_t sb;
    rapira_vfs_fill_stat(&st, &sb);
    RETURN_LONG((zend_long)sb.st_dev);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_file_exists) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_file_exists,
                          FS_EXISTS);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_readable) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_readable,
                          FS_IS_R);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_writable) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_writable,
                          FS_IS_W);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_writeable) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_writeable,
                          FS_IS_W);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_executable) {
    rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_executable,
                          FS_IS_X);
}

static void rapira_vfs_realpath_result(INTERNAL_FUNCTION_PARAMETERS,
                                       const char *path, size_t path_len,
                                       zif_handler orig) {
    // Both realpath implementations use the literal name, even for file URLs.
    if (php_is_stream_path(path)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);
    if (!path_len && cwd) {
        path = cwd;
        path_len = cwd_len;
    }

    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(path, path_len, cwd, cwd_len, true, NULL, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        const char *host = rapira_vfs_mount_exit(path, false);
        if (host == path) {
            orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
            return;
        }
        if (!VCWD_REALPATH(host, canon) || php_check_open_basedir(canon)) {
            RETURN_FALSE;
        }
        RETURN_STRING(canon);
    }
    if (rc != RAPIRA_VFS_FOUND ||
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    RETURN_STRINGL(canon, canon_len);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_realpath) {
    char *path = NULL;
    size_t path_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(path, path_len)
    ZEND_PARSE_PARAMETERS_END();
    rapira_vfs_realpath_result(INTERNAL_FUNCTION_PARAM_PASSTHRU, path, path_len,
                               orig_realpath);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_readlink) {
    char *link = NULL;
    size_t link_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(link, link_len)
    ZEND_PARSE_PARAMETERS_END();

    if (php_is_stream_path(link)) {
        orig_readlink(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    char target[MAXPATHLEN];
    size_t target_len = 0;
    int rc = rapira_rs_vfs_readlink(link, link_len, cwd, cwd_len, target,
                                    sizeof(target), &target_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                   orig_readlink, 1, link, 0, NULL, false);
        return;
    }
    if (rapira_vfs_check_open_basedir(link, link_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        php_error_docref(NULL, E_WARNING, "%s",
                         rapira_vfs_strerror(rapira_vfs_errno(rc)));
        RETURN_FALSE;
    }
    RETURN_STRINGL(target, target_len);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_glob) {
    char *pattern = NULL;
    size_t pattern_len = 0;
    zend_long flags = 0;

    ZEND_PARSE_PARAMETERS_START(1, 2)
    Z_PARAM_PATH(pattern, pattern_len)
    Z_PARAM_OPTIONAL
    Z_PARAM_LONG(flags)
    ZEND_PARSE_PARAMETERS_END();

    if (pattern_len >= MAXPATHLEN ||
        (PHP_GLOB_AVAILABLE_FLAGS & flags) != flags) {
        orig_glob(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    int rc = rapira_glob_paths(pattern, pattern_len, flags, 0, return_value);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        orig_glob(INTERNAL_FUNCTION_PARAM_PASSTHRU);
    } else if (rc != RAPIRA_VFS_FOUND) {
        RETURN_FALSE;
    }
}

static ZEND_NAMED_FUNCTION(rapira_vfs_chdir) {
    char *dir = NULL;
    size_t dir_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(dir, dir_len)
    ZEND_PARSE_PARAMETERS_END();

    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = php_is_stream_path(dir)
                 ? RAPIRA_VFS_OUTSIDE
                 : rapira_rs_vfs_stat(dir, dir_len, cwd, cwd_len, true, &st,
                                      canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        const char *host = rapira_vfs_mount_exit(dir, false);
        if (host == dir) {
            orig_chdir(INTERNAL_FUNCTION_PARAM_PASSTHRU);
            if (Z_TYPE_P(return_value) != IS_TRUE) {
                return;
            }
        } else {
            if (php_check_open_basedir(host)) {
                RETURN_FALSE;
            }
            if (VCWD_CHDIR(host) != 0) {
                int err = errno;
                char message[1024];
                // PHP uses strerror_r for Unix error numbers.
                php_error_docref(
                    NULL, E_WARNING, "%s (errno %d)",
                    php_socket_strerror(err, message, sizeof(message)), err);
                RETURN_FALSE;
            }
            php_clear_stat_cache(false, NULL, 0);
        }
        rapira_vfs_cwd_len = 0;
        RETURN_TRUE;
    }
    if (rc != RAPIRA_VFS_FOUND || !st.is_dir) {
        int err = rc != RAPIRA_VFS_FOUND ? rapira_vfs_errno(rc) : ENOTDIR;
        php_error_docref(NULL, E_WARNING, "%s (errno %d)",
                         rapira_vfs_strerror(err), err);
        RETURN_FALSE;
    }
    if (rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    memcpy(rapira_vfs_cwd, canon, canon_len + 1);
    rapira_vfs_cwd_len = canon_len;
    php_clear_stat_cache(false, NULL, 0);
    RETURN_TRUE;
}

static ZEND_NAMED_FUNCTION(rapira_vfs_getcwd) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (rapira_vfs_cwd_len) {
        RETURN_STRINGL(rapira_vfs_cwd, rapira_vfs_cwd_len);
    }
    orig_getcwd(INTERNAL_FUNCTION_PARAM_PASSTHRU);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_touch) {
    char *path = NULL;
    size_t path_len = 0;
    zend_long mtime = 0;
    bool mtime_is_null = true;
    zend_long atime = 0;
    bool atime_is_null = true;

    ZEND_PARSE_PARAMETERS_START(1, 3)
    Z_PARAM_PATH(path, path_len)
    Z_PARAM_OPTIONAL
    Z_PARAM_LONG_OR_NULL(mtime, mtime_is_null)
    Z_PARAM_LONG_OR_NULL(atime, atime_is_null)
    ZEND_PARSE_PARAMETERS_END();
    (void)mtime;
    (void)atime;

    if ((!mtime_is_null || atime_is_null) && path_len > 0 &&
        rapira_vfs_deny_write(path, NULL, REPORT_ERRORS)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_touch, 1,
                               path, 0, NULL, true);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_chmod) {
    char *path = NULL;
    size_t path_len = 0;
    zend_long mode = 0;

    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_PATH(path, path_len)
    Z_PARAM_LONG(mode)
    ZEND_PARSE_PARAMETERS_END();
    (void)path_len;
    (void)mode;

    if (rapira_vfs_deny_write(path, NULL, REPORT_ERRORS)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_chmod, 1,
                               path, 0, NULL, true);
}

static void rapira_vfs_deny_owner_change(INTERNAL_FUNCTION_PARAMETERS,
                                         zif_handler orig) {
    char *path = NULL;
    size_t path_len = 0;
    zend_string *name = NULL;
    zend_long id = 0;

    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_PATH(path, path_len)
    Z_PARAM_STR_OR_LONG(name, id)
    ZEND_PARSE_PARAMETERS_END();
    (void)path_len;
    (void)name;
    (void)id;

    if (rapira_vfs_deny_write(path, NULL, REPORT_ERRORS)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig, 1, path,
                               0, NULL, true);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_chown) {
    rapira_vfs_deny_owner_change(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_chown);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_lchown) {
    rapira_vfs_deny_owner_change(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_lchown);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_chgrp) {
    rapira_vfs_deny_owner_change(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_chgrp);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_lchgrp) {
    rapira_vfs_deny_owner_change(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_lchgrp);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_symlink) {
    char *target = NULL;
    size_t target_len = 0;
    char *link = NULL;
    size_t link_len = 0;

    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_PATH(target, target_len)
    Z_PARAM_PATH(link, link_len)
    ZEND_PARSE_PARAMETERS_END();
    (void)target;
    (void)target_len;
    (void)link_len;

    // symlink() treats stream URLs as literal relative paths, not file:// URLs.
    if (rapira_vfs_deny_write_ex(link, NULL, REPORT_ERRORS, true)) {
        RETURN_FALSE;
    }
    // Keep the symlink target literal. Only translate the link path.
    rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_symlink,
                               2, link, 0, NULL, false);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_link) {
    char *target = NULL;
    size_t target_len = 0;
    char *link = NULL;
    size_t link_len = 0;

    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_PATH(target, target_len)
    Z_PARAM_PATH(link, link_len)
    ZEND_PARSE_PARAMETERS_END();
    (void)target_len;
    (void)link_len;

    // link() treats stream URLs as literal relative paths, not file:// URLs.
    if (rapira_vfs_deny_write_ex(target, link, REPORT_ERRORS, true)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_with_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_link, 1,
                               target, 2, link, false);
}

// ============================================================================
// SplFileInfo & GlobIterator hooks (bypass php_plain_files_wrapper in ext/spl)
// ============================================================================

static zif_handler orig_spl_is_readable = NULL;
static zif_handler orig_spl_is_writable = NULL;
static zif_handler orig_spl_is_executable = NULL;
static zif_handler orig_spl_is_file = NULL;
static zif_handler orig_spl_is_dir = NULL;
static zif_handler orig_spl_is_link = NULL;
static zif_handler orig_spl_get_size = NULL;
static zif_handler orig_spl_get_mtime = NULL;
static zif_handler orig_spl_get_atime = NULL;
static zif_handler orig_spl_get_ctime = NULL;
static zif_handler orig_spl_get_perms = NULL;
static zif_handler orig_spl_get_inode = NULL;
static zif_handler orig_spl_get_owner = NULL;
static zif_handler orig_spl_get_group = NULL;
static zif_handler orig_spl_get_type = NULL;
static zif_handler orig_spl_get_realpath = NULL;
static zif_handler orig_spl_get_link_target = NULL;
static zif_handler orig_spl_file_object_ctor = NULL;
static zif_handler orig_spl_open_file = NULL;

static zif_handler orig_glob_ctor = NULL;
static zif_handler orig_glob_count = NULL;
static zif_handler orig_glob_next = NULL;
static zif_handler orig_glob_rewind = NULL;
static zend_object_iterator *(*orig_glob_get_iterator)(zend_class_entry *ce,
                                                       zval *object,
                                                       int by_ref) = NULL;
static pthread_mutex_t rapira_glob_it_lock = PTHREAD_MUTEX_INITIALIZER;
static const zend_object_iterator_funcs *orig_glob_it_funcs = NULL;
static zend_object_iterator_funcs rapira_glob_it_funcs;

static inline spl_filesystem_object *rapira_spl_from_this(zval *zv) {
    return (spl_filesystem_object *)((char *)Z_OBJ_P(zv) -
                                     offsetof(spl_filesystem_object, std));
}

static inline rapira_vfs_glob_ctx *
rapira_spl_glob_ctx(const spl_filesystem_object *intern) {
    if (intern->type == SPL_FS_DIR && intern->u.dir.dirp != NULL &&
        intern->u.dir.dirp->ops == &rapira_vfs_glob_stream_ops) {
        return (rapira_vfs_glob_ctx *)intern->u.dir.dirp->abstract;
    }
    return NULL;
}

static bool rapira_spl_pathname(const spl_filesystem_object *intern,
                                bool prefer_orig, char *out_buf, size_t out_cap,
                                size_t *out_len) {
    rapira_vfs_glob_ctx *gctx = rapira_spl_glob_ctx(intern);
    if (gctx != NULL) {
        if (prefer_orig && !intern->file_name &&
            !intern->u.dir.entry.d_name[0]) {
            return false;
        }
        return gctx->current && rapira_copy_path(ZSTR_VAL(gctx->current),
                                                 ZSTR_LEN(gctx->current),
                                                 out_buf, out_cap, out_len);
    }

    if (intern->type == SPL_FS_DIR) {
        if (intern->file_name != NULL && ZSTR_LEN(intern->file_name) > 0) {
            return rapira_copy_path(ZSTR_VAL(intern->file_name),
                                    ZSTR_LEN(intern->file_name), out_buf,
                                    out_cap, out_len);
        }
        if (intern->u.dir.entry.d_name[0] == '\0') {
            return false;
        }
        zend_string *dir_path = spl_filesystem_object_get_path(intern);
        size_t dlen = dir_path ? ZSTR_LEN(dir_path) : 0;
        size_t nlen = strlen(intern->u.dir.entry.d_name);
        if (dlen == 0) {
            if (dir_path != NULL) {
                zend_string_release(dir_path);
            }
            return rapira_copy_path(intern->u.dir.entry.d_name, nlen, out_buf,
                                    out_cap, out_len);
        }
        if (dlen + 1 + nlen + 1 > out_cap) {
            zend_string_release(dir_path);
            return false;
        }
        memcpy(out_buf, ZSTR_VAL(dir_path), dlen);
        zend_string_release(dir_path);
        if (out_buf[dlen - 1] != '/') {
            out_buf[dlen++] = '/';
        }
        memcpy(out_buf + dlen, intern->u.dir.entry.d_name, nlen + 1);
        *out_len = dlen + nlen;
        return true;
    }

    zend_string *src = (prefer_orig && intern->orig_path != NULL)
                           ? intern->orig_path
                           : intern->file_name;
    return src != NULL && rapira_copy_path(ZSTR_VAL(src), ZSTR_LEN(src),
                                           out_buf, out_cap, out_len);
}

static void rapira_spl_stat_method(INTERNAL_FUNCTION_PARAMETERS,
                                   zif_handler orig, int type) {
    ZEND_PARSE_PARAMETERS_NONE();
    spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    rapira_vfs_glob_ctx *ctx = rapira_spl_glob_ctx(intern);
    if (ctx && ctx->current && !intern->file_name &&
        !intern->u.dir.entry.d_name[0]) {
        // A trailing slash leaves no entry name for SPL to save on the first
        // stat.
        intern->file_name = zend_string_copy(ctx->current);
    }
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, false, path, sizeof(path), &path_len) ||
        !rapira_vfs_eval_stat(path, path_len, type, true, return_value)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
    }
}

static ZEND_NAMED_FUNCTION(rapira_spl_is_readable) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                           orig_spl_is_readable, FS_IS_R);
}
static ZEND_NAMED_FUNCTION(rapira_spl_is_writable) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                           orig_spl_is_writable, FS_IS_W);
}
static ZEND_NAMED_FUNCTION(rapira_spl_is_executable) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                           orig_spl_is_executable, FS_IS_X);
}
static ZEND_NAMED_FUNCTION(rapira_spl_is_file) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_is_file,
                           FS_IS_FILE);
}
static ZEND_NAMED_FUNCTION(rapira_spl_is_dir) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_is_dir,
                           FS_IS_DIR);
}
static ZEND_NAMED_FUNCTION(rapira_spl_is_link) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_is_link,
                           FS_IS_LINK);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_size) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_size,
                           FS_SIZE);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_mtime) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_mtime,
                           FS_MTIME);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_atime) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_atime,
                           FS_ATIME);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_ctime) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_ctime,
                           FS_CTIME);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_perms) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_perms,
                           FS_PERMS);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_inode) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_inode,
                           FS_INODE);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_owner) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_owner,
                           FS_OWNER);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_group) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_group,
                           FS_GROUP);
}
static ZEND_NAMED_FUNCTION(rapira_spl_get_type) {
    rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_get_type,
                           FS_TYPE);
}

// openFile uses the source pathname when the class inherits the SPL
// constructor.
static void rapira_spl_open(INTERNAL_FUNCTION_PARAMETERS, zif_handler orig) {
    bool from_info = orig == orig_spl_open_file;
    spl_filesystem_object *self = rapira_spl_from_this(ZEND_THIS);
    zend_string *mode_str = ZSTR_CHAR('r');
    bool use_include_path = false;
    zval *zcontext = NULL;
    char path[MAXPATHLEN];
    const char *fn;
    size_t fn_len;

    if (from_info) {
        if (zend_parse_parameters(ZEND_NUM_ARGS(), "|Sbr!", &mode_str,
                                  &use_include_path, &zcontext) == FAILURE) {
            RETURN_THROWS();
        }
        if (!self->file_class->constructor ||
            self->file_class->constructor->common.scope !=
                spl_ce_SplFileObject ||
            !rapira_spl_pathname(self, false, path, sizeof(path), &fn_len) ||
            fn_len == 0) {
            orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
            return;
        }
        fn = path;
    } else {
        zend_string *filename;
        if (zend_parse_parameters(ZEND_NUM_ARGS(), "P|Sbr!", &filename,
                                  &mode_str, &use_include_path,
                                  &zcontext) == FAILURE) {
            RETURN_THROWS();
        }
        fn = ZSTR_VAL(filename);
        fn_len = ZSTR_LEN(filename);
        if (fn_len == 0 || self->u.file.stream) {
            orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
            return;
        }
    }
    // Let SPL install its exception handler before PHP looks up a URL wrapper.
    const char *local;
    if ((!use_include_path && !PG(open_basedir)) ||
        (fn[0] != '/' && rapira_rs_vfs_has_non_file_scheme(fn, fn_len)) ||
        php_stream_locate_url_wrapper(fn, &local, 0) !=
            &php_plain_files_wrapper) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    size_t local_len = fn_len - (size_t)(local - fn);
    int rc = rapira_rs_vfs_stat(local, local_len, cwd, cwd_len, true, NULL,
                                canon, sizeof(canon), &canon_len);
    const char *host =
        rc == RAPIRA_VFS_OUTSIDE ? rapira_vfs_mount_exit(local, false) : local;
    bool escaped = rc == RAPIRA_VFS_OUTSIDE && host != local;
    if ((rc != RAPIRA_VFS_OUTSIDE || escaped) && PG(open_basedir)) {
        zend_error_handling handling;
        zend_replace_error_handling(EH_THROW, spl_ce_RuntimeException,
                                    &handling);
        bool blocked = escaped ? php_check_open_basedir(host) != 0
                               : rapira_vfs_check_open_basedir(
                                     local, local_len, cwd, cwd_len, true) != 0;
        zend_restore_error_handling(&handling);
        if (blocked) {
            RETURN_THROWS();
        }
    }
    bool search =
        use_include_path && rapira_vfs_can_use_include_path(fn, fn_len);
    if (!search && rc == RAPIRA_VFS_OUTSIDE && !escaped) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    zval *include_arg = use_include_path
                            ? ZEND_CALL_ARG(execute_data, from_info ? 2 : 3)
                            : NULL;
    zval saved_include;
    if (include_arg) {
        saved_include = *include_arg;
        ZVAL_FALSE(include_arg);
    }

    // php_stat uses the host cwd. The plain opener restores open_basedir
    // before it checks the actual target.
    rapira_spl_open_t pending = {
        .frame = execute_data,
        .search = search,
        .selected = canon,
        .length = use_include_path && !search && rc == RAPIRA_VFS_FOUND
                      ? canon_len
                      : 0,
        .open_basedir = PG(open_basedir),
    };
    rapira_spl_open_t *previous = rapira_spl_pending;
    rapira_spl_pending = &pending;
    if (rc != RAPIRA_VFS_OUTSIDE || escaped) {
        PG(open_basedir) = NULL;
    }
    bool completed =
        rapira_vfs_try_call(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig);
    if (rapira_spl_pending == &pending) {
        PG(open_basedir) = pending.open_basedir;
    }
    rapira_spl_pending = previous;
    if (include_arg) {
        *include_arg = saved_include;
    }
    if (!completed) {
        zend_bailout();
    }
    if (EG(exception) || !pending.length) {
        return;
    }
    canon_len = pending.length;

    // PHP sets the stream URI from the original argument after the opener
    // returns.
    spl_filesystem_object *intern =
        from_info ? rapira_spl_from_this(return_value) : self;
    php_stream *stream = intern->u.file.stream;
    ZEND_ASSERT(stream != NULL);
    if (pending.wrapper) {
        stream->wrapper = pending.wrapper;
    }
    char *uri = stream->orig_path;
    stream->orig_path = pestrndup(canon, canon_len, stream->is_persistent);
    pefree(uri, stream->is_persistent);
    zend_string *previous_path = intern->orig_path;
    intern->orig_path = zend_string_init(canon, canon_len, false);
    zend_string_release(previous_path);
    // openFile keeps the path of its source object.
    if (!from_info) {
        const char *slash = strrchr(canon, '/');
        previous_path = intern->path;
        intern->path =
            zend_string_init(canon, slash ? (size_t)(slash - canon) : 0, false);
        zend_string_release(previous_path);
    }
}

static ZEND_NAMED_FUNCTION(rapira_spl_file_object_ctor) {
    rapira_spl_open(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                    orig_spl_file_object_ctor);
}

static ZEND_NAMED_FUNCTION(rapira_spl_open_file) {
    rapira_spl_open(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_spl_open_file);
}

static ZEND_NAMED_FUNCTION(rapira_spl_get_realpath) {
    ZEND_PARSE_PARAMETERS_NONE();
    spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, true, path, sizeof(path), &path_len)) {
        zend_string *src =
            intern->orig_path != NULL ? intern->orig_path : intern->file_name;
        if (intern->type == SPL_FS_DIR || !rapira_vfs_cwd_len ||
            (src && ZSTR_LEN(src))) {
            orig_spl_get_realpath(INTERNAL_FUNCTION_PARAM_PASSTHRU);
            return;
        }
        path[0] = '\0';
    }
    rapira_vfs_realpath_result(INTERNAL_FUNCTION_PARAM_PASSTHRU, path, path_len,
                               orig_spl_get_realpath);
}

static ZEND_NAMED_FUNCTION(rapira_spl_get_link_target) {
    ZEND_PARSE_PARAMETERS_NONE();
    spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, false, path, sizeof(path), &path_len) ||
        php_is_stream_path(path)) {
        orig_spl_get_link_target(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    size_t cwd_len;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);

    char target[MAXPATHLEN];
    size_t target_len = 0;
    int rc = rapira_rs_vfs_readlink(path, path_len, cwd, cwd_len, target,
                                    sizeof(target), &target_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        const char *host = rapira_vfs_mount_exit(path, false);
        if (host == path) {
            orig_spl_get_link_target(INTERNAL_FUNCTION_PARAM_PASSTHRU);
            return;
        }
        ssize_t ret = php_sys_readlink(host, target, sizeof(target) - 1);
        if (ret == -1) {
            int err = errno;
            char message[1024];
            zend_throw_exception_ex(
                spl_ce_RuntimeException, 0,
                "Unable to read link %.*s, error: %s", (int)path_len, path,
                php_socket_strerror(err, message, sizeof(message)));
            RETURN_THROWS();
        }
        RETURN_STRINGL(target, (size_t)ret);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        zend_throw_exception_ex(
            spl_ce_RuntimeException, 0, "Unable to read link %.*s, error: %s",
            (int)path_len, path, rapira_vfs_strerror(rapira_vfs_errno(rc)));
        RETURN_THROWS();
    }
    RETURN_STRINGL(target, target_len);
}

static void rapira_vfs_glob_sync_path(spl_filesystem_object *intern) {
    rapira_vfs_glob_ctx *gctx = rapira_spl_glob_ctx(intern);
    if (gctx == NULL) {
        return;
    }
    if (intern->path != NULL) {
        zend_string_release(intern->path);
        intern->path = NULL;
    }
    if (intern->file_name != NULL) {
        zend_string_release(intern->file_name);
        intern->file_name = NULL;
    }
    if (gctx->dir_len > 0) {
        intern->path =
            zend_string_init(ZSTR_VAL(gctx->current), gctx->dir_len, false);
    }
}

static void rapira_glob_call_and_sync(INTERNAL_FUNCTION_PARAMETERS,
                                      zif_handler orig) {
    orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
    if (!EG(exception)) {
        rapira_vfs_glob_sync_path(rapira_spl_from_this(ZEND_THIS));
    }
}

static ZEND_NAMED_FUNCTION(rapira_glob_ctor) {
    rapira_glob_call_and_sync(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_glob_ctor);
}
static ZEND_NAMED_FUNCTION(rapira_glob_next) {
    rapira_glob_call_and_sync(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_glob_next);
}
static ZEND_NAMED_FUNCTION(rapira_glob_rewind) {
    rapira_glob_call_and_sync(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                              orig_glob_rewind);
}

static ZEND_NAMED_FUNCTION(rapira_glob_count) {
    ZEND_PARSE_PARAMETERS_NONE();
    rapira_vfs_glob_ctx *gctx =
        rapira_spl_glob_ctx(rapira_spl_from_this(ZEND_THIS));
    if (gctx == NULL) {
        orig_glob_count(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    RETURN_LONG((zend_long)zend_hash_num_elements(Z_ARRVAL(gctx->paths)));
}

static void rapira_glob_it_move_forward(zend_object_iterator *iter) {
    orig_glob_it_funcs->move_forward(iter);
    if (Z_TYPE(iter->data) == IS_OBJECT) {
        rapira_vfs_glob_sync_path(rapira_spl_from_this(&iter->data));
    }
}

static void rapira_glob_it_rewind(zend_object_iterator *iter) {
    orig_glob_it_funcs->rewind(iter);
    if (Z_TYPE(iter->data) == IS_OBJECT) {
        rapira_vfs_glob_sync_path(rapira_spl_from_this(&iter->data));
    }
}

static zend_object_iterator *
rapira_glob_get_iterator(zend_class_entry *ce, zval *object, int by_ref) {
    zend_object_iterator *iter = orig_glob_get_iterator(ce, object, by_ref);
    if (iter != NULL && Z_TYPE_P(object) == IS_OBJECT) {
        spl_filesystem_object *intern = rapira_spl_from_this(object);
        if (rapira_spl_glob_ctx(intern) != NULL) {
            pthread_mutex_lock(&rapira_glob_it_lock);
            if (orig_glob_it_funcs == NULL) {
                orig_glob_it_funcs = iter->funcs;
                rapira_glob_it_funcs = *orig_glob_it_funcs;
                rapira_glob_it_funcs.move_forward = rapira_glob_it_move_forward;
                rapira_glob_it_funcs.rewind = rapira_glob_it_rewind;
            }
            pthread_mutex_unlock(&rapira_glob_it_lock);
            iter->funcs = &rapira_glob_it_funcs;
            rapira_vfs_glob_sync_path(intern);
        }
    }
    return iter;
}

// ============================================================================
// Hook installation helpers
// ============================================================================

typedef struct {
    const char *name;
    size_t len;
    zif_handler replacement;
    zif_handler *saved;
} rapira_fn_hook_t;

static void rapira_vfs_swap_spl_method(zend_class_entry *base_ce,
                                       const rapira_fn_hook_t *hook) {
    zend_function *base_fn =
        zend_hash_str_find_ptr(&base_ce->function_table, hook->name, hook->len);
    if (base_fn == NULL || base_fn->type != ZEND_INTERNAL_FUNCTION) {
        return;
    }
    zif_handler orig = base_fn->internal_function.handler;
    *hook->saved = orig;

    zend_class_entry *ce = NULL;
    ZEND_HASH_FOREACH_PTR(CG(class_table), ce) {
        if (!instanceof_function(ce, base_ce)) {
            continue;
        }
        zend_function *fn =
            zend_hash_str_find_ptr(&ce->function_table, hook->name, hook->len);
        if (fn != NULL && fn->type == ZEND_INTERNAL_FUNCTION &&
            fn->internal_function.handler == orig) {
            fn->internal_function.handler = hook->replacement;
        }
    }
    ZEND_HASH_FOREACH_END();
}

static zend_result (*rapira_orig_post_startup_cb)(void) = NULL;
static void rapira_vfs_install_post_startup_hooks(void);

static zend_result rapira_vfs_post_startup_cb(void) {
    if (rapira_orig_post_startup_cb != NULL &&
        rapira_orig_post_startup_cb() != SUCCESS) {
        return FAILURE;
    }
    rapira_vfs_install_post_startup_hooks();
    return SUCCESS;
}

// Runs inside PHP_MINIT_FUNCTION(rapira), before OPcache initializes.
void rapira_vfs_minit(void) {
    if (!rapira_rs_vfs_active()) {
        return;
    }
    rapira_vfs_uid = getuid();
    rapira_vfs_gid = getgid();
    // Mix the bundle identity into zend_system_id so persistent
    // opcache.file_cache entries never cross bundle versions.
    const char *bundle_id = NULL;
    size_t bundle_id_len = 0;
    if (rapira_rs_vfs_bundle_id(&bundle_id, &bundle_id_len) &&
        bundle_id_len > 0) {
        zend_add_system_entropy("rapira", "bundle", bundle_id, bundle_id_len);
    }
    rapira_set_startup_ini_entry(ZEND_STRL("opcache.validate_timestamps"),
                                 ZEND_STRL("0"));
    rapira_set_startup_ini_entry(ZEND_STRL("opcache.validate_permission"),
                                 ZEND_STRL("0"));
    rapira_set_startup_ini_entry(ZEND_STRL("opcache.file_update_protection"),
                                 ZEND_STRL("0"));
    rapira_set_startup_ini_entry(ZEND_STRL("opcache.revalidate_path"),
                                 ZEND_STRL("1"));

    rapira_orig_plain_wops = php_plain_files_wrapper.wops;
    rapira_vfs_plain_wops = *rapira_orig_plain_wops;
    rapira_vfs_plain_wops.stream_opener = rapira_vfs_stream_opener;
    rapira_vfs_plain_wops.url_stat = rapira_vfs_url_stat;
    rapira_vfs_plain_wops.dir_opener = rapira_vfs_dir_opener;
    rapira_vfs_plain_wops.unlink = rapira_vfs_unlink;
    rapira_vfs_plain_wops.rename = rapira_vfs_rename;
    rapira_vfs_plain_wops.stream_mkdir = rapira_vfs_mkdir;
    rapira_vfs_plain_wops.stream_rmdir = rapira_vfs_rmdir;
    rapira_vfs_plain_wops.stream_metadata = rapira_vfs_metadata;
    php_plain_files_wrapper.wops = &rapira_vfs_plain_wops;

    rapira_orig_resolve_path = zend_resolve_path;
    zend_resolve_path = rapira_vfs_resolve_path;

    // Chain into zend_post_startup_cb so VFS function, glob://, and SPL hooks
    // install after all module MINITs and before OPcache runs opcache.preload.
    rapira_orig_post_startup_cb = zend_post_startup_cb;
    zend_post_startup_cb = rapira_vfs_post_startup_cb;
}

// Runs from zend_post_startup_cb after all module MINITs and before
// opcache.preload.
static void rapira_vfs_install_post_startup_hooks(void) {
    if (!rapira_rs_vfs_active()) {
        return;
    }

    static const rapira_fn_hook_t fn_hooks[] = {
        {ZEND_STRL("file_exists"), rapira_vfs_file_exists, &orig_file_exists},
        {ZEND_STRL("is_readable"), rapira_vfs_is_readable, &orig_is_readable},
        {ZEND_STRL("is_writable"), rapira_vfs_is_writable, &orig_is_writable},
        {
            ZEND_STRL("is_writeable"),
            rapira_vfs_is_writeable,
            &orig_is_writeable,
        },
        {
            ZEND_STRL("is_executable"),
            rapira_vfs_is_executable,
            &orig_is_executable,
        },
        {ZEND_STRL("is_file"), rapira_vfs_is_file, &orig_is_file},
        {ZEND_STRL("is_dir"), rapira_vfs_is_dir, &orig_is_dir},
        {ZEND_STRL("is_link"), rapira_vfs_is_link, &orig_is_link},
        {ZEND_STRL("filesize"), rapira_vfs_filesize, &orig_filesize},
        {ZEND_STRL("filemtime"), rapira_vfs_filemtime, &orig_filemtime},
        {ZEND_STRL("fileatime"), rapira_vfs_fileatime, &orig_fileatime},
        {ZEND_STRL("filectime"), rapira_vfs_filectime, &orig_filectime},
        {ZEND_STRL("fileperms"), rapira_vfs_fileperms, &orig_fileperms},
        {ZEND_STRL("fileinode"), rapira_vfs_fileinode, &orig_fileinode},
        {ZEND_STRL("fileowner"), rapira_vfs_fileowner, &orig_fileowner},
        {ZEND_STRL("filegroup"), rapira_vfs_filegroup, &orig_filegroup},
        {ZEND_STRL("filetype"), rapira_vfs_filetype, &orig_filetype},
        {ZEND_STRL("stat"), rapira_vfs_stat, &orig_stat},
        {ZEND_STRL("lstat"), rapira_vfs_lstat, &orig_lstat},
        {ZEND_STRL("copy"), rapira_vfs_copy, &orig_copy},
        {ZEND_STRL("linkinfo"), rapira_vfs_linkinfo, &orig_linkinfo},
        {ZEND_STRL("realpath"), rapira_vfs_realpath, &orig_realpath},
        {ZEND_STRL("readlink"), rapira_vfs_readlink, &orig_readlink},
        {ZEND_STRL("glob"), rapira_vfs_glob, &orig_glob},
        {ZEND_STRL("chdir"), rapira_vfs_chdir, &orig_chdir},
        {ZEND_STRL("getcwd"), rapira_vfs_getcwd, &orig_getcwd},
        {ZEND_STRL("touch"), rapira_vfs_touch, &orig_touch},
        {ZEND_STRL("chmod"), rapira_vfs_chmod, &orig_chmod},
        {ZEND_STRL("chown"), rapira_vfs_chown, &orig_chown},
        {ZEND_STRL("lchown"), rapira_vfs_lchown, &orig_lchown},
        {ZEND_STRL("chgrp"), rapira_vfs_chgrp, &orig_chgrp},
        {ZEND_STRL("lchgrp"), rapira_vfs_lchgrp, &orig_lchgrp},
        {ZEND_STRL("symlink"), rapira_vfs_symlink, &orig_symlink},
        {ZEND_STRL("link"), rapira_vfs_link, &orig_link},
    };
    for (size_t i = 0; i < sizeof(fn_hooks) / sizeof(fn_hooks[0]); i++) {
        zend_function *fn = zend_hash_str_find_ptr(
            CG(function_table), fn_hooks[i].name, fn_hooks[i].len);
        if (fn != NULL && fn->type == ZEND_INTERNAL_FUNCTION) {
            *fn_hooks[i].saved = fn->internal_function.handler;
            fn->internal_function.handler = fn_hooks[i].replacement;
        }
    }

    php_stream_wrapper *orig_glob_w = zend_hash_str_find_ptr(
        php_stream_get_url_stream_wrappers_hash_global(), ZEND_STRL("glob"));
    if (orig_glob_w != NULL && orig_glob_w->wops != NULL &&
        orig_glob_w->wops->dir_opener != NULL) {
        rapira_orig_glob_wrapper = orig_glob_w;
        php_unregister_url_stream_wrapper("glob");
        php_register_url_stream_wrapper("glob", &rapira_vfs_glob_wrapper);
    }

    if (spl_ce_SplFileInfo != NULL) {
        static const rapira_fn_hook_t spl_hooks[] = {
            {ZEND_STRL("openfile"), rapira_spl_open_file, &orig_spl_open_file},
            {
                ZEND_STRL("isreadable"),
                rapira_spl_is_readable,
                &orig_spl_is_readable,
            },
            {
                ZEND_STRL("iswritable"),
                rapira_spl_is_writable,
                &orig_spl_is_writable,
            },
            {
                ZEND_STRL("isexecutable"),
                rapira_spl_is_executable,
                &orig_spl_is_executable,
            },
            {ZEND_STRL("isfile"), rapira_spl_is_file, &orig_spl_is_file},
            {ZEND_STRL("isdir"), rapira_spl_is_dir, &orig_spl_is_dir},
            {ZEND_STRL("islink"), rapira_spl_is_link, &orig_spl_is_link},
            {ZEND_STRL("getsize"), rapira_spl_get_size, &orig_spl_get_size},
            {ZEND_STRL("getmtime"), rapira_spl_get_mtime, &orig_spl_get_mtime},
            {ZEND_STRL("getatime"), rapira_spl_get_atime, &orig_spl_get_atime},
            {ZEND_STRL("getctime"), rapira_spl_get_ctime, &orig_spl_get_ctime},
            {ZEND_STRL("getperms"), rapira_spl_get_perms, &orig_spl_get_perms},
            {ZEND_STRL("getinode"), rapira_spl_get_inode, &orig_spl_get_inode},
            {ZEND_STRL("getowner"), rapira_spl_get_owner, &orig_spl_get_owner},
            {ZEND_STRL("getgroup"), rapira_spl_get_group, &orig_spl_get_group},
            {ZEND_STRL("gettype"), rapira_spl_get_type, &orig_spl_get_type},
            {
                ZEND_STRL("getrealpath"),
                rapira_spl_get_realpath,
                &orig_spl_get_realpath,
            },
            {
                ZEND_STRL("getlinktarget"),
                rapira_spl_get_link_target,
                &orig_spl_get_link_target,
            },
        };
        for (size_t i = 0; i < sizeof(spl_hooks) / sizeof(spl_hooks[0]); i++) {
            rapira_vfs_swap_spl_method(spl_ce_SplFileInfo, &spl_hooks[i]);
        }
    }

    if (spl_ce_SplFileObject != NULL) {
        static const rapira_fn_hook_t file_obj_hook = {
            ZEND_STRL("__construct"),
            rapira_spl_file_object_ctor,
            &orig_spl_file_object_ctor,
        };
        rapira_vfs_swap_spl_method(spl_ce_SplFileObject, &file_obj_hook);
    }

    if (spl_ce_GlobIterator != NULL) {
        static const rapira_fn_hook_t glob_hooks[] = {
            {ZEND_STRL("__construct"), rapira_glob_ctor, &orig_glob_ctor},
            {ZEND_STRL("count"), rapira_glob_count, &orig_glob_count},
            {ZEND_STRL("next"), rapira_glob_next, &orig_glob_next},
            {ZEND_STRL("rewind"), rapira_glob_rewind, &orig_glob_rewind},
        };
        for (size_t i = 0; i < sizeof(glob_hooks) / sizeof(glob_hooks[0]);
             i++) {
            rapira_vfs_swap_spl_method(spl_ce_GlobIterator, &glob_hooks[i]);
        }
        if (spl_ce_GlobIterator->get_iterator != NULL) {
            orig_glob_get_iterator = spl_ce_GlobIterator->get_iterator;
            spl_ce_GlobIterator->get_iterator = rapira_glob_get_iterator;
        }
    }
}
