fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rustc-check-cfg=cfg(php_static)");

    let php = rapira_php_build::discover()?;
    if php.link_kind == rapira_php_build::LinkKind::Static {
        println!("cargo:rustc-cfg=php_static");
        php.emit_bin_link_args();
    }
    rapira_php_build::rerun_if_changed(&[]);

    Ok(())
}
