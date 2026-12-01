use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::store::write_json;

fn file(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

pub fn save<T: Serialize>(dir: &Path, key: &str, value: &T) -> Result<()> {
    write_json(&file(dir, key), value)
}

pub fn load<T: DeserializeOwned>(dir: &Path, key: &str) -> Option<T> {
    let text = std::fs::read_to_string(file(dir, key)).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_value_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("provider");

        save(&cache, "issues", &vec![1, 2, 3]).unwrap();

        assert_eq!(load::<Vec<u32>>(&cache, "issues"), Some(vec![1, 2, 3]));
        assert!(cache.join("issues.json").exists());
    }

    #[test]
    fn a_missing_file_loads_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load::<Vec<u32>>(dir.path(), "issues"), None);
    }

    #[test]
    fn a_broken_file_loads_none() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("issues.json"), "{ broken").unwrap();

        assert_eq!(load::<Vec<u32>>(dir.path(), "issues"), None);
    }
}
