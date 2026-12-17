//! Recent models, favorites and variants in `<state>/model.json`. Locked updates preserve unrelated fields.

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::lock;
use crate::storage::write_json_atomic;
use crate::watch::{self, Watch};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Model {
    pub provider_id: String,
    pub model_id: String,
}

impl Model {
    pub fn new(provider_id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self { provider_id: provider_id.into(), model_id: model_id.into() }
    }

    /// `modelPreferenceKey`: `<providerID>/<modelID>`.
    pub fn key(&self) -> String {
        format!("{}/{}", self.provider_id, self.model_id)
    }

    fn into_value(self) -> Value {
        Value::Object(Map::from_iter([
            ("providerID".into(), Value::String(self.provider_id)),
            ("modelID".into(), Value::String(self.model_id)),
        ]))
    }
}

/// `ModelPreference`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preference {
    pub recent: Vec<Model>,
    pub favorite: Vec<Model>,
    /// Variant by model key; `"default"` is kept, since it overrides an agent's configured variant.
    pub variant: IndexMap<String, String>,
}

fn nonempty_pair(first: &str, second: &str) -> bool {
    !first.is_empty() && !second.is_empty()
}

fn models(value: Option<&Value>) -> Vec<Model> {
    let Some(items) = value.and_then(Value::as_array) else { return Vec::new() };
    items
        .iter()
        .filter_map(|item| {
            let item = item.as_object()?;
            let provider = item.get("providerID")?.as_str()?;
            let model = item.get("modelID")?.as_str()?;
            nonempty_pair(provider, model).then(|| Model::new(provider, model))
        })
        .collect()
}

fn variants(value: Option<&Value>) -> IndexMap<String, String> {
    let Some(map) = value.and_then(Value::as_object) else { return IndexMap::new() };
    map.iter()
        .filter_map(|(key, item)| {
            let item = item.as_str()?;
            nonempty_pair(key, item).then(|| (key.clone(), item.to_string()))
        })
        .collect()
}

/// `decodeModelPreference`: the document with sanitized `recent`, `favorite`, and `variant`.
pub fn decode(value: Option<&Value>) -> Map<String, Value> {
    let mut document = value.and_then(Value::as_object).cloned().unwrap_or_default();
    let preference = preference(&document);
    put(&mut document, preference);
    document
}

fn preference(document: &Map<String, Value>) -> Preference {
    Preference {
        recent: models(document.get("recent")),
        favorite: models(document.get("favorite")),
        variant: variants(document.get("variant")),
    }
}

fn put(document: &mut Map<String, Value>, value: Preference) {
    let list = |models: Vec<Model>| {
        Value::Array(
            models
                .into_iter()
                .filter(|model| nonempty_pair(&model.provider_id, &model.model_id))
                .map(Model::into_value)
                .collect(),
        )
    };
    document.insert("recent".into(), list(value.recent));
    document.insert("favorite".into(), list(value.favorite));
    let variant = value
        .variant
        .into_iter()
        .filter(|(key, item)| nonempty_pair(key, item))
        .map(|(key, item)| (key, Value::String(item)))
        .collect();
    document.insert("variant".into(), Value::Object(variant));
}

/// `normalizeModelVariant`: `"default"` means none.
pub fn normalize_variant(value: Option<&str>) -> Option<&str> {
    value.filter(|v| *v != "default")
}

/// `recentModels`: `model` first, without repeats, at most 10.
pub fn recent_models(model: &Model, recent: &[Model]) -> Vec<Model> {
    let mut seen = std::collections::HashSet::new();
    std::iter::once(model).chain(recent).filter(|item| seen.insert(item.key())).take(10).cloned().collect()
}

/// `favoriteModels`.
pub fn favorite_models(model: &Model, favorite: &[Model], enabled: bool) -> Vec<Model> {
    let key = model.key();
    let rest = favorite.iter().filter(|item| item.key() != key).cloned();
    if enabled { std::iter::once(model.clone()).chain(rest).collect() } else { rest.collect() }
}

