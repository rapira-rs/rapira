use std::ffi::{c_char, c_void};
use std::mem::MaybeUninit;
use std::ptr::null_mut;

use crate::runtime::RuntimeHandle;

fn write_err_buf(err_buf: *mut c_char, err_cap: usize, msg: &str) {
    if err_buf.is_null() || err_cap == 0 {
        return;
    }
    let mut end = msg.len().min(err_cap - 1);
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    // SAFETY: caller provides a writable buffer of at least `err_cap` bytes and `end < err_cap`.
    unsafe {
        let out = std::slice::from_raw_parts_mut(err_buf.cast::<MaybeUninit<u8>>(), err_cap);
        for (dst, &src) in out[..end].iter_mut().zip(&msg.as_bytes()[..end]) {
            dst.write(if src == 0 { b' ' } else { src });
        }
        out[end].write(0);
    }
}

fn box_runtime(
    err_buf: *mut c_char,
    err_cap: usize,
    build: fn() -> Result<RuntimeHandle, String>,
) -> *mut c_void {
    match build() {
        Ok(handle) => Box::into_raw(Box::new(handle)).cast(),
        Err(msg) => {
            write_err_buf(err_buf, err_cap, &msg);
            null_mut()
        }
    }
}

/// # Safety
///
/// If initialization fails, `err_buf` must be null or writable for `err_cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_temporal_rs_runtime_default(
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut c_void {
    rapira_sapi::callbacks::guard(null_mut(), || {
        box_runtime(err_buf, err_cap, RuntimeHandle::shared_default)
    })
}

/// # Safety
///
/// If initialization fails, `err_buf` must be null or writable for `err_cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_temporal_rs_runtime_create(
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut c_void {
    rapira_sapi::callbacks::guard(null_mut(), || {
        box_runtime(err_buf, err_cap, RuntimeHandle::create)
    })
}

/// # Safety
///
/// `ptr` must be null or point to a live `RuntimeHandle` returned by
/// `rapira_temporal_rs_runtime_default` or `rapira_temporal_rs_runtime_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_temporal_rs_runtime_is_shutdown_requested(
    ptr: *const c_void,
) -> bool {
    if ptr.is_null() {
        return false;
    }
    rapira_sapi::callbacks::guard(false, || {
        // SAFETY: `ptr` points to a live `RuntimeHandle` allocated via `Box::into_raw` and not yet freed.
        let handle = unsafe { &*ptr.cast::<RuntimeHandle>() };
        handle.is_shutdown_requested()
    })
}

/// # Safety
///
/// `ptr` must be null or a unique handle returned by `rapira_temporal_rs_runtime_default`
/// or `rapira_temporal_rs_runtime_create` that has not yet been dropped.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_temporal_rs_runtime_drop(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    rapira_sapi::callbacks::guard((), || {
        // SAFETY: `ptr` was created by `Box::into_raw(Box::new(RuntimeHandle))` and is dropped at most once.
        unsafe {
            drop(Box::from_raw(ptr.cast::<RuntimeHandle>()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_err_buf_sanitizes_and_respects_utf8_boundaries() {
        struct Case {
            name: &'static str,
            msg: &'static str,
            cap: usize,
            want: &'static str,
        }
        let cases = [
            Case {
                name: "empty message writes empty C string",
                msg: "",
                cap: 8,
                want: "",
            },
            Case {
                name: "fits exactly inside capacity",
                msg: "abc",
                cap: 4,
                want: "abc",
            },
            Case {
                name: "ASCII truncates before NUL terminator",
                msg: "abcdef",
                cap: 4,
                want: "abc",
            },
            Case {
                name: "multibyte UTF-8 truncates on valid char boundary",
                msg: "ok\u{1F680}",
                cap: 5,
                want: "ok",
            },
            Case {
                name: "interior NUL becomes ASCII space",
                msg: "a\0b",
                cap: 8,
                want: "a b",
            },
            Case {
                name: "capacity 1 writes only NUL",
                msg: "hello",
                cap: 1,
                want: "",
            },
        ];

        for case in cases {
            let mut buf = vec![MaybeUninit::<u8>::uninit(); case.cap];
            write_err_buf(buf.as_mut_ptr().cast(), case.cap, case.msg);
            let mut bytes = Vec::new();
            for slot in &buf {
                // SAFETY: `write_err_buf` initializes `out[0..=end]` with `0` at `end`.
                let byte = unsafe { slot.assume_init_read() };
                if byte == 0 {
                    break;
                }
                bytes.push(byte);
            }
            let got = std::str::from_utf8(&bytes).expect("valid UTF-8");
            assert_eq!(got, case.want, "{}", case.name);
        }

        // Zero capacity and null buffer must be no-ops even with uninitialized memory.
        let mut uninit = [MaybeUninit::<u8>::uninit(); 4];
        write_err_buf(uninit.as_mut_ptr().cast(), 0, "ignored");
        write_err_buf(null_mut(), 16, "ignored");
    }
}
