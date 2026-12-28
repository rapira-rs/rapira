#include "rapira_vfs_internal.h"

#include <ext/standard/file.h>

#define RAPIRA_FS_STAT_HOOKS(X)                                                \
    X(file_exists, "file_exists", FS_EXISTS)                                   \
    X(is_readable, "is_readable", FS_IS_R)                                     \
    X(is_writable, "is_writable", FS_IS_W)                                     \
    X(is_writeable, "is_writeable", FS_IS_W)                                   \
    X(is_executable, "is_executable", FS_IS_X)                                 \
    X(is_file, "is_file", FS_IS_FILE)                                          \
    X(is_dir, "is_dir", FS_IS_DIR)                                             \
    X(is_link, "is_link", FS_IS_LINK)                                          \
    X(filesize, "filesize", FS_SIZE)                                           \
    X(filemtime, "filemtime", FS_MTIME)                                        \
    X(fileatime, "fileatime", FS_ATIME)                                        \
    X(filectime, "filectime", FS_CTIME)                                        \
    X(fileperms, "fileperms", FS_PERMS)                                        \
    X(fileinode, "fileinode", FS_INODE)                                        \
    X(fileowner, "fileowner", FS_OWNER)                                        \
    X(filegroup, "filegroup", FS_GROUP)                                        \
    X(filetype, "filetype", FS_TYPE)                                           \
    X(stat, "stat", FS_STAT)                                                   \
    X(lstat, "lstat", FS_LSTAT)

static zif_handler orig_copy = NULL;
static zif_handler orig_linkinfo = NULL;
static zif_handler orig_realpath = NULL;
static zif_handler orig_readlink = NULL;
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

