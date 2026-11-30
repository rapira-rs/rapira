use std::collections::HashSet;
use std::env;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail};

/// How `rapira_sapi` links against `libphp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Dynamic,
    Static,
}

/// Linker search path or library directive emitted for static `libphp.a` builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkDirective {
    SearchNative(String),
    SearchFramework(String),
    Lib(String),
    Verbatim(String),
    Framework(String),
}

/// What the build scripts need from `php-config`.
pub struct Php {
    pub includes: Vec<String>,
    pub lib_dirs: Vec<String>,
    pub version: PhpVersion,
    pub link_kind: LinkKind,
    pub link_directives: Vec<LinkDirective>,
}

/// The PHP version from `php-config --version`.
#[derive(PartialEq, PartialOrd)]
pub struct PhpVersion {
    pub major: u32,
    pub minor: u32,
}

/// Runs `$PHP_CONFIG`, or `php-config` when it is unset, and fails with its stderr when it cannot run.
pub fn discover() -> anyhow::Result<Php> {
    println!("cargo:rerun-if-env-changed=RAPIRA_PHP_STATIC");
    println!("cargo:rerun-if-env-changed=RAPIRA_PHP_EXTRA_LIBS");

    let includes: Vec<String> = php_config("--includes")?
        .split_whitespace()
        .map(|s| s.trim_start_matches("-I").to_string())
        .collect();
    if let Some(config) = includes
        .iter()
        .map(|dir| Path::new(dir).join("main/php_config.h"))
        .find(|path| path.is_file())
    {
        println!("cargo:rerun-if-changed={}", config.display());
    }
    let prefix: String = php_config("--prefix")?;
    let mut lib_dirs = vec![format!("{prefix}/lib"), format!("{prefix}/lib64")];
    if let Ok(lib_dir) = php_config("--lib-dir")
        && !lib_dir.is_empty()
        && !lib_dirs.contains(&lib_dir)
    {
        lib_dirs.push(lib_dir);
    }
    let version: PhpVersion = parse_version(&php_config("--version")?)?;
    let env_override = env::var("RAPIRA_PHP_STATIC").ok();
    let lib_embed = php_config("--lib-embed").ok();
    let link_kind = resolve_link_kind(env_override.as_deref(), lib_embed.as_deref(), &lib_dirs)?;

    let link_directives = if link_kind == LinkKind::Static {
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
        Vec::new()
    };

    Ok(Php {
        includes,
        lib_dirs,
        version,
        link_kind,
        link_directives,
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
        #[cfg(target_os = "macos")]
        if target_os == "macos"
            && self.link_kind == LinkKind::Static
            && let Some(dir) = macos_clang_rt_dir()
        {
            // rustc links with -nodefaultlibs, so __builtin_available() calls in libphp.a need libclang_rt.osx.a for ___isPlatformVersionAtLeast.
            println!("cargo:rustc-link-search=native={dir}");
            println!("cargo:rustc-link-lib=static:-bundle=clang_rt.osx");
        }
    }

    /// Emits `cargo:rustc-link-arg-bins` directives needed by the final binary for static `libphp.a` builds.
    pub fn emit_bin_link_args(&self) {
        let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| env::consts::OS.into());
        for line in self.format_bin_link_args(&target_os) {
            println!("{line}");
        }
    }

    /// Formats the binary linker arguments for `target_os`.
    pub fn format_bin_link_args(&self, target_os: &str) -> Vec<String> {
        if self.link_kind != LinkKind::Static {
            return Vec::new();
        }
        // Export all linked PHP and Zend symbols so dlopen()ed extensions resolve them.
        if target_os == "macos" {
            vec!["cargo:rustc-link-arg-bins=-Wl,-export_dynamic".to_string()]
        } else {
            vec!["cargo:rustc-link-arg-bins=-Wl,--export-dynamic".to_string()]
        }
    }

    /// Formats the Cargo link directives for `target_os`.
    pub fn format_link_directives(&self, target_os: &str) -> Vec<String> {
        let mut lines = Vec::new();
        let mut seen_native = HashSet::new();
        for dir in &self.lib_dirs {
            if seen_native.insert(dir.as_str()) {
                lines.push(format!("cargo:rustc-link-search=native={dir}"));
            }
        }
        for directive in &self.link_directives {
            match directive {
                LinkDirective::SearchNative(dir) => {
                    if seen_native.insert(dir.as_str()) {
                        lines.push(format!("cargo:rustc-link-search=native={dir}"));
                    }
                }
                LinkDirective::SearchFramework(dir) => {
                    lines.push(format!("cargo:rustc-link-search=framework={dir}"));
                }
                _ => {}
            }
        }

        match self.link_kind {
            LinkKind::Dynamic => lines.push("cargo:rustc-link-lib=dylib=php".to_string()),
            // -bundle avoids unpacking libphp.a into librapira_sapi.rlib and keeps link order after librapira_sapi. +whole-archive retains every PHP and Zend symbol for dlopen()ed extensions.
            LinkKind::Static => {
                lines.push("cargo:rustc-link-lib=static:-bundle,+whole-archive=php".to_string())
            }
        }

        for directive in &self.link_directives {
            match directive {
                LinkDirective::SearchNative(_) | LinkDirective::SearchFramework(_) => {}
                LinkDirective::Lib(name) => {
                    // PHP ext/intl adds -lstdc++ to php-config --libs, while macOS ships libc++ (-lc++).
                    let lib = if target_os == "macos" && name == "stdc++" {
                        "c++"
                    } else {
                        name.as_str()
                    };
                    lines.push(format!("cargo:rustc-link-lib={lib}"));
                }
                LinkDirective::Verbatim(file) => {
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
                LinkDirective::Framework(name) => {
                    lines.push(format!("cargo:rustc-link-lib=framework={name}"));
                }
            }
        }
        lines
    }
}

/// Selects dynamic or static linking from `RAPIRA_PHP_STATIC`, `php-config --lib-embed`, and files in `lib_dirs`.
pub fn resolve_link_kind(
    env_override: Option<&str>,
    lib_embed: Option<&str>,
    lib_dirs: &[String],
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

    let has_static = lib_dirs
        .iter()
        .any(|dir| Path::new(dir).join("libphp.a").is_file());
    let has_dynamic = lib_dirs.iter().any(|dir| {
        let path = Path::new(dir);
        path.join("libphp.so").is_file() || path.join("libphp.dylib").is_file()
    });
    if has_static && !has_dynamic {
        Ok(LinkKind::Static)
    } else {
        Ok(LinkKind::Dynamic)
    }
}

/// Parses `php-config --ldflags`, `php-config --libs`, and `RAPIRA_PHP_EXTRA_LIBS` into ordered Cargo link directives.
pub fn parse_link_flags(
    ldflags: &str,
    libs: &str,
    extra_libs: Option<&str>,
) -> anyhow::Result<Vec<LinkDirective>> {
    let mut extra_searches = Vec::new();
    let mut extra_libs_out = Vec::new();
    if let Some(extra) = extra_libs {
        parse_flag_stream(extra, true, &mut extra_searches, &mut extra_libs_out)?;
    }

    let mut php_searches = Vec::new();
    let mut php_libs_out = Vec::new();
    parse_flag_stream(ldflags, false, &mut php_searches, &mut php_libs_out)?;
    parse_flag_stream(libs, false, &mut php_searches, &mut php_libs_out)?;

    let mut out = Vec::new();
    let mut seen_native = HashSet::new();
    let mut framework_searches = Vec::new();
    let mut seen_framework_search = HashSet::new();
    for directive in extra_searches.into_iter().chain(php_searches) {
        match directive {
            LinkDirective::SearchNative(dir) if seen_native.insert(dir.clone()) => {
                out.push(LinkDirective::SearchNative(dir));
            }
            LinkDirective::SearchFramework(dir) if seen_framework_search.insert(dir.clone()) => {
                framework_searches.push(LinkDirective::SearchFramework(dir));
            }
            _ => {}
        }
    }
    out.extend(framework_searches);

    // Keep non-adjacent library order intact for single-pass GNU ld static linking; collapse adjacent repeats.
    let mut seen_frameworks = HashSet::new();
    for directive in php_libs_out.into_iter().chain(extra_libs_out) {
        if let LinkDirective::Framework(ref name) = directive
            && !seen_frameworks.insert(name.clone())
        {
            continue;
        }
        if out.last() == Some(&directive) {
            continue;
        }
        out.push(directive);
    }

    Ok(out)
}

fn parse_flag_stream(
    raw: &str,
    strict: bool,
    searches: &mut Vec<LinkDirective>,
    libs: &mut Vec<LinkDirective>,
) -> anyhow::Result<()> {
    let mut tokens = raw.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "-L" {
            let dir = tokens
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing argument for -L"))?;
            searches.push(LinkDirective::SearchNative(dir.to_string()));
        } else if let Some(dir) = tok.strip_prefix("-L") {
            searches.push(LinkDirective::SearchNative(dir.to_string()));
        } else if tok == "-F" {
            let dir = tokens
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing argument for -F"))?;
            searches.push(LinkDirective::SearchFramework(dir.to_string()));
        } else if let Some(dir) = tok.strip_prefix("-F") {
            searches.push(LinkDirective::SearchFramework(dir.to_string()));
        } else if tok == "-framework" {
            let name = tokens
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing argument for -framework"))?;
            libs.push(LinkDirective::Framework(name.to_string()));
        } else if tok == "-l" {
            let spec = tokens
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing argument for -l"))?;
            push_lib_spec(spec, libs)?;
        } else if let Some(spec) = tok.strip_prefix("-l") {
            push_lib_spec(spec, libs)?;
        } else if tok == "-pthread" {
            libs.push(LinkDirective::Lib("pthread".to_string()));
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
                searches.push(LinkDirective::SearchNative(parent.to_string()));
            }
            libs.push(LinkDirective::Verbatim(file.to_string()));
        } else if strict {
            bail!("unsupported token in RAPIRA_PHP_EXTRA_LIBS: {tok:?}");
        }
    }
    Ok(())
}

