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
    let known = if flavor == Flavor::Posix && input.starts_with('/') {
        match posix_relation(input, home) {
            Some(PosixRelation::Child(child)) => Some(child),
            Some(PosixRelation::Outside) => return input.to_owned(),
            None => None,
        }
    } else {
        None
    };
    let relative = known.map_or_else(|| Cow::Owned(flavor.relative(home, input)), Cow::Borrowed);
    if relative.is_empty() {
        return "~".to_owned();
    }
    if flavor.outside(&relative) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(relative.len() + 2);
    out.push_str("~/");
    if flavor == Flavor::Posix {
        out.push_str(&relative);
    } else {
        for (index, part) in relative.split(flavor.sep()).enumerate() {
            if index > 0 {
                out.push('/');
            }
            out.push_str(part);
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum PosixRelation<'a> {
    Child(&'a str),
    Outside,
}

/// Recognize display-only POSIX relations without assembling a relative path.
/// Unsettled separators and dot segments still use the normal formatter.
fn posix_relation<'a>(input: &'a str, base: &str) -> Option<PosixRelation<'a>> {
    fn clean(path: &str) -> bool {
        path.is_empty() || path.split('/').all(|part| !matches!(part, "" | "." | ".."))
    }

    let base = base.strip_prefix('/')?.trim_end_matches('/');
    if !clean(base) {
        return None;
    }
    let child = if let Some(input) = input.strip_prefix('/') {
        let input = input.trim_end_matches('/');
        if base.is_empty() {
            input
        } else if let Some(child) = input
            .strip_prefix(base)
            .and_then(|suffix| if suffix.is_empty() { Some(suffix) } else { suffix.strip_prefix('/') })
        {
            child
        } else {
            return clean(input).then_some(PosixRelation::Outside);
        }
    } else {
        input.trim_end_matches('/')
    };
    clean(child).then_some(PosixRelation::Child(child))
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
        match posix_relation(input, base) {
            Some(PosixRelation::Child(child)) => {
                let child = if child.is_empty() { "." } else { child };
                return if forward_slashes { child.replace('\\', "/") } else { child.to_owned() };
            }
            Some(PosixRelation::Outside) => {
                return slashes(
                    home.filter(|home| !home.is_empty())
                        .map_or_else(|| input.to_owned(), |home| abbreviate_home(input, home)),
                );
            }
            None => {}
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
    fn outside_posix_labels_keep_home_prefix_and_unsettled_paths() {
        assert_eq!(posix_relation("/worktree/file", "/work"), Some(PosixRelation::Outside));
        assert_eq!(posix_relation("/worktree/../work/file", "/work"), None);
        assert_eq!(format_path("/worktree/../work/file", "/work", None, false), "file");
        assert_eq!(format_path("/var//data/", "/work", None, false), "/var//data/");
        assert_eq!(format_path("/home/lena/repos/x.rs", "/work", Some("/home/lena"), false), "~/repos/x.rs");
        assert_eq!(abbreviate_home("/home/lena/projects/文/", "/home/lena/"), "~/projects/文");
        assert_eq!(abbreviate_home("relative/path", "/home/lena/"), "~/relative/path");
    }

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
            let short = match posix_relation(input, base) {
                Some(PosixRelation::Child("")) => Some("."),
                Some(PosixRelation::Child(child)) => Some(child),
                _ => None,
            };
            assert_eq!(short, expected, "{input:?} from {base:?}");
        }
    }
}
