fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rustc-check-cfg=cfg(php_static)");

    let link_kind = rapira_php_build::discover_link_kind()?;
    if link_kind == rapira_php_build::LinkKind::Static {
        println!("cargo:rustc-cfg=php_static");
        // Export all linked PHP and Zend symbols so dlopen()ed extensions resolve them.
        let flag = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
            "-Wl,-export_dynamic"
        } else {
            "-Wl,--export-dynamic"
        };
        println!("cargo:rustc-link-arg-bins={flag}");
    }
    rapira_php_build::rerun_if_changed(&[]);

    Ok(())
}
