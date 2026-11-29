#include "rapira_sapi.h"

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include <Zend/zend_system_id.h>
#include <ext/spl/spl_directory.h>
#include <ext/standard/php_filestat.h>
#if PHP_VERSION_ID >= 80500
#include <main/php_glob.h>
#else
#include <glob.h>
#ifndef GLOB_ONLYDIR
#define GLOB_ONLYDIR (1 << 30)
#endif
#ifdef GLOB_MARK
#define PHP_GLOB_MARK GLOB_MARK
#endif
#ifdef GLOB_NOSORT
#define PHP_GLOB_NOSORT GLOB_NOSORT
#endif
#ifdef GLOB_NOCHECK
#define PHP_GLOB_NOCHECK GLOB_NOCHECK
#endif
#ifdef GLOB_NOESCAPE
#define PHP_GLOB_NOESCAPE GLOB_NOESCAPE
#endif
#ifdef GLOB_BRACE
#define PHP_GLOB_BRACE GLOB_BRACE
#endif
#define PHP_GLOB_ONLYDIR GLOB_ONLYDIR
#endif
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
    RAPIRA_GLOB_MARK = 1u << 0,
    RAPIRA_GLOB_NOSORT = 1u << 1,
    RAPIRA_GLOB_NOCHECK = 1u << 2,
    RAPIRA_GLOB_NOESCAPE = 1u << 3,
    RAPIRA_GLOB_BRACE = 1u << 4,
    RAPIRA_GLOB_ONLYDIR = 1u << 5,
};

typedef struct {
    uint64_t size;
    uint64_t mtime;
    uint64_t ino;
    uint32_t mode;
    bool is_dir;
    bool is_symlink;
} rapira_vfs_stat_t;

extern bool rapira_rs_vfs_active(void);
extern bool rapira_rs_vfs_bundle_id(const char **out_ptr, size_t *out_len);
extern bool rapira_rs_vfs_is_under_root(const char *path, size_t len,
                                        const char *cwd, size_t cwd_len);
extern int rapira_rs_vfs_stat(const char *path, size_t len, const char *cwd,
                              size_t cwd_len, bool follow_links,
                              rapira_vfs_stat_t *out_stat, char *canon_buf,
                              size_t canon_cap, size_t *canon_len);
extern int rapira_rs_vfs_readlink(const char *path, size_t len, const char *cwd,
                                  size_t cwd_len, char *out_buf, size_t out_cap,
                                  size_t *out_len);
extern int rapira_rs_vfs_open(const char *path, size_t len, const char *cwd,
                              size_t cwd_len, void **out_handle,
                              char *canon_buf, size_t canon_cap,
                              size_t *canon_len);
extern size_t rapira_rs_vfs_read(void *handle, char *buf, size_t count,
                                 bool *eof);
extern int rapira_rs_vfs_seek(void *handle, int64_t offset, int whence,
                              int64_t *newoffs);
extern void rapira_rs_vfs_fstat(const void *handle,
                                rapira_vfs_stat_t *out_stat);
extern void rapira_rs_vfs_close(void *handle);
extern int rapira_rs_vfs_opendir(const char *path, size_t len, const char *cwd,
                                 size_t cwd_len, void **out_handle,
                                 char *canon_buf, size_t canon_cap,
                                 size_t *canon_len);
extern bool rapira_rs_vfs_readdir(void *handle, char *name_buf, size_t name_cap,
                                  size_t *name_len, bool *is_dir,
                                  bool *is_symlink);
extern void rapira_rs_vfs_rewinddir(void *handle);
extern void rapira_rs_vfs_closedir(void *handle);
extern int rapira_rs_vfs_glob(const char *pattern, size_t len, const char *cwd,
                              size_t cwd_len, uint32_t flags, void **out_list);
extern size_t rapira_rs_vfs_glob_count(const void *list);
extern bool rapira_rs_vfs_glob_get(const void *list, size_t index,
                                   const char **out_ptr, size_t *out_len);
extern bool rapira_rs_vfs_glob_next(void *list, char *name_buf, size_t name_cap,
                                    size_t *name_len);
extern void rapira_rs_vfs_glob_rewind(void *list);
extern size_t rapira_rs_vfs_glob_filter(void *list,
                                        bool (*allow)(const char *path,
                                                      size_t len, void *ctx),
                                        void *ctx);
