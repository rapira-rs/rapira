#include "rapira_sapi_internal.h"

#include <fcntl.h>
#if PHP_VERSION_ID < 80700
#include <main/php_content_types.h>
#endif
#include <main/php_network.h>
#include <unistd.h>

enum {
    RAPIRA_BODY_RAW = 0,
    RAPIRA_BODY_INPUT = 1,
    RAPIRA_BODY_FORM = 2,
};

// Zero-copy read-only body stream backed by Rust Bytes chunks (callbacks.rs).
extern void rapira_rs_buffer_form(void);
extern void *rapira_rs_body_open(uint8_t view, bool *no_buffer);
extern size_t rapira_rs_body_read(void *cursor, char *buf, size_t count);
extern int rapira_rs_body_seek(void *cursor, int64_t offset, int whence,
                               int64_t *newoffs);
extern size_t rapira_rs_body_len(const void *cursor);
extern void rapira_rs_body_drop(void *cursor);
// The Authorization field of the bound request (callbacks.rs); NULL when none.
extern const char *rapira_rs_authorization(void);

static bool rapira_body_cli_mode = false;

#if PHP_VERSION_ID >= 80700
ZEND_TLS zend_resource *rapira_default_body = NULL;
#endif

// sapi_deactivate and the next form reader clear the pointer. Neither drops
// the SAPI reference. PHP can keep another reference with get_resources().
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/SAPI.c#L472-L477
void rapira_release_body(void) {
    if (SG(request_info).request_body) {
        zend_resource *body = SG(request_info).request_body->res;
        SG(request_info).request_body = NULL;
#if PHP_VERSION_ID >= 80700
        rapira_default_body = NULL;
#endif
        zend_list_delete(body);
    }
}

static ssize_t rapira_body_stream_write(php_stream *stream, const char *buf,
                                        size_t count) {
    (void)stream;
    (void)buf;
    (void)count;
    return -1;
}

static ssize_t rapira_body_stream_read(php_stream *stream, char *buf,
                                       size_t count) {
    size_t n = rapira_rs_body_read(stream->abstract, buf, count);
    if (n == 0 && count != 0) {
        stream->eof = 1;
    }
    return (ssize_t)n;
}

static int rapira_body_stream_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    if (stream->abstract != NULL) {
        rapira_rs_body_drop(stream->abstract);
        stream->abstract = NULL;
    }
    return 0;
}

static int rapira_body_stream_flush(php_stream *stream) {
    (void)stream;
    return 0;
}

static int rapira_body_stream_seek(php_stream *stream, zend_off_t offset,
                                   int whence, zend_off_t *newoffs) {
    int64_t pos = -1;
    if (rapira_rs_body_seek(stream->abstract, (int64_t)offset, whence, &pos) !=
        0) {
        *newoffs = -1;
        return -1;
    }
    *newoffs = (zend_off_t)pos;
    stream->eof = 0;
    stream->fatal_error = 0;
    return 0;
}

static int rapira_body_stream_stat(php_stream *stream,
                                   php_stream_statbuf *ssb) {
    size_t len = rapira_rs_body_len(stream->abstract);
    if (len == 0) {
        return -1;
    }
    *ssb = (php_stream_statbuf){
        .sb.st_mode = 0444U | S_IFREG,
        .sb.st_size = (zend_off_t)len,
        .sb.st_nlink = 1,
        .sb.st_rdev = -1,
        .sb.st_dev = 0xC,
        .sb.st_blksize = -1,
        .sb.st_blocks = -1,
    };
    return 0;
}

static const php_stream_ops rapira_body_stream_ops = {
    rapira_body_stream_write,
    rapira_body_stream_read,
    rapira_body_stream_close,
    rapira_body_stream_flush,
    "MEMORY",
    rapira_body_stream_seek,
    NULL, /* cast */
    rapira_body_stream_stat,
    NULL, /* set_option */
};

static const php_stream_ops rapira_input_stream_ops = {
    rapira_body_stream_write,
    rapira_body_stream_read,
    rapira_body_stream_close,
    rapira_body_stream_flush,
    "Input",
    rapira_body_stream_seek,
    NULL, /* cast */
    rapira_body_stream_stat,
    NULL, /* set_option */
};

// Match the prefix lookup in sapi_read_post_data().
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/SAPI.c#L160-L179
static bool rapira_has_post_entry(const char *ct) {
    return zend_hash_str_find_ptr_lc(&SG(known_post_content_types), ct,
                                     strcspn(ct, ";, ")) != NULL;
}

// Register the PHP resource before Rust transfers the cursor to it.
static php_stream *rapira_open_body(const php_stream_ops *ops, uint8_t view) {
    php_stream *stream = php_stream_alloc(ops, NULL, 0, "rb");
    bool no_buffer = false;
    stream->abstract = rapira_rs_body_open(view, &no_buffer);
    if (!stream->abstract) {
        php_stream_close(stream);
        return NULL;
    }
    // Only an input with unread transport bytes needs PHP read-ahead.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/streams/streams.c#L678-L705
    if (no_buffer) {
        stream->flags |= PHP_STREAM_FLAG_NO_BUFFER;
    }
    return stream;
}

