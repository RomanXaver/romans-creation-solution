use std::fs::ReadDir;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::model::AppState;

pub const TEMP_SUFFIX: &str = ".rcs-tmp";

pub fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

pub fn read_dir_optional(dir: &Path) -> Result<Option<ReadDir>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => Ok(Some(entries)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", dir.display())),
    }
}

pub fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("delete {}", path.display()))
        }
        _ => Ok(()),
    }
}

pub fn load(path: &Path) -> Result<AppState> {
    let Some(text) = read_optional(path)? else {
        return Ok(AppState::default());
    };
    match serde_json::from_str(&text) {
        Ok(state) => Ok(state),
        Err(error) => {
            let mut bad = path.as_os_str().to_owned();
            bad.push(".bad");
            log::warn!(
                "{} is damaged ({error}), moving it to {} and starting empty",
                path.display(),
                Path::new(&bad).display()
            );
            std::fs::rename(path, &bad)
                .with_context(|| format!("rename {} aside", path.display()))?;
            Ok(AppState::default())
        }
    }
}

pub fn save(path: &Path, state: &AppState) -> Result<()> {
    write_json(path, state)
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut temp_name = path.as_os_str().to_owned();
    temp_name.push(TEMP_SUFFIX);
    let temp = Path::new(&temp_name);
    std::fs::write(temp, bytes).with_context(|| format!("write {}", temp.display()))?;
    std::fs::rename(temp, path).with_context(|| format!("rename to {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WindowGeometry;

    fn sample() -> AppState {
        AppState {
            version: 1,
            window: Some(WindowGeometry {
                x: 1.0,
                y: 2.0,
                width: 800.0,
                height: 600.0,
            }),
            ..AppState::default()
        }
    }

    #[test]
    fn saved_state_loads_back_equal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/dir/state.json");
        save(&path, &sample()).unwrap();
        assert_eq!(load(&path).unwrap(), sample());
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn a_corrupt_file_is_moved_aside_and_loads_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let bad = dir.path().join("state.json.bad");
        std::fs::write(&bad, "older").unwrap();
        std::fs::write(&path, "{ not json").unwrap();

        let state = load(&path).unwrap();

        assert_eq!(state, AppState::default());
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(bad).unwrap(), "{ not json");
    }

    #[test]
    fn missing_file_loads_default() {
        let dir = tempfile::tempdir().unwrap();
        let state = load(&dir.path().join("none.json")).unwrap();
        assert_eq!(state, AppState::default());
    }
}
