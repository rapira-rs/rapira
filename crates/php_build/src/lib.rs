use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};

/// How `rapira_sapi` links against `libphp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Dynamic,
    Static,
}

/// Library directive emitted for static `libphp.a` builds.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LinkLib {
    Lib(String),
    Verbatim(String),
    Framework(String),
}

/// Parsed linker search paths and library order for static `libphp.a` builds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LinkPlan {
    native_search_dirs: Vec<String>,
    framework_search_dirs: Vec<String>,
    libs: Vec<LinkLib>,
}

struct LibLayout {
    lib_dirs: Vec<String>,
    link_kind: LinkKind,
}

/// What the build scripts need from `php-config`.
pub struct Php {
    pub includes: Vec<String>,
    lib_dirs: Vec<String>,
    pub version: PhpVersion,
    link_kind: LinkKind,
    link_plan: LinkPlan,
}

/// The PHP version from `php-config --version`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PhpVersion {
    pub major: u32,
    pub minor: u32,
}

fn find_header(includes: &[String], rel: &str) -> Option<PathBuf> {
    includes
        .iter()
        .map(|dir| Path::new(dir).join(rel))
        .find(|path| path.is_file())
}

struct DiscoveredIncludes {
    includes: Vec<String>,
    main_header: Option<PathBuf>,
}

fn discover_includes_inner() -> anyhow::Result<DiscoveredIncludes> {
    let includes: Vec<String> = php_config("--includes")?
        .split_whitespace()
        .map(|s| s.strip_prefix("-I").unwrap_or(s).to_string())
        .collect();
    if let Some(config) = find_header(&includes, "main/php_config.h") {
        println!("cargo:rerun-if-changed={}", config.display());
    }
    let main_header = find_header(&includes, "main/php_main.h");
    if let Some(ref header) = main_header {
        println!("cargo:rerun-if-changed={}", header.display());
    }
    Ok(DiscoveredIncludes {
        includes,
        main_header,
    })
}

/// Returns the PHP include directories from `$PHP_CONFIG --includes` and emits header rerun hints.
pub fn discover_includes() -> anyhow::Result<Vec<String>> {
    Ok(discover_includes_inner()?.includes)
}

fn discover_lib_layout() -> anyhow::Result<LibLayout> {
    println!("cargo:rerun-if-env-changed=RAPIRA_PHP_STATIC");
    let prefix: String = php_config("--prefix")?;
    let mut lib_dirs = vec![format!("{prefix}/lib"), format!("{prefix}/lib64")];
    if let Ok(lib_dir) = php_config("--lib-dir")
        && !lib_dir.is_empty()
        && !lib_dirs.contains(&lib_dir)
    {
        lib_dirs.push(lib_dir);
    }
    let env_override = env::var("RAPIRA_PHP_STATIC").ok();
    let lib_embed = php_config("--lib-embed").ok();
    let has_static = lib_dirs
        .iter()
        .any(|dir| Path::new(dir).join("libphp.a").is_file());
    let has_dynamic = lib_dirs.iter().any(|dir| {
        let path = Path::new(dir);
        path.join("libphp.so").is_file() || path.join("libphp.dylib").is_file()
    });
    let link_kind = resolve_link_kind(
        env_override.as_deref(),
        lib_embed.as_deref(),
        has_static,
        has_dynamic,
    )?;
    Ok(LibLayout {
        lib_dirs,
        link_kind,
    })
}

/// Discovers whether `libphp` links statically or dynamically without running header preprocessing.
pub fn discover_link_kind() -> anyhow::Result<LinkKind> {
    Ok(discover_lib_layout()?.link_kind)
}

