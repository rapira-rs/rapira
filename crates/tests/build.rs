use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    const HEADER: &str = "../sapi/rapira_sapi.h";
    println!("cargo:rustc-check-cfg=cfg(php_execution_timers)");
    rapira_php_build::rerun_if_changed(&[HEADER]);

    let includes = rapira_php_build::discover_includes()?;
    let macros = cc::Build::new()
        .std("gnu23")
        .includes(&includes)
        .file(HEADER)
        .flag("-dM")
        .try_expand()?;
    let macros = str::from_utf8(&macros)?;
    // PHP defines the macro when it can arm a separate execution timer for each thread.
    let timers = ["#define", "ZEND_MAX_EXECUTION_TIMERS"];
    if macros
        .lines()
        .any(|line| line.split_whitespace().take(2).eq(timers))
    {
        println!("cargo:rustc-cfg=php_execution_timers");
    }
    Ok(())
}
