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
#include <main/php_glob.h>
#include <main/php_streams.h>

// Status codes returned by the Rust VFS bridge (crates/sapi/src/vfs.rs).
enum {
    RAPIRA_VFS_OUTSIDE = 0,
    RAPIRA_VFS_FOUND = 1,
    RAPIRA_VFS_NOT_FOUND = -1,
    RAPIRA_VFS_LOOP = -2,
    RAPIRA_VFS_NOT_DIR = -3,
    RAPIRA_VFS_IS_DIR = -4,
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
} rapira_vfs_file_t;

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
                              char *canon_buf, size_t canon_cap,
                              size_t *canon_len);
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
                              void **out_list, size_t *out_blocked);
extern size_t rapira_rs_vfs_glob_count(const void *list);
extern bool rapira_rs_vfs_glob_get(const void *list, size_t index,
                                   const char **out_ptr, size_t *out_len);
extern void rapira_rs_vfs_glob_free(void *list);

// Process uid and gid cached once in rapira_vfs_minit().
static uid_t rapira_vfs_uid = 0;
static gid_t rapira_vfs_gid = 0;

// Per-thread virtual working directory when inside /app.
ZEND_TLS char rapira_vfs_cwd[MAXPATHLEN];
ZEND_TLS size_t rapira_vfs_cwd_len = 0;
ZEND_TLS bool rapira_vfs_cwd_active = false;
ZEND_TLS zend_stat_t rapira_vfs_script_stat;

const char *rapira_vfs_get_cwd(size_t *len) {
    if (!rapira_vfs_cwd_active) {
        if (len != NULL) {
            *len = 0;
        }
        return NULL;
    }
    if (len != NULL) {
        *len = rapira_vfs_cwd_len;
    }
    return rapira_vfs_cwd;
}