extern void rapira_rs_vfs_glob_free(void *list);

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
    if (!rapira_rs_vfs_active() || script_path == NULL) {
        rapira_vfs_cwd_active = false;
        rapira_vfs_cwd_len = 0;
        return;
    }
    size_t slen = strlen(script_path);
    if (!rapira_rs_vfs_is_under_root(script_path, slen, NULL, 0)) {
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
    if (rapira_vfs_cwd_active) {
        *cwd = rapira_vfs_cwd;
        *cwd_len = rapira_vfs_cwd_len;
    } else {
        *cwd = NULL;
        *cwd_len = 0;
    }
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

static void rapira_vfs_fill_stat(const rapira_vfs_stat_t *src,
                                 zend_stat_t *sb) {
    memset(sb, 0, sizeof(*sb));
    sb->st_dev = 0x524150;
    sb->st_ino = (ino_t)src->ino;
    sb->st_nlink = 1;
    sb->st_uid = getuid();
    sb->st_gid = getgid();
    sb->st_size = (off_t)src->size;
    sb->st_mtime = (time_t)src->mtime;
    sb->st_ctime = (time_t)src->mtime;
    sb->st_atime = (time_t)src->mtime;
#ifndef PHP_WIN32
    sb->st_blksize = 4096;
    sb->st_blocks = (blkcnt_t)((src->size + 511) / 512);
#endif
    mode_t perms = (mode_t)(src->mode & 0555);
    if (src->is_symlink) {
        sb->st_mode = S_IFLNK | 0777;
    } else if (src->is_dir) {
        sb->st_mode = S_IFDIR | perms;
    } else {
        sb->st_mode = S_IFREG | perms;
    }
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

static bool rapira_has_non_file_scheme(const char *path, size_t len) {
    size_t i = 0;
    while (i < len && ((path[i] >= 'a' && path[i] <= 'z') ||
                       (path[i] >= 'A' && path[i] <= 'Z') ||
                       (path[i] >= '0' && path[i] <= '9') || path[i] == '+' ||
                       path[i] == '-' || path[i] == '.')) {
        i++;
    }
    if (i > 1 && i + 3 <= len && path[i] == ':' && path[i + 1] == '/' &&
        path[i + 2] == '/') {
        if (i == 2 && path[0] == '.' && path[1] == '.') {
            return false;
        }
        if (i == 4 && strncasecmp(path, "file", 4) == 0) {
            return false;
        }
        return true;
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
    if (rc != RAPIRA_VFS_OUTSIDE) {
        return NULL;
    }
    if (VCWD_STAT(path, &SG(global_stat)) == -1) {
        return NULL;
    }
    return &SG(global_stat);
}

// ============================================================================
// In-memory VFS file stream ops
// ============================================================================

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
    bool eof = false;
    size_t n = rapira_rs_vfs_read(stream->abstract, buf, count, &eof);
    if (eof) {
        stream->eof = 1;
    }
    return (ssize_t)n;
}

static int rapira_vfs_file_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    if (stream->abstract != NULL) {
        rapira_rs_vfs_close(stream->abstract);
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
    int64_t pos = -1;
    if (rapira_rs_vfs_seek(stream->abstract, (int64_t)offset, whence, &pos) !=
        0) {
        *newoffs = -1;
        return -1;
    }
    *newoffs = (zend_off_t)pos;
    stream->eof = 0;
    stream->fatal_error = 0;
    return 0;
}

static int rapira_vfs_file_stat(php_stream *stream, php_stream_statbuf *ssb) {
    rapira_vfs_stat_t st;
    rapira_rs_vfs_fstat(stream->abstract, &st);
    rapira_vfs_fill_stat(&st, &ssb->sb);
    return 0;
}

static int rapira_vfs_file_set_option(php_stream *stream, int option, int value,
                                      void *ptrparam) {
    (void)stream;
    if (option == PHP_STREAM_OPTION_LOCKING) {
        if (ptrparam == NULL) {
            return PHP_STREAM_OPTION_RETURN_OK;
        }
        int op = value & ~LOCK_NB;
        if (op == LOCK_SH || op == LOCK_UN) {
            return PHP_STREAM_OPTION_RETURN_OK;
        }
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
    NULL, /* cast */
    rapira_vfs_file_stat,
    rapira_vfs_file_set_option,
};

// ============================================================================
// In-memory VFS directory stream ops
// ============================================================================

static ssize_t rapira_vfs_dir_read(php_stream *stream, char *buf,
                                   size_t count) {
    if (count != sizeof(php_stream_dirent)) {
        return -1;
    }
    php_stream_dirent *ent = (php_stream_dirent *)buf;
    memset(ent, 0, sizeof(*ent));
    size_t name_len = 0;
    bool is_dir = false;
    bool is_symlink = false;
    if (!rapira_rs_vfs_readdir(stream->abstract, ent->d_name,
                               sizeof(ent->d_name), &name_len, &is_dir,
                               &is_symlink)) {
        stream->eof = 1;
        return 0;
    }
#ifdef HAVE_STRUCT_DIRENT_D_TYPE
    ent->d_type = is_symlink ? DT_LNK : (is_dir ? DT_DIR : DT_REG);
#endif
    return (ssize_t)sizeof(php_stream_dirent);
}

static int rapira_vfs_dir_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    if (stream->abstract != NULL) {
        rapira_rs_vfs_closedir(stream->abstract);
        stream->abstract = NULL;
    }
    return 0;
}

static int rapira_vfs_dir_seek(php_stream *stream, zend_off_t offset,
                               int whence, zend_off_t *newoffs) {
    if (offset == 0 && whence == SEEK_SET) {
        rapira_rs_vfs_rewinddir(stream->abstract);
        stream->eof = 0;
        if (newoffs != NULL) {
            *newoffs = 0;
        }
        return 0;
    }
    return -1;
}

static const php_stream_ops rapira_vfs_dir_stream_ops = {
    NULL, /* write */
    rapira_vfs_dir_read,
    rapira_vfs_dir_close,
    NULL, /* flush */
    "rapira_vfs_dir",
    rapira_vfs_dir_seek,
    NULL, /* cast */
    NULL, /* stat */
    NULL, /* set_option */
};

// ============================================================================
// In-memory VFS glob:// stream ops (for opendir('glob://...') and GlobIterator)
// ============================================================================

typedef struct {
    void *list;
    char cur_full[MAXPATHLEN];
    size_t cur_full_len;
    char cur_dir[MAXPATHLEN];
    size_t cur_dir_len;
} rapira_vfs_glob_ctx;

static ssize_t rapira_vfs_glob_read(php_stream *stream, char *buf,
                                    size_t count) {
    if (count != sizeof(php_stream_dirent)) {
        return -1;
    }
    rapira_vfs_glob_ctx *ctx = (rapira_vfs_glob_ctx *)stream->abstract;
    php_stream_dirent *ent = (php_stream_dirent *)buf;
    memset(ent, 0, sizeof(*ent));
    if (!rapira_rs_vfs_glob_next(ctx->list, ctx->cur_full,
                                 sizeof(ctx->cur_full), &ctx->cur_full_len)) {
        ctx->cur_full[0] = '\0';
        ctx->cur_full_len = 0;
        ctx->cur_dir[0] = '\0';
        ctx->cur_dir_len = 0;
        stream->eof = 1;
        return 0;
    }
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
#ifdef HAVE_STRUCT_DIRENT_D_TYPE
    ent->d_type = DT_UNKNOWN;
#endif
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
        rapira_rs_vfs_glob_rewind(ctx->list);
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
    NULL, /* write */
    rapira_vfs_glob_read,
    rapira_vfs_glob_close,
    NULL, /* flush */
    "rapira_vfs_glob",
    rapira_vfs_glob_seek,
    NULL, /* cast */
    NULL, /* stat */
    NULL, /* set_option */
};

static const php_stream_wrapper *rapira_orig_glob_wrapper = NULL;

typedef struct {
    const char *cwd;
    size_t cwd_len;
} rapira_vfs_obd_ctx;

static bool rapira_vfs_path_within(const char *canon, size_t canon_len,
                                   const char *base, size_t base_len,
                                   bool allow_subpath) {
    if (base_len == 1 && base[0] == '/') {
        return canon_len >= 1 && canon[0] == '/';
    }
    if (canon_len == base_len && memcmp(canon, base, base_len) == 0) {
        return true;
    }
    return allow_subpath && canon_len > base_len &&
           memcmp(canon, base, base_len) == 0 && canon[base_len] == '/';
}

// Lexically normalizes an absolute POSIX path (or relative path joined with
// cwd) without consulting host filesystem symlinks.
static bool rapira_vfs_normalize_lexical(const char *raw, size_t raw_len,
                                         const char *cwd, size_t cwd_len,
                                         char *out, size_t out_cap,
                                         size_t *out_len) {
    char joined[MAXPATHLEN];
    const char *src = raw;
    size_t src_len = raw_len;
    if (raw_len == 0) {
        return false;
    }
    if (raw[0] != '/') {
        if (cwd == NULL || cwd_len == 0 ||
            cwd_len + 1 + raw_len >= sizeof(joined)) {
            return false;
        }
        memcpy(joined, cwd, cwd_len);
        joined[cwd_len] = '/';
        memcpy(joined + cwd_len + 1, raw, raw_len);
        src = joined;
        src_len = cwd_len + 1 + raw_len;
    }

    size_t seg_starts[256];
    size_t seg_lens[256];
    size_t depth = 0;
    size_t i = 0;
    while (i < src_len) {
        while (i < src_len && src[i] == '/') {
            i++;
        }
        size_t start = i;
        while (i < src_len && src[i] != '/') {
            i++;
        }
        size_t len = i - start;
        if (len == 0 || (len == 1 && src[start] == '.')) {
            continue;
        }
        if (len == 2 && src[start] == '.' && src[start + 1] == '.') {
            if (depth > 0) {
                depth--;
            }
            continue;
        }
        if (depth >= 256) {
            return false;
        }
        seg_starts[depth] = start;
        seg_lens[depth] = len;
        depth++;
    }

    if (depth == 0) {
        if (out_cap < 2) {
            return false;
        }
        out[0] = '/';
        out[1] = '\0';
        *out_len = 1;
        return true;
    }

    size_t pos = 0;
    for (size_t d = 0; d < depth; d++) {
        if (pos + 1 + seg_lens[d] >= out_cap) {
            return false;
        }
        out[pos++] = '/';
        memcpy(out + pos, src + seg_starts[d], seg_lens[d]);
        pos += seg_lens[d];
    }
    out[pos] = '\0';
    *out_len = pos;
    return true;
}

// Checks a canonical VFS path against PG(open_basedir) purely within the VFS
// namespace so host filesystem symlinks cannot bypass or break containment.
// Returns 0 when allowed, -1 when restricted.
static int rapira_vfs_check_open_basedir(const char *canon, size_t canon_len,
                                         const char *cwd, size_t cwd_len,
                                         bool warn) {
    const char *obd = PG(open_basedir);
    if (obd == NULL || *obd == '\0') {
        return 0;
    }

    const char *ptr = obd;
    while (*ptr != '\0') {
        const char *sep = strchr(ptr, DEFAULT_DIR_SEPARATOR);
        size_t entry_len = sep != NULL ? (size_t)(sep - ptr) : strlen(ptr);
        if (entry_len > 0) {
            bool entry_trailing_slash = ptr[entry_len - 1] == '/';
            rapira_vfs_stat_t st;
            char base_canon[MAXPATHLEN];
            size_t base_len = 0;
            int rc =
                rapira_rs_vfs_stat(ptr, entry_len, cwd, cwd_len, true, &st,
                                   base_canon, sizeof(base_canon), &base_len);
            if (rc == RAPIRA_VFS_FOUND) {
                if (rapira_vfs_path_within(canon, canon_len, base_canon,
                                           base_len,
                                           st.is_dir || entry_trailing_slash)) {
                    return 0;
                }
            } else {
                // Covers configured ancestors of /app (such as "/") and missing
                // virtual prefixes, requiring a separator boundary without
                // consulting host symlinks.
                char norm[MAXPATHLEN];
                size_t norm_len = 0;
                if (rapira_vfs_normalize_lexical(ptr, entry_len, cwd, cwd_len,
                                                 norm, sizeof(norm),
                                                 &norm_len) &&
                    rapira_vfs_path_within(canon, canon_len, norm, norm_len,
                                           true)) {
                    return 0;
                }
            }
        }
        if (sep == NULL) {
            break;
        }
        ptr = sep + 1;
    }

    if (warn) {
        php_error_docref(
            NULL, E_WARNING,
            "open_basedir restriction in effect. File(%.*s) is not within the "
            "allowed path(s): (%s)",
            (int)canon_len, canon, obd);
    }
    return -1;
}

static bool rapira_vfs_glob_allow_cb(const char *item, size_t item_len,
                                     void *userdata) {
    const rapira_vfs_obd_ctx *obd = (const rapira_vfs_obd_ctx *)userdata;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(item, item_len, obd->cwd, obd->cwd_len, true,
                                NULL, canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_FOUND) {
        return rapira_vfs_check_open_basedir(canon, canon_len, obd->cwd,
                                             obd->cwd_len, false) == 0;
    }
    char buf[MAXPATHLEN];
    size_t buf_len = 0;
    if (item_len > 0 && item[0] == '/') {
        if (item_len >= sizeof(buf)) {
            return false;
        }
        memcpy(buf, item, item_len);
        buf[item_len] = '\0';
        buf_len = item_len;
    } else if (obd->cwd != NULL && obd->cwd_len > 0 &&
               obd->cwd_len + 1 + item_len < sizeof(buf)) {
        memcpy(buf, obd->cwd, obd->cwd_len);
        buf[obd->cwd_len] = '/';
        memcpy(buf + obd->cwd_len + 1, item, item_len);
        buf_len = obd->cwd_len + 1 + item_len;
        buf[buf_len] = '\0';
    } else {
        return false;
    }
    return rapira_vfs_check_open_basedir(buf, buf_len, obd->cwd, obd->cwd_len,
                                         false) == 0;
}

static php_stream *
rapira_vfs_glob_dir_opener(php_stream_wrapper *wrapper, const char *path,
                           const char *mode, int options,
                           zend_string **opened_path,
                           php_stream_context *context STREAMS_DC) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    void *list = NULL;
    int rc = rapira_rs_vfs_glob(path, strlen(path), cwd, cwd_len, 0, &list);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return rapira_orig_glob_wrapper->wops->dir_opener(
            wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        return NULL;
    }
    if (!(options & STREAM_DISABLE_OPEN_BASEDIR) && PG(open_basedir) != NULL &&
        *PG(open_basedir) != '\0') {
        rapira_vfs_obd_ctx obd = {.cwd = cwd, .cwd_len = cwd_len};
        rapira_rs_vfs_glob_filter(list, rapira_vfs_glob_allow_cb, &obd);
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

static int rapira_vfs_resolve_in_include_path(const char *filename, size_t flen,
                                              char *canon, size_t canon_cap,
                                              size_t *canon_len) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    const char *inc = PG(include_path);
    if (inc != NULL && *inc != '\0') {
        const char *ptr = inc;
        while (*ptr != '\0') {
            const char *sep = strchr(ptr, DEFAULT_DIR_SEPARATOR);
            size_t entry_len = sep ? (size_t)(sep - ptr) : strlen(ptr);
            if (entry_len > 0) {
                char trypath[MAXPATHLEN];
                if (entry_len == 1 && ptr[0] == '.') {
                    if (rapira_vfs_cwd_active) {
                        int rc = rapira_rs_vfs_stat(filename, flen, cwd,
                                                    cwd_len, true, NULL, canon,
                                                    canon_cap, canon_len);
                        if (rc == RAPIRA_VFS_FOUND) {
                            return RAPIRA_VFS_FOUND;
                        }
                    }
                } else if (entry_len + 1 + flen < sizeof(trypath)) {
                    memcpy(trypath, ptr, entry_len);
                    trypath[entry_len] = '/';
                    memcpy(trypath + entry_len + 1, filename, flen);
                    trypath[entry_len + 1 + flen] = '\0';
                    int rc = rapira_rs_vfs_stat(trypath, entry_len + 1 + flen,
                                                cwd, cwd_len, true, NULL, canon,
                                                canon_cap, canon_len);
                    if (rc == RAPIRA_VFS_FOUND) {
                        return RAPIRA_VFS_FOUND;
                    }
                }
            }
            if (!sep) {
                break;
            }
            ptr = sep + 1;
        }
    }

    // Fallback: directory of currently executing script (matches
    // fopen_wrappers.c:623).
    if (zend_is_executing()) {
        zend_string *exec_filename = zend_get_executed_filename_ex();
        if (exec_filename != NULL) {
            const char *exec_str = ZSTR_VAL(exec_filename);
            size_t exec_len = ZSTR_LEN(exec_filename);
            if (rapira_rs_vfs_is_under_root(exec_str, exec_len, NULL, 0)) {
                const char *slash = strrchr(exec_str, '/');
                if (slash != NULL) {
                    size_t dir_len = (size_t)(slash - exec_str);
                    char trypath[MAXPATHLEN];
                    if (dir_len + 1 + flen < sizeof(trypath)) {
                        memcpy(trypath, exec_str, dir_len);
                        trypath[dir_len] = '/';
                        memcpy(trypath + dir_len + 1, filename, flen);
                        trypath[dir_len + 1 + flen] = '\0';
                        int rc = rapira_rs_vfs_stat(trypath, dir_len + 1 + flen,
                                                    NULL, 0, true, NULL, canon,
                                                    canon_cap, canon_len);
                        if (rc == RAPIRA_VFS_FOUND) {
                            return RAPIRA_VFS_FOUND;
                        }
                    }
                }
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
                                 strerror(err));
#else
    (void)context;
    php_stream_wrapper_log_error(wrapper, options, "%s", strerror(err));
#endif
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
        return rapira_orig_plain_wops->stream_opener(
            wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
    }

    void *handle = NULL;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_open(path, path_len, cwd, cwd_len, &handle, canon,
                                sizeof(canon), &canon_len);

    if (rc != RAPIRA_VFS_FOUND && (options & USE_PATH) && path_len > 0 &&
        path[0] != '/' && !rapira_has_non_file_scheme(path, path_len)) {
        char inc_canon[MAXPATHLEN];
        size_t inc_len = 0;
        if (rapira_vfs_resolve_in_include_path(path, path_len, inc_canon,
                                               sizeof(inc_canon),
                                               &inc_len) == RAPIRA_VFS_FOUND) {
            rc = rapira_rs_vfs_open(inc_canon, inc_len, NULL, 0, &handle, canon,
                                    sizeof(canon), &canon_len);
        }
    }

    if (rc == RAPIRA_VFS_OUTSIDE) {
        return rapira_orig_plain_wops->stream_opener(
            wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        int err = rapira_vfs_errno(rc);
        errno = err;
        rapira_vfs_wrapper_error(wrapper, context, options, err);
        return NULL;
    }

    if (!(options & STREAM_DISABLE_OPEN_BASEDIR) &&
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        rapira_rs_vfs_close(handle);
        return NULL;
    }

    const char *persistent_id =
        (options & STREAM_OPEN_PERSISTENT) ? "rapira_vfs" : NULL;
    php_stream *stream = php_stream_alloc_rel(&rapira_vfs_file_stream_ops,
                                              handle, persistent_id, mode);
    if (stream == NULL) {
        rapira_rs_vfs_close(handle);
        return NULL;
    }
    stream->flags |= PHP_STREAM_FLAG_NO_BUFFER;
    if (opened_path != NULL) {
        *opened_path = zend_string_init(canon, canon_len, 0);
    }
    return stream;
}

static int rapira_vfs_url_stat(php_stream_wrapper *wrapper, const char *url,
                               int flags, php_stream_statbuf *ssb,
                               php_stream_context *context) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    bool follow = !(flags & PHP_STREAM_URL_STAT_LINK);
    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(url, strlen(url), cwd, cwd_len, follow, &st,
                                canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return rapira_orig_plain_wops->url_stat(wrapper, url, flags, ssb,
                                                context);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        errno = rapira_vfs_errno(rc);
        return -1;
    }
    if (!(flags & PHP_STREAM_URL_STAT_IGNORE_OPEN_BASEDIR) &&
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len,
                                      !(flags & PHP_STREAM_URL_STAT_QUIET))) {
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

    void *handle = NULL;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_opendir(path, strlen(path), cwd, cwd_len, &handle,
                                   canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return rapira_orig_plain_wops->dir_opener(
            wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        int err = rapira_vfs_errno(rc);
        errno = err;
        rapira_vfs_wrapper_error(wrapper, context, options, err);
        return NULL;
    }
    if (!(options & STREAM_DISABLE_OPEN_BASEDIR) &&
        rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        rapira_rs_vfs_closedir(handle);
        return NULL;
    }
    return php_stream_alloc_rel(&rapira_vfs_dir_stream_ops, handle, NULL, mode);
}

static int rapira_vfs_unlink(php_stream_wrapper *wrapper, const char *url,
                             int options, php_stream_context *context) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);
    if (rapira_rs_vfs_is_under_root(url, strlen(url), cwd, cwd_len)) {
        if (options & REPORT_ERRORS) {
            php_error_docref(NULL, E_WARNING, "%s: %s", url, strerror(EROFS));
        }
        return 0;
    }
    return rapira_orig_plain_wops->unlink(wrapper, url, options, context);
}

static int rapira_vfs_rename(php_stream_wrapper *wrapper, const char *url_from,
                             const char *url_to, int options,
                             php_stream_context *context) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);
    if (rapira_rs_vfs_is_under_root(url_from, strlen(url_from), cwd, cwd_len) ||
        rapira_rs_vfs_is_under_root(url_to, strlen(url_to), cwd, cwd_len)) {
        if (options & REPORT_ERRORS) {
            php_error_docref(NULL, E_WARNING, "%s,%s: %s", url_from, url_to,
                             strerror(EROFS));
        }
        return 0;
    }
    return rapira_orig_plain_wops->rename(wrapper, url_from, url_to, options,
                                          context);
}

static int rapira_vfs_mkdir(php_stream_wrapper *wrapper, const char *url,
                            int mode, int options,
                            php_stream_context *context) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);
    if (rapira_rs_vfs_is_under_root(url, strlen(url), cwd, cwd_len)) {
        if (options & REPORT_ERRORS) {
            php_error_docref(NULL, E_WARNING, "%s", strerror(EROFS));
        }
        return 0;
    }
    return rapira_orig_plain_wops->stream_mkdir(wrapper, url, mode, options,
                                                context);
}

