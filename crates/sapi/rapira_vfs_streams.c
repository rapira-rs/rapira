#include "rapira_vfs_internal.h"

#include <sys/file.h>

static const php_stream_wrapper_ops *rapira_orig_plain_wops = NULL;
static php_stream_wrapper_ops rapira_vfs_plain_wops;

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
// In-memory VFS file & directory stream ops
// ============================================================================

typedef struct {
    const char *data;
    size_t len;
    size_t pos;
    rapira_vfs_stat_t stat;
} rapira_vfs_file_handle_t;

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

bool rapira_vfs_dir_next(rapira_vfs_dir_handle_t *h, const char **name,
                         size_t *len, unsigned char *type) {
    if (h->pos < 2) {
        *name = "..";
        *len = h->pos + 1;
        *type = DT_DIR;
        h->pos++;
        return true;
    }
    size_t idx = h->pos - 2;
    if (h->entries == NULL || idx >= h->count) {
        return false;
    }
    const rapira_vfs_dir_entry_t *entry = &h->entries[idx];
    *name = entry->name;
    *len = entry->name_len;
    *type = entry->is_symlink ? DT_LNK : (entry->is_dir ? DT_DIR : DT_REG);
    h->pos++;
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
// Patched php_plain_files_wrapper.wops
// ============================================================================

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

    char host_buf[MAXPATHLEN];
    const char *host = path;
    rapira_vfs_lookup_t res;
    bool check_obd = (flags & (unsigned int)STREAM_DISABLE_OPEN_BASEDIR) == 0;
    int rc = rapira_vfs_lookup_path(path, path_len, true, true, check_obd,
                                    host_buf, &host, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return rapira_orig_plain_wops->stream_opener(
            wrapper, host, mode, options, opened_path, context STREAMS_REL_CC);
    }
    if (check_obd && res.obd_blocked) {
        rapira_vfs_warn_open_basedir(path, path_len);
        return NULL;
    }
    // SPL can select a directory after its check of the original path.
    int err = 0;
    if (rapira_mode_is_write(mode)) {
        err = EROFS;
    } else if (rc != RAPIRA_VFS_FOUND) {
        err = rapira_vfs_errno(rc);
    } else if (res.canonical_len >= MAXPATHLEN) {
        err = ENAMETOOLONG;
    } else if (res.stat.is_dir && !spl) {
        err = EISDIR;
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
                 (int)res.canonical_len, res.canonical);
        php_stream *reused = NULL;
        switch (php_stream_from_persistent_id(persistent_id, &reused)) {
        case PHP_STREAM_PERSISTENT_SUCCESS:
            if (opened_path != NULL) {
                *opened_path =
                    zend_string_init(res.canonical, res.canonical_len, false);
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
    h->data = res.stat.is_dir ? NULL : res.data;
    h->len = res.stat.is_dir ? 0 : res.data_len;
    h->pos = 0;
    h->stat = res.stat;

    php_stream *stream = php_stream_alloc_rel(&rapira_vfs_file_stream_ops, h,
                                              persistent_id, mode);
    if (persistent_id != NULL) {
        efree(persistent_id);
    }
    if (stream == NULL) {
        pefree(h, persistent);
        return NULL;
    }
    if (!res.stat.is_dir) {
        stream->flags |= (uint32_t)PHP_STREAM_FLAG_NO_BUFFER;
    }
    if (opened_path != NULL) {
        *opened_path =
            zend_string_init(res.canonical, res.canonical_len, false);
    }
    return stream;
}

static int rapira_vfs_url_stat(php_stream_wrapper *wrapper, const char *url,
                               int flags, php_stream_statbuf *ssb,
                               php_stream_context *context) {
    char host_buf[MAXPATHLEN];
    const char *host = url;
    rapira_vfs_lookup_t res;
    size_t url_len = strlen(url);
    bool check_obd = (flags & PHP_STREAM_URL_STAT_IGNORE_OPEN_BASEDIR) == 0;
    int rc = rapira_vfs_lookup_path(url, url_len,
                                    (flags & PHP_STREAM_URL_STAT_LINK) == 0,
                                    true, check_obd, host_buf, &host, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return rapira_orig_plain_wops->url_stat(wrapper, host, flags, ssb,
                                                context);
    }
    if (check_obd && res.obd_blocked) {
        if ((flags & PHP_STREAM_URL_STAT_QUIET) == 0) {
            rapira_vfs_warn_open_basedir(url, url_len);
        } else {
            errno = EPERM;
        }
        return -1;
    }
    if (rc != RAPIRA_VFS_FOUND) {
        errno = rapira_vfs_errno(rc);
        return -1;
    }
    if (res.canonical_len >= MAXPATHLEN) {
        errno = ENAMETOOLONG;
        return -1;
    }
    rapira_vfs_fill_stat(&res.stat, &ssb->sb);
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

    char host_buf[MAXPATHLEN];
    const char *host = path;
    rapira_vfs_lookup_t res;
    size_t path_len = strlen(path);
    bool check_obd = (options & STREAM_DISABLE_OPEN_BASEDIR) == 0;
    int rc = rapira_vfs_lookup_path(path, path_len, true, true, check_obd,
                                    host_buf, &host, &res);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        return rapira_orig_plain_wops->dir_opener(
            wrapper, host, mode, options, opened_path, context STREAMS_REL_CC);
    }
    if (check_obd && res.obd_blocked) {
        rapira_vfs_warn_open_basedir(path, path_len);
        return NULL;
    }
    if (rc != RAPIRA_VFS_FOUND || !res.stat.is_dir ||
        res.canonical_len >= MAXPATHLEN) {
        int err = rc != RAPIRA_VFS_FOUND
                      ? rapira_vfs_errno(rc)
                      : (!res.stat.is_dir ? ENOTDIR : ENAMETOOLONG);
        errno = err;
        rapira_vfs_wrapper_error(wrapper, context, options, err);
        return NULL;
    }
    rapira_vfs_dir_handle_t *h = emalloc(sizeof(*h));
    h->entries = res.entries;
    h->count = res.entries_count;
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
    char host_buf[MAXPATHLEN];
    const char *host = url;
    if (rapira_vfs_deny_write_and_host(url, NULL, true, options, host_buf, NULL,
                                       &host, NULL)) {
        return 0;
    }
    return rapira_orig_plain_wops->unlink(wrapper, host, options, context);
}

static int rapira_vfs_rename(php_stream_wrapper *wrapper, const char *url_from,
                             const char *url_to, int options,
                             php_stream_context *context) {
    char host_buf1[MAXPATHLEN];
    char host_buf2[MAXPATHLEN];
    const char *host_from = url_from;
    const char *host_to = url_to;
    if (rapira_vfs_deny_write_and_host(url_from, url_to, true, options,
                                       host_buf1, host_buf2, &host_from,
                                       &host_to)) {
        return 0;
    }
    return rapira_orig_plain_wops->rename(wrapper, host_from, host_to, options,
                                          context);
}

static int rapira_vfs_mkdir(php_stream_wrapper *wrapper, const char *url,
                            int mode, int options,
                            php_stream_context *context) {
    char host_buf[MAXPATHLEN];
    const char *host = url;
    if (rapira_vfs_deny_write_and_host(url, NULL, true, options, host_buf, NULL,
                                       &host, NULL)) {
        return 0;
    }
    return rapira_orig_plain_wops->stream_mkdir(wrapper, host, mode, options,
                                                context);
}

static int rapira_vfs_rmdir(php_stream_wrapper *wrapper, const char *url,
                            int options, php_stream_context *context) {
    char host_buf[MAXPATHLEN];
    const char *host = url;
    if (rapira_vfs_deny_write_and_host(url, NULL, true, options, host_buf, NULL,
                                       &host, NULL)) {
        return 0;
    }
    return rapira_orig_plain_wops->stream_rmdir(wrapper, host, options,
                                                context);
}

static int rapira_vfs_metadata(php_stream_wrapper *wrapper, const char *url,
                               int options, void *value,
                               php_stream_context *context) {
    char host_buf[MAXPATHLEN];
    const char *host = url;
    if (rapira_vfs_deny_write_and_host(url, NULL, true, 0, host_buf, NULL,
                                       &host, NULL)) {
        return 0;
    }
    return rapira_orig_plain_wops->stream_metadata(wrapper, host, options,
                                                   value, context);
}

void rapira_vfs_install_plain_wrapper(void) {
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
}