void rapira_vfs_set_cwd_from_script(const char *script_path) {
    if (!rapira_rs_vfs_active() || script_path == NULL ||
        !rapira_rs_vfs_is_under_root(script_path, strlen(script_path), NULL,
                                     0)) {
        rapira_vfs_cwd_active = false;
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
    rapira_vfs_cwd_active = true;
    // Prevent php_execute_script_ex from calling VCWD_CHDIR_FILE on the virtual
    // path.
    SG(options) |= SAPI_OPTION_NO_CHDIR;
}

static inline void rapira_vfs_current_cwd(const char **cwd, size_t *cwd_len) {
    *cwd = rapira_vfs_cwd_active ? rapira_vfs_cwd : NULL;
    *cwd_len = rapira_vfs_cwd_active ? rapira_vfs_cwd_len : 0;
}

static bool rapira_vfs_push_segments(const char *src, size_t len, char *out,
                                     size_t out_cap, size_t *pos) {
    size_t i = 0;
    while (i < len) {
        while (i < len && src[i] == '/') {
            i++;
        }
        size_t start = i;
        while (i < len && src[i] != '/') {
            i++;
        }
        size_t seg_len = i - start;
        if (seg_len == 0 || (seg_len == 1 && src[start] == '.')) {
            continue;
        }
        if (seg_len == 2 && src[start] == '.' && src[start + 1] == '.') {
            while (*pos > 0 && out[*pos - 1] != '/') {
                (*pos)--;
            }
            if (*pos > 0) {
                (*pos)--;
            }
            continue;
        }
        // Reserve room for leading '/', segment, optional trailing '/', and
        // NUL.
        if (*pos + 1 + seg_len + 2 > out_cap) {
            return false;
        }
        out[(*pos)++] = '/';
        memcpy(out + *pos, src + start, seg_len);
        *pos += seg_len;
    }
    return true;
}

// Resolves a relative path that escapes /app against the virtual VFS cwd so
// host fallback uses the virtual location instead of the process OS cwd.
static bool rapira_vfs_anchor_outside_path(const char *path, size_t path_len,
                                           char *out, size_t out_cap,
                                           size_t *out_len) {
    if (!rapira_vfs_cwd_active || path == NULL || path_len == 0 ||
        path[0] == '/' || rapira_rs_vfs_has_non_file_scheme(path, path_len) ||
        (path_len >= 7 && strncasecmp(path, "file://", 7) == 0)) {
        return false;
    }
    size_t pos = 0;
    if (!rapira_vfs_push_segments(rapira_vfs_cwd, rapira_vfs_cwd_len, out,
                                  out_cap, &pos) ||
        !rapira_vfs_push_segments(path, path_len, out, out_cap, &pos)) {
        return false;
    }
    if (pos == 0) {
        if (out_cap < 2) {
            return false;
        }
        out[0] = '/';
        pos = 1;
    } else if (path[path_len - 1] == '/') {
        out[pos++] = '/';
    }
    out[pos] = '\0';
    if (pos >= 4 && memcmp(out, "/app", 4) == 0 &&
        (pos == 4 || out[4] == '/')) {
        return false;
    }
    if (out_len != NULL) {
        *out_len = pos;
    }
    return true;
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
    case RAPIRA_VFS_IS_DIR:
        return EISDIR;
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

static ssize_t rapira_vfs_dir_read(php_stream *stream, char *buf,
                                   size_t count) {
    if (count != sizeof(php_stream_dirent)) {
        return -1;
    }
    rapira_vfs_dir_handle_t *h = (rapira_vfs_dir_handle_t *)stream->abstract;
    php_stream_dirent *ent = (php_stream_dirent *)buf;
    memset(ent, 0, sizeof(*ent));

    const char *name = NULL;
    size_t name_len = 0;
    bool is_dir = false;
    bool is_symlink = false;
    if (h->pos == 0) {
        name = ".";
        name_len = 1;
        is_dir = true;
    } else if (h->pos == 1) {
        name = "..";
        name_len = 2;
        is_dir = true;
    } else {
        size_t idx = h->pos - 2;
        if (idx >= h->count ||
            !rapira_rs_vfs_dir_entry(h->entries, h->count, idx, &name,
                                     &name_len, &is_dir, &is_symlink)) {
            stream->eof = 1;
            return 0;
        }
    }
    if (name_len >= sizeof(ent->d_name)) {
        stream->eof = 1;
        return 0;
    }
    h->pos++;
    memcpy(ent->d_name, name, name_len);
    ent->d_name[name_len] = '\0';
    ent->d_type = is_symlink ? DT_LNK : (is_dir ? DT_DIR : DT_REG);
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
    void *list;
    size_t pos;
    char cur_full[MAXPATHLEN];
    size_t cur_full_len;
    char cur_dir[MAXPATHLEN];
    size_t cur_dir_len;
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
    return -1;
}

static ssize_t rapira_vfs_glob_read(php_stream *stream, char *buf,
                                    size_t count) {
    if (count != sizeof(php_stream_dirent)) {
        return -1;
    }
    rapira_vfs_glob_ctx *ctx = (rapira_vfs_glob_ctx *)stream->abstract;
    php_stream_dirent *ent = (php_stream_dirent *)buf;
    memset(ent, 0, sizeof(*ent));

    const char *item = NULL;
    size_t item_len = 0;
    if (!rapira_rs_vfs_glob_get(ctx->list, ctx->pos, &item, &item_len) ||
        !rapira_copy_path(item, item_len, ctx->cur_full, sizeof(ctx->cur_full),
                          &ctx->cur_full_len)) {
        ctx->cur_full[0] = '\0';
        ctx->cur_full_len = 0;
        ctx->cur_dir[0] = '\0';
        ctx->cur_dir_len = 0;
        stream->eof = 1;
        return 0;
    }
    ctx->pos++;

    size_t end = ctx->cur_full_len;
    while (end > 1 && ctx->cur_full[end - 1] == '/') {
        end--;
    }
    const char *slash = NULL;
    for (size_t i = end; i > 0; i--) {
        if (ctx->cur_full[i - 1] == '/') {
            slash = ctx->cur_full + (i - 1);
            break;
        }
    }
    const char *base = ctx->cur_full;
    size_t base_len = end;
    if (slash != NULL) {
        size_t dir_len = (size_t)(slash - ctx->cur_full);
        if (dir_len == 0) {
            ctx->cur_dir[0] = '/';
            ctx->cur_dir[1] = '\0';
            ctx->cur_dir_len = 1;
        } else {
            memcpy(ctx->cur_dir, ctx->cur_full, dir_len);
            ctx->cur_dir[dir_len] = '\0';
            ctx->cur_dir_len = dir_len;
        }
        base = slash + 1;
        base_len = end - (size_t)(base - ctx->cur_full);
    } else {
        ctx->cur_dir[0] = '\0';
        ctx->cur_dir_len = 0;
    }
    if (base_len >= sizeof(ent->d_name)) {
        base_len = sizeof(ent->d_name) - 1;
    }
    memcpy(ent->d_name, base, base_len);
    ent->d_name[base_len] = '\0';
    ent->d_type = DT_UNKNOWN;
    return (ssize_t)sizeof(php_stream_dirent);
}

static int rapira_vfs_glob_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    rapira_vfs_glob_ctx *ctx = (rapira_vfs_glob_ctx *)stream->abstract;
    if (ctx != NULL) {
        rapira_rs_vfs_glob_free(ctx->list);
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
        ctx->cur_full[0] = '\0';
        ctx->cur_full_len = 0;
        ctx->cur_dir[0] = '\0';
        ctx->cur_dir_len = 0;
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
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    const char *obd = (!(options & STREAM_DISABLE_OPEN_BASEDIR) &&
                       PG(open_basedir) != NULL && *PG(open_basedir) != '\0')
                          ? PG(open_basedir)
                          : NULL;
    size_t obd_len = obd != NULL ? strlen(obd) : 0;

    void *list = NULL;
    int rc = rapira_rs_vfs_glob(path, strlen(path), cwd, cwd_len, 0, obd,
                                obd_len, &list, NULL);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        char anchored[MAXPATHLEN];
        const char *orig_path = path;
        if (strncasecmp(path, "glob://", 7) == 0) {
            size_t rest_len = strlen(path + 7);
            if (rapira_vfs_anchor_outside_path(path + 7, rest_len, anchored + 7,
                                               sizeof(anchored) - 7, NULL)) {
                memcpy(anchored, path, 7);
                orig_path = anchored;
            }
        } else if (rapira_vfs_anchor_outside_path(path, strlen(path), anchored,
                                                  sizeof(anchored), NULL)) {
            orig_path = anchored;
        }
        return rapira_orig_glob_wrapper->wops->dir_opener(
            wrapper, orig_path, mode, options, opened_path,
            context STREAMS_REL_CC);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        return NULL;
    }
    rapira_vfs_glob_ctx *ctx = ecalloc(1, sizeof(*ctx));
    ctx->list = list;
    return php_stream_alloc_rel(&rapira_vfs_glob_stream_ops, ctx, NULL, mode);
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

static int rapira_vfs_try_join_stat(const char *dir, size_t dir_len,
                                    const char *filename, size_t flen,
                                    const char *cwd, size_t cwd_len,
                                    char *canon, size_t canon_cap,
                                    size_t *canon_len) {
    char trypath[MAXPATHLEN];
    if (dir_len + 1 + flen >= sizeof(trypath)) {
        return RAPIRA_VFS_OUTSIDE;
    }
    memcpy(trypath, dir, dir_len);
    trypath[dir_len] = '/';
    memcpy(trypath + dir_len + 1, filename, flen);
    trypath[dir_len + 1 + flen] = '\0';
    return rapira_rs_vfs_stat(trypath, dir_len + 1 + flen, cwd, cwd_len, true,
                              NULL, canon, canon_cap, canon_len);
}

static bool rapira_vfs_host_file_exists(const char *dir, size_t dir_len,
                                        const char *filename, size_t flen) {
    char trypath[MAXPATHLEN];
    if (dir == NULL || dir_len == 0) {
        if (flen >= sizeof(trypath)) {
            return false;
        }
        memcpy(trypath, filename, flen);
        trypath[flen] = '\0';
    } else {
        if (dir_len + 1 + flen >= sizeof(trypath)) {
            return false;
        }
        memcpy(trypath, dir, dir_len);
        trypath[dir_len] = '/';
        memcpy(trypath + dir_len + 1, filename, flen);
        trypath[dir_len + 1 + flen] = '\0';
    }
    zend_stat_t sb = {0};
    return VCWD_STAT(trypath, &sb) == 0 && !S_ISDIR(sb.st_mode);
}

static int rapira_vfs_resolve_in_include_path(const char *filename, size_t flen,
                                              char *canon, size_t canon_cap,
                                              size_t *canon_len,
                                              bool *saw_host_dir,
                                              bool *host_matched) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    const char *inc = PG(include_path);
    if (inc != NULL && *inc != '\0') {
        const char *ptr = inc;
        while (*ptr != '\0') {
            const char *sep = strchr(ptr, DEFAULT_DIR_SEPARATOR);
            size_t entry_len = sep ? (size_t)(sep - ptr) : strlen(ptr);
            if (entry_len == 1 && ptr[0] == '.') {
                if (rapira_vfs_cwd_active) {
                    if (rapira_rs_vfs_stat(filename, flen, cwd, cwd_len, true,
                                           NULL, canon, canon_cap,
                                           canon_len) == RAPIRA_VFS_FOUND) {
                        return RAPIRA_VFS_FOUND;
                    }
                } else {
                    if (saw_host_dir != NULL) {
                        *saw_host_dir = true;
                    }
                    if (rapira_vfs_host_file_exists(NULL, 0, filename, flen)) {
                        if (host_matched != NULL) {
                            *host_matched = true;
                        }
                        return RAPIRA_VFS_OUTSIDE;
                    }
                }
            } else if (entry_len > 0) {
                int rc = rapira_vfs_try_join_stat(ptr, entry_len, filename,
                                                  flen, cwd, cwd_len, canon,
                                                  canon_cap, canon_len);
                if (rc == RAPIRA_VFS_FOUND) {
                    return RAPIRA_VFS_FOUND;
                }
                if (rc == RAPIRA_VFS_OUTSIDE) {
                    if (saw_host_dir != NULL) {
                        *saw_host_dir = true;
                    }
                    if (rapira_vfs_host_file_exists(ptr, entry_len, filename,
                                                    flen)) {
                        if (host_matched != NULL) {
                            *host_matched = true;
                        }
                        return RAPIRA_VFS_OUTSIDE;
                    }
                }
            }
            if (!sep) {
                break;
            }
            ptr = sep + 1;
        }
    }

    // Fallback: directory of the executing script.
    if (zend_is_executing()) {
        zend_string *exec_filename = zend_get_executed_filename_ex();
        if (exec_filename != NULL &&
            rapira_rs_vfs_is_under_root(ZSTR_VAL(exec_filename),
                                        ZSTR_LEN(exec_filename), NULL, 0)) {
            const char *slash = strrchr(ZSTR_VAL(exec_filename), '/');
            if (slash != NULL &&
                rapira_vfs_try_join_stat(
                    ZSTR_VAL(exec_filename),
                    (size_t)(slash - ZSTR_VAL(exec_filename)), filename, flen,
                    NULL, 0, canon, canon_cap, canon_len) == RAPIRA_VFS_FOUND) {
                return RAPIRA_VFS_FOUND;
            }
        }
    }
    return RAPIRA_VFS_OUTSIDE;
}

// ============================================================================
// Patched php_plain_files_wrapper.wops & zend_resolve_path
// ============================================================================

static const php_stream_wrapper_ops *rapira_orig_plain_wops = NULL;
static php_stream_wrapper_ops rapira_vfs_plain_wops;
static zend_string *(*rapira_orig_resolve_path)(zend_string *filename) = NULL;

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

static bool rapira_vfs_deny_write(const char *url, const char *url2,
                                  int report_flags) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);
    bool under = rapira_rs_vfs_is_under_root(url, strlen(url), cwd, cwd_len) ||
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