static int rapira_vfs_rmdir(php_stream_wrapper *wrapper, const char *url,
                            int options, php_stream_context *context) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);
    if (rapira_rs_vfs_is_under_root(url, strlen(url), cwd, cwd_len)) {
        if (options & REPORT_ERRORS) {
            php_error_docref(NULL, E_WARNING, "%s: %s", url, strerror(EROFS));
        }
        return 0;
    }
    return rapira_orig_plain_wops->stream_rmdir(wrapper, url, options, context);
}

static int rapira_vfs_metadata(php_stream_wrapper *wrapper, const char *url,
                               int options, void *value,
                               php_stream_context *context) {
    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);
    if (rapira_rs_vfs_is_under_root(url, strlen(url), cwd, cwd_len)) {
        return 0;
    }
    return rapira_orig_plain_wops->stream_metadata(wrapper, url, options, value,
                                                   context);
}

static zend_string *rapira_vfs_resolve_path(zend_string *filename) {
    if (filename == NULL || ZSTR_LEN(filename) == 0 ||
        zend_str_has_nul_byte(filename)) {
        return NULL;
    }
    const char *fn = ZSTR_VAL(filename);
    size_t flen = ZSTR_LEN(filename);
    if (rapira_has_non_file_scheme(fn, flen)) {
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
            return zend_string_init(canon, canon_len, 0);
        }
        if (rc != RAPIRA_VFS_OUTSIDE) {
            return NULL;
        }
        return rapira_orig_resolve_path(filename);
    }

    if (rapira_vfs_resolve_in_include_path(fn, flen, canon, sizeof(canon),
                                           &canon_len) == RAPIRA_VFS_FOUND) {
        return zend_string_init(canon, canon_len, 0);
    }
    return rapira_orig_resolve_path(filename);
}