fn push_lib_spec(spec: &str, libs: &mut Vec<LinkDirective>) -> anyhow::Result<()> {
    if let Some(verbatim) = spec.strip_prefix(':') {
        if verbatim.is_empty() {
            bail!("empty library name in -l:");
        }
        if verbatim == "libphp.a" {
            return Ok(());
        }
        libs.push(LinkDirective::Verbatim(verbatim.to_string()));
        return Ok(());
    }
    if spec.is_empty() {
        bail!("empty library name in -l");
    }
    if spec == "php" {
        return Ok(());
    }
    libs.push(LinkDirective::Lib(spec.to_string()));
    Ok(())
}

/// Compiles `files` with cc into a static library named `name`, with the PHP include dirs, and defines RAPIRA_VERSION from CARGO_PKG_VERSION. Emits rerun-if-changed for `files`.
pub fn compile(name: &str, files: &[&str], php: &Php) {
    let version = env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");
    let mut c = cc::Build::new();
    c.flag_if_supported("-Wno-unused-parameter");
    c.define("RAPIRA_VERSION", format!("\"{version}\"").as_str());
    c.files(files);
    c.includes(&php.includes);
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

fn parse_version(v: &str) -> anyhow::Result<PhpVersion> {
    let mut it = v.trim().split('.');
    let major: u32 = it.next().context("php version missing major")?.parse()?;
    let minor: u32 = it.next().context("php version missing minor")?.parse()?;
    Ok(PhpVersion { major, minor })
}

#[cfg(target_os = "macos")]
fn macos_clang_rt_dir() -> Option<String> {
    let out = Command::new("clang")
        .arg("-print-resource-dir")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let dir = Path::new(String::from_utf8_lossy(&out.stdout).trim()).join("lib/darwin");
    dir.join("libclang_rt.osx.a")
        .is_file()
        .then(|| dir.to_string_lossy().into_owned())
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
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn make_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "rapira-php-build-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn resolve_link_kind_cases() {
        struct Case {
            name: &'static str,
            env_override: Option<&'static str>,
            lib_embed: Option<&'static str>,
            files: &'static [&'static str],
            want: Result<LinkKind, &'static str>,
        }

        let cases = [
            Case {
                name: "env 1 forces static over shared lib-embed and dylib",
                env_override: Some("1"),
                lib_embed: Some("libphp.so"),
                files: &["libphp.so"],
                want: Ok(LinkKind::Static),
            },
            Case {
                name: "env 0 forces dynamic over static lib-embed and archive",
                env_override: Some("0"),
                lib_embed: Some("libphp.a"),
                files: &["libphp.a"],
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "env invalid value fails validation",
                env_override: Some("true"),
                lib_embed: None,
                files: &[],
                want: Err("RAPIRA_PHP_STATIC"),
            },
            Case {
                name: "env empty string fails validation",
                env_override: Some(""),
                lib_embed: None,
                files: &[],
                want: Err("RAPIRA_PHP_STATIC"),
            },
            Case {
                name: "lib-embed static archive selects static",
                env_override: None,
                lib_embed: Some("libphp.a"),
                files: &[],
                want: Ok(LinkKind::Static),
            },
            Case {
                name: "lib-embed shared library selects dynamic",
                env_override: None,
                lib_embed: Some("libphp.so"),
                files: &["libphp.a", "libphp.so"],
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "lib-embed macOS dylib selects dynamic",
                env_override: None,
                lib_embed: Some("libphp.dylib"),
                files: &["libphp.a", "libphp.dylib"],
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "filesystem fallback selects static when only libphp.a exists",
                env_override: None,
                lib_embed: None,
                files: &["libphp.a"],
                want: Ok(LinkKind::Static),
            },
            Case {
                name: "filesystem fallback selects dynamic when both libphp.a and libphp.so exist",
                env_override: None,
                lib_embed: Some(""),
                files: &["libphp.a", "libphp.so"],
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "filesystem fallback selects dynamic when both libphp.a and libphp.dylib exist",
                env_override: None,
                lib_embed: None,
                files: &["libphp.a", "libphp.dylib"],
                want: Ok(LinkKind::Dynamic),
            },
            Case {
                name: "filesystem fallback defaults to dynamic when lib dir is empty",
                env_override: None,
                lib_embed: None,
                files: &[],
                want: Ok(LinkKind::Dynamic),
            },
        ];

        for case in cases {
            let dir = make_temp_dir("kind");
            for file in case.files {
                fs::write(dir.join(file), b"").expect("write fixture file");
            }
            let lib_dirs = vec![dir.to_string_lossy().into_owned()];
            let got = resolve_link_kind(case.env_override, case.lib_embed, &lib_dirs);
            let _ = fs::remove_dir_all(&dir);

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
        use LinkDirective::*;

        struct Case {
            name: &'static str,
            ldflags: &'static str,
            libs: &'static str,
            extra_libs: Option<&'static str>,
            want: Result<Vec<LinkDirective>, &'static str>,
        }

        let cases = [
            Case {
                name: "preserves non-adjacent GNU ld order and collapses adjacent duplicates",
                ldflags: "-L/usr/lib64/x86_64-linux-gnu",
                libs: "-lstdc++ -lm -lxml2 -lssl -lcrypto -lz -lcurl -lxml2 -lssl -lcrypto -lxml2 -lxml2 -lxml2",
                extra_libs: None,
                want: Ok(vec![
                    SearchNative("/usr/lib64/x86_64-linux-gnu".into()),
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
                ]),
            },
            Case {
                name: "extra_libs search dirs precede ldflags search dirs and extra libs follow php libs",
                ldflags: "-L/usr/lib -L/usr/lib -Wl,-O1",
                libs: "-lm -lz",
                extra_libs: Some("-L/opt/static/lib -L/usr/lib -lssl -lcrypto"),
                want: Ok(vec![
                    SearchNative("/opt/static/lib".into()),
                    SearchNative("/usr/lib".into()),
                    Lib("m".into()),
                    Lib("z".into()),
                    Lib("ssl".into()),
                    Lib("crypto".into()),
                ]),
            },
            Case {
                name: "handles spaced flags, macOS frameworks, verbatim libs, pthread, and explicit archives",
                ldflags: "-L /opt/homebrew/lib -F /Library/Frameworks -F/System/Library/Frameworks",
                libs: "-l m -pthread -framework CoreFoundation -framework CoreFoundation -l:libicuuc.a -l:libfoo.so /opt/static/libnghttp2.a",
                extra_libs: Some("/opt/extra/libz.a"),
                want: Ok(vec![
                    SearchNative("/opt/extra".into()),
                    SearchNative("/opt/homebrew/lib".into()),
                    SearchNative("/opt/static".into()),
                    SearchFramework("/Library/Frameworks".into()),
                    SearchFramework("/System/Library/Frameworks".into()),
                    Lib("m".into()),
                    Lib("pthread".into()),
                    Framework("CoreFoundation".into()),
                    Verbatim("libicuuc.a".into()),
                    Verbatim("libfoo.so".into()),
                    Verbatim("libnghttp2.a".into()),
                    Verbatim("libz.a".into()),
                ]),
            },
            Case {
                name: "filters libphp from -l and archive paths",
                ldflags: "",
                libs: "-lphp /opt/php/lib/libphp.a -lm",
                extra_libs: Some("-l php -l:libphp.a -ldl"),
                want: Ok(vec![Lib("m".into()), Lib("dl".into())]),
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
        use LinkDirective::*;

        struct Case {
            name: &'static str,
            target_os: &'static str,
            link_kind: LinkKind,
            lib_dirs: &'static [&'static str],
            directives: Vec<LinkDirective>,
            want: &'static [&'static str],
        }

        let cases = [
            Case {
                name: "dynamic mode emits deduplicated search dirs and dylib php",
                target_os: "linux",
                link_kind: LinkKind::Dynamic,
                lib_dirs: &["/opt/php/lib", "/opt/php/lib64", "/opt/php/lib"],
                directives: Vec::new(),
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
                directives: vec![
                    SearchNative("/opt/php/lib".into()),
                    SearchNative("/opt/static".into()),
                    Lib("stdc++".into()),
                    Lib("xml2".into()),
                    Verbatim("liblzma.a".into()),
                    Lib("m".into()),
                ],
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
                directives: vec![
                    SearchNative("/opt/homebrew/lib".into()),
                    SearchFramework("/Library/Frameworks".into()),
                    Lib("stdc++".into()),
                    Lib("xml2".into()),
                    Verbatim("liblzma.a".into()),
                    Verbatim("libssl.dylib".into()),
                    Verbatim("custom.a".into()),
                    Framework("CoreFoundation".into()),
                ],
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
                link_directives: case.directives,
            };
            let got = php.format_link_directives(case.target_os);
            let want: Vec<String> = case.want.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(got, want, "{}", case.name);
        }
    }

    #[test]
    fn format_bin_link_args_cases() {
        struct Case {
            name: &'static str,
            target_os: &'static str,
            link_kind: LinkKind,
            want: &'static [&'static str],
        }

        let cases = [
            Case {
                name: "dynamic linux emits no export-dynamic flag",
                target_os: "linux",
                link_kind: LinkKind::Dynamic,
                want: &[],
            },
            Case {
                name: "dynamic macos emits no export_dynamic flag",
                target_os: "macos",
                link_kind: LinkKind::Dynamic,
                want: &[],
            },
            Case {
                name: "static linux exports dynamic symbol table with GNU flag",
                target_os: "linux",
                link_kind: LinkKind::Static,
                want: &["cargo:rustc-link-arg-bins=-Wl,--export-dynamic"],
            },
            Case {
                name: "static macos exports dynamic symbol table with ld64 flag",
                target_os: "macos",
                link_kind: LinkKind::Static,
                want: &["cargo:rustc-link-arg-bins=-Wl,-export_dynamic"],
            },
        ];

        for case in cases {
            let php = Php {
                includes: Vec::new(),
                lib_dirs: Vec::new(),
                version: PhpVersion { major: 8, minor: 6 },
                link_kind: case.link_kind,
                link_directives: Vec::new(),
            };
            let got = php.format_bin_link_args(case.target_os);
            let want: Vec<String> = case.want.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(got, want, "{}", case.name);
        }
    }
}
