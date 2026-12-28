use std::env;
use std::path::PathBuf;

use rapira_php_build::PhpVersion;

const ALLOWED_BINDINGS: &[&str] = include!("allowed_bindings.rs");

const C_FILES: &[&str] = &[
    "wrapper.c",
    "module.c",
    "rapira_timer.c",
    "rapira_body.c",
    "rapira_classes.c",
    "rapira_future.c",
    "rapira_otel.c",
    "rapira_dispatcher.c",
    "rapira_log.c",
    "rapira_env.c",
    "rapira_opcache.c",
];

// bindgen panics on the preserve_none opcode handlers of php-src master, so _zend_op stays opaque. https://clang.llvm.org/docs/AttributeReference.html#preserve-none
fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rustc-check-cfg=cfg(php84)");
    println!("cargo:rustc-check-cfg=cfg(php87)");

    let php = rapira_php_build::discover()?;

    let php84 = php.version < (PhpVersion { major: 8, minor: 5 });
    if php84 {
        println!("cargo:rustc-cfg=php84");
    }
    if php.version >= (PhpVersion { major: 8, minor: 7 }) {
        println!("cargo:rustc-cfg=php87");
    }

    let mut c_files = C_FILES.to_vec();
    if !php84 {
        c_files.extend([
            "rapira_vfs.c",
            "rapira_vfs_streams.c",
            "rapira_vfs_fs.c",
            "rapira_vfs_spl.c",
            "rapira_vfs_glob.c",
        ]);
    }
    rapira_php_build::compile("rapira_sapi", &c_files, &php.includes);
    php.emit_link_directives();

    let mut bindings = bindgen::Builder::default()
        .header("rapira_sapi.h")
        .clang_arg("-std=gnu23")
        .clang_args(php.includes.iter().map(|d| format!("-I{d}")))
        .opaque_type("_zend_op");
    #[cfg(target_os = "macos")]
    {
        bindings = macos_sysroot(bindings);
    }

    for binding in ALLOWED_BINDINGS {
        bindings = bindings.allowlist_item(binding);
    }

    bindings
        .generate()?
        .write_to_file(PathBuf::from(env::var("OUT_DIR")?).join("bindings.rs"))?;

    let inputs: &[&str] = &[
        "rapira_sapi.h",
        "rapira_sapi_internal.h",
        "rapira_vfs_internal.h",
        "allowed_bindings.rs",
        "rapira_arginfo.h",
        "rapira_exception_arginfo.h",
        "rapira_otel_arginfo.h",
    ];
    rapira_php_build::rerun_if_changed(inputs);

    Ok(())
}

// libclang 19+ does not infer the macOS SDK path. Without -isysroot, the parse cannot find <stdlib.h>.
#[cfg(target_os = "macos")]
fn macos_sysroot(bindings: bindgen::Builder) -> bindgen::Builder {
    if let Ok(out) = std::process::Command::new("xcrun")
        .args(["--show-sdk-path"])
        .output()
        && out.status.success()
    {
        let sdk = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !sdk.is_empty() {
            return bindings
                .clang_arg(format!("-isysroot{sdk}"))
                .clang_arg(format!("-I{sdk}/usr/include"));
        }
    }
    bindings
}