bool rapira_vfs_eval_stat(const char *path, size_t path_len, int type,
                          bool throw_spl, zval *return_value) {
    // PHP sends host metadata requests to the plain wrapper. Avoid a second
    // lookup for absolute paths that cannot reach the mount.
    if (rapira_vfs_plain_host(path, path_len)) {
        return false;
    }

    bool follow_links =
        type != FS_IS_LINK && type != FS_LSTAT && type != FS_TYPE;
    const char *local = path;
    // A replacement file wrapper also handles paths without a scheme.
    bool custom = php_stream_get_url_stream_wrappers_hash() !=
                  php_stream_get_url_stream_wrappers_hash_global();
    if ((custom || rapira_vfs_file_url(path, path_len)) &&
        ((path[0] != '/' && rapira_vfs_has_non_file_scheme(path, path_len)) ||
         php_stream_locate_url_wrapper(path, &local, 0) !=
             &php_plain_files_wrapper)) {
        return false;
    }
    size_t local_len = path_len - (size_t)(local - path);

    char host_buf[MAXPATHLEN];
    const char *host = local;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(local, local_len, follow_links, true, true,
                                    host_buf, &host, &res);
    bool access_check = type == FS_EXISTS || type == FS_IS_R ||
                        type == FS_IS_W || type == FS_IS_X;
    if (rc == RAPIRA_VFS_OUTSIDE) {
        // PHP checks access and open_basedir before it calls the wrapper.
        // Otherwise let PHP keep the original name for diagnostics.
        if (host == local || (!access_check && !PG(open_basedir))) {
            return false;
        }
        zend_error_handling err_handling;
        if (throw_spl) {
            zend_replace_error_handling(EH_THROW, spl_ce_RuntimeException,
                                        &err_handling);
        }
        zend_string *target = zend_string_init(host, strlen(host), false);
        php_stat(target, type, return_value);
        zend_string_release(target);
        if (throw_spl) {
            zend_restore_error_handling(&err_handling);
        }
        return true;
    }

    zend_error_handling err_handling;
    if (throw_spl) {
        zend_replace_error_handling(EH_THROW, spl_ce_RuntimeException,
                                    &err_handling);
    }
    bool quiet = access_check || type == FS_IS_FILE || type == FS_IS_DIR ||
                 type == FS_IS_LINK;
    if (res.obd_blocked) {
        rapira_vfs_warn_open_basedir(local, local_len);
    } else if (rc != RAPIRA_VFS_FOUND && !quiet) {
        php_error_docref(NULL, E_WARNING, "%s failed for %.*s",
                         follow_links ? "stat" : "Lstat", (int)path_len, path);
    }
    if (throw_spl) {
        zend_restore_error_handling(&err_handling);
    }
    if (res.obd_blocked || rc != RAPIRA_VFS_FOUND) {
        RETVAL_FALSE;
        return true;
    }

    mode_t mode = res.stat.is_symlink ? (S_IFLNK | 0777)
                                      : ((res.stat.is_dir ? S_IFDIR : S_IFREG) |
                                         (mode_t)(res.stat.mode & 0555));
    switch (type) {
    case FS_EXISTS:
    case FS_IS_R:
        RETVAL_TRUE;
        break;
    case FS_IS_W:
        RETVAL_FALSE;
        break;
    case FS_IS_X:
        RETVAL_BOOL((mode & 0111) != 0);
        break;
    case FS_PERMS:
        RETVAL_LONG((zend_long)mode);
        break;
    case FS_INODE:
        RETVAL_LONG((zend_long)res.stat.ino);
        break;
    case FS_SIZE:
        RETVAL_LONG((zend_long)res.stat.size);
        break;
    case FS_OWNER:
        RETVAL_LONG((zend_long)rapira_vfs_uid);
        break;
    case FS_GROUP:
        RETVAL_LONG((zend_long)rapira_vfs_gid);
        break;
    case FS_ATIME:
    case FS_MTIME:
    case FS_CTIME:
        RETVAL_LONG((zend_long)res.stat.mtime);
        break;
    case FS_TYPE:
        RETVAL_STRING(res.stat.is_symlink ? "link"
                                          : (res.stat.is_dir ? "dir" : "file"));
        break;
    case FS_IS_FILE:
        RETVAL_BOOL(!res.stat.is_symlink && !res.stat.is_dir);
        break;
    case FS_IS_DIR:
        RETVAL_BOOL(!res.stat.is_symlink && res.stat.is_dir);
        break;
    case FS_IS_LINK:
        RETVAL_BOOL(res.stat.is_symlink);
        break;
    case FS_STAT:
    case FS_LSTAT: {
        zend_stat_t sb;
        rapira_vfs_fill_stat(&res.stat, &sb);
        rapira_vfs_fill_stat_array(&sb, return_value);
        break;
    }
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

#define RAPIRA_DECL_FS_STAT(id, php_name, fs_type)                             \
    static zif_handler orig_##id = NULL;                                       \
    static ZEND_NAMED_FUNCTION(rapira_vfs_##id) {                              \
        rapira_vfs_stat_check(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_##id,     \
                              fs_type);                                        \
    }
RAPIRA_FS_STAT_HOOKS(RAPIRA_DECL_FS_STAT)
#undef RAPIRA_DECL_FS_STAT

// Forward already-translated host paths to a PHP hook without re-walking VFS.
static void rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAMETERS,
                                            zif_handler orig, uint32_t arg1,
                                            const char *orig1,
                                            const char *host1, uint32_t arg2,
                                            const char *orig2,
                                            const char *host2) {
    bool swap1 = orig1 != NULL && host1 != NULL && host1 != orig1;
    bool swap2 = orig2 != NULL && host2 != NULL && host2 != orig2;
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

    char dst_buf[MAXPATHLEN];
    const char *host_dst = dst;
    if (rapira_vfs_deny_write_and_host(dst, NULL, true, REPORT_ERRORS, dst_buf,
                                       NULL, &host_dst, NULL)) {
        RETURN_FALSE;
    }

    char src_buf[MAXPATHLEN];
    const char *host_src = src;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(src, src_len, true, true, true, src_buf,
                                    &host_src, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                        orig_copy, 1, src, host_src, 2, dst,
                                        host_dst);
        return;
    }
    if (res.obd_blocked) {
        const char *warn_path = rapira_vfs_strip_file_url(src);
        rapira_vfs_warn_open_basedir(warn_path,
                                     src_len - (size_t)(warn_path - src));
        RETURN_FALSE;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        php_error_docref(NULL, E_WARNING, "Failed to open stream: %s",
                         rapira_vfs_strerror(rapira_vfs_errno(rc)));
        RETURN_FALSE;
    }
    if (res.stat.is_dir) {
        php_error_docref(
            NULL, E_WARNING,
            "The first argument to copy() function cannot be a directory");
        RETURN_FALSE;
    }
    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    if (!rapira_copy_path(res.canonical, res.canonical_len, canon,
                          sizeof(canon), &canon_len)) {
        php_error_docref(NULL, E_WARNING, "Failed to open stream: %s",
                         rapira_vfs_strerror(ENAMETOOLONG));
        RETURN_FALSE;
    }
    php_stream_context *ctx = php_stream_context_from_zval(zcontext, false);
    RETURN_BOOL(php_copy_file_ctx(canon, host_dst, STREAM_DISABLE_OPEN_BASEDIR,
                                  ctx) == SUCCESS);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_linkinfo) {
    char *path = NULL;
    size_t path_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(path, path_len)
    ZEND_PARSE_PARAMETERS_END();

    char host_buf[MAXPATHLEN];
    const char *host = path;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(path, path_len, false, false, true,
                                    host_buf, &host, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                        orig_linkinfo, 1, path, host, 0, NULL,
                                        NULL);
        return;
    }
    if (res.obd_blocked) {
        rapira_vfs_warn_open_basedir(path, path_len);
        RETURN_FALSE;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        php_error_docref(NULL, E_WARNING, "%s",
                         rapira_vfs_strerror(rapira_vfs_errno(rc)));
        RETURN_LONG(-1);
    }
    RETURN_LONG(0x524150);
}

