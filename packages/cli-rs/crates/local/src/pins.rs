//! Changes to `<state>/session.json` reread the file under its lock so concurrent pins and unrelated fields survive.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::lock;
use crate::storage::write_json_atomic;

pub fn file(state: &Path) -> PathBuf {
    state.join("session.json")
}

/// The pinned session IDs, oldest pin first; none when the file is missing or broken.
pub fn load(state: &Path) -> Vec<String> {
    into_pins(read(&file(state)))
}

/// Adds `id` at the end, or with `pinned: false` removes it, and returns the list written.
pub fn set(state: &Path, id: &str, pinned: bool) -> Result<Vec<String>, lock::Error> {
    let file = file(state);
    lock::with_lock(&state.join("locks"), &file.to_string_lossy(), &lock::Options::default(), || {
        let mut document = read(&file);
        let present = document["pinned"].as_array().is_some_and(|pins| pins.iter().any(|pin| pin.as_str() == Some(id)));
        if present != pinned {
            let entry = &mut document["pinned"];
            if let Value::Array(pins) = entry {
                pins.retain(|pin| pin.as_str().is_some_and(|pin| pinned || pin != id));
                if pinned {
                    pins.push(Value::String(id.to_owned()));
                }
            } else {
                *entry = Value::Array(vec![Value::String(id.to_owned())]);
            }
            write_json_atomic(&file, &document)?;
        }
        Ok(into_pins(document))
    })?
    .map_err(lock::Error::Io)
}

fn read(file: &Path) -> Value {
    crate::read_lossy(file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()))
}

fn into_pins(mut document: Value) -> Vec<String> {
    let Some(Value::Array(pins)) = document.get_mut("pinned").map(Value::take) else { return Vec::new() };
    let mut names = Vec::new();
    for pin in pins {
        if let Value::String(name) = pin {
            names.push(name);
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn changes_keep_pins_and_fields_written_since() {
        let state = opencode_util::temp::tempdir().unwrap();
        assert_eq!(set(state.path(), "a", true).unwrap(), ["a"]);
        // Another client pins `b` and adds a field after this one read the file.
        fs::write(file(state.path()), r#"{"pinned":["a","b"],"other":1}"#).unwrap();
        assert_eq!(set(state.path(), "c", true).unwrap(), ["a", "b", "c"]);
        assert_eq!(set(state.path(), "a", false).unwrap(), ["b", "c"]);
        assert_eq!(set(state.path(), "a", false).unwrap(), ["b", "c"]);
        assert_eq!(fs::read_to_string(file(state.path())).unwrap(), r#"{"pinned":["b","c"],"other":1}"#);
        assert_eq!(load(state.path()), ["b", "c"]);
        let leftovers: Vec<_> = fs::read_dir(state.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn concurrent_changes_lose_nothing() {
        let state = opencode_util::temp::tempdir().unwrap();
        let threads: Vec<_> = (0..4)
            .map(|n| {
                let state = state.path().to_owned();
                std::thread::spawn(move || {
                    for i in 0..5 {
                        set(&state, &format!("{n}-{i}"), true).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(load(state.path()).len(), 20);
    }
}
