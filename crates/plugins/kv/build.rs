fn main() -> Result<(), Box<dyn std::error::Error>> {
    let includes = rapira_php_build::discover_includes()?;
    rapira_php_build::compile("rapira_kv_php", &["rapira_kv.c"], &includes);
    rapira_php_build::rerun_if_changed(&["rapira_kv_arginfo.h", "../../sapi/rapira_sapi.h"]);
    Ok(())
}