void rapira_vfs_realpath_result(INTERNAL_FUNCTION_PARAMETERS, const char *path,
                                size_t path_len, zif_handler orig) {
    // Both realpath implementations use the literal name, even for file URLs.
    if (php_is_stream_path(path)) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }
    if (path_len == 0) {
        size_t cwd_len = 0;
        const char *cwd = rapira_vfs_get_cwd(&cwd_len);
        if (cwd != NULL && cwd_len > 0) {
            path = cwd;
            path_len = cwd_len;
        }
    }

    char host_buf[MAXPATHLEN];
    const char *host = path;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(path, path_len, true, false, true, host_buf,
                                    &host, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        if (host == path) {
            orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
            return;
        }
        char canon[MAXPATHLEN];
        if (!VCWD_REALPATH(host, canon) || php_check_open_basedir(canon)) {
            RETURN_FALSE;
        }
        RETURN_STRING(canon);
    }
    if (rc != RAPIRA_VFS_FOUND || res.canonical_len >= MAXPATHLEN) {
        RETURN_FALSE;
    }
    if (res.obd_blocked) {
        rapira_vfs_warn_open_basedir(path, path_len);
        RETURN_FALSE;
    }
    RETURN_STRINGL(res.canonical, res.canonical_len);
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

    char host_buf[MAXPATHLEN];
    const char *host = link;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(link, link_len, false, false, true,
                                    host_buf, &host, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                        orig_readlink, 1, link, host, 0, NULL,
                                        NULL);
        return;
    }
    if (res.obd_blocked) {
        rapira_vfs_warn_open_basedir(link, link_len);
        RETURN_FALSE;
    }
    if (rc != RAPIRA_VFS_FOUND || !res.stat.is_symlink) {
        int err = rc == RAPIRA_VFS_FOUND ? EINVAL : rapira_vfs_errno(rc);
        php_error_docref(NULL, E_WARNING, "%s", rapira_vfs_strerror(err));
        RETURN_FALSE;
    }
    RETURN_STRINGL(res.data, res.data_len);
}