/// Runs `$PHP_CONFIG`, or `php-config` when it is unset, and fails with its stderr when it cannot run.
pub fn discover() -> anyhow::Result<Php> {
    println!("cargo:rerun-if-env-changed=RAPIRA_PHP_EXTRA_LIBS");

    let DiscoveredIncludes {
        includes,
        main_header,
    } = discover_includes_inner()?;
    let main_header = main_header.context("main/php_main.h not found in php-config --includes")?;
    let macros = cc::Build::new()
        .includes(&includes)
        .file(&main_header)
        .flag("-dM")
        .try_expand()
        .context("expanding PHP headers to check ZTS")?;
    let macros = str::from_utf8(&macros).context("decoding PHP header macros")?;
    ensure_zts(macros)?;
    let LibLayout {
        lib_dirs,
        link_kind,
    } = discover_lib_layout()?;
    let version: PhpVersion = parse_version(&php_config("--version")?)?;

    let link_plan = if link_kind == LinkKind::Static {
        for dir in &lib_dirs {
            let archive = Path::new(dir).join("libphp.a");
            if archive.is_file() {
                println!("cargo:rerun-if-changed={}", archive.display());
            }
        }
        let ldflags = php_config("--ldflags")?;
        let libs = php_config("--libs")?;
        let extra_libs = env::var("RAPIRA_PHP_EXTRA_LIBS").ok();
        parse_link_flags(&ldflags, &libs, extra_libs.as_deref())?
    } else {
        LinkPlan::default()
    };

    Ok(Php {
        includes,
        lib_dirs,
        version,
        link_kind,
        link_plan,
    })
}

impl Php {
    /// Emits `cargo:rustc-link-search` and `cargo:rustc-link-lib` directives for `libphp` and its transitive static dependencies.
    /// Call after `compile()` so `librapira_sapi.a` precedes `libphp.a` on the linker command line.
    pub fn emit_link_directives(&self) {
        let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| env::consts::OS.into());
        for line in self.format_link_directives(&target_os) {
            println!("{line}");
        }
    }

    /// Formats the Cargo link directives for `target_os`.
    fn format_link_directives(&self, target_os: &str) -> Vec<String> {
        let mut lines = Vec::new();
        let mut seen_native = HashSet::new();
        for dir in self
            .lib_dirs
            .iter()
            .chain(&self.link_plan.native_search_dirs)
        {
            if seen_native.insert(dir.as_str()) {
                lines.push(format!("cargo:rustc-link-search=native={dir}"));
            }
        }
        for dir in &self.link_plan.framework_search_dirs {
            lines.push(format!("cargo:rustc-link-search=framework={dir}"));
        }

        match self.link_kind {
            LinkKind::Dynamic => lines.push("cargo:rustc-link-lib=dylib=php".to_string()),
            // -bundle avoids unpacking libphp.a into librapira_sapi.rlib and keeps link order after librapira_sapi. +whole-archive retains every PHP and Zend symbol for dlopen()ed extensions.
            LinkKind::Static => {
                lines.push("cargo:rustc-link-lib=static:-bundle,+whole-archive=php".to_string())
            }
        }

        for lib in &self.link_plan.libs {
            match lib {
                LinkLib::Lib(name) => {
                    // PHP ext/intl adds -lstdc++ to php-config --libs, while macOS ships libc++ (-lc++).
                    let name = if target_os == "macos" && name == "stdc++" {
                        "c++"
                    } else {
                        name.as_str()
                    };
                    lines.push(format!("cargo:rustc-link-lib={name}"));
                }
                LinkLib::Verbatim(file) => {
                    if target_os == "macos" {
                        // ld64 does not accept GNU -l:filename verbatim flags; strip lib*.a so -l preserves order with -L search paths.
                        if let Some(name) = file
                            .strip_prefix("lib")
                            .and_then(|s| s.strip_suffix(".a"))
                            .filter(|s| !s.is_empty())
                        {
                            lines.push(format!("cargo:rustc-link-lib={name}"));
                        } else if let Some(name) = file
                            .strip_prefix("lib")
                            .and_then(|s| s.strip_suffix(".dylib"))
                            .filter(|s| !s.is_empty())
                        {
                            lines.push(format!("cargo:rustc-link-lib=dylib={name}"));
                        } else {
                            lines.push(format!(
                                "cargo:rustc-link-lib=static:-bundle,+verbatim={file}"
                            ));
                        }
                    } else {
                        // dylib:+verbatim emits -l:filename in the same pass as -l flags so mixed -l and .a inputs keep single-pass GNU ld order.
                        lines.push(format!("cargo:rustc-link-lib=dylib:+verbatim={file}"));
                    }
                }
                LinkLib::Framework(name) => {
                    lines.push(format!("cargo:rustc-link-lib=framework={name}"));
                }
            }
        }
        lines
    }
}

