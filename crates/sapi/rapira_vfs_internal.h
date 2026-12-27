#ifndef RAPIRA_VFS_INTERNAL_H
#define RAPIRA_VFS_INTERNAL_H

#include "rapira_sapi.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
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
    RAPIRA_VFS_NOT_FOUND = -1,
    RAPIRA_VFS_LOOP = -2,
};

typedef struct {
    uint64_t size;
    uint64_t mtime;
    uint64_t ino;
    uint32_t mode;
    bool is_dir;
    bool is_symlink;
} rapira_vfs_stat_t;

// Matches `#[repr(C)] rapira_bundle::vfs::DirEntry` for direct indexing.
typedef struct {
    const char *name;
    size_t name_len;
    bool is_dir;
    bool is_symlink;
} rapira_vfs_dir_entry_t;

// Matches `#[repr(C)] RapiraVfsLookup` in crates/sapi/src/vfs.rs.
typedef struct {
    rapira_vfs_stat_t stat;
    const char *canonical;
    size_t canonical_len;
    const char *data;
    size_t data_len;
    const rapira_vfs_dir_entry_t *entries;
    size_t entries_count;
    size_t host_exit_offset;
    bool obd_blocked;
} rapira_vfs_lookup_t;

typedef struct {
    const char *data;
    size_t len;
    size_t pos;
    rapira_vfs_stat_t stat;
} rapira_vfs_file_handle_t;

typedef struct {
    const rapira_vfs_dir_entry_t *entries;
    size_t count;
    // 0 => ".", 1 => "..", 2.. => entries[pos - 2].
    size_t pos;
} rapira_vfs_dir_handle_t;

typedef struct {
    zval paths;
    size_t pos;
    zend_string *current; // Borrows from paths until the stream closes.
    size_t dir_len;
} rapira_vfs_glob_ctx;

// SPL checks the original name before it opens the selected include path.
typedef struct {
    zend_execute_data *frame;
    char *open_basedir;
    bool search;
    char *selected;
    size_t length;
    php_stream_wrapper *wrapper;
} rapira_spl_open_t;

typedef struct {
    const char *name;
    size_t len;
    zif_handler replacement;
    zif_handler *saved;
} rapira_fn_hook_t;

extern bool rapira_rs_vfs_active(void);
extern bool rapira_rs_vfs_bundle_id(const char **out_ptr, size_t *out_len);
extern int rapira_rs_vfs_lookup(const char *path, size_t len, const char *cwd,
                                size_t cwd_len, bool follow_links,
                                const char *open_basedir, size_t obd_len,
                                rapira_vfs_lookup_t *out);

extern uid_t rapira_vfs_uid;
extern gid_t rapira_vfs_gid;

extern TSRM_TLS char rapira_vfs_cwd[MAXPATHLEN];
extern TSRM_TLS size_t rapira_vfs_cwd_len;
extern TSRM_TLS rapira_spl_open_t *rapira_spl_pending;

extern const php_stream_ops rapira_vfs_glob_stream_ops;
extern const php_stream_wrapper *rapira_orig_glob_wrapper;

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

static inline size_t rapira_vfs_scheme_len(const char *raw, size_t len) {
    size_t i = 0;
    while (i < len) {
        unsigned char c = (unsigned char)raw[i];
        bool ok = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                  (c >= '0' && c <= '9') || c == '+' || c == '-' || c == '.';
        if (!ok) {
            break;
        }
        i++;
    }
    if (i > 1 && i + 3 <= len && raw[i] == ':' && raw[i + 1] == '/' &&
        raw[i + 2] == '/' && !(i == 2 && raw[0] == '.' && raw[1] == '.')) {
        return i;
    }
    return 0;
}

static inline bool rapira_vfs_has_non_file_scheme(const char *raw, size_t len) {
    size_t slen = rapira_vfs_scheme_len(raw, len);
    return slen > 0 && !(slen == 4 && strncasecmp(raw, "file", 4) == 0);
}

