#include "rapira_vfs_internal.h"

#include <Zend/zend_system_id.h>

extern bool rapira_rs_vfs_active(void);
extern bool rapira_rs_vfs_bundle_id(const char **out_ptr, size_t *out_len);
extern int rapira_rs_vfs_lookup(const char *path, size_t len, const char *cwd,
                                size_t cwd_len, bool follow_links,
                                const char *open_basedir, size_t obd_len,
                                rapira_vfs_lookup_t *out);

// Process uid, gid, and root directory identity cached once in
// rapira_vfs_minit().
uid_t rapira_vfs_uid = 0;
gid_t rapira_vfs_gid = 0;
dev_t rapira_vfs_root_dev = 0;
ino_t rapira_vfs_root_ino = 0;
bool rapira_vfs_root_valid = false;

// Only a virtual directory needs a saved length. PHP owns the host cwd.
TSRM_TLS char rapira_vfs_cwd[MAXPATHLEN];
TSRM_TLS size_t rapira_vfs_cwd_len = 0;
ZEND_TLS zend_stat_t rapira_vfs_script_stat;
TSRM_TLS rapira_spl_open_t *rapira_spl_pending = NULL;

static zend_op_array *(*rapira_orig_compile_file)(zend_file_handle *file_handle,
                                                  int type) = NULL;
static zend_string *(*rapira_orig_resolve_path)(zend_string *filename) = NULL;
static zend_result (*rapira_orig_post_startup_cb)(void) = NULL;

// OPcache wrappers installed after php_module_startup().
static zend_op_array *(*rapira_opcache_orig_compile_file)(
    zend_file_handle *file_handle, int type) = NULL;
