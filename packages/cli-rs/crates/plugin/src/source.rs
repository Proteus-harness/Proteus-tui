//! Read and classify legacy `plugin.toml` entries without running external plugins.

use std::collections::BTreeMap;
use std::path::Path;

/// A script plugin's manifest file.
pub const MANIFEST: &str = "plugin.toml";

/// The most a plugin's sources may hold.
pub const SOURCES: u64 = 1 << 20;

/// How deep a plugin's modules may nest in directories.
const DEPTH: usize = 8;

/// Whether `dir` holds a `plugin.toml`.
pub fn is_plugin(dir: &Path) -> bool {
    dir.join(MANIFEST).is_file()
}

/// Which carrier a `plugin.toml` directory targets, chosen by its `entry` extension or default entry file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Carrier {
    Luau,
    Script,
}

/// Picks the carrier for a directory holding `plugin.toml`:
/// - An explicit `entry = "..."` ending in `.luau` selects [`Carrier::Luau`]; anything else selects [`Carrier::Script`].
/// - Without `entry`, `init.js` or `init.ts` wins over `init.luau`; [`Manifest::parse`] then refuses a `.ts` one.
pub fn carrier(dir: &Path) -> Option<Carrier> {
    let manifest = dir.join(MANIFEST);
    if !manifest.is_file() {
        return None;
    }
    if let Ok(text) = std::fs::read_to_string(&manifest)
        && let Some(entry) = manifest_entry(&text)
    {
        return Some(if entry.ends_with(".luau") { Carrier::Luau } else { Carrier::Script });
    }
    if dir.join("init.ts").is_file() || dir.join("init.js").is_file() {
        return Some(Carrier::Script);
    }
    if dir.join("init.luau").is_file() {
        return Some(Carrier::Luau);
    }
    Some(Carrier::Script)
}

fn manifest_entry(text: &str) -> Option<&str> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        if key.trim() != "entry" {
            continue;
        }
        return value.trim().strip_prefix('"').and_then(|v| v.strip_suffix('"'));
    }
    None
}

/// A script plugin's files, read once: `plugin.toml`, its `.js` sources, and any `.ts` left so the refusal can name
/// it, by path with `/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    pub(crate) files: BTreeMap<String, Vec<u8>>,
}

impl Sources {
    /// Reads the plugin in `dir`: at most [`SOURCES`] bytes, [`DEPTH`] directories deep, skipping hidden entries.
    /// Symlinks must resolve inside `dir` (`dir` itself may be a link).
    pub fn read(dir: &Path) -> Result<Self, String> {
        let root = std::fs::canonicalize(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        let mut sources = Self::default();
        let mut total = 0;
        read_dir(&root, &root, "", &mut sources.files, &mut total, 0)?;
        Ok(sources)
    }

    pub fn from_files<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let files = files.into_iter().map(|(path, text)| (path.to_owned(), text.as_bytes().to_vec())).collect();
        Self { files }
    }

    pub fn files(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.files.iter().map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
    }

    pub fn text(&self, path: &str) -> Result<&str, String> {
        let bytes = self.files.get(path).ok_or_else(|| format!("the plugin has no {path}"))?;
        std::str::from_utf8(bytes).map_err(|_| format!("{path} is not UTF-8"))
    }
}

fn read_dir(
    root: &Path,
    dir: &Path,
    relative: &str,
    files: &mut BTreeMap<String, Vec<u8>>,
    total: &mut u64,
    depth: usize,
) -> Result<(), String> {
    if depth > DEPTH {
        return Err(format!("{}: nested deeper than {DEPTH} directories", dir.display()));
    }
    let error = |error: std::io::Error| format!("{}: {error}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(error)? {
        let entry = entry.map_err(error)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = format!("{relative}{name}");
        let real = std::fs::canonicalize(entry.path()).map_err(error)?;
        if !real.starts_with(root) {
            return Err(format!(
                "{}: a link out of the plugin directory, to {}",
                entry.path().display(),
                real.display()
            ));
        }
        let metadata = std::fs::metadata(&real).map_err(error)?;
        if metadata.is_dir() {
            read_dir(root, &real, &format!("{path}/"), files, total, depth + 1)?;
            continue;
        }
        let kept = path == MANIFEST || ((name.ends_with(".ts") || name.ends_with(".js")) && !name.ends_with(".d.ts"));
        if !kept {
            continue;
        }
        *total += metadata.len();
        if *total > SOURCES {
            return Err(format!("{}: sources larger than {} MiB", dir.display(), SOURCES >> 20));
        }
        files.insert(path, std::fs::read(&real).map_err(error)?);
    }
    Ok(())
}

/// What a script plugin is refused with when it names TypeScript: script plugins are JavaScript, so `path` is
/// renamed to the `.js` module the carrier compiles.
pub(crate) fn javascript_only(path: &str) -> String {
    let js = path.strip_suffix(".ts").unwrap_or(path);
    format!("script plugins are JavaScript: rename {path} to {js}.js and remove its types")
}

/// Flat `key = "string"` manifest parsed from `plugin.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub id: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub description: Option<String>,
    pub entry: String,
}

impl Manifest {
    /// Parses `plugin.toml` from `sources`, defaulting `entry` to `init.js`. Script plugins are JavaScript: a `.ts` entry
    /// is refused, naming the `.js` to rename it to.
    pub fn parse(sources: &Sources) -> Result<Self, String> {
        let mut fields = BTreeMap::new();
        for (number, line) in sources.text(MANIFEST)?.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let unsupported = || format!("plugin.toml:{}: only `key = \"string\"` lines are read", number + 1);
            let (key, value) = line.split_once('=').ok_or_else(unsupported)?;
            let value = value.trim().strip_prefix('"').and_then(|v| v.strip_suffix('"')).ok_or_else(unsupported)?;
            if value.contains(['"', '\\']) {
                return Err(unsupported());
            }
            fields.insert(key.trim().to_owned(), value.to_owned());
        }
        let id = fields.remove("id").filter(|id| !id.is_empty()).ok_or("plugin.toml names no id")?;
        if let Some(contract) = fields.get("contract").filter(|c| c.split('.').next() != Some("2")) {
            return Err(format!("plugin.toml asks for contract {contract}; this opencode-native serves 2.x"));
        }
        // `init.js` is the entry; `init.ts` is only selected so the refusal below can name it.
        let default =
            if sources.text("init.js").is_ok() || sources.text("init.ts").is_err() { "init.js" } else { "init.ts" };
        let entry = fields.remove("entry").unwrap_or_else(|| default.to_owned());
        if entry.ends_with(".d.ts") {
            return Err(format!("plugin.toml's entry {entry:?} is a declaration file, not a script entry"));
        }
        if entry.split('/').any(|part| part.is_empty() || part == "..")
            || !(entry.ends_with(".js") || entry.ends_with(".ts"))
        {
            return Err(format!("plugin.toml's entry {entry:?} is not a .js file of the plugin"));
        }
        if entry.ends_with(".ts") {
            return Err(javascript_only(&entry));
        }
        Ok(Self {
            id,
            name: fields.remove("name"),
            version: fields.remove("version"),
            description: fields.remove("description"),
            entry,
        })
    }
}