static inline bool rapira_vfs_file_url(const char *path, size_t len) {
    return len >= 7 && path[0] != '/' && strncasecmp(path, "file://", 7) == 0;
}

static inline const char *rapira_vfs_strip_file_url(const char *path) {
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

static inline bool rapira_vfs_plain_host(const char *path, size_t len) {
    return path[0] == '/' && (len < 4 || memcmp(path, "/app", 4) != 0) &&
           path[1] != '/' && !strstr(path, "/.");
}

static inline const char *rapira_vfs_skip_root_dots(const char *path) {
    while (path[0] == '/' && (path[1] == '/' || strncmp(path, "/./", 3) == 0 ||
                              strncmp(path, "/../", 4) == 0)) {
        path = strchr(path + 1, '/');
    }
    return path;
}

static inline const char *rapira_vfs_find_dotdot(const char *path) {
    for (const char *p = strstr(path, "/.."); p != NULL;
         p = strstr(p + 1, "/..")) {
        if (p[3] == '/' || p[3] == '\0') {
            return p;
        }
    }
    return NULL;
}

static inline int rapira_vfs_errno(int rc) {
    return rc == RAPIRA_VFS_LOOP ? ELOOP : ENOENT;
}

static inline const char *rapira_vfs_strerror(int err) {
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

static inline void rapira_vfs_warn_open_basedir(const char *path,
                                                size_t path_len) {
    const char *obd = PG(open_basedir);
    if (obd != NULL && *obd != '\0') {
        php_error_docref(
            NULL, E_WARNING,
            "open_basedir restriction in effect. File(%.*s) is not within the "
            "allowed path(s): (%s)",
            (int)path_len, path, obd);
    }
    errno = EPERM;
}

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

// Shared functions implemented in rapira_vfs.c
void rapira_vfs_fill_stat(const rapira_vfs_stat_t *src, zend_stat_t *sb);
int rapira_vfs_lookup_path(const char *path, size_t path_len, bool follow_links,
                           bool allow_file_url, bool check_obd,
                           char host_buf[MAXPATHLEN], const char **out_host,
                           rapira_vfs_lookup_t *out);
bool rapira_vfs_deny_write_and_host(const char *url, const char *url2,
                                    bool allow_file_url, int report_flags,
                                    char host_buf1[MAXPATHLEN],
                                    char host_buf2[MAXPATHLEN],
                                    const char **out_host1,
                                    const char **out_host2);
// Shared functions implemented in rapira_vfs_streams.c
bool rapira_vfs_dir_next(rapira_vfs_dir_handle_t *h, const char **name,
                         size_t *len, unsigned char *type);
void rapira_vfs_install_plain_wrapper(void);
bool rapira_vfs_can_use_include_path(const char *path, size_t len);
bool rapira_vfs_resolve_in_include_path(const char *filename, size_t flen,
                                        bool check_wrapper,
                                        char canon[MAXPATHLEN],
                                        size_t *canon_len);
bool rapira_vfs_try_call(INTERNAL_FUNCTION_PARAMETERS, zif_handler orig);
void rapira_vfs_swap_spl_method(zend_class_entry *base_ce,
                                const rapira_fn_hook_t *hook);

// Shared functions implemented in rapira_vfs_fs.c
bool rapira_vfs_eval_stat(const char *path, size_t path_len, int type,
                          bool throw_spl, zval *return_value);
void rapira_vfs_realpath_result(INTERNAL_FUNCTION_PARAMETERS, const char *path,
                                size_t path_len, zif_handler orig);
void rapira_vfs_install_fs_hooks(void);

// Shared functions implemented in rapira_vfs_spl.c
void rapira_vfs_install_spl_hooks(void);

// Shared functions implemented in rapira_vfs_glob.c
php_stream *rapira_vfs_glob_dir_opener(php_stream_wrapper *wrapper,
                                       const char *path, const char *mode,
                                       int options, zend_string **opened_path,
                                       php_stream_context *context STREAMS_DC);
void rapira_vfs_install_glob_hooks(void);

#endif // RAPIRA_VFS_INTERNAL_H