// ============================================================================
// CG(function_table) hooks (installed after php_module_startup / OPcache)
// ============================================================================

static zif_handler orig_file_exists = NULL;
static zif_handler orig_is_readable = NULL;
static zif_handler orig_is_writable = NULL;
static zif_handler orig_is_writeable = NULL;
static zif_handler orig_is_executable = NULL;
static zif_handler orig_realpath = NULL;
static zif_handler orig_readlink = NULL;
static zif_handler orig_glob = NULL;
static zif_handler orig_chdir = NULL;
static zif_handler orig_getcwd = NULL;

static void rapira_vfs_access_check(INTERNAL_FUNCTION_PARAMETERS,
                                    zif_handler orig, int kind) {
    zend_string *filename = NULL;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH_STR(filename)
    ZEND_PARSE_PARAMETERS_END();

    if (ZSTR_LEN(filename) == 0) {
        RETURN_FALSE;
    }

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc =
        rapira_rs_vfs_stat(ZSTR_VAL(filename), ZSTR_LEN(filename), cwd, cwd_len,
                           true, &st, canon, sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        RETURN_FALSE;
    }
    if (rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    switch (kind) {
    case 0: // file_exists
    case 1: // is_readable
        RETURN_TRUE;
    case 2: // is_writable
        RETURN_FALSE;
    case 3: // is_executable
        RETURN_BOOL((st.mode & 0111) != 0);
    default:
        RETURN_FALSE;
    }
}

static ZEND_NAMED_FUNCTION(rapira_vfs_file_exists) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_file_exists,
                            0);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_is_readable) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_readable,
                            1);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_is_writable) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_writable,
                            2);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_is_writeable) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_is_writeable,
                            2);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_is_executable) {
    rapira_vfs_access_check(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                            orig_is_executable, 3);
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

    // PHP realpath("") resolves CWD (Zend/zend_virtual_cwd.c:1264-1270).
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
        orig_realpath(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        RETURN_FALSE;
    }
    if (rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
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
        orig_readlink(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        int err = rapira_vfs_errno(rc);
        php_error_docref(NULL, E_WARNING, "%s", strerror(err));
        RETURN_FALSE;
    }
    RETURN_STRINGL(target, target_len);
}

static uint32_t rapira_translate_glob_flags(zend_long php_flags) {
    uint32_t out = 0;
#ifdef PHP_GLOB_MARK
    if (php_flags & PHP_GLOB_MARK) {
        out |= RAPIRA_GLOB_MARK;
    }
#endif
#ifdef PHP_GLOB_NOSORT
    if (php_flags & PHP_GLOB_NOSORT) {
        out |= RAPIRA_GLOB_NOSORT;
    }
#endif
#ifdef PHP_GLOB_NOCHECK
    if (php_flags & PHP_GLOB_NOCHECK) {
        out |= RAPIRA_GLOB_NOCHECK;
    }
#endif
#ifdef PHP_GLOB_NOESCAPE
    if (php_flags & PHP_GLOB_NOESCAPE) {
        out |= RAPIRA_GLOB_NOESCAPE;
    }
#endif
#ifdef PHP_GLOB_BRACE
    if (php_flags & PHP_GLOB_BRACE) {
        out |= RAPIRA_GLOB_BRACE;
    }
#endif
#ifdef PHP_GLOB_ONLYDIR
    if (php_flags & PHP_GLOB_ONLYDIR) {
        out |= RAPIRA_GLOB_ONLYDIR;
    }
#endif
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

    void *list = NULL;
    uint32_t rust_flags = rapira_translate_glob_flags(flags);
    int rc = rapira_rs_vfs_glob(pattern, pattern_len, cwd, cwd_len, rust_flags,
                                &list);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        orig_glob(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        RETURN_FALSE;
    }
    size_t blocked = 0;
    if (PG(open_basedir) != NULL && *PG(open_basedir) != '\0') {
        rapira_vfs_obd_ctx obd = {.cwd = cwd, .cwd_len = cwd_len};
        blocked =
            rapira_rs_vfs_glob_filter(list, rapira_vfs_glob_allow_cb, &obd);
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
        orig_chdir(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        if (Z_TYPE_P(return_value) == IS_TRUE) {
            rapira_vfs_cwd_active = false;
            rapira_vfs_cwd_len = 0;
        }
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        int err = rapira_vfs_errno(rc);
        php_error_docref(NULL, E_WARNING, "%s (errno %d)", strerror(err), err);
        RETURN_FALSE;
    }
    if (!st.is_dir) {
        php_error_docref(NULL, E_WARNING, "%s (errno %d)", strerror(ENOTDIR),
                         ENOTDIR);
        RETURN_FALSE;
    }
    if (rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    memcpy(rapira_vfs_cwd, canon, canon_len + 1);
    rapira_vfs_cwd_len = canon_len;
    rapira_vfs_cwd_active = true;
    php_clear_stat_cache(0, NULL, 0);
    RETURN_TRUE;
}

static ZEND_NAMED_FUNCTION(rapira_vfs_getcwd) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (rapira_vfs_cwd_active) {
        RETURN_STRINGL(rapira_vfs_cwd, rapira_vfs_cwd_len);
    }
    orig_getcwd(INTERNAL_FUNCTION_PARAM_PASSTHRU);
}

// ============================================================================
// SplFileInfo & GlobIterator hooks (bypass php_plain_files_wrapper in ext/spl)
// ============================================================================

static zif_handler orig_spl_is_readable = NULL;
static zif_handler orig_spl_is_writable = NULL;
static zif_handler orig_spl_is_executable = NULL;
static zif_handler orig_spl_get_realpath = NULL;
static zif_handler orig_spl_get_link_target = NULL;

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

// Extracts the effective pathname for an SplFileInfo / DirectoryIterator /
// SplFileObject / GlobIterator instance into out_buf. Returns false if the
// object is uninitialized or at EOF (caller delegates to original SPL handler).
static bool rapira_spl_pathname(const spl_filesystem_object *intern,
                                bool prefer_orig, char *out_buf, size_t out_cap,
                                size_t *out_len) {
    rapira_vfs_glob_ctx *gctx = rapira_spl_glob_ctx(intern);
    if (gctx != NULL) {
        if (gctx->cur_full_len == 0 || gctx->cur_full_len + 1 > out_cap) {
            return false;
        }
        memcpy(out_buf, gctx->cur_full, gctx->cur_full_len + 1);
        *out_len = gctx->cur_full_len;
        return true;
    }

    if (intern->type == SPL_FS_DIR) {
        if (intern->file_name != NULL && ZSTR_LEN(intern->file_name) > 0) {
            size_t len = ZSTR_LEN(intern->file_name);
            if (len + 1 > out_cap) {
                return false;
            }
            memcpy(out_buf, ZSTR_VAL(intern->file_name), len + 1);
            *out_len = len;
            return true;
        }
        if (intern->u.dir.entry.d_name[0] == '\0') {
            return false;
        }
        zend_string *dir_path = spl_filesystem_object_get_path(intern);
        size_t dlen = dir_path ? ZSTR_LEN(dir_path) : 0;
        size_t nlen = strlen(intern->u.dir.entry.d_name);
        if (dlen > 0) {
            if (dlen + 1 + nlen + 1 > out_cap) {
                return false;
            }
            memcpy(out_buf, ZSTR_VAL(dir_path), dlen);
            if (out_buf[dlen - 1] != '/') {
                out_buf[dlen++] = '/';
            }
            memcpy(out_buf + dlen, intern->u.dir.entry.d_name, nlen + 1);
            *out_len = dlen + nlen;
            return true;
        }
        if (nlen + 1 > out_cap) {
            return false;
        }
        memcpy(out_buf, intern->u.dir.entry.d_name, nlen + 1);
        *out_len = nlen;
        return true;
    }

    zend_string *src = (prefer_orig && intern->orig_path != NULL)
                           ? intern->orig_path
                           : intern->file_name;
    if (src == NULL || ZSTR_LEN(src) == 0) {
        return false;
    }
    size_t len = ZSTR_LEN(src);
    if (len + 1 > out_cap) {
        return false;
    }
    memcpy(out_buf, ZSTR_VAL(src), len + 1);
    *out_len = len;
    return true;
}

static void rapira_spl_access_method(INTERNAL_FUNCTION_PARAMETERS,
                                     zif_handler orig, int kind) {
    ZEND_PARSE_PARAMETERS_NONE();
    const spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, false, path, sizeof(path), &path_len)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    const char *cwd = NULL;
    size_t cwd_len = 0;
    rapira_vfs_current_cwd(&cwd, &cwd_len);

    rapira_vfs_stat_t st;
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    int rc = rapira_rs_vfs_stat(path, path_len, cwd, cwd_len, true, &st, canon,
                                sizeof(canon), &canon_len);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        RETURN_FALSE;
    }
    if (rapira_vfs_check_open_basedir(canon, canon_len, cwd, cwd_len, true)) {
        RETURN_FALSE;
    }
    switch (kind) {
    case 1:
        RETURN_TRUE;
    case 2:
        RETURN_FALSE;
    case 3:
        RETURN_BOOL((st.mode & 0111) != 0);
    default:
        RETURN_FALSE;
    }
}

