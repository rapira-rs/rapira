#include "rapira_vfs_internal.h"

#include <pthread.h>
#include <stdatomic.h>

#include <main/php_glob.h>

// Per-glob visit budget for VFS lookups and virtual directory reads.
#define RAPIRA_GLOB_MAX_VISITS 65536

ZEND_TLS zend_long rapira_glob_visits = 0;

static zif_handler orig_glob = NULL;
static zif_handler orig_glob_ctor = NULL;
static zif_handler orig_glob_count = NULL;
static zif_handler orig_glob_next = NULL;
static zif_handler orig_glob_rewind = NULL;
static zend_object_iterator *(*orig_glob_get_iterator)(zend_class_entry *ce,
                                                       zval *object,
                                                       int by_ref) = NULL;

static pthread_mutex_t rapira_glob_it_lock = PTHREAD_MUTEX_INITIALIZER;
static _Atomic(const zend_object_iterator_funcs *) rapira_glob_it_ready = NULL;
static const zend_object_iterator_funcs *orig_glob_it_funcs = NULL;
static zend_object_iterator_funcs rapira_glob_it_funcs;

static dev_t rapira_vfs_root_dev = 0;
static ino_t rapira_vfs_root_ino = 0;
static bool rapira_vfs_root_valid = false;

const php_stream_wrapper *rapira_orig_glob_wrapper = NULL;

typedef struct {
    rapira_vfs_dir_handle_t dir;
    DIR *host;
    bool root;
    struct dirent entry;
} rapira_glob_dir;

static inline bool rapira_glob_visit(void) { return --rapira_glob_visits >= 0; }

static int rapira_glob_errfunc(const char *epath, int eerrno) {
    (void)epath;
    (void)eerrno;
    return rapira_glob_visits < 0 ? 1 : 0;
}

static bool rapira_glob_is_root_dir(const char *path, DIR *host_dir) {
    if (strcmp(path, "/") == 0) {
        return true;
    }
    if (path[0] != '/' && rapira_vfs_cwd_len != 0) {
        return false;
    }
    if (!rapira_vfs_root_valid) {
        return false;
    }
    int fd = dirfd(host_dir);
    struct stat sb;
    return fd >= 0 && fstat(fd, &sb) == 0 && sb.st_dev == rapira_vfs_root_dev &&
           sb.st_ino == rapira_vfs_root_ino;
}

static void *rapira_glob_opendir(const char *path) {
    if (rapira_glob_visits < 0) {
        errno = ENOMEM;
        return NULL;
    }
    char host_buf[MAXPATHLEN];
    const char *host = path;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(path, strlen(path), true, false, false,
                                    host_buf, &host, &res);
    if ((rc != RAPIRA_VFS_OUTSIDE || host != path) && !rapira_glob_visit()) {
        errno = ENOMEM;
        return NULL;
    }
    if (rc == RAPIRA_VFS_FOUND && res.stat.is_dir) {
        rapira_glob_dir *dir = malloc(sizeof(*dir));
        if (dir == NULL) {
            rapira_glob_visits = -1;
            errno = ENOMEM;
            return NULL;
        }
        dir->dir.entries = res.entries;
        dir->dir.count = res.entries_count;
        dir->dir.pos = 0;
        dir->host = NULL;
        dir->root = false;
        memset(&dir->entry, 0, offsetof(struct dirent, d_name));
        return dir;
    }
    if (rc == RAPIRA_VFS_OUTSIDE) {
        DIR *host_dir = host[0] == '/' ? opendir(host) : VCWD_OPENDIR(host);
        if (host_dir == NULL) {
            return NULL;
        }
        rapira_glob_dir *dir = malloc(sizeof(*dir));
        if (dir == NULL) {
            closedir(host_dir);
            rapira_glob_visits = -1;
            errno = ENOMEM;
            return NULL;
        }
        dir->dir.entries = NULL;
        dir->dir.count = 0;
        dir->dir.pos = 0;
        dir->host = host_dir;
        dir->root = rapira_glob_is_root_dir(host, host_dir);
        if (dir->root) {
            memset(&dir->entry, 0, offsetof(struct dirent, d_name));
        }
        return dir;
    }
    errno = rc != RAPIRA_VFS_FOUND ? rapira_vfs_errno(rc) : ENOTDIR;
    return NULL;
}