static php_stream *
rapira_vfs_stream_opener(php_stream_wrapper *wrapper, const char *path,
                         const char *mode, int options,
                         zend_string **opened_path,
                         php_stream_context *context STREAMS_DC) {
    size_t path_len = strlen(path);
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    if (rapira_mode_is_write(mode)) {
        if (rapira_rs_vfs_is_under_root(path, path_len, cwd, cwd_len)) {
            errno = EROFS;
            rapira_vfs_wrapper_error(wrapper, context, options, EROFS);
            return NULL;
        }
        char anchored[MAXPATHLEN];
        const char *orig_path =
            rapira_vfs_anchor_outside_path(path, path_len, anchored,
                                           sizeof(anchored), NULL)
                ? anchored
                : path;
        return rapira_orig_plain_wops->stream_opener(wrapper, orig_path, mode,
                                                     options, opened_path,
                                                     context STREAMS_REL_CC);
    }

    rapira_vfs_file_t file = {0};
    char canon[MAXPATHLEN];
    size_t canon_len = 0;

    bool explicit_dot =
        path_len >= 2 && path[0] == '.' &&
        (path[1] == '/' || (path_len >= 3 && path[1] == '.' && path[2] == '/'));
    bool use_inc = (options & USE_PATH) && path_len > 0 && path[0] != '/' &&
                   !explicit_dot &&
                   !rapira_rs_vfs_has_non_file_scheme(path, path_len);

    int rc = RAPIRA_VFS_OUTSIDE;
    bool host_matched = false;
    if (use_inc) {
        char inc_canon[MAXPATHLEN];
        size_t inc_len = 0;
        if (rapira_vfs_resolve_in_include_path(
                path, path_len, inc_canon, sizeof(inc_canon), &inc_len, NULL,
                &host_matched) == RAPIRA_VFS_FOUND) {
            rc = rapira_rs_vfs_open(inc_canon, inc_len, NULL, 0, &file, canon,
                                    sizeof(canon), &canon_len);
        }
    }
    if (rc != RAPIRA_VFS_FOUND && !host_matched) {
        rc = rapira_rs_vfs_open(path, path_len, cwd, cwd_len, &file, canon,
                                sizeof(canon), &canon_len);
    }

    if (rc == RAPIRA_VFS_OUTSIDE) {
        char anchored[MAXPATHLEN];
        const char *orig_path =
            (!host_matched &&
             rapira_vfs_anchor_outside_path(path, path_len, anchored,
                                            sizeof(anchored), NULL))
                ? anchored
                : path;
        return rapira_orig_plain_wops->stream_opener(wrapper, orig_path, mode,
                                                     options, opened_path,
                                                     context STREAMS_REL_CC);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        int err = rapira_vfs_errno(rc);
        errno = err;
        rapira_vfs_wrapper_error(wrapper, context, options, err);
        return NULL;
    }
    if (!(options & STREAM_DISABLE_OPEN_BASEDIR) &&
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        return NULL;
    }

    bool persistent = (options & STREAM_OPEN_PERSISTENT) != 0;
    rapira_vfs_file_handle_t *h = pemalloc(sizeof(*h), persistent);
    h->data = file.data;
    h->len = file.len;
    h->pos = 0;
    h->stat = file.stat;

    char persistent_buf[48];
    const char *persistent_id = NULL;
    if (persistent) {
        snprintf(persistent_buf, sizeof(persistent_buf), "rapira_vfs:%p",
                 (void *)h);
        persistent_id = persistent_buf;
    }
    php_stream *stream = php_stream_alloc_rel(&rapira_vfs_file_stream_ops, h,
                                              persistent_id, mode);
    if (stream == NULL) {
        pefree(h, persistent);
        return NULL;
    }
    stream->flags |= PHP_STREAM_FLAG_NO_BUFFER;
    if (opened_path != NULL) {
        *opened_path = zend_string_init(canon, canon_len, false);
    }
    return stream;
}

