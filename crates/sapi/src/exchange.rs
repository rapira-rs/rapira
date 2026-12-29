use std::{
    ffi::c_char, fmt::NumBuffer, io::Write, net::IpAddr, os::unix::ffi::OsStrExt, sync::OnceLock,
};

pub use crate::context::Permanent;
use crate::{
    add_assoc_zval_ex, object_init_ex, rapira_array_init, rapira_ce_inet_address, rapira_ce_tls,
    rapira_ce_unix_address, types::Addr, types::TlsInfo, zend, zend_hash_update, zval,
};

/// The number of the current cycle of this PHP thread. A plugin that closes something at the cycle end reopens it when the number changes.
pub fn cycle() -> u64 {
    crate::worker::current_cycle()
}

/// Writes the text of `ip` into `buf` and returns it, the same bytes as its `Display`.
/// 39 bytes hold every `Display` of an `Ipv6Addr`: eight groups of four hex digits and seven colons, or "::ffff:" and a dotted IPv4 (22 bytes). The std padding path of that `Display` uses the same bound. A dotted IPv4 has at most 15 bytes.
pub fn ip_text(ip: IpAddr, buf: &mut [u8; 39]) -> &str {
    let len = match ip {
        IpAddr::V4(v4) => {
            let mut len = 0;
            for (i, octet) in v4.octets().into_iter().enumerate() {
                if i > 0 {
                    buf[len] = b'.';
                    len += 1;
                }
                let mut digits = NumBuffer::new();
                let digits = octet.format_into(&mut digits).as_bytes();
                buf[len..len + digits.len()].copy_from_slice(digits);
                len += digits.len();
            }
            len
        }
        IpAddr::V6(v6) => {
            let mut rest = &mut buf[..];
            write!(rest, "{v6}").expect("39 bytes hold the Display of an Ipv6Addr");
            let free = rest.len();
            buf.len() - free
        }
    };
    std::str::from_utf8(&buf[..len]).expect("an IP text is ASCII")
}

/// Inserts a list of header values under `name`, using `perm` when pre-interned to avoid hashing and allocation.
/// # Safety
/// `dst` is a live array, and the engine is active on this thread.
#[inline]
pub unsafe fn add_list_with<'v>(
    dst: *mut zval,
    name: &str,
    perm: Option<Permanent>,
    values: impl Iterator<Item = &'v [u8]>,
) {
    unsafe {
        let mut list: zval = std::mem::zeroed();
        rapira_array_init(&mut list, values.size_hint().0 as u32);
        for v in values {
            crate::add_next_index_stringl(&mut list, zend::ptr_or_empty(v), v.len());
        }
        if let Some(perm) = perm {
            zend_hash_update((*dst).value.arr, perm.as_ptr(), &mut list);
        } else {
            add_assoc_zval_ex(dst, header_key(name), name.len(), &mut list);
        }
    }
}

/// Inserts a list of header values under `name`.
/// # Safety
/// `dst` is a live array, and the engine is active on this thread.
pub unsafe fn add_list<'v>(dst: *mut zval, name: &str, values: impl Iterator<Item = &'v [u8]>) {
    unsafe { add_list_with(dst, name, None, values) }
}

/// The key pointer of a header name for add_assoc_zval_ex.
/// The symtable prefilter in add_assoc_zval_ex reads byte 0 (and byte 1 after a leading `-`).
/// Replace `""` and `"-"` with static NUL-terminated strings so the prefilter never dereferences past the slice or a dangling empty pointer.
fn header_key(name: &str) -> *const c_char {
    match name {
        "" => c"".as_ptr(),
        "-" => c"-".as_ptr(),
        _ => name.as_ptr().cast(),
    }
}

/// Slot offsets of `InetAddress` (ip, port), `UnixAddress` (path), and `Tls`; the classes are fixed after MINIT.
static INET_SLOTS: OnceLock<[u32; 2]> = OnceLock::new();
static UNIX_SLOT: OnceLock<u32> = OnceLock::new();
static TLS_SLOTS: OnceLock<[u32; 7]> = OnceLock::new();

/// # Safety
/// `dst` is writable, and the engine is active on this thread.
pub unsafe fn build_address(dst: *mut zval, addr: &Addr) {
    unsafe {
        match addr {
            Addr::Inet(sa) => {
                let mut buf = [0; _];
                let ip = ip_text(sa.ip(), &mut buf);
                let ce = rapira_ce_inet_address;
                let [ip_slot, port_slot] =
                    *INET_SLOTS.get_or_init(|| [c"ip", c"port"].map(|n| zend::prop_offset(ce, n)));
                let _ = object_init_ex(dst, ce);
                let o = (*dst).value.obj;
                zend::slot_stringl(o, ip_slot, ip.as_bytes());
                zend::slot_long(o, port_slot, i64::from(sa.port()));
            }
            Addr::Unix(path) => {
                let path = path.as_deref().map(|p| p.as_os_str().as_bytes());
                let ce = rapira_ce_unix_address;
                let path_slot = *UNIX_SLOT.get_or_init(|| zend::prop_offset(ce, c"path"));
                let _ = object_init_ex(dst, ce);
                zend::slot_str_or_null((*dst).value.obj, path_slot, path);
            }
        }
    }
}

