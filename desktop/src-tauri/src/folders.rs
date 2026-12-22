//! Desktop-authorized locations for new Studio syncs. The first is the default.
//! Paths stay on the desktop. The plugin sees only names and opaque IDs, which
//! are stable across reordering and restarts and never used as path components.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{HostError, HostResult};

#[derive(Debug, Serialize)]
pub(crate) struct Folder {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) available: bool,
}

pub(crate) fn id(path: &Path) -> String {
    let hash = Sha256::digest(path.as_os_str().as_encoded_bytes());
    format!("{hash:x}")[..32].to_owned()
}

/// The picker stores the canonical path. A later symlink replacement is not
/// authorization for a different directory, even after the host restarts.
pub(crate) fn available(path: &Path) -> bool {
    path.is_absolute() && path.is_dir() && fs::canonicalize(path).is_ok_and(|real| real == path)
}

fn label(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Drive");
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    if clean.trim().is_empty() {
        "Folder".to_string()
    } else {
        clean
    }
}

pub(crate) fn describe(paths: &[PathBuf]) -> Vec<Folder> {
    let names: Vec<_> = paths.iter().map(|p| label(p)).collect();
    paths
        .iter()
        .zip(&names)
        .map(|(path, name)| {
            let id = id(path);
            // Use the same short disambiguator on both surfaces without exposing
            // parent directories or making the name depend on list order.
            let name = if names.iter().filter(|other| *other == name).nth(1).is_some() {
                format!("{} · {name}", &id[..6])
            } else {
                name.clone()
            };
            Folder {
                id,
                name,
                path: path.clone(),
                available: available(path),
            }
        })
        .collect()
}

pub(crate) fn read(document: &Map<String, Value>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let saved = document
        .get("projectFolders")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    // A single-folder installation needs no migration dialog.
    for raw in document
        .get("projectsRoot")
        .and_then(Value::as_str)
        .into_iter()
        .chain(saved)
    {
        let path = PathBuf::from(raw);
        if path.is_absolute() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

pub(crate) fn patch(paths: &[PathBuf]) -> Map<String, Value> {
    Map::from_iter([
        ("projectsRoot".into(), json!(paths.first())),
        ("projectFolders".into(), json!(paths)),
    ])
}

pub(crate) enum Change {
    Add(PathBuf),
    Remove(String),
    MakeDefault(String),
}

pub(crate) fn find(paths: &[PathBuf], folder_id: &str) -> HostResult<usize> {
    paths
        .iter()
        .position(|p| id(p) == folder_id)
        .ok_or_else(|| HostError::invalid_argument("This folder is no longer in Settings."))
}

pub(crate) fn apply(paths: &mut Vec<PathBuf>, change: Change) -> HostResult<()> {
    match change {
        Change::Add(path) => {
            if !available(&path) || path.to_str().is_none() {
                return Err(HostError::invalid_argument(
                    "Choose an accessible project folder.",
                ));
            }
            if paths.contains(&path) {
                return Err(HostError::invalid_argument(
                    "This folder is already in the list.",
                ));
            }
            paths.push(path);
        }
        Change::Remove(folder_id) => {
            paths.remove(find(paths, &folder_id)?);
        }
        Change::MakeDefault(folder_id) => {
            let index = find(paths, &folder_id)?;
            if !available(&paths[index]) {
                return Err(HostError::unavailable("This folder is unavailable."));
            }
            paths[..=index].rotate_right(1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_add_change_default_remove_and_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().canonicalize().unwrap();
        let b = a.join("Team-Projects");
        fs::create_dir(&b).unwrap();
        let legacy = Map::from_iter([("projectsRoot".into(), json!(a))]);
        let mut roots = read(&legacy);
        assert_eq!(roots, [a.clone()]);
        apply(&mut roots, Change::Add(b.clone())).unwrap();
        assert!(apply(&mut roots, Change::Add(b.clone())).is_err());
        assert_eq!(read(&patch(&roots)), [a.clone(), b.clone()]);
        assert!(apply(&mut roots, Change::Remove("../".into())).is_err());
        apply(&mut roots, Change::MakeDefault(id(&b))).unwrap();
        assert_eq!(patch(&roots)["projectsRoot"], json!(b));
        assert_eq!(read(&patch(&roots)), [b.clone(), a.clone()]);
        apply(&mut roots, Change::Remove(id(&b))).unwrap();
        assert!(b.is_dir());
        assert_eq!(read(&patch(&roots)), [a.clone()]);
        apply(&mut roots, Change::Remove(id(&a))).unwrap();
        assert!(read(&patch(&roots)).is_empty());
        assert_eq!(patch(&roots)["projectsRoot"], Value::Null);
    }

    #[test]
    fn missing_and_duplicate_folders_remain_identifiable() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let a = base.join("one/Work");
        let b = base.join("two/Work");
        fs::create_dir_all(&b).unwrap();
        let mut roots = vec![a.clone(), b.clone()];
        let list = describe(&roots);
        assert!(!list[0].available && list[1].available);
        assert_ne!(list[0].name, list[1].name);
        assert!(apply(&mut roots, Change::MakeDefault(id(&a))).is_err());
        apply(&mut roots, Change::MakeDefault(id(&b))).unwrap();
        assert_eq!(list[1].name, describe(&roots)[0].name);
        assert_eq!(list[1].id, describe(&roots)[0].id);
    }
}