static void rapira_glob_closedir(void *opaque) {
    rapira_glob_dir *dir = opaque;
    if (dir->host != NULL) {
        closedir(dir->host);
    }
    free(dir);
}

static struct dirent *rapira_glob_readdir(void *opaque) {
    rapira_glob_dir *dir = opaque;
    if (dir->host != NULL) {
        // Host readdir does not consume the VFS visit budget.
        struct dirent *ent = readdir(dir->host);
        if (!dir->root) {
            return ent;
        }
        if (ent != NULL) {
            if (strcmp(ent->d_name, "app") == 0) {
                dir->root = false;
            }
            return ent;
        }
        dir->root = false;
        memcpy(dir->entry.d_name, "app", 4);
        dir->entry.d_type = DT_DIR;
        return &dir->entry;
    }
    if (!rapira_glob_visit()) {
        return NULL;
    }
    const char *name;
    size_t len;
    if (!rapira_vfs_dir_next(&dir->dir, &name, &len, &dir->entry.d_type)) {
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
    if (count_visits && rapira_glob_visits < 0) {
        errno = ENOMEM;
        return -1;
    }
    char host_buf[MAXPATHLEN];
    const char *host = path;
    rapira_vfs_lookup_t res;
    int rc = rapira_vfs_lookup_path(path, strlen(path), follow, false, false,
                                    host_buf, &host, &res);
    if (count_visits && (rc != RAPIRA_VFS_OUTSIDE || host != path) &&
        !rapira_glob_visit()) {
        errno = ENOMEM;
        return -1;
    }
    if (rc == RAPIRA_VFS_OUTSIDE) {
        if (host[0] == '/') {
            return follow ? stat(host, sb) : lstat(host, sb);
        }
        return follow ? VCWD_STAT(host, sb) : VCWD_LSTAT(host, sb);
    }
    if (rc != RAPIRA_VFS_FOUND) {
        errno = rapira_vfs_errno(rc);
        return -1;
    }
    rapira_vfs_fill_stat(&res.stat, sb);
    return 0;
}

static int rapira_glob_stat(const char *path, zend_stat_t *sb) {
    return rapira_glob_stat_path(path, sb, true, true);
}

static int rapira_glob_lstat(const char *path, zend_stat_t *sb) {
    return rapira_glob_stat_path(path, sb, false, true);
}

// virtual_file_ex checks the length before it removes repeated separators.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/Zend/zend_virtual_cwd.c#L1079-L1086
static bool rapira_glob_vcwd_fits(const char *path) {
    size_t base =
        path[0] != '/' && rapira_vfs_cwd_len ? rapira_vfs_cwd_len + 1 : 0;
    return base + strlen(path) < MAXPATHLEN - 1;
}

static int rapira_glob_vcwd_lstat(const char *path, zend_stat_t *sb) {
    size_t cwd_len = 0;
    const char *cwd = rapira_vfs_get_cwd(&cwd_len);
    char expanded[MAXPATHLEN];
    path = expand_filepath_with_mode(path, expanded, cwd, cwd_len, CWD_EXPAND);
    return path != NULL ? rapira_glob_lstat(path, sb) : -1;
}

static void *rapira_glob_vcwd_opendir(const char *path) {
    return rapira_glob_vcwd_fits(path) ? rapira_glob_opendir(path) : NULL;
}

static int rapira_glob_vcwd_stat(const char *path, zend_stat_t *sb) {
    return rapira_glob_vcwd_fits(path) ? rapira_glob_stat(path, sb) : -1;
}

typedef struct {
    size_t sum;
    size_t prod;
} rapira_brace_frame_t;

static inline size_t rapira_sat_add(size_t a, size_t b, size_t cap) {
    return a >= cap || b >= cap - a ? cap : a + b;
}

static inline size_t rapira_sat_mul(size_t a, size_t b, size_t cap) {
    if (a == 0 || b == 0) {
        return 0;
    }
    return a > cap / b ? cap : a * b;
}

// Computes the discrete AM-GM upper bound on leaf expansions for a pattern with
// opens unescaped '{' and commas unescaped ',', saturating at cap.
static size_t rapira_brace_upper_bound(size_t opens, size_t commas,
                                       size_t cap) {
    if (opens == 0 || commas == 0) {
        return 1;
    }
    size_t q = commas / opens;
    size_t r = commas % opens;
    size_t hi = q >= cap ? cap : q + 2;
    size_t lo = q >= cap ? cap : q + 1;
    size_t total = 1;
    for (size_t i = 0; i < r && total < cap; i++) {
        total = rapira_sat_mul(total, hi, cap);
    }
    if (lo > 1) {
        for (size_t i = 0; i < opens - r && total < cap; i++) {
            total = rapira_sat_mul(total, lo, cap);
        }
    }
    return total;
}

// Counts GLOB_BRACE alternatives in O(len) time and saturates at cap.
// Falls back to the discrete AM-GM bound when a bracket group hides '{' or '}'.
static size_t rapira_glob_brace_count(const char *pattern, size_t len,
                                      bool noescape, size_t cap) {
    rapira_brace_frame_t stack_buf[128];
    rapira_brace_frame_t *stack = stack_buf;
    size_t stack_cap = sizeof(stack_buf) / sizeof(stack_buf[0]);
    size_t depth = 0;
    size_t sum = 0;
    size_t prod = 1;
    size_t total_opens = 0;
    size_t total_commas = 0;
    bool unclosed_bracket = false;
    bool has_bracket_brace = false;
    size_t total = 1;

    for (size_t i = 0; i < len; i++) {
        char c = pattern[i];
        if (c == '\\' && !noescape) {
            if (i + 1 < len) {
                i++;
            }
            continue;
        }
        if (c == '[' && depth > 0 && !unclosed_bracket) {
            size_t j = i + 1;
            bool closed = false;
            size_t bracket_opens = 0;
            size_t bracket_commas = 0;
            bool bracket_brace = false;
            while (j < len) {
                char bc = pattern[j];
                if (bc == ']') {
                    closed = true;
                    break;
                }
                if (bc == '\\' && !noescape) {
                    if (j + 1 < len) {
                        j++;
                    }
                    j++;
                    continue;
                }
                if (bc == '{') {
                    bracket_opens++;
                    bracket_brace = true;
                } else if (bc == '}') {
                    bracket_brace = true;
                } else if (bc == ',') {
                    bracket_commas++;
                }
                j++;
            }
            if (closed) {
                total_opens += bracket_opens;
                total_commas += bracket_commas;
                if (bracket_brace) {
                    has_bracket_brace = true;
                }
                i = j;
                continue;
            }
            unclosed_bracket = true;
            continue;
        }
        if (c == '{') {
            total_opens++;
            if (depth == stack_cap) {
                size_t next_cap = stack_cap * 2;
                rapira_brace_frame_t *next =
                    (stack == stack_buf)
                        ? malloc(next_cap * sizeof(*next))
                        : realloc(stack, next_cap * sizeof(*next));
                if (next == NULL) {
                    total = cap;
                    goto done;
                }
                if (stack == stack_buf) {
                    memcpy(next, stack_buf, depth * sizeof(*next));
                }
                stack = next;
                stack_cap = next_cap;
            }
            stack[depth++] = (rapira_brace_frame_t){.sum = sum, .prod = prod};
            sum = 0;
            prod = 1;
        } else if (c == ',') {
            total_commas++;
            if (depth > 0) {
                sum = rapira_sat_add(sum, prod, cap);
                prod = 1;
            }
        } else if (c == '}' && depth > 0) {
            size_t group = rapira_sat_add(sum, prod, cap);
            depth--;
            sum = stack[depth].sum;
            prod = rapira_sat_mul(stack[depth].prod, group, cap);
            if (depth == 0 && prod >= cap) {
                total = cap;
                goto done;
            }
        }
    }

    if (has_bracket_brace) {
        total = rapira_brace_upper_bound(total_opens, total_commas, cap);
    } else {
        // An unclosed '{' causes php_glob to truncate at that '{'.
        total = depth > 0 ? stack[0].prod : prod;
    }

done:
    if (stack != stack_buf) {
        free(stack);
    }
    return total;
}

static bool rapira_glob_is_plain_dot_next(char next, bool brace) {
    if (next == '\0' || next == '/' || next == '.' || next == '*' ||
        next == '?' || next == '[' || next == ']' || next == '\\') {
        return false;
    }
    return !(brace && (next == '{' || next == ',' || next == '}'));
}

static bool rapira_glob_has_plain_tail(const char *s, size_t len, bool brace) {
    size_t no_close_before = 0;
    for (size_t i = 0; i < len; i++) {
        char c = s[i];
        if (c == '\\') {
            return false;
        }
        if (brace && c == '[' && i >= no_close_before) {
            // Skip [...] only when ']' closes it in the same path segment.
            // An unclosed '[' lets php_glob split on ',' or '}' inside it.
            size_t j = i + 1;
            while (j < len && s[j] != ']' && s[j] != '/') {
                if (s[j] == '\\') {
                    return false;
                }
                j++;
            }
            if (j < len && s[j] == ']') {
                i = j;
                continue;
            }
            no_close_before = j;
        }
        if (c == '.' && i > 0) {
            char prev = s[i - 1];
            if (prev == '/' ||
                (brace && (prev == '{' || prev == ',' || prev == '}'))) {
                if (i + 1 >= len ||
                    !rapira_glob_is_plain_dot_next(s[i + 1], brace)) {
                    return false;
                }
            }
        }
    }
    return true;
}

static bool rapira_glob_is_plain_host(const char *pattern, size_t len,
                                      unsigned flags) {
    if (len == 0) {
        return false;
    }
    bool brace = (flags & PHP_GLOB_BRACE) != 0;
    if (pattern[0] != '/') {
        if (rapira_vfs_cwd_len != 0) {
            return false;
        }
        bool had_dot_slash = false;
        while (len >= 2 && pattern[0] == '.' && pattern[1] == '/') {
            pattern += 2;
            len -= 2;
            had_dot_slash = true;
        }
        if (len == 0 || pattern[0] == '/') {
            return false;
        }
        if (had_dot_slash) {
            // pattern[-1] is '/' from the stripped "./" prefix.
            if (!rapira_glob_has_plain_tail(pattern - 1, len + 1, brace)) {
                return false;
            }
        } else if (pattern[0] == '.' || (brace && pattern[0] == '{') ||
                   !rapira_glob_has_plain_tail(pattern, len, brace)) {
            return false;
        }
        char cwd[MAXPATHLEN];
        if (VCWD_GETCWD(cwd, sizeof(cwd)) == NULL) {
            return false;
        }
        size_t cwd_len = strlen(cwd);
        return cwd_len > 1 && rapira_vfs_plain_host(cwd, cwd_len);
    }
    if (len == 1) {
        return true;
    }
    if (pattern[1] == '/') {
        return false;
    }
    const char *seg = pattern + 1;
    const char *slash = memchr(seg, '/', len - 1);
    size_t seg_len = slash != NULL ? (size_t)(slash - seg) : len - 1;
    if ((seg_len == 3 && memcmp(seg, "app", 3) == 0) ||
        (seg_len == 1 && seg[0] == '.') ||
        (seg_len == 2 && seg[0] == '.' && seg[1] == '.')) {
        return false;
    }
    for (size_t i = 0; i < seg_len; i++) {
        char c = seg[i];
        if (c == '\\' || c == '*' || c == '?' || c == '[' || c == '{') {
            return false;
        }
    }
    if (slash == NULL) {
        return true;
    }
    return rapira_glob_has_plain_tail(slash, len - (size_t)(slash - pattern),
                                      brace);
}

static int rapira_glob_paths(const char *pattern, size_t pattern_len,
                             unsigned flags, unsigned options,
                             zval *return_value) {
    bool stream = (options & STREAM_USE_GLOB_DIR_OPEN) != 0;
    if (stream && pattern_len >= 7 && strncasecmp(pattern, "glob://", 7) == 0) {
        pattern += 7;
        pattern_len -= 7;
    } else if (!stream && pattern_len > 0 && pattern[0] != '/' &&
               rapira_vfs_scheme_len(pattern, pattern_len) > 0) {
        return RAPIRA_VFS_OUTSIDE;
    }
    if (pattern_len == 0) {
        return RAPIRA_VFS_OUTSIDE;
    }
    if (rapira_glob_is_plain_host(pattern, pattern_len, flags)) {
        return RAPIRA_VFS_OUTSIDE;
    }
    if ((flags & PHP_GLOB_BRACE) != 0 &&
        rapira_glob_brace_count(
            pattern, pattern_len, (flags & PHP_GLOB_NOESCAPE) != 0,
            RAPIRA_GLOB_MAX_VISITS + 1) > RAPIRA_GLOB_MAX_VISITS) {
        return RAPIRA_VFS_NOT_FOUND;
    }

    // ZTS glob() selects virtual_cwd callbacks before expanding braces.
    bool vcwd = !stream && !IS_ABSOLUTE_PATH(pattern, pattern_len);
    bool restrict_paths = (options & STREAM_DISABLE_OPEN_BASEDIR) == 0 &&
                          PG(open_basedir) != NULL && *PG(open_basedir) != '\0';

    php_glob_t matches = {
        .gl_opendir = vcwd ? rapira_glob_vcwd_opendir : rapira_glob_opendir,
        .gl_readdir = rapira_glob_readdir,
        .gl_closedir = rapira_glob_closedir,
        .gl_lstat = vcwd ? rapira_glob_vcwd_lstat : rapira_glob_lstat,
        .gl_stat = vcwd ? rapira_glob_vcwd_stat : rapira_glob_stat,
    };
    unsigned native_flags =
        (flags & ~(unsigned)PHP_GLOB_ONLYDIR) | PHP_GLOB_ALTDIRFUNC;
    rapira_glob_visits = RAPIRA_GLOB_MAX_VISITS;
    int rc =
        php_glob(pattern, (int)native_flags, rapira_glob_errfunc, &matches);
    if ((rc != 0 && rc != PHP_GLOB_NOMATCH) || rapira_glob_visits < 0) {
        php_globfree(&matches);
        return RAPIRA_VFS_NOT_FOUND;
    }

    bool blocked = false;
    zend_try {
        array_init_size(return_value, (uint32_t)matches.gl_pathc);
        for (size_t i = 0; i < matches.gl_pathc; i++) {
            const char *match = matches.gl_pathv[i];
            size_t match_len = strlen(match);
            if (restrict_paths) {
                char host_buf[MAXPATHLEN];
                const char *host = match;
                rapira_vfs_lookup_t res;
                int lrc = rapira_vfs_lookup_path(match, match_len, true, false,
                                                 true, host_buf, &host, &res);
                bool is_blocked = lrc == RAPIRA_VFS_OUTSIDE
                                      ? php_check_open_basedir_ex(host, 0) != 0
                                      : res.obd_blocked;
                if (is_blocked) {
                    blocked = true;
                    continue;
                }
            }
            if ((flags & (unsigned)PHP_GLOB_ONLYDIR) != 0) {
                zend_stat_t sb;
                if (!rapira_glob_vcwd_fits(match) ||
                    rapira_glob_stat_path(match, &sb, true, false) != 0 ||
                    !S_ISDIR(sb.st_mode)) {
                    continue;
                }
            }
            add_next_index_stringl(return_value, match, match_len);
        }
    }
    zend_catch {
        php_globfree(&matches);
        zend_bailout();
    }
    zend_end_try();
    php_globfree(&matches);

    if (!stream && blocked &&
        zend_hash_num_elements(Z_ARRVAL_P(return_value)) == 0) {
        zval_ptr_dtor(return_value);
        return RAPIRA_VFS_NOT_FOUND;
    }
    return RAPIRA_VFS_FOUND;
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

    int rc = rapira_glob_paths(pattern, pattern_len, (unsigned)flags, 0,
                               return_value);
    if (rc == RAPIRA_VFS_OUTSIDE) {
        orig_glob(INTERNAL_FUNCTION_PARAM_PASSTHRU);
    } else if (rc != RAPIRA_VFS_FOUND) {
        RETURN_FALSE;
    }
}

// ============================================================================
// glob:// stream wrapper & GlobIterator hooks
// ============================================================================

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

const php_stream_ops rapira_vfs_glob_stream_ops = {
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

php_stream *rapira_vfs_glob_dir_opener(php_stream_wrapper *wrapper,
                                       const char *path, const char *mode,
                                       int options, zend_string **opened_path,
                                       php_stream_context *context STREAMS_DC) {
    zval paths;
    int rc =
        rapira_glob_paths(path, strlen(path), 0,
                          (unsigned)options | STREAM_USE_GLOB_DIR_OPEN, &paths);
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
            const zend_object_iterator_funcs *funcs = atomic_load_explicit(
                &rapira_glob_it_ready, memory_order_acquire);
            if (funcs == NULL) {
                pthread_mutex_lock(&rapira_glob_it_lock);
                funcs = atomic_load_explicit(&rapira_glob_it_ready,
                                             memory_order_relaxed);
                if (funcs == NULL) {
                    orig_glob_it_funcs = iter->funcs;
                    rapira_glob_it_funcs = *orig_glob_it_funcs;
                    rapira_glob_it_funcs.move_forward =
                        rapira_glob_it_move_forward;
                    rapira_glob_it_funcs.rewind = rapira_glob_it_rewind;
                    funcs = &rapira_glob_it_funcs;
                    atomic_store_explicit(&rapira_glob_it_ready, funcs,
                                          memory_order_release);
                }
                pthread_mutex_unlock(&rapira_glob_it_lock);
            }
            iter->funcs = funcs;
            rapira_vfs_glob_sync_path(intern);
        }
    }
    return iter;
}

void rapira_vfs_install_glob_hooks(void) {
    struct stat root_sb;
    if (stat("/", &root_sb) == 0) {
        rapira_vfs_root_dev = root_sb.st_dev;
        rapira_vfs_root_ino = root_sb.st_ino;
        rapira_vfs_root_valid = true;
    }
    zend_function *fn =
        zend_hash_str_find_ptr(CG(function_table), ZEND_STRL("glob"));
    if (fn != NULL && fn->type == ZEND_INTERNAL_FUNCTION) {
        orig_glob = fn->internal_function.handler;
        fn->internal_function.handler = rapira_vfs_glob;
    }

    php_stream_wrapper *orig_glob_w = zend_hash_str_find_ptr(
        php_stream_get_url_stream_wrappers_hash_global(), ZEND_STRL("glob"));
    if (orig_glob_w != NULL && orig_glob_w->wops != NULL &&
        orig_glob_w->wops->dir_opener != NULL) {
        rapira_orig_glob_wrapper = orig_glob_w;
        php_unregister_url_stream_wrapper("glob");
        php_register_url_stream_wrapper("glob", &rapira_vfs_glob_wrapper);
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
