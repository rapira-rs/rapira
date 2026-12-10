fn main() -> Result<(), Box<dyn std::error::Error>> {
    if cfg!(feature = "temporal") {
        let includes = rapira_php_build::discover_includes()?;
        rapira_php_build::compile("rapira_temporal_php", &["rapira_temporal.c"], &includes);
        rapira_php_build::rerun_if_changed(&[
            "rapira_temporal.h",
            "rapira_temporal_arginfo.h",
            "../../sapi/rapira_sapi.h",
        ]);
    }
    Ok(())
}
