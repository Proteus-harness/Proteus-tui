//! Shows paths relative to the working directory where possible.

use std::borrow::Cow;
use std::path::Path;

pub use opencode_util::path::Flavor;

/// `abbreviateHome`: `~` or `~/…` when `input` is inside `home`, else `input`.
pub fn abbreviate_home(input: &str, home: &str) -> String {
    if home.is_empty() {
        return input.to_owned();
    }
    let flavor = Flavor::of(home);
    let relative = flavor.relative(home, input);
    if relative.is_empty() {
        return "~".to_owned();
    }
    if flavor.outside(&relative) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(relative.len() + 2);
    out.push_str("~/");
    for (index, part) in relative.split(flavor.sep()).enumerate() {
        if index > 0 {
            out.push('/');
        }
        out.push_str(part);
    }
    out
}

/// Common transcript/tool paths need no resolution when they are already relative to an absolute
/// POSIX directory, or are spelled as a child of it. Leave normalization and other path flavors
/// to the regular formatter.
fn posix_child<'a>(input: &'a str, base: &str) -> Option<&'a str> {
    fn clean(path: &str) -> bool {
        path.split('/').all(|part| !matches!(part, "" | "." | ".."))
    }

    let segments = base.strip_prefix('/')?.trim_end_matches('/');
    let child = if input.starts_with('/') {
        let suffix = input.strip_prefix(base.trim_end_matches('/'))?;
        if suffix.is_empty() { suffix } else { suffix.strip_prefix('/')? }
    } else {
        input
    };
    if !segments.is_empty() && !clean(segments) {
        return None;
    }
    let child = child.trim_end_matches('/');
    if child.is_empty() { Some(".") } else { clean(child).then_some(child) }
}

/// `formatPath`: `input` relative to `base` when inside it (`.` for `base` itself), else abbreviated with `home`
/// when given, else absolute.
pub fn format_path(input: &str, base: &str, home: Option<&str>, forward_slashes: bool) -> String {
    if input.is_empty() {
        return String::new();
    }
    let flavor = Flavor::of(base);
    let slashes = |text: String| {
        if forward_slashes && text.contains('\\') { text.replace('\\', "/") } else { text }
    };
    if flavor == Flavor::Posix {
        if Flavor::of(input) == Flavor::Windows {
            return slashes(input.to_owned());
        }
        if let Some(child) = posix_child(input, base) {
            return if forward_slashes { child.replace('\\', "/") } else { child.to_owned() };
        }
    }
    let absolute =
        if flavor.is_absolute(input) { Cow::Borrowed(input) } else { Cow::Owned(flavor.resolve(&[base, input])) };
    let relative = flavor.relative(base, &absolute);
    let formatted = if relative.is_empty() {
        ".".to_owned()
    } else if !flavor.outside(&relative) {
        relative
    } else {
        match home {
            Some(home) if !home.is_empty() => abbreviate_home(&absolute, home),
            _ => absolute.into_owned(),
        }
    };
    slashes(formatted)
}

/// `usePathFormatter().format`: relative to the location's directory, else the working directory, with `~` for
/// the user's home.
pub fn format(input: &str, directory: Option<&str>, cwd: &Path, home: Option<&Path>) -> String {
    let cwd = cwd.to_string_lossy();
    let base = directory.filter(|directory| !directory.is_empty()).unwrap_or(&cwd);
    let home = home.map(Path::to_string_lossy);
    format_path(input, base, home.as_deref(), false)
}

/// `path.relative(from, to)`, by the rules `from` looks like.
pub fn relative(from: &str, to: &str) -> String {
    Flavor::of(from).relative(from, to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_posix_children_are_returned_without_lexical_resolution() {
        for (input, base, expected) in [
            ("src/я.rs", "/work", Some("src/я.rs")),
            ("/work/src/я.rs", "/work/", Some("src/я.rs")),
            ("/work/src/", "/work/", Some("src")),
            ("/work", "/work", Some(".")),
            ("/work/", "/work", Some(".")),
            ("/", "/", Some(".")),
            ("/usr/local", "/", Some("usr/local")),
            ("/worker/file", "/work", None),
            ("../out", "/work", None),
            ("dir//out", "/work", None),
            ("a/./out", "/work", None),
            ("a/../out", "/work", None),
            ("out", "/work/../work", None),
            ("out", "relative/base", None),
        ] {
            assert_eq!(posix_child(input, base), expected, "{input:?} from {base:?}");
        }
    }
}