/// Builds a `Rapira\Tls` object into `dst`.
/// Callers must keep `tls` owned outside this frame because Zend OOM can longjmp past `Drop`.
/// # Safety
/// `dst` is writable, and the engine is active on this thread.
pub unsafe fn build_tls(dst: *mut zval, tls: &TlsInfo) {
    unsafe {
        let ce = rapira_ce_tls;
        let [
            version_slot,
            cipher_slot,
            negotiated_protocol_slot,
            requested_server_name_slot,
            cert_serial_slot,
            cert_organization_slot,
            cert_fingerprint_slot,
        ] = *TLS_SLOTS.get_or_init(|| {
            [
                c"version",
                c"cipher",
                c"negotiatedProtocol",
                c"requestedServerName",
                c"certSerial",
                c"certOrganization",
                c"certFingerprint",
            ]
            .map(|n| zend::prop_offset(ce, n))
        });
        let _ = object_init_ex(dst, ce);
        let o = (*dst).value.obj;
        zend::slot_stringl(o, version_slot, tls.version.as_bytes());
        zend::slot_str_or_null(o, cipher_slot, tls.cipher.map(str::as_bytes));
        zend::slot_str_or_null(
            o,
            negotiated_protocol_slot,
            tls.negotiated_protocol.as_deref().map(str::as_bytes),
        );
        zend::slot_str_or_null(
            o,
            requested_server_name_slot,
            tls.requested_server_name.as_deref().map(str::as_bytes),
        );
        zend::slot_str_or_null(
            o,
            cert_serial_slot,
            tls.cert_serial.as_deref().map(str::as_bytes),
        );
        zend::slot_str_or_null(
            o,
            cert_organization_slot,
            tls.cert_organization.as_deref().map(str::as_bytes),
        );
        zend::slot_str_or_null(
            o,
            cert_fingerprint_slot,
            tls.cert_fingerprint.as_deref().map(str::as_bytes),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{SocketAddr, SocketAddrV6};

    /// The ip text of an inet address is the `Display` of its ip, with no port and no scope id.
    #[test]
    fn ip_text_is_the_display_of_the_ip() {
        struct Case {
            name: &'static str,
            addr: SocketAddr,
            want: &'static str,
        }
        let v6 = |segments: [u16; 8], scope| {
            SocketAddr::V6(SocketAddrV6::new(segments.into(), 0, 0, scope))
        };
        let cases = [
            Case {
                name: "ipv4 client",
                addr: ([10, 0, 0, 1], 5000).into(),
                want: "10.0.0.1",
            },
            Case {
                name: "ipv4 zero address",
                addr: ([0, 0, 0, 0], 0).into(),
                want: "0.0.0.0",
            },
            Case {
                name: "ipv4 octets of three and one digits",
                addr: ([192, 168, 100, 9], 65535).into(),
                want: "192.168.100.9",
            },
            Case {
                name: "ipv4 loopback",
                addr: ([127, 0, 0, 1], 0).into(),
                want: "127.0.0.1",
            },
            Case {
                name: "ipv6 with a compressed zero run",
                addr: v6([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1], 0),
                want: "2001:db8::1",
            },
            Case {
                name: "ipv6 scope id stays out of the ip",
                addr: v6([0xfe80, 0, 0, 0, 0, 0, 0, 1], 3),
                want: "fe80::1",
            },
            Case {
                name: "ipv4-mapped ipv6",
                addr: v6([0, 0, 0, 0, 0, 0xffff, 0x0102, 0x0304], 0),
                want: "::ffff:1.2.3.4",
            },
            Case {
                name: "longest ipv6 text fills the buffer",
                addr: v6([0xffff; 8], 0),
                want: "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            },
        ];
        for c in cases {
            assert_eq!(ip_text(c.addr.ip(), &mut [0; _]), c.want, "{}", c.name);
        }
    }

    #[test]
    fn header_key_handles_empty_and_dash_safely() {
        let empty = header_key("");
        // SAFETY: `header_key("")` must point to a readable NUL byte, not a dangling slice pointer.
        assert_eq!(unsafe { *empty }, 0);

        let dash = header_key("-");
        // SAFETY: `header_key("-")` must point to a readable NUL-terminated "-" string.
        assert_eq!(unsafe { *dash }, b'-' as c_char);
        assert_eq!(unsafe { *dash.add(1) }, 0);
    }
}
