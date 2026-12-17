//! `flagEnabled` (`packages/tui/src/config/flag.ts`): whether a feature flag is on in this client, from its own
//! settings. The server resolves the same key from its own config, so the two can differ.

use indexmap::IndexMap;

use crate::generated::flags::{FLAGS, LOCAL_ONLY, OPT_IN_ONLY};

/// The `OPENCODE_FLAGS` entry that turns on every flag but the opt-in-only ones.
const WILDCARD: &str = "all";

/// What decided a flag, highest priority first, as core's `FlagResolve.State` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// `OPENCODE_FLAGS`, which no setting overrides.
    Env,
    Config,
    Default,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Config => "config",
            Self::Default => "default",
        }
    }
}

/// `flagEnabled`: whether the flag is on. See [`state`].
pub fn enabled(
    key: &str,
    experimental: Option<&IndexMap<String, bool>>,
    channel: &str,
    overrides: Option<&str>,
) -> bool {
    state(key, experimental, channel, overrides).0
}

/// `flagState`: whether the flag is on, and what decided it. `OPENCODE_FLAGS` (`key` or `-key`, then `all`), then
/// `experimental.<key>`, then `experimental.all_flags`, then on in `local` and `dev` builds. An opt-in-only flag skips
/// `all`, `all_flags` and the build default, so only its own name turns it on, and a local-only flag is off outside
/// local and dev builds whatever sets it.
pub fn state(
    key: &str,
    experimental: Option<&IndexMap<String, bool>>,
    channel: &str,
    overrides: Option<&str>,
) -> (bool, Source) {
    debug_assert!(FLAGS.contains(&key), "{key} is not a feature flag");
    let local = on_by_default(channel);
    if LOCAL_ONLY.contains(&key) && !local {
        return (false, Source::Default);
    }
    let opt_in = OPT_IN_ONLY.contains(&key);
    if let Some(value) = overrides.and_then(|list| override_value(list, key, opt_in)) {
        return (value, Source::Env);
    }
    let setting = |name: &str| experimental.and_then(|flags| flags.get(name)).copied();
    let configured = setting(key).or((!opt_in && setting("all_flags") == Some(true)).then_some(true));
    match configured {
        Some(value) => (value, Source::Config),
        None => (!opt_in && local, Source::Default),
    }
}

/// `ConfigFlag.onByDefault`: a release or a branch preview keeps flags off, so none turns on by accident.
pub fn on_by_default(channel: &str) -> bool {
    matches!(channel, "local" | "dev")
}

// A later entry wins for the same key, but the explicit key outranks the wildcard.
// Read only those two entries; this query does not need a complete override map.
fn override_value(list: &str, key: &str, opt_in: bool) -> Option<bool> {
    let mut wildcard = None;
    for item in list.rsplit(',').map(str::trim).filter(|item| !item.is_empty()) {
        let (name, value) = item.strip_prefix('-').map_or((item, true), |name| (name, false));
        if name == key {
            return Some(value);
        }
        if !opt_in && name == WILDCARD {
            wildcard.get_or_insert(value);
        }
    }
    wildcard.filter(|value| *value)
}
