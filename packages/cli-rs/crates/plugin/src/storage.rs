//! An undotted key keeps its TS name `plugin.{id}.{key}`. Dotted keys use `..` as the separator so
//! `(acme.cloud, token)` and `(acme, cloud.token)` cannot collide. A dotted key's TS name is not read: it is also
//! another plugin's undotted key's name.

use std::io::{self, Write};

use serde::Serializer as _;
use serde_json::{Map, Value};

use crate::Host;

pub const KEYS: usize = 128;
pub const VALUE_BYTES: usize = 256 << 10;

/// The name of plugin `id`'s key `key`, or why the pair has none.
pub(crate) fn name(id: &str, key: &str) -> Result<String, String> {
    if !part(id) {
        return Err(format!("plugin ID {id:?} cannot name storage"));
    }
    if !part(key) {
        return Err(format!("storage key {key:?} is not letters, digits, '.', '_' and '-' between them"));
    }
    match key.contains('.') {
        false => Ok(format!("plugin.{id}.{key}")),
        true => Ok(format!("plugin.{id}..{key}")),
    }
}

/// Whether `text` is an ID or a key the names keep apart.
fn part(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|char| char.is_ascii_alphanumeric() || matches!(char, '.' | '_' | '-'))
        && !text.starts_with('.')
        && !text.ends_with('.')
        && !text.contains("..")
}

/// Declares `key` among `keys`, a plugin's, within [`KEYS`].
pub(crate) fn declare(keys: &mut Vec<String>, key: &str) -> Result<(), String> {
    if keys.iter().any(|known| known == key) {
        return Ok(());
    }
    if keys.len() >= KEYS {
        return Err(format!("a plugin declares {KEYS} storage keys at most"));
    }
    keys.push(key.to_owned());
    Ok(())
}

/// Refuses a merge of `fields` into what `name` holds when the value it makes is past [`VALUE_BYTES`]: the fields
/// over the stored object, as the host merges them (a value that is no object is replaced by the fields). A merge
/// that replaces a field with one of its size keeps the value's size, so it stays legal.
pub(crate) fn bounded_merge(
    host: &dyn Host,
    name: &str,
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let previous = host.storage_read(name).and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default();
    bounded(merged_bytes(&previous, fields)?)
}

// The host still owns the write under its storage lock. Here we only need
// the exact compact length of the overlay, without cloning or buffering it.
fn merged_bytes(previous: &Map<String, Value>, fields: &Map<String, Value>) -> Result<usize, String> {
    #[derive(Default)]
    struct Count(usize);

    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.checked_add(bytes.len()).ok_or_else(|| io::Error::other("merge size overflow"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let entries = previous
        .iter()
        .map(|(key, old)| (key, fields.get(key).unwrap_or(old)))
        .chain(fields.iter().filter(|(key, _)| !previous.contains_key(*key)));
    let mut count = Count::default();
    serde_json::Serializer::new(&mut count).collect_map(entries).map_err(|error| error.to_string())?;
    Ok(count.0)
}

pub(crate) fn merged(
    previous: Option<String>,
    fields: impl IntoIterator<Item = (String, serde_json::Value)>,
) -> String {
    let mut object: serde_json::Map<_, _> =
        previous.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default();
    object.extend(fields);
    serde_json::Value::Object(object).to_string()
}

/// Refuses a value of `bytes` JSON bytes past [`VALUE_BYTES`].
pub(crate) fn bounded(bytes: usize) -> Result<(), String> {
    match bytes <= VALUE_BYTES {
        true => Ok(()),
        false => Err(format!("a stored value of {bytes} bytes, past {VALUE_BYTES}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_counts_the_same_bytes_as_the_owned_merge() {
        for previous in [None, Some("[]"), Some("false"), Some("{"), Some(r#"{"z":99,"текст":"старый","a":-0.0}"#)] {
            for fields in [
                serde_json::json!({}),
                serde_json::json!({"z": {"escaped": "\\t\t\n\u{0000}", "float": 1.2345}, "🌿": ["ё",true,null]}),
                serde_json::json!({"текст": "new", "a": false, "new": "\\\""}),
            ] {
                let fields = fields.as_object().unwrap();
                let own = previous.map(str::to_owned);
                let expected = merged(own.clone(), fields.clone()).len();
                let old = own.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
                assert_eq!(merged_bytes(&old, fields), Ok(expected));
            }
        }
        for size in [VALUE_BYTES - 1, VALUE_BYTES, VALUE_BYTES + 1, 4 * VALUE_BYTES] {
            let fields = serde_json::json!({"x": "a".repeat(size - 8)});
            let fields = fields.as_object().unwrap();
            let expected = merged(None, fields.clone()).len();
            assert_eq!(expected, size, "compact object adds eight bytes");
            assert_eq!(merged_bytes(&Map::new(), fields).and_then(bounded), bounded(expected));
        }
    }

    #[test]
    fn what_a_plugin_keeps_is_bounded() {
        let mut keys = Vec::new();
        for index in 0..KEYS {
            declare(&mut keys, &format!("k{index}")).unwrap();
        }
        declare(&mut keys, "k0").unwrap();
        assert!(declare(&mut keys, "one-more").is_err());
        assert_eq!(keys.len(), KEYS);
        assert!(bounded(VALUE_BYTES).is_ok() && bounded(VALUE_BYTES + 1).is_err());
    }
}