// SoapServer::handle() rewinds the SAPI stream before it opens php://input.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/soap/soap.c#L1454-L1455
static void rapira_install_body(uint8_t view) {
    php_stream *stream = rapira_open_body(&rapira_body_stream_ops, view);
    if (stream) {
        stream->flags |= PHP_STREAM_FLAG_NO_FCLOSE;
        SG(request_info).request_body = stream;
#if PHP_VERSION_ID >= 80700
        rapira_default_body = stream->res;
#endif
    }
}

static const php_stream_wrapper *rapira_orig_php_wrapper = NULL;

static php_stream *rapira_open_dup_stdio(int target_fd, const char *mode,
                                         int options STREAMS_DC) {
    if (target_fd == STDIN_FILENO && (options & STREAM_OPEN_FOR_INCLUDE) &&
        !PG(allow_url_include)) {
        if (options & REPORT_ERRORS) {
            php_error_docref(
                NULL, E_WARNING,
                "URL file-access is disabled in the server configuration");
        }
        return NULL;
    }
    int fd = fcntl(target_fd, F_DUPFD_CLOEXEC, 0);
    if (fd == -1) {
        return NULL;
    }
#ifdef S_IFSOCK
    zend_stat_t st = {0};
    if (zend_fstat(fd, &st) == 0 && (st.st_mode & S_IFMT) == S_IFSOCK) {
        php_stream *stream = php_stream_sock_open_from_socket_rel(fd, NULL);
        if (stream != NULL) {
            stream->ops = &php_stream_socket_ops;
            return stream;
        }
        close(fd);
        return NULL;
    }
#endif
    php_stream *stream =
        _php_stream_fopen_from_fd(fd, mode, NULL, false STREAMS_REL_CC);
    if (stream == NULL) {
        close(fd);
    }
    return stream;
}