/// Selects dynamic or static linking from `RAPIRA_PHP_STATIC`, `php-config --lib-embed`, and archive/dylib presence.
fn resolve_link_kind(
    env_override: Option<&str>,
    lib_embed: Option<&str>,
    has_static: bool,
    has_dynamic: bool,
) -> anyhow::Result<LinkKind> {
    if let Some(raw) = env_override {
        return match raw {
            "1" => Ok(LinkKind::Static),
            "0" => Ok(LinkKind::Dynamic),
            other => bail!("RAPIRA_PHP_STATIC must be 0 or 1, got {other:?}"),
        };
    }

    if let Some(embed) = lib_embed.map(str::trim).filter(|s| !s.is_empty()) {
        if embed.ends_with(".a") {
            return Ok(LinkKind::Static);
        }
        if embed.ends_with(".so") || embed.ends_with(".dylib") {
            return Ok(LinkKind::Dynamic);
        }
    }

    if has_static && !has_dynamic {
        Ok(LinkKind::Static)
    } else {
        Ok(LinkKind::Dynamic)
    }
}

#[derive(Default)]
struct RawFlags {
    native_searches: Vec<String>,
    framework_searches: Vec<String>,
    libs: Vec<LinkLib>,
}

/// Parses `php-config --ldflags`, `php-config --libs`, and `RAPIRA_PHP_EXTRA_LIBS` into ordered search paths and libraries.
fn parse_link_flags(
    ldflags: &str,
    libs: &str,
    extra_libs: Option<&str>,
) -> anyhow::Result<LinkPlan> {
    let mut extra_flags = RawFlags::default();
    if let Some(extra) = extra_libs {
        parse_flag_stream(extra, true, &mut extra_flags)?;
    }

    let mut php_flags = RawFlags::default();
    parse_flag_stream(ldflags, false, &mut php_flags)?;
    parse_flag_stream(libs, false, &mut php_flags)?;

    let mut native_search_dirs = Vec::new();
    let mut seen_native = HashSet::new();
    for dir in extra_flags
        .native_searches
        .into_iter()
        .chain(php_flags.native_searches)
    {
        if seen_native.insert(dir.clone()) {
            native_search_dirs.push(dir);
        }
    }

    let mut framework_search_dirs = Vec::new();
    let mut seen_framework_search = HashSet::new();
    for dir in extra_flags
        .framework_searches
        .into_iter()
        .chain(php_flags.framework_searches)
    {
        if seen_framework_search.insert(dir.clone()) {
            framework_search_dirs.push(dir);
        }
    }

    // Keep non-adjacent library order intact for single-pass GNU ld static linking; collapse adjacent repeats.
    let mut ordered_libs = Vec::new();
    let mut seen_frameworks = HashSet::new();
    for lib in php_flags.libs.into_iter().chain(extra_flags.libs) {
        if let LinkLib::Framework(ref name) = lib
            && !seen_frameworks.insert(name.clone())
        {
            continue;
        }
        if ordered_libs.last() == Some(&lib) {
            continue;
        }
        ordered_libs.push(lib);
    }

    Ok(LinkPlan {
        native_search_dirs,
        framework_search_dirs,
        libs: ordered_libs,
    })
}

fn parse_flag_stream(raw: &str, strict: bool, out: &mut RawFlags) -> anyhow::Result<()> {
    let mut tokens = raw.split_whitespace();
    while let Some(tok) = tokens.next() {
        match tok {
            "-L" => {
                let dir = tokens
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing argument for -L"))?;
                out.native_searches.push(dir.to_string());
            }
            "-F" => {
                let dir = tokens
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing argument for -F"))?;
                out.framework_searches.push(dir.to_string());
            }
            "-framework" => {
                let name = tokens
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing argument for -framework"))?;
                out.libs.push(LinkLib::Framework(name.to_string()));
            }
            "-l" => {
                let spec = tokens
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing argument for -l"))?;
                push_lib_spec(spec, &mut out.libs)?;
            }
            "-pthread" => out.libs.push(LinkLib::Lib("pthread".to_string())),
            _ => {
                if let Some(dir) = tok.strip_prefix("-L") {
                    out.native_searches.push(dir.to_string());
                } else if let Some(dir) = tok.strip_prefix("-F") {
                    out.framework_searches.push(dir.to_string());
                } else if let Some(spec) = tok.strip_prefix("-l") {
                    push_lib_spec(spec, &mut out.libs)?;
                } else if !tok.starts_with('-') && tok.ends_with(".a") {
                    let path = Path::new(tok);
                    let file = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .ok_or_else(|| anyhow::anyhow!("invalid archive path {tok:?}"))?;
                    if file == "libphp.a" {
                        continue;
                    }
                    if let Some(parent) = path.parent().and_then(|p| p.to_str())
                        && !parent.is_empty()
                    {
                        out.native_searches.push(parent.to_string());
                    }
                    out.libs.push(LinkLib::Verbatim(file.to_string()));
                } else if strict {
                    bail!("unsupported token in RAPIRA_PHP_EXTRA_LIBS: {tok:?}");
                }
            }
        }
    }
    Ok(())
}