static int rapira_vfs_url_stat(php_stream_wrapper *wrapper, const char *url,
                               int flags, php_stream_statbuf *ssb,
                               php_stream_context *context) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(url, strlen(url), cwd, cwd_len,
                                (flags & PHP_STREAM_URL_STAT_LINK) == 0, &st,
                                canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        char anchored[MAXPATHLEN];
        const char *orig_url =
            rapira_vfs_anchor_outside_path(url, strlen(url), anchored,
                                           sizeof(anchored), NULL)
                ? anchored
                : url;
        return rapira_orig_plain_wops->url_stat(wrapper, orig_url, flags, ssb,
                                                context);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        errno = rapira_vfs_errno(rc);
        return -1;
    }
    if ((flags & PHP_STREAM_URL_STAT_IGNORE_OPEN_BASEDIR) == 0 &&
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len,
                                      (flags & PHP_STREAM_URL_STAT_QUIET) ==
                                          0)) {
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

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    const void *entries = NULL;
    size_t count = 0;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_opendir(path, strlen(path), cwd, cwd_len, &entries,
                                   &count, canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        char anchored[MAXPATHLEN];
        const char *orig_path =
            rapira_vfs_anchor_outside_path(path, strlen(path), anchored,
                                           sizeof(anchored), NULL)
                ? anchored
                : path;
        return rapira_orig_plain_wops->dir_opener(wrapper, orig_path, mode,
                                                  options, opened_path,
                                                  context STREAMS_REL_CC);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        int err = rapira_vfs_errno(rc);
        errno = err;
        rapira_vfs_wrapper_error(wrapper, context, options, err);
        return NULL;
    }
    if (!(options & STREAM_DISABLE_OPEN_BASEDIR) &&
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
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
    char anchored[MAXPATHLEN];
    const char *orig_url =
        rapira_vfs_anchor_outside_path(url, strlen(url), anchored,
                                       sizeof(anchored), NULL)
            ? anchored
            : url;
    return rapira_orig_plain_wops->unlink(wrapper, orig_url, options, context);
}

static int rapira_vfs_rename(php_stream_wrapper *wrapper, const char *url_from,
                             const char *url_to, int options,
                             php_stream_context *context) {
    if (rapira_vfs_deny_write(url_from, url_to, options)) {
        return 0;
    }
    char anchored_from[MAXPATHLEN];
    char anchored_to[MAXPATHLEN];
    const char *orig_from = rapira_vfs_anchor_outside_path(
                                url_from, strlen(url_from), anchored_from,
                                sizeof(anchored_from), NULL)
                                ? anchored_from
                                : url_from;
    const char *orig_to =
        rapira_vfs_anchor_outside_path(url_to, strlen(url_to), anchored_to,
                                       sizeof(anchored_to), NULL)
            ? anchored_to
            : url_to;
    return rapira_orig_plain_wops->rename(wrapper, orig_from, orig_to, options,
                                          context);
}

static int rapira_vfs_mkdir(php_stream_wrapper *wrapper, const char *url,
                            int mode, int options,
                            php_stream_context *context) {
    if (rapira_vfs_deny_write(url, NULL, options)) {
        return 0;
    }
    char anchored[MAXPATHLEN];
    const char *orig_url =
        rapira_vfs_anchor_outside_path(url, strlen(url), anchored,
                                       sizeof(anchored), NULL)
            ? anchored
            : url;
    return rapira_orig_plain_wops->stream_mkdir(wrapper, orig_url, mode,
                                                options, context);
}

static int rapira_vfs_rmdir(php_stream_wrapper *wrapper, const char *url,
                            int options, php_stream_context *context) {
    if (rapira_vfs_deny_write(url, NULL, options)) {
        return 0;
    }
    char anchored[MAXPATHLEN];
    const char *orig_url =
        rapira_vfs_anchor_outside_path(url, strlen(url), anchored,
                                       sizeof(anchored), NULL)
            ? anchored
            : url;
    return rapira_orig_plain_wops->stream_rmdir(wrapper, orig_url, options,
                                                context);
}

static int rapira_vfs_metadata(php_stream_wrapper *wrapper, const char *url,
                               int options, void *value,
                               php_stream_context *context) {
    if (rapira_vfs_deny_write(url, NULL, 0)) {
        return 0;
    }
    char anchored[MAXPATHLEN];
    const char *orig_url =
        rapira_vfs_anchor_outside_path(url, strlen(url), anchored,
                                       sizeof(anchored), NULL)
            ? anchored
            : url;
    return rapira_orig_plain_wops->stream_metadata(wrapper, orig_url, options,
                                                   value, context);
}

static zend_string *rapira_vfs_resolve_path(zend_string *filename) {
    if (filename == NULL || ZSTR_LEN(filename) == 0 ||
        zend_str_has_nul_byte(filename)) {
        return NULL;
    }
    const char *fn = ZSTR_VAL(filename);
    size_t flen = ZSTR_LEN(filename);
    if (rapira_rs_vfs_has_non_file_scheme(fn, flen)) {
        return rapira_orig_resolve_path(filename);
    }

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    bool direct =
        fn[0] == '/' || (flen >= 7 && strncasecmp(fn, "file://", 7) == 0) ||
        (fn[0] == '.' && (fn[1] == '/' || (fn[1] == '.' && fn[2] == '/'))) ||
        PG(include_path) == NULL || PG(include_path)[0] == '\0';

    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    if (direct) {
        int rc = rapira_rs_vfs_stat(fn, flen, cwd, cwd_len, true, NULL, canon,
                                    sizeof(canon), &canon_len);
        if (rc == RAPIRA_VFS_FOUND) {
            return zend_string_init(canon, canon_len, false);
        }
        if (rc != RAPIRA_VFS_OUTSIDE) {
            return NULL;
        }
        char anchored[MAXPATHLEN];
        size_t anchored_len = 0;
        if (rapira_vfs_anchor_outside_path(fn, flen, anchored, sizeof(anchored),
                                           &anchored_len)) {
            zend_string *str = zend_string_init(anchored, anchored_len, false);
            zend_string *res = rapira_orig_resolve_path(str);
            zend_string_release(str);
            return res;
        }
        return rapira_orig_resolve_path(filename);
    }

    bool saw_host_dir = false;
    bool host_matched = false;
    if (rapira_vfs_resolve_in_include_path(fn, flen, canon, sizeof(canon),
                                           &canon_len, &saw_host_dir,
                                           &host_matched) == RAPIRA_VFS_FOUND) {
        return zend_string_init(canon, canon_len, false);
    }
    return (host_matched || saw_host_dir || !rapira_vfs_cwd_active)
               ? rapira_orig_resolve_path(filename)
               : NULL;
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

typedef enum {
    RAPIRA_ACCESS_EXISTS,
    RAPIRA_ACCESS_READABLE,
    RAPIRA_ACCESS_WRITABLE,
    RAPIRA_ACCESS_EXECUTABLE,
} rapira_access_kind_t;

static void rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAMETERS,
                                     zif_handler orig, uint32_t arg_num,
                                     const char *path, size_t path_len) {
    char anchored[MAXPATHLEN];
    size_t anchored_len = 0;
    if (!rapira_vfs_anchor_outside_path(path, path_len, anchored,
                                        sizeof(anchored), &anchored_len)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    zval *arg = ZEND_CALL_ARG(execute_data, arg_num);
    zval saved = *arg;
    zend_string *str = zend_string_init(anchored, anchored_len, false);
    ZVAL_STR(arg, str);
    zend_try { orig(INTERNAL_FUNCTION_PARAM_PASSTHRU); }
    zend_catch {
        *arg = saved;
        zend_string_release(str);
        zend_bailout();
    }
    zend_end_try();
    *arg = saved;
    zend_string_release(str);
}

static void rapira_vfs_call_anchored2(INTERNAL_FUNCTION_PARAMETERS,
                                      zif_handler orig, const char *p1,
                                      size_t p1_len, const char *p2,
                                      size_t p2_len) {
    char a1[MAXPATHLEN];
    char a2[MAXPATHLEN];
    size_t a1_len = 0;
    size_t a2_len = 0;
    bool has_a1 =
        rapira_vfs_anchor_outside_path(p1, p1_len, a1, sizeof(a1), &a1_len);
    bool has_a2 =
        rapira_vfs_anchor_outside_path(p2, p2_len, a2, sizeof(a2), &a2_len);
    if (!has_a1 && !has_a2) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    zval *arg1 = ZEND_CALL_ARG(execute_data, 1);
    zval *arg2 = ZEND_CALL_ARG(execute_data, 2);
    zval saved1 = *arg1;
    zval saved2 = *arg2;
    zend_string *s1 = has_a1 ? zend_string_init(a1, a1_len, false) : NULL;
    zend_string *s2 = has_a2 ? zend_string_init(a2, a2_len, false) : NULL;
    if (s1 != NULL) {
        ZVAL_STR(arg1, s1);
    }
    if (s2 != NULL) {
        ZVAL_STR(arg2, s2);
    }
    zend_try { orig(INTERNAL_FUNCTION_PARAM_PASSTHRU); }
    zend_catch {
        *arg1 = saved1;
        *arg2 = saved2;
        if (s1 != NULL) {
            zend_string_release(s1);
        }
        if (s2 != NULL) {
            zend_string_release(s2);
        }
        zend_bailout();
    }
    zend_end_try();
    *arg1 = saved1;
    *arg2 = saved2;
    if (s1 != NULL) {
        zend_string_release(s1);
    }
    if (s2 != NULL) {
        zend_string_release(s2);
    }
}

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
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    bool follow_links = type != FS_IS_LINK && type != FS_LSTAT &&
                        type != FS_TYPE && type != FS_LPERMS;
    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(path, path_len, cwd, cwd_len, follow_links, &st,
                                canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return false;
    }

    zend_error_handling err_handling;
    if (throw_spl) {
        zend_replace_error_handling(EH_THROW, spl_ce_RuntimeException,
                                    &err_handling);
    }
    bool obd_blocked = rapira_vfs_check_open_basedir(
                           rc == RAPIRA_VFS_FOUND ? canon : path,
                           rc == RAPIRA_VFS_FOUND ? canon_len : path_len, cwd,
                           cwd_len, true) != 0;
    if (obd_blocked) {
        if (throw_spl) {
            zend_restore_error_handling(&err_handling);
        }
        RETVAL_FALSE;
        return true;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        if (type != FS_IS_FILE && type != FS_IS_DIR && type != FS_IS_LINK) {
            php_error_docref(NULL, E_WARNING, "%s failed for %.*s",
                             follow_links ? "stat" : "lstat", (int)path_len,
                             path);
        }
        if (throw_spl) {
            zend_restore_error_handling(&err_handling);
        }
        RETVAL_FALSE;
        return true;
    }
    if (throw_spl) {
        zend_restore_error_handling(&err_handling);
    }

    zend_stat_t sb;
    rapira_vfs_fill_stat(&st, &sb);
    switch (type) {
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
        rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig, 1,
                                 ZSTR_VAL(filename), ZSTR_LEN(filename));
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

    if (rapira_vfs_deny_write(dst, NULL, REPORT_ERRORS)) {
        RETURN_FALSE;
    }

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(src, src_len, cwd, cwd_len, true, &st, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_anchored2(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_copy,
                                  src, src_len, dst, dst_len);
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
    char anchored_dst[MAXPATHLEN];
    const char *orig_dst =
        rapira_vfs_anchor_outside_path(dst, dst_len, anchored_dst,
                                       sizeof(anchored_dst), NULL)
            ? anchored_dst
            : dst;
    RETURN_BOOL(php_copy_file_ctx(canon, orig_dst, STREAM_DISABLE_OPEN_BASEDIR,
                                  ctx) == SUCCESS);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_linkinfo) {
    char *path = NULL;
    size_t path_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(path, path_len)
    ZEND_PARSE_PARAMETERS_END();

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(path, path_len, cwd, cwd_len, false, &st, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                 orig_linkinfo, 1, path, path_len);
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

static bool rapira_vfs_eval_access(const char *path, size_t path_len,
                                   rapira_access_kind_t kind,
                                   zval *return_value) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(path, path_len, cwd, cwd_len, true, &st, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return false;
    }
    if (rc != RAPIRA_VFS_FOUND ||
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETVAL_FALSE;
        return true;
    }
    switch (kind) {
    case RAPIRA_ACCESS_EXISTS:
    case RAPIRA_ACCESS_READABLE:
        RETVAL_TRUE;
        break;
    case RAPIRA_ACCESS_WRITABLE:
        RETVAL_FALSE;
        break;
    case RAPIRA_ACCESS_EXECUTABLE:
        RETVAL_BOOL((st.mode & 0111) != 0);
        break;
    }
    return true;
}

static void rapira_vfs_access_check(INTERNAL_FUNCTION_PARAMETERS,
                                    zif_handler orig,
                                    rapira_access_kind_t kind) {
    zend_string *filename = NULL;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH_STR(filename)
    ZEND_PARSE_PARAMETERS_END();

    if (ZSTR_LEN(filename) == 0) {
        RETURN_FALSE;
    }
    if (!rapira_vfs_eval_access(ZSTR_VAL(filename), ZSTR_LEN(filename), kind,
                                return_value)) {
        rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig, 1,
                                 ZSTR_VAL(filename), ZSTR_LEN(filename));
    }
}

static ZEND_NAMED_FUNCTION(rapira_vfs_file_exists) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_file_exists,
                            RAPIRA_ACCESS_EXISTS);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_readable) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_readable,
                            RAPIRA_ACCESS_READABLE);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_writable) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_writable,
                            RAPIRA_ACCESS_WRITABLE);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_writeable) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_writeable,
                            RAPIRA_ACCESS_WRITABLE);
}
static ZEND_NAMED_FUNCTION(rapira_vfs_is_executable) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                            orig_is_executable, RAPIRA_ACCESS_EXECUTABLE);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_realpath) {
    char *path = NULL;
    size_t path_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(path, path_len)
    ZEND_PARSE_PARAMETERS_END();

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    // PHP realpath("") resolves the current working directory.
    if (path_len == 0 && rapira_vfs_cwd_active) {
        if (rapira_vfs_check_open_basedir(rapira_vfs_cwd, rapira_vfs_cwd_len,
                                          cwd, cwd_len, true)) {
            RETURN_FALSE;
        }
        RETURN_STRINGL(rapira_vfs_cwd, rapira_vfs_cwd_len);
    }

    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(path, path_len, cwd, cwd_len, true, NULL, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                 orig_realpath, 1, path, path_len);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND ||
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    RETURN_STRINGL(canon, canon_len);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_readlink) {
    char *link = NULL;
    size_t link_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(link, link_len)
    ZEND_PARSE_PARAMETERS_END();

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    char target[MAXPATHLEN];
    size_t target_len = 0;
    int rc = rapira_rs_vfs_readlink(link, link_len, cwd, cwd_len, target,
                                    sizeof(target), &target_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                 orig_readlink, 1, link, link_len);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        php_error_docref(NULL, E_WARNING, "%s",
                         rapira_vfs_strerror(rapira_vfs_errno(rc)));
        RETURN_FALSE;
    }
    if (rapira_vfs_check_open_basedir(link, link_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    if (rapira_rs_vfs_stat(link, link_len, cwd, cwd_len, true, NULL, canon,
                           sizeof(canon), &canon_len) == RAPIRA_VFS_FOUND &&
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    RETURN_STRINGL(target, target_len);
}

static uint32_t rapira_translate_glob_flags(zend_long php_flags) {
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
    if (php_flags & PHP_GLOB_ONLYDIR) {
        out |= RAPIRA_GLOB_ONLYDIR;
    }
    return out;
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

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    const char *obd = (PG(open_basedir) != NULL && *PG(open_basedir) != '\0')
                          ? PG(open_basedir)
                          : NULL;
    size_t obd_len = obd != NULL ? strlen(obd) : 0;

    void *list = NULL;
    size_t blocked = 0;
    int rc = rapira_rs_vfs_glob(pattern, pattern_len, cwd, cwd_len,
                                rapira_translate_glob_flags(flags), obd,
                                obd_len, &list, &blocked);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_glob, 1,
                                 pattern, pattern_len);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        RETURN_FALSE;
    }
    size_t count = rapira_rs_vfs_glob_count(list);
    if (blocked > 0 && count == 0) {
        rapira_rs_vfs_glob_free(list);
        RETURN_FALSE;
    }
    array_init_size(return_value, (uint32_t)count);
    for (size_t i = 0; i < count; i++) {
        const char *item = NULL;
        size_t item_len = 0;
        if (rapira_rs_vfs_glob_get(list, i, &item, &item_len)) {
            add_next_index_stringl(return_value, item, item_len);
        }
    }
    rapira_rs_vfs_glob_free(list);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_chdir) {
    char *dir = NULL;
    size_t dir_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(dir, dir_len)
    ZEND_PARSE_PARAMETERS_END();

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(dir, dir_len, cwd, cwd_len, true, &st, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_chdir,
                                 1, dir, dir_len);
        if (Z_TYPE_P(return_value) == IS_TRUE) {
            rapira_vfs_cwd_active = false;
            rapira_vfs_cwd_len = 0;
        }
        return;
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
    rapira_vfs_cwd_active = true;
    php_clear_stat_cache(false, NULL, 0);
    RETURN_TRUE;
}

