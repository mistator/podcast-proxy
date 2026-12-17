//! Key/value cache stored as plain text files: one file per key, named after the key,
//! holding JSON data.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::{env, fs, io};
use anyhow::anyhow;
use serde::de::DeserializeOwned;
use serde::Serialize;

/// Environment variable that sets the cache directory, used as is.
pub const CACHE_DIR_ENV: &str = "CACHE_DIR";
/// Subdirectory used inside the XDG cache home.
const APP_DIR: &str = "podcast-proxy";

#[derive(Debug, Clone)]
pub struct Cache {
    dir: PathBuf,
}

/// Picks the cache directory from the given environment values. Empty values count as unset,
/// and a relative `XDG_CACHE_HOME` is ignored, as the XDG spec requires.
fn resolve_dir(
    cache_dir: Option<OsString>,
    xdg_cache_home: Option<OsString>,
    home: Option<OsString>,
) -> anyhow::Result<PathBuf> {
    let set = |value: Option<OsString>| value.filter(|v| !v.is_empty()).map(PathBuf::from);

    if let Some(dir) = set(cache_dir) {
        return Ok(dir);
    }
    if let Some(dir) = set(xdg_cache_home).filter(|dir| dir.is_absolute()) {
        return Ok(dir.join(APP_DIR));
    }
    set(home)
        .map(|home| home.join(".cache").join(APP_DIR))
        .ok_or(anyhow!("no cache directory: set {CACHE_DIR_ENV}, XDG_CACHE_HOME or HOME"))
}

/// Returns `subpath` if it is a relative path of plain names that stays inside the directory it
/// is joined to: no `..`, root or prefix, and not empty.
fn checked_subpath(subpath: &Path) -> anyhow::Result<&Path> {
    let plain = subpath.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !plain || subpath.components().all(|c| c == Component::CurDir) {
        return Err(anyhow!("invalid cache subpath: {subpath:?}"));
    }
    Ok(subpath)
}

impl Cache {
    /// Opens the cache in `subpath`, such as `youtube` or `videos/meta`, inside the first of:
    /// `$CACHE_DIR`, `$XDG_CACHE_HOME/podcast-proxy`, `$HOME/.cache/podcast-proxy`. The
    /// directory is created if missing. `subpath` must be relative and can't contain `..`.
    pub fn new(subpath: impl AsRef<Path>) -> anyhow::Result<Self> {
        let dir = resolve_dir(
            env::var_os(CACHE_DIR_ENV),
            env::var_os("XDG_CACHE_HOME"),
            env::var_os("HOME"),
        )?;

        Self::with_dir(dir.join(checked_subpath(subpath.as_ref())?))
    }

    /// Opens the cache in the given directory, creating it if missing.
    fn with_dir(dir: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn contains(&self, key: &str) -> anyhow::Result<bool> {
        fs::exists(self.path(key)?).map_err(|err| anyhow!(err))
    }

    /// Returns the raw content stored under `key`, or `None` if there is none.
    pub fn get_raw(&self, key: &str) -> anyhow::Result<Option<String>> {
        match fs::read_to_string(self.path(key)?) {
            Ok(data) => Ok(Some(data)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Stores `data` under `key`, replacing any previous value.
    pub fn set_raw(&self, key: &str, data: &str) -> anyhow::Result<()> {
        let path = self.path(key)?;
        // write to a temporary file and rename it, so readers never see a partial file
        let tmp = self.dir.join(format!(".{key}.tmp"));
        fs::write(&tmp, data)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Returns the value stored under `key`, deserialized from JSON, or `None` if there is none.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> anyhow::Result<Option<T>> {
        match self.get_raw(key)? {
            Some(data) => Ok(Some(serde_json::from_str(&data)?)),
            None => Ok(None),
        }
    }

    /// Stores `value` under `key` as JSON, replacing any previous value.
    pub fn set<T: Serialize + ?Sized>(&self, key: &str, value: &T) -> anyhow::Result<()> {
        self.set_raw(key, &serde_json::to_string(value)?)
    }

    /// Removes the value stored under `key`. Does nothing if there is none.
    pub fn remove(&self, key: &str) -> anyhow::Result<()> {
        match fs::remove_file(self.path(key)?) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    /// Path of the file for `key`. Keys must be plain file names, so they can't escape the
    /// cache directory or collide with temporary files.
    fn path(&self, key: &str) -> anyhow::Result<PathBuf> {
        if key.is_empty() || key.starts_with('.') || key.contains(['/', '\\', '\0']) {
            return Err(anyhow!("invalid cache key: {key:?}"));
        }
        Ok(self.dir.join(key))
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Value {
        name: String,
        count: u32,
    }

    fn temp_cache(name: &str) -> Cache {
        let dir = env::temp_dir().join(format!("podcast-proxy-cache-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Cache::with_dir(dir).unwrap()
    }

    #[test]
    fn stores_and_reads_values() {
        let cache = temp_cache("values");
        let value = Value { name: "episode".to_string(), count: 3 };

        assert_eq!(cache.get::<Value>("key").unwrap(), None);
        cache.set("key", &value).unwrap();
        assert_eq!(cache.get::<Value>("key").unwrap(), Some(value));
        assert_eq!(cache.get_raw("key").unwrap().unwrap(), r#"{"name":"episode","count":3}"#);

        cache.remove("key").unwrap();
        assert_eq!(cache.get::<Value>("key").unwrap(), None);
        cache.remove("key").unwrap();

        fs::remove_dir_all(cache.dir()).unwrap();
    }

    #[test]
    fn rejects_invalid_keys() {
        let cache = temp_cache("keys");
        for key in ["", "../escape", "a/b", ".hidden"] {
            assert!(cache.set(key, &1).is_err(), "{key:?} accepted");
            assert!(cache.get::<u32>(key).is_err(), "{key:?} accepted");
        }
        fs::remove_dir_all(cache.dir()).unwrap();
    }

    #[test]
    fn checks_subpaths() {
        for subpath in ["youtube", "videos/meta", "./youtube"] {
            assert!(checked_subpath(Path::new(subpath)).is_ok(), "{subpath:?} rejected");
        }
        for subpath in ["", ".", "..", "../escape", "a/../../b", "/absolute"] {
            assert!(checked_subpath(Path::new(subpath)).is_err(), "{subpath:?} accepted");
        }
    }

    #[test]
    fn resolves_dir_by_priority() {
        let os = |s: &str| Some(OsString::from(s));

        assert_eq!(resolve_dir(os("/custom"), os("/xdg"), os("/home/u")).unwrap(), PathBuf::from("/custom"));
        assert_eq!(resolve_dir(None, os("/xdg"), os("/home/u")).unwrap(), PathBuf::from("/xdg/podcast-proxy"));
        assert_eq!(resolve_dir(os(""), os(""), os("/home/u")).unwrap(), PathBuf::from("/home/u/.cache/podcast-proxy"));
        assert_eq!(resolve_dir(None, os("relative"), os("/home/u")).unwrap(), PathBuf::from("/home/u/.cache/podcast-proxy"));
        assert!(resolve_dir(None, None, None).is_err());
    }
}