fn push_lib_spec(spec: &str, libs: &mut Vec<LinkLib>) -> anyhow::Result<()> {
    if let Some(verbatim) = spec.strip_prefix(':') {
        if verbatim.is_empty() {
            bail!("empty library name in -l:");
        }
        if verbatim == "libphp.a" {
            return Ok(());
        }
        libs.push(LinkLib::Verbatim(verbatim.to_string()));
        return Ok(());
    }
    if spec.is_empty() {
        bail!("empty library name in -l");
    }
    if spec == "php" {
        return Ok(());
    }
    libs.push(LinkLib::Lib(spec.to_string()));
    Ok(())
}

/// Compiles `files` with cc into a static library named `name`, with the PHP include dirs, and defines RAPIRA_VERSION from CARGO_PKG_VERSION. Emits rerun-if-changed for `files`.
pub fn compile(name: &str, files: &[&str], includes: &[String]) {
    let version = env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");
    let mut c = cc::Build::new();
    c.std("gnu23");
    c.flag_if_supported("-Wno-unused-parameter");
    c.define("RAPIRA_VERSION", format!("\"{version}\"").as_str());
    c.files(files);
    c.includes(includes);
    c.compile(name);
    for f in files {
        println!("cargo:rerun-if-changed={f}");
    }
}

/// Emits rerun-if-changed for each file that `compile` does not take, and for PATH and PHP_CONFIG.
pub fn rerun_if_changed(files: &[&str]) {
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=PHP_CONFIG");
    for f in files {
        println!("cargo:rerun-if-changed={f}");
    }
}

fn ensure_zts(macros: &str) -> anyhow::Result<()> {
    let value = macros.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("#define") && parts.next() == Some("PHP_ZTS") {
            let val = parts.next()?;
            parts.next().is_none().then_some(val)
        } else {
            None
        }
    });
    match value {
        Some("1") => Ok(()),
        Some("0") => bail!("Rapira requires ZTS PHP (--enable-zts)"),
        other => bail!("expected PHP_ZTS to be 0 or 1 in PHP headers, got {other:?}"),
    }
}

fn parse_version(v: &str) -> anyhow::Result<PhpVersion> {
    let mut it = v.trim().split('.');
    let major: u32 = it.next().context("php version missing major")?.parse()?;
    let minor: u32 = it.next().context("php version missing minor")?.parse()?;
    Ok(PhpVersion { major, minor })
}

