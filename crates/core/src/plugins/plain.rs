//! Stands in for the optional `local` module. Every function here is the
//! neutral answer for a plug-in that needs no special treatment.
use super::*;
use std::path::Path;

/// How a plug-in is being started.
#[allow(dead_code)]
pub(super) struct Start<'a> {
    pub store: &'a Store,
    pub imported: bool,
    pub no_refresh: bool,
    pub follow: bool,
    pub probe: bool,
}

/// Prepares the environment of third-party libraries. Call it from `main`
/// while the program still has a single thread.
pub fn isolate(_root: &Path) -> Result<()> {
    Ok(())
}
pub(crate) fn kinds() -> &'static [&'static str] {
    &[]
}
pub(super) fn identity(_kind: &str) -> Option<&'static [&'static str]> {
    None
}
/// Fields besides the tokens whose change means a new grant on import.
pub(super) fn grant_fields() -> &'static [&'static str] {
    &[]
}
pub(super) fn describe(_library: &str, _features: &mut Features) {}
pub(super) fn independent(_stem: Option<&str>, _path: &Path) -> bool {
    false
}
pub(super) fn standard_name(_stem: Option<&str>, _id: &str) -> bool {
    true
}
pub(super) fn configure(stem: Option<&str>, _config: &mut Value, start: &Start) -> Result<Option<Box<dyn Extra>>> {
    // Their saved grants would look usable although the owner has replaced or withdrawn them.
    ensure!(stem.is_none() || !start.follow, "跟随 CPA 时不能加载动态库插件，请从渠道目录移走它");
    Ok(None)
}
pub(super) fn quota(_library: Option<&str>, _error: &Value) -> bool {
    false
}
pub(super) fn cached(_library: Option<&str>, _log: &Value) -> bool {
    false
}
pub(super) fn accepts_login(_library: Option<&str>, _grant: &Value) -> bool {
    true
}
pub(super) fn environment() -> &'static [&'static str] {
    &[]
}

#[cfg(target_os = "linux")]
mod sharing {
    use super::*;
    use serde::Deserialize;

    pub(crate) fn complete(_grant: &Value) -> bool {
        false
    }
    pub(crate) fn handoff(
        _kind: &str,
        _action: &str,
        _store: &Store,
        _tx: &rusqlite::Transaction<'_>,
        _marker: &[u8],
        _path: &Path,
        _source: Value,
    ) -> Result<Option<String>> {
        anyhow::bail!("不支持交接这种账号")
    }

    #[derive(Default, Serialize, Deserialize)]
    pub(crate) struct Scope {}
    impl Scope {
        pub fn read(_store: &Store) -> Result<Self> {
            Ok(Self {})
        }
        pub fn len(&self) -> usize {
            0
        }
        pub fn valid(&self) -> bool {
            true
        }
    }

    #[derive(Default, Serialize, Deserialize)]
    pub(crate) struct Grants {}
    impl Grants {
        pub fn begin(_scope: &Scope) -> Self {
            Self {}
        }
        pub fn named(_lower: &[u8]) -> bool {
            false
        }
        pub fn pending(&self) -> bool {
            false
        }
        pub fn present(&mut self, _marker: &[u8]) {}
        pub fn uncertain(&mut self) {}
        pub fn offer(&mut self, _scope: &Scope, _marker: &[u8], _named: bool, _grant: &Value) {}
        pub fn len(&self) -> usize {
            0
        }
    }

    impl Plugins {
        pub(crate) fn follow(&self, _grants: Grants) -> Result<(usize, usize)> {
            Ok((0, 0))
        }
    }
}
#[cfg(target_os = "linux")]
pub(crate) use sharing::{Grants, Scope, complete, handoff};