static ZEND_NAMED_FUNCTION(rapira_spl_is_readable) {
    rapira_spl_access_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                             orig_spl_is_readable, 1);
}

static ZEND_NAMED_FUNCTION(rapira_spl_is_writable) {
    rapira_spl_access_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                             orig_spl_is_writable, 2);
}

static ZEND_NAMED_FUNCTION(rapira_spl_is_executable) {
    rapira_spl_access_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                             orig_spl_is_executable, 3);
}

static ZEND_NAMED_FUNCTION(rapira_spl_get_realpath) {
    ZEND_PARSE_PARAMETERS_NONE();
    const spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    char path[MAXPATHLEN];
    size_t path_len = 0;
    if (!rapira_spl_pathname(intern, true, path, sizeof(path), &path_len)) {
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
        orig_spl_get_realpath(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        RETURN_FALSE;
    }
    RETURN_STRINGL(canon, canon_len);
}

static ZEND_NAMED_FUNCTION(rapira_spl_get_link_target) {
    ZEND_PARSE_PARAMETERS_NONE();
    const spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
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
        orig_spl_get_link_target(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        int err = rapira_vfs_errno(rc);
        zend_throw_exception_ex(spl_ce_RuntimeException, 0,
                                "Unable to read link %.*s, error: %s",
                                (int)path_len, path, strerror(err));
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
        intern->path = zend_string_init(gctx->cur_dir, gctx->cur_dir_len, 0);
    }
}

static ZEND_NAMED_FUNCTION(rapira_glob_ctor) {
    orig_glob_ctor(INTERNAL_FUNCTION_PARAM_PASSTHRU);
    if (!EG(exception)) {
        rapira_vfs_glob_sync_path(rapira_spl_from_this(ZEND_THIS));
    }
}

static ZEND_NAMED_FUNCTION(rapira_glob_count) {
    ZEND_PARSE_PARAMETERS_NONE();
    const spl_filesystem_object *intern = rapira_spl_from_this(ZEND_THIS);
    rapira_vfs_glob_ctx *gctx = rapira_spl_glob_ctx(intern);
    if (gctx == NULL) {
        orig_glob_count(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    RETURN_LONG((zend_long)rapira_rs_vfs_glob_count(gctx->list));
}

static ZEND_NAMED_FUNCTION(rapira_glob_next) {
    orig_glob_next(INTERNAL_FUNCTION_PARAM_PASSTHRU);
    if (!EG(exception)) {
        rapira_vfs_glob_sync_path(rapira_spl_from_this(ZEND_THIS));
    }
}

static ZEND_NAMED_FUNCTION(rapira_glob_rewind) {
    orig_glob_rewind(INTERNAL_FUNCTION_PARAM_PASSTHRU);
    if (!EG(exception)) {
        rapira_vfs_glob_sync_path(rapira_spl_from_this(ZEND_THIS));
    }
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

static void rapira_vfs_swap_fn(const char *name, size_t len,
                               zif_handler replacement, zif_handler *saved) {
    zend_function *fn = zend_hash_str_find_ptr(CG(function_table), name, len);
    if (fn != NULL && fn->type == ZEND_INTERNAL_FUNCTION) {
        *saved = fn->internal_function.handler;
        fn->internal_function.handler = replacement;
    }
}

static void rapira_vfs_swap_spl_method(zend_class_entry *base_ce,
                                       const char *method_lc, size_t len,
                                       zif_handler replacement,
                                       zif_handler *saved) {
    zend_function *base_fn =
        zend_hash_str_find_ptr(&base_ce->function_table, method_lc, len);
    if (base_fn == NULL || base_fn->type != ZEND_INTERNAL_FUNCTION) {
        return;
    }
    zif_handler orig = base_fn->internal_function.handler;
    *saved = orig;

    zend_class_entry *ce = NULL;
    ZEND_HASH_FOREACH_PTR(CG(class_table), ce) {
        if (!instanceof_function(ce, base_ce)) {
            continue;
        }
        zend_function *fn =
            zend_hash_str_find_ptr(&ce->function_table, method_lc, len);
        if (fn != NULL && fn->type == ZEND_INTERNAL_FUNCTION &&
            fn->internal_function.handler == orig) {
            fn->internal_function.handler = replacement;
        }
    }
    ZEND_HASH_FOREACH_END();
}

// Runs inside PHP_MINIT_FUNCTION(rapira), before OPcache's
// accel_startup() / accel_post_startup().
void rapira_vfs_minit(void) {
    if (!rapira_rs_vfs_active()) {
        return;
    }
    // Virtual entries are immutable in memory; disable mtime/permission
    // revalidation in global configuration_hash before OPcache initializes.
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
}

// Runs in Engine::start() after php_module_startup() (and OPcache
// post-startup).
void rapira_vfs_post_startup(void) {
    if (!rapira_rs_vfs_active()) {
        return;
    }
    rapira_vfs_swap_fn(ZEND_STRL("file_exists"), rapira_vfs_file_exists,
                       &orig_file_exists);
    rapira_vfs_swap_fn(ZEND_STRL("is_readable"), rapira_vfs_is_readable,
                       &orig_is_readable);
    rapira_vfs_swap_fn(ZEND_STRL("is_writable"), rapira_vfs_is_writable,
                       &orig_is_writable);
    rapira_vfs_swap_fn(ZEND_STRL("is_writeable"), rapira_vfs_is_writeable,
                       &orig_is_writeable);
    rapira_vfs_swap_fn(ZEND_STRL("is_executable"), rapira_vfs_is_executable,
                       &orig_is_executable);
    rapira_vfs_swap_fn(ZEND_STRL("realpath"), rapira_vfs_realpath,
                       &orig_realpath);
    rapira_vfs_swap_fn(ZEND_STRL("readlink"), rapira_vfs_readlink,
                       &orig_readlink);
    rapira_vfs_swap_fn(ZEND_STRL("glob"), rapira_vfs_glob, &orig_glob);
    rapira_vfs_swap_fn(ZEND_STRL("chdir"), rapira_vfs_chdir, &orig_chdir);
    rapira_vfs_swap_fn(ZEND_STRL("getcwd"), rapira_vfs_getcwd, &orig_getcwd);

    php_stream_wrapper *orig_glob_w = zend_hash_str_find_ptr(
        php_stream_get_url_stream_wrappers_hash_global(), ZEND_STRL("glob"));
    if (orig_glob_w != NULL && orig_glob_w->wops != NULL &&
        orig_glob_w->wops->dir_opener != NULL) {
        rapira_orig_glob_wrapper = orig_glob_w;
        php_unregister_url_stream_wrapper("glob");
        php_register_url_stream_wrapper("glob", &rapira_vfs_glob_wrapper);
    }

    if (spl_ce_SplFileInfo != NULL) {
        rapira_vfs_swap_spl_method(spl_ce_SplFileInfo, ZEND_STRL("isreadable"),
                                   rapira_spl_is_readable,
                                   &orig_spl_is_readable);
        rapira_vfs_swap_spl_method(spl_ce_SplFileInfo, ZEND_STRL("iswritable"),
                                   rapira_spl_is_writable,
                                   &orig_spl_is_writable);
        rapira_vfs_swap_spl_method(
            spl_ce_SplFileInfo, ZEND_STRL("isexecutable"),
            rapira_spl_is_executable, &orig_spl_is_executable);
        rapira_vfs_swap_spl_method(spl_ce_SplFileInfo, ZEND_STRL("getrealpath"),
                                   rapira_spl_get_realpath,
                                   &orig_spl_get_realpath);
        rapira_vfs_swap_spl_method(
            spl_ce_SplFileInfo, ZEND_STRL("getlinktarget"),
            rapira_spl_get_link_target, &orig_spl_get_link_target);
    }

    if (spl_ce_GlobIterator != NULL) {
        rapira_vfs_swap_spl_method(spl_ce_GlobIterator,
                                   ZEND_STRL("__construct"), rapira_glob_ctor,
                                   &orig_glob_ctor);
        rapira_vfs_swap_spl_method(spl_ce_GlobIterator, ZEND_STRL("count"),
                                   rapira_glob_count, &orig_glob_count);
        rapira_vfs_swap_spl_method(spl_ce_GlobIterator, ZEND_STRL("next"),
                                   rapira_glob_next, &orig_glob_next);
        rapira_vfs_swap_spl_method(spl_ce_GlobIterator, ZEND_STRL("rewind"),
                                   rapira_glob_rewind, &orig_glob_rewind);
        if (spl_ce_GlobIterator->get_iterator != NULL) {
            orig_glob_get_iterator = spl_ce_GlobIterator->get_iterator;
            spl_ce_GlobIterator->get_iterator = rapira_glob_get_iterator;
        }
    }
}
