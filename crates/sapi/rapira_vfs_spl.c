#include "rapira_vfs_internal.h"

#define RAPIRA_SPL_STAT_HOOKS(X)                                               \
    X(is_readable, "isreadable", FS_IS_R)                                      \
    X(is_writable, "iswritable", FS_IS_W)                                      \
    X(is_executable, "isexecutable", FS_IS_X)                                  \
    X(is_file, "isfile", FS_IS_FILE)                                           \
    X(is_dir, "isdir", FS_IS_DIR)                                              \
    X(is_link, "islink", FS_IS_LINK)                                           \
    X(get_size, "getsize", FS_SIZE)                                            \
    X(get_mtime, "getmtime", FS_MTIME)                                         \
    X(get_atime, "getatime", FS_ATIME)                                         \
    X(get_ctime, "getctime", FS_CTIME)                                         \
    X(get_perms, "getperms", FS_PERMS)                                         \
    X(get_inode, "getinode", FS_INODE)                                         \
    X(get_owner, "getowner", FS_OWNER)                                         \
    X(get_group, "getgroup", FS_GROUP)                                         \
    X(get_type, "gettype", FS_TYPE)

static zif_handler orig_spl_get_realpath = NULL;
static zif_handler orig_spl_get_link_target = NULL;
static zif_handler orig_spl_file_object_ctor = NULL;
static zif_handler orig_spl_open_file = NULL;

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

#define RAPIRA_DECL_SPL_STAT(id, php_name, fs_type)                            \
    static zif_handler orig_spl_##id = NULL;                                   \
    static ZEND_NAMED_FUNCTION(rapira_spl_##id) {                              \
        rapira_spl_stat_method(INTERNAL_FUNCTION_PARAM_PASSTHRU,               \
                               orig_spl_##id, fs_type);                        \
    }
RAPIRA_SPL_STAT_HOOKS(RAPIRA_DECL_SPL_STAT)
#undef RAPIRA_DECL_SPL_STAT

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
        (fn[0] != '/' && rapira_vfs_has_non_file_scheme(fn, fn_len)) ||
        php_stream_locate_url_wrapper(fn, &local, 0) !=
            &php_plain_files_wrapper) {
        orig(INTERNAL_FUNCTION_PARAM_PASSTHRU);
        return;
    }

    size_t local_len = fn_len - (size_t)(local - fn);
    char host_buf[MAXPATHLEN];
    const char *host = local;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(local, local_len, true, true, true,
                                    host_buf, &host, &res);
    bool escaped = rc == RAPIRA_VFS_OUTSIDE && host != local;
    if ((rc != RAPIRA_VFS_OUTSIDE || escaped) && PG(open_basedir)) {
        zend_error_handling handling;
        zend_replace_error_handling(EH_THROW, spl_ce_RuntimeException,
                                    &handling);
        bool blocked = false;
        if (escaped) {
            blocked = php_check_open_basedir(host) != 0;
        } else if (res.obd_blocked) {
            rapira_vfs_warn_open_basedir(local, local_len);
            blocked = true;
        }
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

    char canon[MAXPATHLEN];
    size_t canon_len = 0;
    if (use_include_path && !search && rc == RAPIRA_VFS_FOUND &&
        !rapira_copy_path(res.canonical, res.canonical_len, canon,
                          sizeof(canon), &canon_len)) {
        canon_len = 0;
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
        .length = canon_len,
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

    char host_buf[MAXPATHLEN];
    const char *host = path;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(path, path_len, false, false, false,
                                    host_buf, &host, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        if (host == path) {
            orig_spl_get_link_target(INTERNAL_FUNCTION_PARAM_PASSTHRU);
            return;
        }
        char target[MAXPATHLEN];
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
    if (rc != RAPIRA_VFS_FOUND || !res.stat.is_symlink) {
        int err = rc == RAPIRA_VFS_FOUND ? EINVAL : rapira_vfs_errno(rc);
        zend_throw_exception_ex(spl_ce_RuntimeException, 0,
                                "Unable to read link %.*s, error: %s",
                                (int)path_len, path, rapira_vfs_strerror(err));
        RETURN_THROWS();
    }
    RETURN_STRINGL(res.data, res.data_len);
}

void rapira_vfs_install_spl_hooks(void) {
    if (spl_ce_SplFileInfo != NULL) {
#define RAPIRA_ENTRY_SPL_STAT(id, php_name, fs_type)                           \
    {ZEND_STRL(php_name), rapira_spl_##id, &orig_spl_##id},
        static const rapira_fn_hook_t spl_hooks[] = {
            {ZEND_STRL("openfile"), rapira_spl_open_file, &orig_spl_open_file},
            RAPIRA_SPL_STAT_HOOKS(RAPIRA_ENTRY_SPL_STAT){
                ZEND_STRL("getrealpath"), rapira_spl_get_realpath,
                &orig_spl_get_realpath},
            {ZEND_STRL("getlinktarget"), rapira_spl_get_link_target,
             &orig_spl_get_link_target},
        };
#undef RAPIRA_ENTRY_SPL_STAT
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
}
