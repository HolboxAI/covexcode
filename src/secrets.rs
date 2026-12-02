/*---------------------------------------------------------------------------------------------
 *  Copyright (c) HolboxAI. Licensed under the MIT License.
 *--------------------------------------------------------------------------------------------*/

//! Per-project environment secrets for `deploy_backend`.
//!
//! Stored locally at `<config dir>/secrets.json`, keyed by the project's
//! canonical path. Values are never printed by the CLI and never written into
//! the project tree; `deploy_backend` attaches them to the deploy payload, and
//! the hosting control plane injects them into the server's environment.
//!
//! At rest the file is owner-only (0600) on Unix. It is deliberately not
//! encrypted here: the same machine already holds `config.toml` with the
//! user's model API key, and a local key protecting this file would have to
//! live on the same disk. The property provided is that secrets do not enter
//! git, the model's context, or the uploaded file set.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_VALUE_LEN: usize = 8192;
const MAX_NAME_LEN: usize = 64;

/// Names the hosting platform owns. A project cannot override them.
const RESERVED: &[&str] = &["PORT", "DATABASE_URL", "PATH", "HOME"];

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default = "store_version")]
    version: u32,
    #[serde(default)]
    projects: BTreeMap<String, BTreeMap<String, String>>,
}

fn store_version() -> u32 {
    1
}

fn store_path() -> Option<PathBuf> {
    Some(crate::config::Config::config_dir().join("secrets.json"))
}

fn project_key(project: &Path) -> Result<String, String> {
    let canonical = project
        .canonicalize()
        .map_err(|e| format!("{} is unusable as a project directory: {e}", project.display()))?;
    if !canonical.is_dir() {
        return Err(format!("{} is not a directory", canonical.display()));
    }
    Ok(canonical.to_string_lossy().into_owned())
}

fn load() -> Result<Store, String> {
    let Some(path) = store_path() else {
        return Ok(Store::default());
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Store::default()),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Store::default());
    }
    let mut store: Store = serde_json::from_str(&text)
        .map_err(|e| format!("{} is not valid secrets JSON: {e}", path.display()))?;
    if store.version == 0 {
        store.version = 1;
    }
    Ok(store)
}

fn save(store: &Store) -> Result<(), String> {
    let Some(path) = store_path() else {
        return Err("no home directory to store secrets in".to_string());
    };
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no containing directory", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("could not create {}: {e}", parent.display()))?;

    let data = serde_json::to_string_pretty(store)
        .map_err(|e| format!("could not serialize secrets: {e}"))?;
    let tmp = path.with_extension("json.tmp");

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
        file.write_all(data.as_bytes())
            .map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, data).map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    }

    fs::rename(&tmp, &path)
        .map_err(|e| format!("could not replace {}: {e}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// A name the platform accepts. Kept identical to the control-plane validator.
pub fn validate_key(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_NAME_LEN {
        return Err(format!("a secret name must be 1-{MAX_NAME_LEN} characters"));
    }
    let first = trimmed.chars().next().unwrap_or(' ');
    if !(first.is_ascii_uppercase() || first == '_') {
        return Err(format!("'{trimmed}' must start with A-Z or _"));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!("'{trimmed}' may only contain A-Z, 0-9 and _"));
    }
    if RESERVED.contains(&trimmed) {
        return Err(format!(
            "'{trimmed}' is set by the hosting platform and cannot be overridden"
        ));
    }
    if trimmed.starts_with("BOXCODE_") {
        return Err("names starting with BOXCODE_ are reserved".to_string());
    }
    Ok(())
}

fn validate_value(value: &str) -> Result<(), String> {
    if value.len() > MAX_VALUE_LEN {
        return Err(format!(
            "a secret value must be at most {MAX_VALUE_LEN} bytes"
        ));
    }
    if value.contains('\0') {
        return Err("a secret value cannot contain a NUL byte".to_string());
    }
    Ok(())
}

/// The environment variables set for this project. Never printed.
pub fn env_for(project: &Path) -> Result<BTreeMap<String, String>, String> {
    let key = project_key(project)?;
    Ok(load()?.projects.get(&key).cloned().unwrap_or_default())
}

/// Names only, sorted. Values are deliberately not returned.
pub fn list(project: &Path) -> Result<BTreeSet<String>, String> {
    let key = project_key(project)?;
    Ok(load()?
        .projects
        .get(&key)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default())
}

pub fn set(project: &Path, name: &str, value: &str) -> Result<(), String> {
    let name = name.trim();
    validate_key(name)?;
    validate_value(value)?;
    let key = project_key(project)?;
    let mut store = load()?;
    store
        .projects
        .entry(key)
        .or_default()
        .insert(name.to_string(), value.to_string());
    save(&store)
}

/// Remove one name. Returns whether it existed.
pub fn remove(project: &Path, name: &str) -> Result<bool, String> {
    let name = name.trim();
    let key = project_key(project)?;
    let mut store = load()?;
    let removed = store
        .projects
        .get_mut(&key)
        .and_then(|map| map.remove(name))
        .is_some();
    if store.projects.get(&key).is_some_and(|map| map.is_empty()) {
        store.projects.remove(&key);
    }
    if removed {
        save(&store)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::with_isolated_home;

    #[test]
    fn set_list_and_env_round_trip() {
        with_isolated_home(|| {
            let dir = tempfile::tempdir().unwrap();
            set(dir.path(), "API_KEY", "s3cret").unwrap();
            assert_eq!(
                list(dir.path()).unwrap().into_iter().collect::<Vec<_>>(),
                vec!["API_KEY".to_string()]
            );
            assert_eq!(
                env_for(dir.path()).unwrap().get("API_KEY").map(String::as_str),
                Some("s3cret")
            );
            assert!(remove(dir.path(), "API_KEY").unwrap());
            assert!(env_for(dir.path()).unwrap().is_empty());
        });
    }

    #[test]
    fn reserved_and_invalid_names_are_refused() {
        with_isolated_home(|| {
            let dir = tempfile::tempdir().unwrap();
            for name in ["PORT", "DATABASE_URL", "PATH", "HOME", "BOXCODE_APP_ENV"] {
                assert!(validate_key(name).is_err(), "{name} must be reserved");
                assert!(set(dir.path(), name, "x").is_err());
            }
            for name in ["", "lower", "has-dash", "1LEADING", "has space"] {
                assert!(validate_key(name).is_err(), "{name} must be invalid");
            }
            assert!(validate_key("API_KEY_2").is_ok());
        });
    }

    #[test]
    fn values_are_scoped_to_the_canonical_project() {
        with_isolated_home(|| {
            let a = tempfile::tempdir().unwrap();
            let b = tempfile::tempdir().unwrap();
            set(a.path(), "TOKEN", "one").unwrap();
            assert!(env_for(b.path()).unwrap().is_empty());
            assert_eq!(
                env_for(a.path()).unwrap().get("TOKEN").map(String::as_str),
                Some("one")
            );
        });
    }

    #[test]
    fn overwriting_replaces_the_value() {
        with_isolated_home(|| {
            let dir = tempfile::tempdir().unwrap();
            set(dir.path(), "TOKEN", "one").unwrap();
            set(dir.path(), "TOKEN", "two").unwrap();
            assert_eq!(
                env_for(dir.path()).unwrap().get("TOKEN").map(String::as_str),
                Some("two")
            );
        });
    }
}