// Serves php://input directly over the Rust request chunks. Nonempty fixed
// bodies report their size through stat() so file_get_contents('php://input')
// allocates the full buffer once. In CLI mode php://stdin, php://stdout, and
// php://stderr wrap F_DUPFD_CLOEXEC duplicates without NO_CLOSE so ZTS threads
// never race or close FD 0/1/2 process-wide.
static php_stream *
rapira_php_stream_opener(php_stream_wrapper *wrapper, const char *path,
                         const char *mode, int options,
                         zend_string **opened_path,
                         php_stream_context *context STREAMS_DC) {
    const char *sub = path;
    if (!strncasecmp(sub, "php://", 6)) {
        sub += 6;
    }
    if (rapira_body_cli_mode) {
        if (!strcasecmp(sub, "stdin")) {
            return rapira_open_dup_stdio(STDIN_FILENO, mode,
                                         options STREAMS_REL_CC);
        }
        if (!strcasecmp(sub, "stdout")) {
            return rapira_open_dup_stdio(STDOUT_FILENO, mode,
                                         options STREAMS_REL_CC);
        }
        if (!strcasecmp(sub, "stderr")) {
            return rapira_open_dup_stdio(STDERR_FILENO, mode,
                                         options STREAMS_REL_CC);
        }
    }
    // Native Input borrows a TEMP stream. A Worker can keep Input after
    // the request ends, including an empty input from the boot script.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/standard/php_fopen_wrapper.c#L245-L263
    if (!strcasecmp(sub, "input") &&
        (SG(server_context) || rapira_current_mode() == RAPIRA_MODE_WORKER)) {
        if ((options & STREAM_OPEN_FOR_INCLUDE) && !PG(allow_url_include)) {
            if (options & REPORT_ERRORS) {
                php_error_docref(
                    NULL, E_WARNING,
                    "URL file-access is disabled in the server configuration");
            }
            return NULL;
        }
        if (SG(server_context) && !SG(request_info).request_body) {
            uint8_t view =
                (!SG(request_info).content_type ||
                 !SG(request_info).request_method ||
                 (strcmp(SG(request_info).request_method, "POST") != 0 &&
                  !rapira_has_post_entry(SG(request_info).content_type)))
                    ? RAPIRA_BODY_RAW
                    : RAPIRA_BODY_INPUT;
            rapira_install_body(view);
        }
        return rapira_open_body(&rapira_input_stream_ops, RAPIRA_BODY_INPUT);
    }
    return rapira_orig_php_wrapper->wops->stream_opener(
        wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
}

static const php_stream_wrapper_ops rapira_php_wops = {
    rapira_php_stream_opener,
    NULL, /* close */
    NULL, /* fstat */
    NULL, /* stat */
    NULL, /* opendir */
    "PHP",
    NULL, /* unlink */
    NULL, /* rename */
    NULL, /* mkdir */
    NULL, /* rmdir */
    NULL,
};

static const php_stream_wrapper rapira_php_wrapper = {
    &rapira_php_wops,
    NULL,
    0, /* is_url */
};

// The post reader of the urlencoded entry: the post_max_size check of
// sapi_read_standard_form_data (main/SAPI.c), then the body.
static void rapira_post_reader(void) {
    zend_long post_max_size =
        REQUEST_PARSE_BODY_OPTION_GET(post_max_size, SG(post_max_size));
    if (post_max_size > 0 && SG(request_info).content_length > post_max_size) {
        php_error_docref(NULL, E_WARNING,
                         "POST Content-Length of " ZEND_LONG_FMT
                         " bytes exceeds the limit of " ZEND_LONG_FMT " bytes",
                         SG(request_info).content_length, post_max_size);
        if (!SG(request_info).request_body) {
            return;
        }
    } else {
        rapira_rs_buffer_form();
    }
    rapira_release_body();
    rapira_install_body(RAPIRA_BODY_FORM);
}

#if PHP_VERSION_ID < 80700
// Like php_default_post_reader (main/php_content_types.c), reads the body only
// for a POST with no entry.
static void rapira_default_post_reader(void) {
    if (SG(request_info).request_method &&
        strcmp(SG(request_info).request_method, "POST") == 0 &&
        !SG(request_info).post_entry) {
        rapira_post_reader();
    }
}
#else
// Saved Content-Type for a POST with no entry in SG(known_post_content_types).
// rapira_pre_request_init hides it from sapi_activate() so PHP skips
// sapi_read_standard_form_data(), and rapira_activate() restores it.
ZEND_TLS const char *rapira_deferred_content_type = NULL;

static int rapira_pre_request_init(void) {
    rapira_deferred_content_type = NULL;
    rapira_default_body = NULL;
    if (SG(server_context) && PG(enable_post_data_reading) &&
        SG(request_info).content_type && SG(request_info).request_method &&
        strcmp(SG(request_info).request_method, "POST") == 0 &&
        !rapira_has_post_entry(SG(request_info).content_type)) {
        rapira_deferred_content_type = SG(request_info).content_type;
        SG(request_info).content_type = NULL;
    }
    return SUCCESS;
}

// For an unsupported POST, request_parse_body() calls the standard reader
// directly. It replaces request_body with a new TEMP before read_post.
// https://github.com/php/php-src/blob/d393421d02a05d15ad80ba0e0482317648328db2/main/SAPI.c#L225-L265
extern size_t rapira_rs_read_post(char *buf, size_t count);

static size_t rapira_read_post(char *buf, size_t count) {
    if (SG(request_info).post_entry || !SG(request_info).request_body) {
        return rapira_rs_read_post(buf, count);
    }

    php_stream *temp = SG(request_info).request_body;
    temp->flags |= PHP_STREAM_FLAG_NO_FCLOSE;
    zend_resource *previous = rapira_default_body;
    rapira_default_body = temp->res;
    if (previous) {
        zend_list_delete(previous);
    }
    // Leave TEMP for the standard reader to rewind. Input streams use the
    // new buffer in Rust and need no copy of the bytes in TEMP.
    rapira_rs_buffer_form();
    return 0;
}
#endif

static int rapira_activate(void) {
#if PHP_VERSION_ID >= 80700
    if (rapira_deferred_content_type != NULL) {
        SG(request_info).content_type = rapira_deferred_content_type;
        rapira_deferred_content_type = NULL;
        rapira_post_reader();
    }
#endif
    // The host received the whole body. Skip the drain in sapi_deactivate.
    // The multipart handler calls read_post directly.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/rfc1867.c#L233-L249
    SG(post_read) = true;
    // php_handle_auth_data allocates. A memory_limit bailout must land in the
    // zend_try around sapi_activate and must not cross a Rust frame.
    php_handle_auth_data(rapira_rs_authorization());
    return SUCCESS;
}

void rapira_body_install_hooks(bool cli_mode) {
    rapira_body_cli_mode = cli_mode;
    if (!cli_mode) {
#if PHP_VERSION_ID < 80700
        // https://github.com/php/php-src/blob/php-8.6.0/main/php_content_types.c#L39-L46
        sapi_register_default_post_reader(rapira_default_post_reader);
#else
        sapi_module.pre_request_init = rapira_pre_request_init;
        sapi_module.read_post = rapira_read_post;
#endif
        sapi_module.activate = rapira_activate;
    }
    php_stream_wrapper *orig = zend_hash_str_find_ptr(
        php_stream_get_url_stream_wrappers_hash_global(), "php", 3);
    if (orig != NULL && orig->wops != NULL &&
        orig->wops->stream_opener != NULL) {
        rapira_orig_php_wrapper = orig;
        php_unregister_url_stream_wrapper("php");
        php_register_url_stream_wrapper("php", &rapira_php_wrapper);
    }
}

void rapira_body_thread_init(void) {
    // Each thread has its own content type table. Keep the POST handler that
    // mbstring selected.
    // https://github.com/php/php-src/blob/php-8.6.0/main/SAPI.c#L50-L55
    sapi_post_entry *entry = zend_hash_str_find_ptr(
        &SG(known_post_content_types), DEFAULT_POST_CONTENT_TYPE,
        sizeof(DEFAULT_POST_CONTENT_TYPE) - 1);
    if (entry) {
        entry->post_reader = rapira_post_reader;
    }
}