static ZEND_NAMED_FUNCTION(rapira_vfs_getcwd) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (rapira_vfs_cwd_active) {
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
    rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_touch, 1,
                             path, path_len);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_chmod) {
    char *path = NULL;
    size_t path_len = 0;
    zend_long mode = 0;

    ZEND_PARSE_PARAMETERS_START(2, 2)
    Z_PARAM_PATH(path, path_len)
    Z_PARAM_LONG(mode)
    ZEND_PARSE_PARAMETERS_END();
    (void)mode;

    if (rapira_vfs_deny_write(path, NULL, REPORT_ERRORS)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_chmod, 1,
                             path, path_len);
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
    (void)name;
    (void)id;

    if (rapira_vfs_deny_write(path, NULL, REPORT_ERRORS)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig, 1, path,
                             path_len);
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

    if (rapira_vfs_deny_write(link, NULL, REPORT_ERRORS)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_symlink, 2,
                             link, link_len);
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

    if (rapira_vfs_deny_write(target, link, REPORT_ERRORS)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_anchored2(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_link,
                              target, target_len, link, link_len);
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
        return rapira_copy_path(gctx->cur_full, gctx->cur_full_len, out_buf,
                                out_cap, out_len);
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

static void rapira_spl_call_anchored(INTERNAL_FUNCTION_PARAMETERS,
                                     zif_handler orig,
                                     spl_filesystem_object *intern,
                                     bool swap_orig_path, const char *path,
                                     size_t path_len) {
    char anchored[MAXPATHLEN];
    size_t anchored_len = 0;
    if (intern->type == SPL_FS_DIR ||
        !rapira_vfs_anchor_outside_path(path, path_len, anchored,
                                        sizeof(anchored), &anchored_len)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    zend_string *saved_file_name = intern->file_name;
    zend_string *saved_orig_path = intern->orig_path;
    zend_string *str = zend_string_init(anchored, anchored_len, false);
    intern->file_name = str;
    if (swap_orig_path && saved_orig_path != NULL) {
        intern->orig_path = str;
    }
    zend_try { orig(INTERNAL_FUNCTION_PARAM_PASSTHRU); }
    zend_catch {
        intern->file_name = saved_file_name;
        intern->orig_path = saved_orig_path;
        zend_string_release(str);
        zend_bailout();
    }
    zend_end_try();
    intern->file_name = saved_file_name;
    intern->orig_path = saved_orig_path;
    zend_string_release(str);
}

static void rapira_spl_access_method(INTERNAL_FUNCTION_PARAMETERS,
                                     zif_handler orig,
                                     rapira_access_kind_t kind) {
    ZEND_PARSE_PARAMETERS_NONE();
    spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, false, path, sizeof(path), &path_len)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (!rapira_vfs_eval_access(path, path_len, kind, return_value)) {
        rapira_spl_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig, intern,
                                 false, path, path_len);
    }
}

static ZEND_NAMED_FUNCTION(rapira_spl_is_readable) {
    rapira_spl_access_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                             orig_spl_is_readable, RAPIRA_ACCESS_READABLE);
}
static ZEND_NAMED_FUNCTION(rapira_spl_is_writable) {
    rapira_spl_access_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                             orig_spl_is_writable, RAPIRA_ACCESS_WRITABLE);
}
static ZEND_NAMED_FUNCTION(rapira_spl_is_executable) {
    rapira_spl_access_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                             orig_spl_is_executable, RAPIRA_ACCESS_EXECUTABLE);
}