fn php_config(arg: &str) -> anyhow::Result<String> {
    let bin = env::var("PHP_CONFIG").unwrap_or_else(|_| "php-config".into());
    let out = Command::new(&bin)
        .arg(arg)
        .output()
        .with_context(|| format!("running {bin} {arg}"))?;

    anyhow::ensure!(
        out.status.success(),
        "{bin} {arg} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_zts_cases() {
        struct Case {
            name: &'static str,
            macros: &'static str,
            want: Result<(), &'static str>,
        }

        let cases = [
            Case {
                name: "accepts PHP_ZTS 1",
                macros: "#define ZTS 1\n#define PHP_ZTS 1\n",
                want: Ok(()),
            },
            Case {
                name: "accepts PHP_ZTS 1 with tab whitespace",
                macros: "#define\tPHP_ZTS\t1\n",
                want: Ok(()),
            },
            Case {
                name: "rejects PHP_ZTS 0 with ZTS requirement error",
                macros: "#define PHP_ZTS 0\n",
                want: Err("Rapira requires ZTS PHP (--enable-zts)"),
            },
            Case {
                name: "ignores similarly named macros before PHP_ZTS 0",
                macros: "#define PHP_ZTS_EXTRA 1\n#define PHP_ZTS 0\n",
                want: Err("Rapira requires ZTS PHP (--enable-zts)"),
            },
            Case {
                name: "rejects missing PHP_ZTS macro",
                macros: "#define ZTS 1\n",
                want: Err("expected PHP_ZTS to be 0 or 1 in PHP headers"),
            },
            Case {
                name: "rejects unexpected PHP_ZTS value",
                macros: "#define PHP_ZTS 2\n",
                want: Err("expected PHP_ZTS to be 0 or 1 in PHP headers"),
            },
            Case {
                name: "rejects PHP_ZTS with trailing tokens",
                macros: "#define PHP_ZTS 1 0\n",
                want: Err("expected PHP_ZTS to be 0 or 1 in PHP headers"),
            },
        ];

        for case in cases {
            let got = ensure_zts(case.macros);
            match (got, case.want) {
                (Ok(()), Ok(())) => {}
                (Err(err), Err(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected error containing {needle:?}, got {err:?}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn resolve_link_kind_cases() {
        struct Case {
            name: &'static str,
            env_override: Option<&'static str>,
            lib_embed: Option<&'static str>,
            has_static: bool,
            has_dynamic: bool,
            want: Result<LinkKind, &'static str>,
        }

        let cases = [
            Case {
                name: "env 1 forces static over shared lib-embed and dylib",
                env_override: Some("1"),
                lib_embed: Some("libphp.so"),
                has_static: false,
                has_dynamic: true,
                want: Ok(LinkKind::Static),
            },
            Case {
                name: "env 0 forces dynamic over static lib-embed and archive",
                env_override: Some("0"),
                lib_embed: Some("libphp.a"),
                has_static: true,
                has_dynamic: false,
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "env invalid value fails validation",
                env_override: Some("true"),
                lib_embed: None,
                has_static: false,
                has_dynamic: false,
                want: Err("RAPIRA_PHP_STATIC"),
            },
            Case {
                name: "env empty string fails validation",
                env_override: Some(""),
                lib_embed: None,
                has_static: false,
                has_dynamic: false,
                want: Err("RAPIRA_PHP_STATIC"),
            },
            Case {
                name: "lib-embed static archive selects static",
                env_override: None,
                lib_embed: Some("libphp.a"),
                has_static: false,
                has_dynamic: false,
                want: Ok(LinkKind::Static),
            },
            Case {
                name: "lib-embed shared library selects dynamic",
                env_override: None,
                lib_embed: Some("libphp.so"),
                has_static: true,
                has_dynamic: true,
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "lib-embed macOS dylib selects dynamic",
                env_override: None,
                lib_embed: Some("libphp.dylib"),
                has_static: true,
                has_dynamic: true,
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "fallback selects static when only static archive exists",
                env_override: None,
                lib_embed: None,
                has_static: true,
                has_dynamic: false,
                want: Ok(LinkKind::Static),
            },
            Case {
                name: "fallback selects dynamic when both static and shared exist",
                env_override: None,
                lib_embed: Some(""),
                has_static: true,
                has_dynamic: true,
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "fallback defaults to dynamic when neither library exists",
                env_override: None,
                lib_embed: None,
                has_static: false,
                has_dynamic: false,
                want: Ok(LinkKind::Dynamic),
            },
        ];

        for case in cases {
            let got = resolve_link_kind(
                case.env_override,
                case.lib_embed,
                case.has_static,
                case.has_dynamic,
            );

            match (got, case.want) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{}", case.name),
                (Err(err), Err(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected error containing {needle:?}, got {err:?}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn parse_link_flags_cases() {
        use LinkLib::*;

        struct Case {
            name: &'static str,
            ldflags: &'static str,
            libs: &'static str,
            extra_libs: Option<&'static str>,
            want: Result<LinkPlan, &'static str>,
        }

        let cases = [
            Case {
                name: "preserves non-adjacent GNU ld order and collapses adjacent duplicates",
                ldflags: "-L/usr/lib64/x86_64-linux-gnu",
                libs: "-lstdc++ -lm -lxml2 -lssl -lcrypto -lz -lcurl -lxml2 -lssl -lcrypto -lxml2 -lxml2 -lxml2",
                extra_libs: None,
                want: Ok(LinkPlan {
                    native_search_dirs: vec!["/usr/lib64/x86_64-linux-gnu".into()],
                    framework_search_dirs: Vec::new(),
                    libs: vec![
                        Lib("stdc++".into()),
                        Lib("m".into()),
                        Lib("xml2".into()),
                        Lib("ssl".into()),
                        Lib("crypto".into()),
                        Lib("z".into()),
                        Lib("curl".into()),
                        Lib("xml2".into()),
                        Lib("ssl".into()),
                        Lib("crypto".into()),
                        Lib("xml2".into()),
                    ],
                }),
            },
            Case {
                name: "extra_libs search dirs precede ldflags search dirs and extra libs follow php libs",
                ldflags: "-L/usr/lib -L/usr/lib -Wl,-O1",
                libs: "-lm -lz",
                extra_libs: Some("-L/opt/static/lib -L/usr/lib -lssl -lcrypto"),
                want: Ok(LinkPlan {
                    native_search_dirs: vec!["/opt/static/lib".into(), "/usr/lib".into()],
                    framework_search_dirs: Vec::new(),
                    libs: vec![
                        Lib("m".into()),
                        Lib("z".into()),
                        Lib("ssl".into()),
                        Lib("crypto".into()),
                    ],
                }),
            },
            Case {
                name: "handles spaced flags, macOS frameworks, verbatim libs, pthread, and explicit archives",
                ldflags: "-L /opt/homebrew/lib -F /Library/Frameworks -F/System/Library/Frameworks",
                libs: "-l m -pthread -framework CoreFoundation -framework CoreFoundation -l:libicuuc.a -l:libfoo.so /opt/static/libnghttp2.a",
                extra_libs: Some("/opt/extra/libz.a"),
                want: Ok(LinkPlan {
                    native_search_dirs: vec![
                        "/opt/extra".into(),
                        "/opt/homebrew/lib".into(),
                        "/opt/static".into(),
                    ],
                    framework_search_dirs: vec![
                        "/Library/Frameworks".into(),
                        "/System/Library/Frameworks".into(),
                    ],
                    libs: vec![
                        Lib("m".into()),
                        Lib("pthread".into()),
                        Framework("CoreFoundation".into()),
                        Verbatim("libicuuc.a".into()),
                        Verbatim("libfoo.so".into()),
                        Verbatim("libnghttp2.a".into()),
                        Verbatim("libz.a".into()),
                    ],
                }),
            },
            Case {
                name: "filters libphp from -l and archive paths",
                ldflags: "",
                libs: "-lphp /opt/php/lib/libphp.a -lm",
                extra_libs: Some("-l php -l:libphp.a -ldl"),
                want: Ok(LinkPlan {
                    native_search_dirs: Vec::new(),
                    framework_search_dirs: Vec::new(),
                    libs: vec![Lib("m".into()), Lib("dl".into())],
                }),
            },
            Case {
                name: "rejects dangling -L in ldflags",
                ldflags: "-L",
                libs: "",
                extra_libs: None,
                want: Err("missing argument for -L"),
            },
            Case {
                name: "rejects dangling -l in libs",
                ldflags: "",
                libs: "-lm -l",
                extra_libs: None,
                want: Err("missing argument for -l"),
            },
            Case {
                name: "rejects dangling -framework in extra_libs",
                ldflags: "",
                libs: "",
                extra_libs: Some("-framework"),
                want: Err("missing argument for -framework"),
            },
            Case {
                name: "rejects empty verbatim -l: name",
                ldflags: "",
                libs: "",
                extra_libs: Some("-l:"),
                want: Err("empty library name"),
            },
            Case {
                name: "rejects unsupported token in extra_libs",
                ldflags: "",
                libs: "",
                extra_libs: Some("--unknown"),
                want: Err("unsupported token"),
            },
        ];

        for case in cases {
            let got = parse_link_flags(case.ldflags, case.libs, case.extra_libs);
            match (got, case.want) {
                (Ok(actual), Ok(expected)) => assert_eq!(actual, expected, "{}", case.name),
                (Err(err), Err(needle)) => assert!(
                    err.to_string().contains(needle),
                    "{}: expected error containing {needle:?}, got {err:?}",
                    case.name
                ),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    #[test]
    fn format_link_directives_cases() {
        use LinkLib::*;

        struct Case {
            name: &'static str,
            target_os: &'static str,
            link_kind: LinkKind,
            lib_dirs: &'static [&'static str],
            link_plan: LinkPlan,
            want: &'static [&'static str],
        }

        let cases = [
            Case {
                name: "dynamic mode emits deduplicated search dirs and dylib php",
                target_os: "linux",
                link_kind: LinkKind::Dynamic,
                lib_dirs: &["/opt/php/lib", "/opt/php/lib64", "/opt/php/lib"],
                link_plan: LinkPlan::default(),
                want: &[
                    "cargo:rustc-link-search=native=/opt/php/lib",
                    "cargo:rustc-link-search=native=/opt/php/lib64",
                    "cargo:rustc-link-lib=dylib=php",
                ],
            },
            Case {
                name: "linux static mode keeps mixed -l and explicit .a archives in one ordered pass",
                target_os: "linux",
                link_kind: LinkKind::Static,
                lib_dirs: &["/opt/php/lib"],
                link_plan: LinkPlan {
                    native_search_dirs: vec!["/opt/php/lib".into(), "/opt/static".into()],
                    framework_search_dirs: Vec::new(),
                    libs: vec![
                        Lib("stdc++".into()),
                        Lib("xml2".into()),
                        Verbatim("liblzma.a".into()),
                        Lib("m".into()),
                    ],
                },
                want: &[
                    "cargo:rustc-link-search=native=/opt/php/lib",
                    "cargo:rustc-link-search=native=/opt/static",
                    "cargo:rustc-link-lib=static:-bundle,+whole-archive=php",
                    "cargo:rustc-link-lib=stdc++",
                    "cargo:rustc-link-lib=xml2",
                    "cargo:rustc-link-lib=dylib:+verbatim=liblzma.a",
                    "cargo:rustc-link-lib=m",
                ],
            },
            Case {
                name: "macos static mode maps stdc++ to c++ and strips lib*.a and lib*.dylib for ld64",
                target_os: "macos",
                link_kind: LinkKind::Static,
                lib_dirs: &["/opt/php/lib"],
                link_plan: LinkPlan {
                    native_search_dirs: vec!["/opt/homebrew/lib".into()],
                    framework_search_dirs: vec!["/Library/Frameworks".into()],
                    libs: vec![
                        Lib("stdc++".into()),
                        Lib("xml2".into()),
                        Verbatim("liblzma.a".into()),
                        Verbatim("libssl.dylib".into()),
                        Verbatim("custom.a".into()),
                        Framework("CoreFoundation".into()),
                    ],
                },
                want: &[
                    "cargo:rustc-link-search=native=/opt/php/lib",
                    "cargo:rustc-link-search=native=/opt/homebrew/lib",
                    "cargo:rustc-link-search=framework=/Library/Frameworks",
                    "cargo:rustc-link-lib=static:-bundle,+whole-archive=php",
                    "cargo:rustc-link-lib=c++",
                    "cargo:rustc-link-lib=xml2",
                    "cargo:rustc-link-lib=lzma",
                    "cargo:rustc-link-lib=dylib=ssl",
                    "cargo:rustc-link-lib=static:-bundle,+verbatim=custom.a",
                    "cargo:rustc-link-lib=framework=CoreFoundation",
                ],
            },
        ];

        for case in cases {
            let php = Php {
                includes: Vec::new(),
                lib_dirs: case.lib_dirs.iter().map(|s| (*s).to_string()).collect(),
                version: PhpVersion { major: 8, minor: 6 },
                link_kind: case.link_kind,
                link_plan: case.link_plan,
            };
            let got = php.format_link_directives(case.target_os);
            let want: Vec<String> = case.want.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(got, want, "{}", case.name);
        }
    }
}