static ZEND_NAMED_FUNCTION(rapira_vfs_chdir) {
    char *dir = NULL;
    size_t dir_len = 0;
    ZEND_PARSE_PARAMETERS_START(1, 1)
    Z_PARAM_PATH(dir, dir_len)
    ZEND_PARSE_PARAMETERS_END();

    char host_buf[MAXPATHLEN];
    const char *host = dir;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(dir, dir_len, true, false, true, host_buf,
                                    &host, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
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
    if (res.obd_blocked) {
        rapira_vfs_warn_open_basedir(dir, dir_len);
        RETURN_FALSE;
    }
    if (rc != RAPIRA_VFS_FOUND || !res.stat.is_dir ||
        res.canonical_len >= sizeof(rapira_vfs_cwd)) {
        int err = rc != RAPIRA_VFS_FOUND
                      ? rapira_vfs_errno(rc)
                      : (!res.stat.is_dir ? ENOTDIR : ENAMETOOLONG);
        php_error_docref(NULL, E_WARNING, "%s (errno %d)",
                         rapira_vfs_strerror(err), err);
        RETURN_FALSE;
    }
    memcpy(rapira_vfs_cwd, res.canonical, res.canonical_len);
    rapira_vfs_cwd[res.canonical_len] = '\0';
    rapira_vfs_cwd_len = res.canonical_len;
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

    char host_buf[MAXPATHLEN];
    const char *host = path;
    if ((!mtime_is_null || atime_is_null) && path_len > 0) {
        if (rapira_vfs_deny_write_and_host(path, NULL, true, REPORT_ERRORS,
                                           host_buf, NULL, &host, NULL)) {
            RETURN_FALSE;
        }
    } else if (path_len > 0) {
        rapira_vfs_lookup_t res;
        (void)rapira_vfs_lookup_path(path, path_len, false, true, false,
                                     host_buf, &host, &res);
    }
    rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                    orig_touch, 1, path, host, 0, NULL, NULL);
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

    char host_buf[MAXPATHLEN];
    const char *host = path;
    if (rapira_vfs_deny_write_and_host(path, NULL, true, REPORT_ERRORS,
                                       host_buf, NULL, &host, NULL)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                    orig_chmod, 1, path, host, 0, NULL, NULL);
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

    char host_buf[MAXPATHLEN];
    const char *host = path;
    if (rapira_vfs_deny_write_and_host(path, NULL, true, REPORT_ERRORS,
                                       host_buf, NULL, &host, NULL)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig, 1,
                                    path, host, 0, NULL, NULL);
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
    char host_buf[MAXPATHLEN];
    const char *host_link = link;
    if (rapira_vfs_deny_write_and_host(link, NULL, false, REPORT_ERRORS,
                                       host_buf, NULL, &host_link, NULL)) {
        RETURN_FALSE;
    }
    // Keep the symlink target literal. Only translate the link path.
    rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU,
                                    orig_symlink, 2, link, host_link, 0, NULL,
                                    NULL);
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
    char host_buf1[MAXPATHLEN];
    char host_buf2[MAXPATHLEN];
    const char *host_target = target;
    const char *host_link = link;
    if (rapira_vfs_deny_write_and_host(target, link, false, REPORT_ERRORS,
                                       host_buf1, host_buf2, &host_target,
                                       &host_link)) {
        RETURN_FALSE;
    }
    rapira_vfs_call_with_host_paths(INTERNAL_FUNCTION_PARAM_PASSTHRU, orig_link,
                                    1, target, host_target, 2, link, host_link);
}

void rapira_vfs_install_fs_hooks(void) {
#define RAPIRA_ENTRY_FS_STAT(id, php_name, fs_type)                            \
    {ZEND_STRL(php_name), rapira_vfs_##id, &orig_##id},
    static const rapira_fn_hook_t fn_hooks[] = {
        RAPIRA_FS_STAT_HOOKS(RAPIRA_ENTRY_FS_STAT){ZEND_STRL("copy"),
                                                   rapira_vfs_copy, &orig_copy},
        {ZEND_STRL("linkinfo"), rapira_vfs_linkinfo, &orig_linkinfo},
        {ZEND_STRL("realpath"), rapira_vfs_realpath, &orig_realpath},
        {ZEND_STRL("readlink"), rapira_vfs_readlink, &orig_readlink},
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
#undef RAPIRA_ENTRY_FS_STAT
    for (size_t i = 0; i < sizeof(fn_hooks) / sizeof(fn_hooks[0]); i++) {
        zend_function *fn = zend_hash_str_find_ptr(
            CG(function_table), fn_hooks[i].name, fn_hooks[i].len);
        if (fn != NULL && fn->type == ZEND_INTERNAL_FUNCTION) {
            *fn_hooks[i].saved = fn->internal_function.handler;
            fn->internal_function.handler = fn_hooks[i].replacement;
        }
    }
}