static void rapira_spl_stat_method(INTERNAL_FUNCTION_PARAMETERS,
                                   zif_handler orig, int type) {
    ZEND_PARSE_PARAMETERS_NONE();
    spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, false, path, sizeof(path), &path_len)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (!rapira_vfs_eval_stat(path, path_len, type, true, return_value)) {
        rapira_spl_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig, intern,
                                 false, path, path_len);
    }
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

static bool rapira_is_scheme_char(unsigned char ch) {
    return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') ||
           (ch >= '0' && ch <= '9') || ch == '+' || ch == '-' || ch == '.';
}

// Returns true when PG(include_path) has a non-file stream wrapper entry that
// php_resolve_path() can invoke while open_basedir is suspended.
static bool rapira_include_path_has_non_plain_wrapper(void) {
    const char *inc = PG(include_path);
    if (inc == NULL || *inc == '\0') {
        return false;
    }
    const char *ptr = inc;
    while (*ptr != '\0') {
        const char *p = ptr;
        while (*p != '\0' && rapira_is_scheme_char((unsigned char)*p)) {
            p++;
        }
        bool is_wrapper = false;
        if ((p - ptr) > 1 && p[0] == ':' && p[1] == '/' && p[2] == '/' &&
            !((p - ptr) == 2 && ptr[0] == '.' && ptr[1] == '.')) {
            is_wrapper = true;
            p += 3;
        }
        const char *end = strchr(p, DEFAULT_DIR_SEPARATOR);
        size_t entry_len = end != NULL ? (size_t)(end - ptr) : strlen(ptr);
        if (is_wrapper && rapira_rs_vfs_has_non_file_scheme(ptr, entry_len)) {
            return true;
        }
        if (end == NULL) {
            break;
        }
        ptr = end + 1;
    }
    return false;
}