static zend_string *(*rapira_opcache_orig_resolve_path)(zend_string *filename) =
    NULL;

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
    if (!rapira_rs_vfs_active() || script_path == NULL) {
        rapira_vfs_cwd_len = 0;
        return;
    }
    rapira_vfs_lookup_t res;
    int rc = rapira_rs_vfs_lookup(script_path, strlen(script_path), NULL, 0,
                                  false, NULL, 0, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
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

void rapira_vfs_fill_stat(const rapira_vfs_stat_t *src, zend_stat_t *sb) {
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

static void rapira_vfs_clear_lookup(rapira_vfs_lookup_t *out) {
    memset(out, 0, sizeof(*out));
    out->host_exit_offset = SIZE_MAX;
}

// Calls Rust VFS lookup, prefixing "./" for literal paths that start with a
// stream scheme so Rust never strips file:// or rejects a:// as non-file.
static int rapira_vfs_lookup_rust(const char *path, size_t len, const char *cwd,
                                  size_t cwd_len, bool follow_links,
                                  bool allow_file_url, const char *obd,
                                  size_t obd_len, rapira_vfs_lookup_t *out) {
    if (allow_file_url || len == 0 || !php_is_stream_path(path)) {
        return rapira_rs_vfs_lookup(path, len, cwd, cwd_len, follow_links, obd,
                                    obd_len, out);
    }
    char stack_buf[MAXPATHLEN + 2];
    char *buf = len + 2 <= sizeof(stack_buf) ? stack_buf : emalloc(len + 2);
    buf[0] = '.';
    buf[1] = '/';
    memcpy(buf + 2, path, len);
    int rc = rapira_rs_vfs_lookup(buf, len + 2, cwd, cwd_len, follow_links, obd,
                                  obd_len, out);
    if (buf != stack_buf) {
        efree(buf);
    }
    if (rc == RAPIRA_VFS_OUTSIDE && out->host_exit_offset != SIZE_MAX) {
        out->host_exit_offset =
            out->host_exit_offset >= 2 ? out->host_exit_offset - 2 : 0;
    }
    return rc;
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

static bool rapira_vfs_lexical_under_mount(const char *path,
                                           char expanded[MAXPATHLEN],
                                           size_t *expanded_len) {
    if (expand_filepath_with_mode(path, expanded, NULL, 0, CWD_FILEPATH) ==
        NULL) {
        return false;
    }
    if (strncmp(expanded, "/app", 4) != 0 ||
        (expanded[4] != '\0' && expanded[4] != '/')) {
        return false;
    }
    if (expanded_len != NULL) {
        *expanded_len = strlen(expanded);
    }
    return true;
}

static bool rapira_vfs_check_lexical_not_found(const char *path,
                                               const char *cwd, size_t cwd_len,
                                               const char *obd, size_t obd_len,
                                               rapira_vfs_lookup_t *out) {
    char expanded[MAXPATHLEN];
    size_t expanded_len = 0;
    if (!rapira_vfs_lexical_under_mount(path, expanded, &expanded_len)) {
        return false;
    }
    if (obd != NULL) {
        rapira_vfs_lookup_t obd_res;
        (void)rapira_rs_vfs_lookup(expanded, expanded_len, cwd, cwd_len, true,
                                   obd, obd_len, &obd_res);
        out->obd_blocked = obd_res.obd_blocked;
    }
    return true;
}

// Resolves host ".." prefixes with VCWD_REALPATH before calling pure-Rust VFS.
// Paths without ".." pay zero host syscalls and one Rust lookup.
int rapira_vfs_lookup_path(const char *path, size_t path_len, bool follow_links,
                           bool allow_file_url, bool check_obd,
                           char host_buf[MAXPATHLEN], const char **out_host,
                           rapira_vfs_lookup_t *out) {
    if (out_host != NULL) {
        *out_host = path;
    }
    if (path_len > 0 && rapira_vfs_plain_host(path, path_len)) {
        return RAPIRA_VFS_OUTSIDE;
    }
    const char *obd =
        (check_obd && PG(open_basedir) != NULL && *PG(open_basedir) != '\0')
            ? PG(open_basedir)
            : NULL;
    size_t obd_len = obd != NULL ? strlen(obd) : 0;

    // Fast path: no ".." anywhere in path.
    if (memmem(path, path_len, "..", 2) == NULL) {
        size_t cwd_len = 0;
        const char *cwd = (path[0] != '/' || obd != NULL)
                              ? rapira_vfs_get_cwd(&cwd_len)
                              : NULL;
        return rapira_vfs_lookup_rust(path, path_len, cwd, cwd_len,
                                      follow_links, allow_file_url, obd,
                                      obd_len, out);
    }

    const char *cur = allow_file_url ? rapira_vfs_strip_file_url(path) : path;
    size_t cur_len = path_len - (size_t)(cur - path);
    // Keep non-local stream URLs outside /app when file URLs are active.
    // Literal callers (!allow_file_url) confine scheme-like relative paths.
    if (cur == path && allow_file_url && path[0] != '/' &&
        rapira_vfs_scheme_len(path, path_len) > 0) {
        rapira_vfs_clear_lookup(out);
        return RAPIRA_VFS_OUTSIDE;
    }

    bool exited_mount = false;
    const char *cwd = NULL;
    size_t cwd_len = 0;

    // Relative path with host cwd: join host cwd first so host ".." resolves
    // via VCWD_REALPATH.
    if (cur_len > 0 && cur[0] != '/' && rapira_vfs_cwd_len == 0) {
        if (host_buf == NULL || !VCWD_GETCWD(host_buf, MAXPATHLEN)) {
            rapira_vfs_clear_lookup(out);
            return RAPIRA_VFS_OUTSIDE;
        }
        size_t base = strlen(host_buf);
        if (base + 1 + cur_len >= MAXPATHLEN) {
            rapira_vfs_clear_lookup(out);
            return RAPIRA_VFS_OUTSIDE;
        }
        if (obd != NULL) {
            memcpy(rapira_vfs_cwd, host_buf, base + 1);
            cwd = rapira_vfs_cwd;
            cwd_len = base;
        }
        if (base > 0 && host_buf[base - 1] != '/') {
            host_buf[base++] = '/';
        }
        memcpy(host_buf + base, cur, cur_len + 1);
        cur = host_buf;
        cur_len = base + cur_len;
    }

    if (cwd == NULL && ((cur_len > 0 && cur[0] != '/') || obd != NULL)) {
        cwd = rapira_vfs_get_cwd(&cwd_len);
    }

    for (int iter = 0; iter < 64; iter++) {
        if (cur_len > 0 && cur[0] == '/') {
            const char *trimmed = rapira_vfs_skip_root_dots(cur);
            if (strncmp(trimmed, "/app", 4) != 0 ||
                (trimmed[4] != '\0' && trimmed[4] != '/')) {
                const char *parent = rapira_vfs_find_dotdot(trimmed);
                if (parent == NULL) {
                    rapira_vfs_clear_lookup(out);
                    if (out_host != NULL && exited_mount) {
                        *out_host = cur;
                    }
                    return RAPIRA_VFS_OUTSIDE;
                }
                char prefix[MAXPATHLEN];
                char resolved[MAXPATHLEN];
                size_t prefix_len = 0;
                if (!rapira_copy_path(trimmed, (size_t)(parent - trimmed) + 3,
                                      prefix, sizeof(prefix), &prefix_len) ||
                    !VCWD_REALPATH(prefix, resolved)) {
                    rapira_vfs_clear_lookup(out);
                    if (rapira_vfs_check_lexical_not_found(
                            trimmed, cwd, cwd_len, obd, obd_len, out)) {
                        return RAPIRA_VFS_NOT_FOUND;
                    }
                    if (out_host != NULL && exited_mount) {
                        *out_host = cur;
                    }
                    return RAPIRA_VFS_OUTSIDE;
                }
                const char *rest = parent + 3;
                size_t rest_len = strlen(rest);
                if (strcmp(resolved, "/") == 0) {
                    if (rest_len == 0) {
                        cur = "/";
                        cur_len = 1;
                    } else {
                        cur = rest;
                        cur_len = rest_len;
                    }
                } else {
                    size_t rlen = strlen(resolved);
                    if (host_buf == NULL || rlen + rest_len >= MAXPATHLEN) {
                        rapira_vfs_clear_lookup(out);
                        if (rapira_vfs_check_lexical_not_found(
                                trimmed, cwd, cwd_len, obd, obd_len, out)) {
                            return RAPIRA_VFS_NOT_FOUND;
                        }
                        if (out_host != NULL && exited_mount) {
                            *out_host = cur;
                        }
                        return RAPIRA_VFS_OUTSIDE;
                    }
                    memcpy(resolved + rlen, rest, rest_len + 1);
                    memcpy(host_buf, resolved, rlen + rest_len + 1);
                    cur = host_buf;
                    cur_len = rlen + rest_len;
                }
                continue;
            }
            cur = trimmed;
            cur_len = strlen(cur);
        }

        int rc =
            rapira_vfs_lookup_rust(cur, cur_len, cwd, cwd_len, follow_links,
                                   allow_file_url, obd, obd_len, out);
        if (rc != RAPIRA_VFS_OUTSIDE) {
            return rc;
        }
        if (out->host_exit_offset == SIZE_MAX) {
            if (out_host != NULL && exited_mount) {
                *out_host = cur;
            }
            return RAPIRA_VFS_OUTSIDE;
        }
        exited_mount = true;
        if (out->host_exit_offset >= cur_len ||
            cur[out->host_exit_offset] == '\0') {
            if (out_host != NULL) {
                *out_host = "/";
            }
            return RAPIRA_VFS_OUTSIDE;
        }
        cur = cur + out->host_exit_offset;
        cur_len = strlen(cur);
    }

    rapira_vfs_clear_lookup(out);
    char expanded[MAXPATHLEN];
    if (exited_mount || rapira_vfs_lexical_under_mount(cur, expanded, NULL)) {
        if (obd != NULL) {
            out->obd_blocked = true;
        }
        return RAPIRA_VFS_LOOP;
    }
    return RAPIRA_VFS_OUTSIDE;
}

bool rapira_vfs_deny_write_and_host(const char *url, const char *url2,
                                    bool allow_file_url, int report_flags,
                                    char host_buf1[MAXPATHLEN],
                                    char host_buf2[MAXPATHLEN],
                                    const char **out_host1,
                                    const char **out_host2) {
    rapira_vfs_lookup_t res1;
    int rc1 = rapira_vfs_lookup_path(url, strlen(url), false, allow_file_url,
                                     false, host_buf1, out_host1, &res1);
    bool under = rc1 != RAPIRA_VFS_OUTSIDE;
    if (!under && url2 != NULL) {
        rapira_vfs_lookup_t res2;
        int rc2 =
            rapira_vfs_lookup_path(url2, strlen(url2), false, allow_file_url,
                                   false, host_buf2, out_host2, &res2);
        under = rc2 != RAPIRA_VFS_OUTSIDE;
    } else if (out_host2 != NULL) {
        *out_host2 = url2;
    }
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

bool rapira_vfs_try_call(INTERNAL_FUNCTION_PARAMETERS, zif_handler orig) {
    zend_try { orig(INTERNAL_FUNCTION_PARAM_PASSTHRU); }
    zend_catch { return false; }
    zend_end_try();
    return true;
}

// ============================================================================
// SAPI get_stat callback
// ============================================================================

zend_stat_t *rapira_vfs_get_stat(void) {
    const char *path = SG(request_info).path_translated;
    if (path == NULL || *path == '\0') {
        return NULL;
    }
    rapira_vfs_lookup_t res;
    int rc =
        rapira_rs_vfs_lookup(path, strlen(path), NULL, 0, true, NULL, 0, &res);
    if (rc == RAPIRA_VFS_FOUND) {
        rapira_vfs_fill_stat(&res.stat, &rapira_vfs_script_stat);
        return &rapira_vfs_script_stat;
    }
    if (rc != RAPIRA_VFS_OUTSIDE || VCWD_STAT(path, &SG(global_stat)) == -1) {
        return NULL;
    }
    return &SG(global_stat);
}

// ============================================================================
// include_path resolution helper for VFS
// ============================================================================

bool rapira_vfs_can_use_include_path(const char *path, size_t len) {
    if (len == 0 || path[0] == '/' || rapira_vfs_file_url(path, len) ||
        !PG(include_path) || !*PG(include_path)) {
        return false;
    }
    bool explicit_dot =
        len >= 2 && path[0] == '.' &&
        (path[1] == '/' || (len >= 3 && path[1] == '.' && path[2] == '/'));
    return !explicit_dot && !rapira_vfs_has_non_file_scheme(path, len);
}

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
    char host_buf[MAXPATHLEN];
    const char *host = local;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(local, strlen(local), true, true, false,
                                    host_buf, &host, &res);
    if (rc != RAPIRA_VFS_OUTSIDE) {
        return rc == RAPIRA_VFS_FOUND &&
               rapira_copy_path(res.canonical, res.canonical_len, canon,
                                MAXPATHLEN, canon_len);
    }
    // Keep the first match. A second search would use the host cwd for ".".
    if (tsrm_realpath(host, canon) == NULL) {
        return false;
    }
    *canon_len = strlen(canon);
    return true;
}

bool rapira_vfs_resolve_in_include_path(const char *filename, size_t flen,
                                        bool check_wrapper,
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

static zend_string *rapira_vfs_resolve_path(zend_string *filename) {
    if (filename == NULL || ZSTR_LEN(filename) == 0 ||
        zend_str_has_nul_byte(filename)) {
        return NULL;
    }
    const char *fn = ZSTR_VAL(filename);
    size_t flen = ZSTR_LEN(filename);

    if (!rapira_vfs_can_use_include_path(fn, flen)) {
        char host_buf[MAXPATHLEN];
        const char *host = fn;
        rapira_vfs_lookup_t res;
        int rc = rapira_vfs_lookup_path(fn, flen, true, true, false, host_buf,
                                        &host, &res);
        if (rc == RAPIRA_VFS_FOUND && res.canonical_len < MAXPATHLEN) {
            return zend_string_init(res.canonical, res.canonical_len, false);
        }
        if (rc != RAPIRA_VFS_OUTSIDE) {
            return NULL;
        }
        return host == fn ? rapira_orig_resolve_path(filename)
                          : php_resolve_path(host, strlen(host), NULL);
    }

    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    if (rapira_vfs_resolve_in_include_path(fn, flen, true, canon, &canon_len)) {
        return zend_string_init(canon, canon_len, false);
    }
    return NULL;
}

// ============================================================================
// Narrow OPcache wrappers (keep opcache.revalidate_path = 0 for absolute paths)
// ============================================================================

static inline bool rapira_vfs_needs_relative_resolve(const zend_string *path) {
    if (rapira_vfs_cwd_len == 0 || path == NULL || ZSTR_LEN(path) == 0) {
        return false;
    }
    const char *s = ZSTR_VAL(path);
    return !IS_ABSOLUTE_PATH(s, ZSTR_LEN(path)) && !php_is_stream_path(s);
}

static zend_op_array *
rapira_vfs_opcache_compile_file(zend_file_handle *file_handle, int type) {
    if (file_handle == NULL ||
        !rapira_vfs_needs_relative_resolve(file_handle->filename)) {
        return rapira_opcache_orig_compile_file(file_handle, type);
    }
    if (file_handle->opened_path != NULL) {
        zend_string *resolved = zend_string_copy(file_handle->opened_path);
        zend_string_release(file_handle->filename);
        file_handle->filename = resolved;
        return rapira_opcache_orig_compile_file(file_handle, type);
    }
    if (file_handle->type != ZEND_HANDLE_FILENAME ||
        zend_str_has_nul_byte(file_handle->filename)) {
        return rapira_opcache_orig_compile_file(file_handle, type);
    }
    zend_string *resolved = rapira_vfs_resolve_path(file_handle->filename);
    if (EG(exception)) {
        if (resolved != NULL) {
            zend_string_release(resolved);
        }
        return NULL;
    }
    if (resolved == NULL) {
        // When include_path omits ".", PHP falls back to opening relative to
        // cwd. Resolve virtual cwd here so OPcache keys by canonical path.
        const char *fn = ZSTR_VAL(file_handle->filename);
        size_t flen = ZSTR_LEN(file_handle->filename);
        char host_buf[MAXPATHLEN];
        const char *host = fn;
        rapira_vfs_lookup_t res;
        int rc = rapira_vfs_lookup_path(fn, flen, true, true, false, host_buf,
                                        &host, &res);
        if (rc == RAPIRA_VFS_FOUND && !res.stat.is_dir &&
            res.canonical_len < MAXPATHLEN) {
            resolved =
                zend_string_init(res.canonical, res.canonical_len, false);
        } else if (rc == RAPIRA_VFS_OUTSIDE && host != fn) {
            resolved = zend_string_init(host, strlen(host), false);
        } else {
            // Bypass OPcache for unresolved VFS targets so a stale host cwd
            // cache key cannot execute an unrelated host script.
            return rapira_orig_compile_file(file_handle, type);
        }
    }
    zend_string_release(file_handle->filename);
    file_handle->filename = resolved;
    return rapira_opcache_orig_compile_file(file_handle, type);
}

static zend_string *rapira_vfs_opcache_resolve_path(zend_string *filename) {
    if (!rapira_vfs_needs_relative_resolve(filename)) {
        return rapira_opcache_orig_resolve_path(filename);
    }
    zend_string *resolved = rapira_vfs_resolve_path(filename);
    if (EG(exception)) {
        if (resolved != NULL) {
            zend_string_release(resolved);
        }
        return NULL;
    }
    return resolved;
}

void rapira_vfs_install_opcache_hooks(void) {
    if (!rapira_rs_vfs_active()) {
        return;
    }
    // Only wrap when OPcache (or another extension) replaced zend_resolve_path
    // on top of rapira_vfs_resolve_path during zend_post_startup.
    if (zend_resolve_path != rapira_vfs_resolve_path &&
        zend_resolve_path != rapira_vfs_opcache_resolve_path) {
        rapira_opcache_orig_compile_file = zend_compile_file;
        zend_compile_file = rapira_vfs_opcache_compile_file;
        rapira_opcache_orig_resolve_path = zend_resolve_path;
        zend_resolve_path = rapira_vfs_opcache_resolve_path;
    }
}

// ============================================================================
// Hook installation helpers
// ============================================================================

void rapira_vfs_swap_spl_method(zend_class_entry *base_ce,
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

static zend_result rapira_vfs_post_startup_cb(void) {
    if (rapira_orig_post_startup_cb != NULL &&
        rapira_orig_post_startup_cb() != SUCCESS) {
        return FAILURE;
    }
    if (!rapira_rs_vfs_active()) {
        return SUCCESS;
    }
    rapira_vfs_install_fs_hooks();
    rapira_vfs_install_glob_hooks();
    rapira_vfs_install_spl_hooks();
    return SUCCESS;
}

// Runs inside PHP_MINIT_FUNCTION(rapira), before OPcache initializes.
void rapira_vfs_minit(void) {
    if (!rapira_rs_vfs_active()) {
        return;
    }
    rapira_vfs_uid = getuid();
    rapira_vfs_gid = getgid();
    struct stat root_sb;
    if (stat("/", &root_sb) == 0) {
        rapira_vfs_root_dev = root_sb.st_dev;
        rapira_vfs_root_ino = root_sb.st_ino;
        rapira_vfs_root_valid = true;
    }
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

    rapira_vfs_install_plain_wrapper();

    rapira_orig_compile_file = zend_compile_file;
    rapira_orig_resolve_path = zend_resolve_path;
    zend_resolve_path = rapira_vfs_resolve_path;

    // Chain into zend_post_startup_cb so VFS function, glob://, and SPL hooks
    // install after all module MINITs and before OPcache runs opcache.preload.
    rapira_orig_post_startup_cb = zend_post_startup_cb;
    zend_post_startup_cb = rapira_vfs_post_startup_cb;
}
