// SPDX-License-Identifier: GPL-3.0-or-later
//! Which driver programs the user has allowed to run. A driver is known by the
//! path it resolves to and the BLAKE3 hash of that file, so a file that
//! changed, or the same bytes elsewhere, is a driver nobody confirmed.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A driver program as the confirmation sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverIdentity {
    /// The absolute path the driver command resolves to.
    pub path: PathBuf,
    /// The hash of the file's bytes, in lowercase hex.
    pub blake3: String,
}

impl DriverIdentity {
    /// Resolves `command` the way the backend starts it and hashes the file.
    /// A name with a separator is relative to `working_dir` (or this
    /// process's folder); a bare name is searched through `PATH`. A command
    /// that resolves to no file is `NotFound`.
    pub fn of(command: &str, working_dir: Option<&Path>) -> io::Result<Self> {
        Self::resolve(command, working_dir, std::env::var_os("PATH").as_deref())
    }

    fn resolve(
        command: &str,
        working_dir: Option<&Path>,
        search_path: Option<&OsStr>,
    ) -> io::Result<Self> {
        let path = resolve_path(command, working_dir, search_path)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(std::fs::File::open(&path)?)?;
        Ok(Self {
            path,
            blake3: hasher.finalize().to_hex().to_string(),
        })
    }
}

/// The absolute path `command` resolves to, as the backend starts it: a name
/// with a separator is relative to `working_dir` (or this process's folder), a
/// bare name is searched through `search_path`.
pub(crate) fn resolve_path(
    command: &str,
    working_dir: Option<&Path>,
    search_path: Option<&OsStr>,
) -> io::Result<PathBuf> {
    let named = Path::new(command);
    let found = if named.components().count() > 1 || named.is_absolute() {
        match working_dir {
            Some(dir) => dir.join(named),
            None => named.to_path_buf(),
        }
    } else {
        search_path
            .into_iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join(named))
            .find(|candidate| candidate.is_file())
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?
    };
    std::fs::canonicalize(found)
}

#[derive(Default, Serialize, Deserialize)]
struct Listing {
    #[serde(default)]
    driver: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
    blake3: String,
}

impl Entry {
    fn is(&self, identity: &DriverIdentity) -> bool {
        self.path == identity.path.to_string_lossy() && self.blake3 == identity.blake3
    }
}

/// The per-user list of confirmed drivers, one TOML file.
#[derive(Debug, Clone)]
pub struct ConfirmedDrivers {
    file: PathBuf,
}

impl ConfirmedDrivers {
    /// The list kept in `file`; a file that is not there is an empty list.
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    fn read(&self) -> io::Result<Listing> {
        let text = match std::fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Listing::default()),
            Err(e) => return Err(self.failure(e)),
        };
        toml::from_str(&text)
            .map_err(|e| self.failure(io::Error::new(io::ErrorKind::InvalidData, e)))
    }

    fn failure(&self, e: io::Error) -> io::Error {
        io::Error::new(
            e.kind(),
            format!("the confirmed-driver list {}: {e}", self.file.display()),
        )
    }

    /// Whether this exact driver, by path and content, was confirmed.
    pub fn contains(&self, identity: &DriverIdentity) -> io::Result<bool> {
        Ok(self.read()?.driver.iter().any(|entry| entry.is(identity)))
    }

    /// Adds the driver to the list; a list that cannot be read is left as it is.
    pub fn confirm(&self, identity: &DriverIdentity) -> io::Result<()> {
        let mut listing = self.read()?;
        if listing.driver.iter().any(|entry| entry.is(identity)) {
            return Ok(());
        }
        listing.driver.push(Entry {
            path: identity.path.to_string_lossy().into_owned(),
            blake3: identity.blake3.clone(),
        });
        let text = toml::to_string(&listing).expect("a list of text pairs serializes");
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent).map_err(|e| self.failure(e))?;
        }
        let partial = self.file.with_extension("toml.partial");
        std::fs::write(&partial, text)
            .and_then(|()| std::fs::rename(&partial, &self.file))
            .map_err(|e| self.failure(e))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::*;

    fn driver_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn confirm_remembers_a_driver_by_path_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfirmedDrivers::new(dir.path().join("config/drivers.toml"));
        let first =
            DriverIdentity::of(driver_file(dir.path(), "a", b"one").to_str().unwrap(), None)
                .unwrap();
        assert!(!store.contains(&first).unwrap());
        store.confirm(&first).unwrap();
        store.confirm(&first).unwrap();
        assert!(store.contains(&first).unwrap());

        // The same bytes under another name, and another byte under the same
        // name, are drivers nobody confirmed.
        let copy = DriverIdentity::of(driver_file(dir.path(), "b", b"one").to_str().unwrap(), None)
            .unwrap();
        assert_eq!(copy.blake3, first.blake3);
        assert!(!store.contains(&copy).unwrap());
        let changed =
            DriverIdentity::of(driver_file(dir.path(), "a", b"onE").to_str().unwrap(), None)
                .unwrap();
        assert_eq!(changed.path, first.path);
        assert!(!store.contains(&changed).unwrap());

        // Another driver joins the list; the first stays confirmed.
        store.confirm(&copy).unwrap();
        assert!(store.contains(&first).unwrap() && store.contains(&copy).unwrap());
        let text = std::fs::read_to_string(dir.path().join("config/drivers.toml")).unwrap();
        assert_eq!(text.matches("[[driver]]").count(), 2, "{text}");
    }

    #[test]
    fn confirm_store_that_is_not_there_is_empty_and_one_that_is_garbled_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let identity =
            DriverIdentity::of(driver_file(dir.path(), "a", b"one").to_str().unwrap(), None)
                .unwrap();
        let missing = ConfirmedDrivers::new(dir.path().join("none.toml"));
        assert!(!missing.contains(&identity).unwrap());

        let garbled = driver_file(dir.path(), "bad.toml", b"driver = 3");
        let err = ConfirmedDrivers::new(&garbled)
            .contains(&identity)
            .unwrap_err();
        assert!(err.to_string().contains("bad.toml"), "{err}");
        assert!(ConfirmedDrivers::new(&garbled).confirm(&identity).is_err());
        assert_eq!(std::fs::read(&garbled).unwrap(), b"driver = 3");
    }

    #[test]
    fn confirm_resolves_a_relative_command_against_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        let file = driver_file(&dir.path().join("bin"), "drv", b"x");
        let identity = DriverIdentity::of("bin/drv", Some(dir.path())).unwrap();
        assert_eq!(identity.path, std::fs::canonicalize(file).unwrap());
    }

    #[test]
    fn confirm_searches_a_bare_name_through_the_search_path() {
        let dir = tempfile::tempdir().unwrap();
        let (empty, with) = (dir.path().join("empty"), dir.path().join("with"));
        std::fs::create_dir(&empty).unwrap();
        std::fs::create_dir(&with).unwrap();
        let file = driver_file(&with, "drv", b"x");
        let path: OsString = std::env::join_paths([&empty, &with]).unwrap();
        let identity = DriverIdentity::resolve("drv", None, Some(&path)).unwrap();
        assert_eq!(identity.path, std::fs::canonicalize(file).unwrap());
        let err = DriverIdentity::resolve("absent", None, Some(&path)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