static ZEND_NAMED_FUNCTION(rapira_spl_file_object_ctor) {
    zend_string *filename = NULL;
    zend_string *mode_str = NULL;
    bool use_include_path = false;
    zval *zcontext = NULL;

    ZEND_PARSE_PARAMETERS_START(1, 4)
    Z_PARAM_PATH_STR(filename)
    Z_PARAM_OPTIONAL
    Z_PARAM_STR(mode_str)
    Z_PARAM_BOOL(use_include_path)
    Z_PARAM_RESOURCE_OR_NULL(zcontext)
    ZEND_PARSE_PARAMETERS_END();
    (void)zcontext;

    const char *fn = ZSTR_VAL(filename);
    size_t fn_len = ZSTR_LEN(filename);
    const char *mode = mode_str != NULL ? ZSTR_VAL(mode_str) : "r";

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    rapira_vfs_stat_t st = {0};
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = RAPIRA_VFS_OUTSIDE;
    bool host_matched = false;
    bool explicit_dot =
        fn_len >= 2 && fn[0] == '.' &&
        (fn[1] == '/' || (fn_len >= 3 && fn[1] == '.' && fn[2] == '/'));
    if (use_include_path && !rapira_mode_is_write(mode) && fn_len > 0 &&
        fn[0] != '/' && !explicit_dot &&
        !rapira_rs_vfs_has_non_file_scheme(fn, fn_len)) {
        char inc_canon[MAXPATHLEN];
        size_t inc_len = 0;
        if (rapira_vfs_resolve_in_include_path(
                fn, fn_len, inc_canon, sizeof(inc_canon), &inc_len, NULL,
                &host_matched) == RAPIRA_VFS_FOUND) {
            rc = rapira_rs_vfs_stat(inc_canon, inc_len, NULL, 0, true, &st,
                                    canon, sizeof(canon), &canon_len);
        }
    }
    if (rc != RAPIRA_VFS_FOUND && !host_matched) {
        rc = rapira_rs_vfs_stat(fn, fn_len, cwd, cwd_len, true, &st, canon,
                                sizeof(canon), &canon_len);
    }
    if (rc == RAPIRA_VFS_OUTSIDE) {
        if (host_matched) {
            orig_spl_file_object_ctor(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        } else {
            rapira_vfs_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                     orig_spl_file_object_ctor, 1, fn, fn_len);
        }
        return;
    }

    zend_error_handling err_handling;
    zend_replace_error_handling(EH_THROW, spl_ce_RuntimeException,
                                &err_handling);
    bool obd_blocked = rapira_vfs_check_open_basedir(
                           rc == RAPIRA_VFS_FOUND ? canon : fn,
                           rc == RAPIRA_VFS_FOUND ? canon_len : fn_len, cwd,
                           cwd_len, true) != 0;
    zend_restore_error_handling(&err_handling);
    if (obd_blocked) {
        RETURN_THROWS();
    }
    if (rapira_mode_is_write(mode)) {
        zend_throw_exception_ex(
            spl_ce_RuntimeException, 0,
            "SplFileObject::__construct(%.*s): Failed to open stream: %s",
            (int)fn_len, fn, rapira_vfs_strerror(EROFS));
        RETURN_THROWS();
    }
    if (rc != RAPIRA_VFS_FOUND) {
        zend_throw_exception_ex(
            spl_ce_RuntimeException, 0,
            "SplFileObject::__construct(%.*s): Failed to open stream: %s",
            (int)fn_len, fn, rapira_vfs_strerror(rapira_vfs_errno(rc)));
        RETURN_THROWS();
    }
    if (st.is_dir) {
        zend_throw_exception(spl_ce_LogicException,
                             "Cannot use SplFileObject with directories", 0);
        RETURN_THROWS();
    }

    // Keep PG(open_basedir) active unless the path resolves to the plain-files
    // wrapper and include_path has no custom stream wrapper that
    // php_resolve_path() could call while open_basedir is suspended.
    if (PG(open_basedir) == NULL || *PG(open_basedir) == '\0' ||
        php_stream_locate_url_wrapper(fn, NULL, 0) !=
            &php_plain_files_wrapper ||
        (use_include_path && rapira_include_path_has_non_plain_wrapper())) {
        orig_spl_file_object_ctor(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    // VFS path is verified readable and within open_basedir. Replace any
    // non-string arguments with already-parsed strings so __toString cannot run
    // while PG(open_basedir) is suspended for php_stat() inside the ctor.
    zval *arg1 = ZEND_CALL_ARG(execute_data, 1);
    zval saved1 = *arg1;
    bool swapped1 = Z_TYPE_P(arg1) != IS_STRING;
    if (swapped1) {
        ZVAL_STR_COPY(arg1, filename);
    }
    zval *arg2 = ZEND_NUM_ARGS() >= 2 ? ZEND_CALL_ARG(execute_data, 2) : NULL;
    zval saved2;
    ZVAL_UNDEF(&saved2);
    bool swapped2 =
        arg2 != NULL && mode_str != NULL && Z_TYPE_P(arg2) != IS_STRING;
    if (swapped2) {
        saved2 = *arg2;
        ZVAL_STR_COPY(arg2, mode_str);
    }

    char *saved_obd = PG(open_basedir);
    PG(open_basedir) = NULL;
    zend_try { orig_spl_file_object_ctor(INTERNAL_FUNCTION_PARAM_PASSTHRU); }
    zend_catch {
        PG(open_basedir) = saved_obd;
        if (swapped1) {
            zval_ptr_dtor(arg1);
            *arg1 = saved1;
        }
        if (swapped2) {
            zval_ptr_dtor(arg2);
            *arg2 = saved2;
        }
        zend_bailout();
    }
    zend_end_try();
    PG(open_basedir) = saved_obd;
    if (swapped1) {
        zval_ptr_dtor(arg1);
        *arg1 = saved1;
    }
    if (swapped2) {
        zval_ptr_dtor(arg2);
        *arg2 = saved2;
    }
}

static ZEND_NAMED_FUNCTION(rapira_spl_get_realpath) {
    ZEND_PARSE_PARAMETERS_NONE();
    spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, true, path, sizeof(path), &path_len)) {
        zend_string *src =
            intern->orig_path != NULL ? intern->orig_path : intern->file_name;
        if (rapira_vfs_cwd_active && intern->type != SPL_FS_DIR &&
            (src == NULL || ZSTR_LEN(src) == 0)) {
            if (rapira_vfs_check_open_basedir(
                    rapira_vfs_cwd, rapira_vfs_cwd_len, rapira_vfs_cwd,
                    rapira_vfs_cwd_len, true)) {
                RETURN_FALSE;
            }
            RETURN_STRINGL(rapira_vfs_cwd, rapira_vfs_cwd_len);
        }
        orig_spl_get_realpath(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(path, path_len, cwd, cwd_len, true, NULL, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_spl_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                 orig_spl_get_realpath, intern, true, path,
                                 path_len);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND ||
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    RETURN_STRINGL(canon, canon_len);
}

static ZEND_NAMED_FUNCTION(rapira_spl_get_link_target) {
    ZEND_PARSE_PARAMETERS_NONE();
    spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, false, path, sizeof(path), &path_len)) {
        orig_spl_get_link_target(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    char target[MAXPATHLEN];
    size_t target_len = 0;
    int rc = rapira_rs_vfs_readlink(path, path_len, cwd, cwd_len, target,
                                    sizeof(target), &target_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_spl_call_anchored(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                 orig_spl_get_link_target, intern, false, path,
                                 path_len);
        return;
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
    if (gctx->cur_dir_len > 0) {
        intern->path =
            zend_string_init(gctx->cur_dir, gctx->cur_dir_len, false);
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
    RETURN_LONG((zend_long)rapira_rs_vfs_glob_count(gctx->list));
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
