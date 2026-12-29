//! Configuration resolution and driver dispatch for `[kv]`.

use std::path::Path;

use crate::driver::PreparedStorage;
use anyhow::{Result, bail, ensure};
use serde::Deserialize;

/// The `[kv]` table: each entry maps a storage name to its driver subtable, preserving TOML order.
#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub struct Section {
    pub storages: toml::Table,
}

/// Validated `[kv]` storages ready to start once the Tokio IO runtime is built.
pub struct Settings {
    pub(crate) storages: Vec<PreparedEntry>,
    needs_io_runtime: bool,
}

pub(crate) struct PreparedEntry {
    pub(crate) name: String,
    pub(crate) storage: Box<dyn PreparedStorage>,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field_with("storages", |f| {
                f.debug_list()
                    .entries(self.storages.iter().map(|s| s.name.as_str()))
                    .finish()
            })
            .field("needs_io_runtime", &self.needs_io_runtime)
            .finish()
    }
}

impl Settings {
    /// Returns true when any configured KV storage needs a multi-thread Tokio IO runtime.
    pub fn needs_io_runtime(&self) -> bool {
        self.needs_io_runtime
    }
}

/// Validates `[kv]` against built-in drivers in TOML configuration order.
pub fn resolve(section: Section, config_dir: &Path) -> Result<Settings> {
    ensure!(
        !section.storages.is_empty(),
        "kv configures no storages: add at least one [kv.<name>] table or remove [kv]"
    );

    let mut storages = Vec::with_capacity(section.storages.len());
    let mut needs_io_runtime = false;

    for (name, value) in section.storages {
        ensure!(!name.is_empty(), "kv storage name must not be empty");
        let toml::Value::Table(mut table) = value else {
            bail!("kv.{name} must be a table");
        };
        let driver_name = match table.remove("driver") {
            Some(toml::Value::String(s)) if !s.is_empty() => s,
            Some(toml::Value::String(_)) | None => {
                bail!("kv.{name}.driver is required");
            }
            Some(_) => {
                bail!("kv.{name}.driver must be a string");
            }
        };

        let Some(factory) = crate::drivers::DRIVERS
            .iter()
            .copied()
            .find(|f| f.driver_name() == driver_name)
        else {
            let known: Vec<String> = crate::drivers::DRIVERS
                .iter()
                .map(|f| format!("\"{}\"", f.driver_name()))
                .collect();
            bail!(
                "kv.{name}.driver \"{driver_name}\" is unknown; known drivers: {}",
                known.join(", ")
            );
        };

        needs_io_runtime |= factory.needs_io_runtime();
        let storage = factory.resolve(&name, table, config_dir)?;
        storages.push(PreparedEntry { name, storage });
    }

    Ok(Settings {
        storages,
        needs_io_runtime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_config_preserves_order_and_validates_drivers() {
        struct Case {
            name: &'static str,
            toml: &'static str,
            want_names: Option<&'static [&'static str]>,
            want_needs_io_runtime: bool,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "preserves non-alphabetical TOML order for memory storages",
                toml: "[zebra]\ndriver = \"memory\"\n[alpha]\ndriver = \"memory\"\nmemory_limit_mb = 8\n[middle]\ndriver = \"memory\"\n",
                want_names: Some(&["zebra", "alpha", "middle"]),
                want_needs_io_runtime: false,
                want_err: None,
            },
            Case {
                name: "redis storage sets needs_io_runtime",
                toml: "[sessions]\ndriver = \"redis\"\nurl = \"redis://127.0.0.1:6379\"\n",
                want_names: Some(&["sessions"]),
                want_needs_io_runtime: true,
                want_err: None,
            },
            Case {
                name: "mixed memory and redis storages preserve order and set needs_io_runtime",
                toml: "[cache]\ndriver = \"memory\"\n[sessions]\ndriver = \"redis\"\nurl = \"redis://127.0.0.1:6379\"\n",
                want_names: Some(&["cache", "sessions"]),
                want_needs_io_runtime: true,
                want_err: None,
            },
            Case {
                name: "empty kv table rejected",
                toml: "",
                want_names: None,
                want_needs_io_runtime: false,
                want_err: Some("kv configures no storages"),
            },
            Case {
                name: "non-table top-level key rejected",
                toml: "default_timeout_ms = 1000\n",
                want_names: None,
                want_needs_io_runtime: false,
                want_err: Some("kv.default_timeout_ms must be a table"),
            },
            Case {
                name: "missing driver rejected",
                toml: "[cache]\nmemory_limit_mb = 16\n",
                want_names: None,
                want_needs_io_runtime: false,
                want_err: Some("kv.cache.driver is required"),
            },
            Case {
                name: "empty driver rejected",
                toml: "[cache]\ndriver = \"\"\n",
                want_names: None,
                want_needs_io_runtime: false,
                want_err: Some("kv.cache.driver is required"),
            },
            Case {
                name: "unknown driver lists known drivers",
                toml: "[cache]\ndriver = \"bogus\"\n",
                want_names: None,
                want_needs_io_runtime: false,
                want_err: Some(
                    "kv.cache.driver \"bogus\" is unknown; known drivers: \"memory\", \"redis\"",
                ),
            },
            Case {
                name: "unknown memory driver-specific key forwarded and rejected",
                toml: "[cache]\ndriver = \"memory\"\nnope = 1\n",
                want_names: None,
                want_needs_io_runtime: false,
                want_err: Some("kv.cache: unknown field `nope`"),
            },
            Case {
                name: "unknown redis driver-specific key forwarded and rejected",
                toml: "[sessions]\ndriver = \"redis\"\nurl = \"redis://127.0.0.1:6379\"\nnope = 1\n",
                want_names: None,
                want_needs_io_runtime: false,
                want_err: Some("kv.sessions: unknown field `nope`"),
            },
        ];

        for case in cases {
            let section: Section = toml::from_str(case.toml).expect(case.name);
            let res = resolve(section, Path::new("/w"));
            match (res, case.want_names, case.want_err) {
                (Ok(got), Some(want), None) => {
                    let names: Vec<&str> = got.storages.iter().map(|s| s.name.as_str()).collect();
                    assert_eq!(names, want, "{}", case.name);
                    assert_eq!(
                        got.needs_io_runtime(),
                        case.want_needs_io_runtime,
                        "{}",
                        case.name
                    );
                }
                (Err(err), None, Some(want)) => {
                    let text = err.to_string();
                    assert!(text.contains(want), "{}: {text}", case.name);
                }
                (got, _, _) => panic!("{}: unexpected {got:?}", case.name),
            }
        }
    }

    #[test]
    fn settings_debug_formats_storage_names_in_order() {
        struct Case {
            name: &'static str,
            toml: Option<&'static str>,
            want: &'static str,
        }
        let cases = [
            Case {
                name: "empty settings",
                toml: None,
                want: "Settings { storages: [], needs_io_runtime: false }",
            },
            Case {
                name: "multiple storages preserve order",
                toml: Some("[sessions]\ndriver = \"memory\"\n[cache]\ndriver = \"memory\"\n"),
                want: "Settings { storages: [\"sessions\", \"cache\"], needs_io_runtime: false }",
            },
        ];

        for case in cases {
            let settings = match case.toml {
                None => Settings {
                    storages: Vec::new(),
                    needs_io_runtime: false,
                },
                Some(raw) => {
                    let section: Section = toml::from_str(raw).expect(case.name);
                    resolve(section, Path::new("/w")).expect(case.name)
                }
            };
            assert_eq!(format!("{settings:?}"), case.want, "{}", case.name);
        }
    }
}