/// `cycleModelVariant`: the next named variant, or `None` after the last.
pub fn cycle_variant(current: Option<&str>, variants: &[&str]) -> Option<String> {
    let named: Vec<&str> = variants.iter().copied().filter(|v| *v != "default").collect();
    let first = *named.first()?;
    let Some(value) = normalize_variant(current) else { return Some(first.to_string()) };
    let index = named.iter().position(|v| *v == value)?;
    named.get(index + 1).map(|v| v.to_string())
}

/// `createModelPreferenceRepository(<state>/model.json)`.
#[derive(Clone, Debug)]
pub struct ModelPreferences {
    file: PathBuf,
    locks: PathBuf,
    lock: lock::Options,
}

impl ModelPreferences {
    pub fn new(state: &Path) -> Self {
        Self { file: state.join("model.json"), locks: state.join("locks"), lock: lock::Options::default() }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn load(&self) -> Preference {
        preference(&self.read())
    }

    pub fn add_recent(&self, model: &Model) -> Result<(), lock::Error> {
        self.update(|current| current.recent = recent_models(model, &current.recent))
    }

    /// `setFavorite`.
    pub fn set_favorite(&self, model: &Model, enabled: bool) -> Result<(), lock::Error> {
        self.update(|current| current.favorite = favorite_models(model, &current.favorite, enabled))
    }

    /// `resolveVariant`.
    pub fn resolve_variant(&self, model: &Model) -> Option<String> {
        let variant = self.load().variant.shift_remove(&model.key());
        normalize_variant(variant.as_deref()).map(str::to_string)
    }

    /// `saveVariant`: `None` saves `"default"`.
    pub fn save_variant(&self, model: &Model, value: Option<&str>) -> Result<(), lock::Error> {
        self.update(|current| {
            let next = normalize_variant(value).unwrap_or("default");
            current.variant.insert(model.key(), next.to_string());
        })
    }

    /// Calls `on_change` after `model.json` (or a temporary file of it) changes, debounced by 50 ms.
    pub fn watch(&self, on_change: impl FnMut() + Send + 'static) -> Option<Watch> {
        let name = self.file.file_name()?.to_string_lossy().into_owned();
        let dir = self.file.parent()?;
        let filter = move |changed: &std::ffi::OsStr| {
            let changed = changed.to_string_lossy();
            changed == name || changed.starts_with(&format!("{name}."))
        };
        watch::watch(dir, filter, watch::DEBOUNCE, on_change)
    }

    fn read(&self) -> Map<String, Value> {
        match crate::read_lossy(&self.file).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
            Some(Value::Object(document)) => document,
            _ => Map::new(),
        }
    }

    fn update(&self, change: impl FnOnce(&mut Preference)) -> Result<(), lock::Error> {
        lock::with_lock(&self.locks, &self.file.to_string_lossy(), &self.lock, || {
            let mut document = self.read();
            let mut current = preference(&document);
            change(&mut current);
            // Keep unrelated keys and sanitize the final typed values before writing.
            put(&mut document, current);
            write_json_atomic(&self.file, &Value::Object(document))
        })?
        .map_err(lock::Error::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_variants_like_typescript() {
        let variants = ["default", "low", "high"];
        assert_eq!(cycle_variant(None, &variants).as_deref(), Some("low"));
        assert_eq!(cycle_variant(Some("low"), &variants).as_deref(), Some("high"));
        assert_eq!(cycle_variant(Some("high"), &variants), None);
        assert_eq!(cycle_variant(Some("gone"), &variants), None);
        assert_eq!(cycle_variant(None, &["default"]), None);
    }

    #[test]
    fn an_empty_variant_is_dropped_as_typescript_drops_it() {
        let state = opencode_util::temp::tempdir().unwrap();
        let prefs = ModelPreferences::new(state.path());
        prefs.save_variant(&Model::new("p", "a"), Some("high")).unwrap();
        prefs.save_variant(&Model::new("p", "a"), Some("")).unwrap();
        assert_eq!(std::fs::read_to_string(prefs.path()).unwrap(), r#"{"recent":[],"favorite":[],"variant":{}}"#);
    }
}
