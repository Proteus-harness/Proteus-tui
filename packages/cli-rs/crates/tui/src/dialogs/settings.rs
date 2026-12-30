//! Settings writes run on a worker because the config lock blocks. File changes refresh the live configuration.

use std::cell::Ref;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use opencode_api::js::number_to_string;
use opencode_local::cli_config::{CliConfig, Info, Permissions, Resolved, merge};
use opencode_local::serial::Serial;
use opencode_local::watch::Watch;
use opencode_ui::select::{Choice, Detail, select};
use opencode_ui::theme::ModeSetting;
use serde_json::Map;

use super::scroll_config;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lit {
    Bool(bool),
    Str(&'static str),
    Num(f64),
}

impl Lit {
    pub fn value(self) -> Value {
        match self {
            Self::Bool(flag) => Value::Bool(flag),
            Self::Str(text) => Value::String(text.to_owned()),
            Self::Num(number) => number_value(number),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub step: f64,
    pub min: f64,
    pub max: f64,
    pub format: fn(f64) -> String,
}

#[derive(Clone, Copy, Debug)]
pub struct Setting {
    pub title: &'static str,
    pub category: &'static str,
    pub path: &'static [&'static str],
    /// Shown below the list while the row is selected.
    pub description: &'static str,
    pub default: Lit,
    pub values: &'static [Lit],
    pub labels: &'static [&'static str],
    pub range: Option<Range>,
    pub keywords: &'static [&'static str],
    /// The default under the `rich_media` flag, when it differs.
    pub rich_media_default: Option<Lit>,
}

impl Setting {
    pub fn id(&self) -> String {
        self.path.join(".")
    }

    fn is_theme(&self) -> bool {
        self.path == ["theme", "name"]
    }
}

const OFF_ON: &[Lit] = &[Lit::Bool(false), Lit::Bool(true)];
const OFF_ON_LABELS: &[&str] = &["off", "on"];

#[allow(clippy::too_many_arguments)]
const fn choice(
    title: &'static str,
    category: &'static str,
    path: &'static [&'static str],
    description: &'static str,
    default: Lit,
    values: &'static [Lit],
    labels: &'static [&'static str],
    keywords: &'static [&'static str],
) -> Setting {
    Setting {
        title,
        category,
        path,
        description,
        default,
        values,
        labels,
        range: None,
        keywords,
        rich_media_default: None,
    }
}

const fn rich_media_default(setting: Setting, default: Lit) -> Setting {
    Setting { rich_media_default: Some(default), ..setting }
}

const fn toggle(
    title: &'static str,
    category: &'static str,
    path: &'static [&'static str],
    description: &'static str,
    default: bool,
    keywords: &'static [&'static str],
) -> Setting {
    choice(title, category, path, description, Lit::Bool(default), OFF_ON, OFF_ON_LABELS, keywords)
}

const fn scroll_toggle(
    title: &'static str,
    path: &'static [&'static str],
    description: &'static str,
    default: bool,
    keywords: &'static [&'static str],
) -> Setting {
    choice(title, "Прокрутка", path, description, Lit::Bool(default), OFF_ON, &["выкл", "вкл"], keywords)
}

const fn number(
    title: &'static str,
    category: &'static str,
    path: &'static [&'static str],
    description: &'static str,
    default: f64,
    range: Range,
    keywords: &'static [&'static str],
) -> Setting {
    Setting {
        title,
        category,
        path,
        description,
        default: Lit::Num(default),
        values: &[],
        labels: &[],
        range: Some(range),
        keywords,
        rich_media_default: None,
    }
}

use Lit::Str as S;

use crate::listeners::Listeners;
use crate::prelude::*;

/// Settings in display order. Core reports no prices and requires approvals.
/// Change the permission mode with Core's /mode command.
pub const SETTINGS: &[Setting] = &[
    choice(
        "Theme",
        "Appearance",
        &["theme", "name"],
        "Color theme used across the interface",
        S("opencode"),
        &[],
        &[],
        &["color scheme", "colors"],
    ),
    choice(
        "Color mode",
        "Appearance",
        &["theme", "mode"],
        "Dark or light variant, or follow the system",
        S("system"),
        &[S("system"), S("dark"), S("light")],
        &[],
        &["dark mode", "light mode", "system theme"],
    ),
    toggle(
        "Animations",
        "Appearance",
        &["animations"],
        "Whether spinners and transitions animate",
        true,
        &["motion", "effects", "анимации"],
    ),
    choice(
        "Sidebar",
        "Session",
        &["session", "sidebar"],
        "Whether the sidebar shows when there is room",
        S("auto"),
        &[S("hide"), S("auto")],
        &[],
        &["side panel"],
    ),
    toggle(
        "Scrollbar",
        "Session",
        &["session", "scrollbar"],
        "Whether a scrollbar is shown next to the chat",
        false,
        &["scroll bar"],
    ),
    choice(
        "Scroll on send",
        "Session",
        &["session", "submit_scroll"],
        "Whether sending a prompt jumps to the latest message",
        S("bottom"),
        &[S("bottom"), S("keep")],
        &["jump to latest", "keep position"],
        &["submit", "scroll position", "jump to latest", "follow"],
    ),
    choice(
        "Thinking",
        "Session",
        &["session", "thinking"],
        "Whether model thinking is shown in the chat",
        S("hide"),
        &[S("hide"), S("show")],
        &[],
        &["reasoning", "chain of thought"],
    ),
    choice(
        "Markdown",
        "Session",
        &["session", "markdown"],
        "Whether chat markdown is rendered or shown as source",
        S("rendered"),
        &[S("source"), S("rendered")],
        &[],
        &["syntax", "concealment", "rendering"],
    ),
    choice(
        "Tool grouping",
        "Session",
        &["session", "grouping"],
        "Whether consecutive reads and searches are grouped",
        S("auto"),
        &[S("none"), S("auto")],
        &[],
        &["transcript", "messages", "reads", "searches"],
    ),
    choice(
        "Verbosity",
        "Session",
        &["session", "verbosity"],
        "How much tool activity is shown in the chat",
        S("low"),
        &[S("low"), S("medium"), S("high")],
        &[],
        &["detail", "activity", "summary", "transcript"],
    ),
    rich_media_default(
        toggle(
            "Transcript images",
            "Session",
            &["session", "image_preview"],
            "Whether images are shown in the chat",
            false,
            &["attachments", "images", "tool output"],
        ),
        Lit::Bool(true),
    ),
    toggle(
        "TPS",
        "Session",
        &["session", "tps"],
        "Whether tokens per second are shown for responses",
        true,
        &["tokens per second", "throughput"],
    ),
    choice(
        "New session location",
        "Session",
        &["session", "new_location"],
        "Directory new sessions start in",
        S("launch"),
        &[S("launch"), S("inherit")],
        &["launch directory", "active session"],
        &["directory", "cwd", "inherit"],
    ),
    choice(
        "Mode",
        "Tabs",
        &["tabs", "mode"],
        "Whether sessions open in tabs",
        S("auto"),
        &[S("off"), S("on"), S("auto")],
        &[],
        &[],
    ),
    choice(
        "Scope",
        "Tabs",
        &["tabs", "scope"],
        "Whether tabs are per directory or shared everywhere",
        S("cwd"),
        &[S("cwd"), S("global")],
        &["current directory", "global"],
        &[],
    ),
    choice(
        "Layout",
        "Tabs",
        &["tabs", "layout"],
        "Авто показывает панель слева, когда в широком окне открыто несколько чатов",
        S("auto"),
        &[S("auto"), S("horizontal"), S("vertical")],
        &["Авто", "Сверху", "Слева"],
        &["sidebar", "orientation", "left", "вкладки", "слева"],
    ),
    choice(
        "Indicators",
        "Tabs",
        &["tabs", "indicators"],
        "Whether tabs show status icons or always numbers",
        S("status"),
        &[S("status"), S("numbers")],
        &["status icons", "always show numbers"],
        &["tab numbers", "number mode", "status icons"],
    ),
    // Only wrapping is configurable in the bundled unified diff.
    choice(
        "Wrapping",
        "Diffs",
        &["diffs", "wrap"],
        "Whether long lines in diffs wrap",
        S("word"),
        &[S("none"), S("word")],
        &[],
        &["diff wrap", "word wrap", "line wrap"],
    ),
    scroll_toggle(
        "Плавная прокрутка в Kitty",
        &["scroll", "kitty_smooth"],
        "В Kitty без tmux. Нужны анимации (Animations).",
        true,
        &["scroll", "kitty_smooth", "плавность"],
    ),
    scroll_toggle(
        "Прокрутка средней кнопкой",
        &["scroll", "middle_button"],
        "Выше точки нажатия — вверх, ниже — вниз.",
        true,
        &["scroll", "middle_button", "колесо", "мышь"],
    ),
    number(
        "Скорость прокрутки",
        "Прокрутка",
        &["scroll", "speed"],
        "Число строк за шаг колеса без ускорения.",
        3.0,
        Range { step: 0.25, min: 0.25, max: 10.0, format: |value| format!("{value:.2}") },
        &["scroll speed", "scrolling", "колесо"],
    ),
    scroll_toggle(
        "Ускорение",
        &["scroll", "acceleration"],
        "Чем быстрее крутите колесо, тем дальше шаг.",
        false,
        &["scroll acceleration", "прокрутка", "колесо"],
    ),
    toggle("Mouse", "Input", &["mouse"], "Whether the interface responds to the mouse", true, &["mouse capture"]),
    toggle(
        "Editor context",
        "Input",
        &["prompt", "editor"],
        "Whether your editor's selection is added to prompts",
        true,
        &["file context", "prompt context", "editor selection"],
    ),
    choice(
        "Large pastes",
        "Input",
        &["prompt", "paste"],
        "Whether large pastes are summarized or shown in full",
        S("compact"),
        &[S("compact"), S("full")],
        &[],
        &["paste summary", "clipboard", "pasted content"],
    ),
    rich_media_default(
        toggle(
            "Image previews",
            "Input",
            &["prompt", "image_preview"],
            "Whether attached images are previewed in the prompt",
            false,
            &["attachments", "clipboard", "images", "prompt"],
        ),
        Lit::Bool(true),
    ),
    toggle(
        "Shortcut hints",
        "Input",
        &["prompt", "hints"],
        "Whether command shortcuts are shown under the prompt",
        true,
        &["footer hints", "keybind hints", "ctrl+p commands", "prompt"],
    ),
    number(
        "Leader timeout",
        "Input",
        &["leader", "timeout"],
        "How long the leader key waits for the next key",
        2000.0,
        Range { step: 250.0, min: 250.0, max: 10000.0, format: |value| format!("{} ms", number_to_string(value)) },
        &["leader key", "shortcut timeout"],
    ),
    toggle(
        "Notifications",
        "Alerts",
        &["attention", "notifications"],
        "Whether to notify when a session needs attention",
        false,
        &["system notifications", "desktop notifications", "alerts"],
    ),
    toggle(
        "Sounds",
        "Alerts",
        &["attention", "sound"],
        "Whether a sound plays when a session needs attention",
        false,
        &["audio", "sound effects", "alerts"],
    ),
    number(
        "Volume",
        "Alerts",
        &["attention", "volume"],
        "Volume of alert sounds",
        0.4,
        Range {
            step: 0.1,
            min: 0.0,
            max: 1.0,
            // `Math.round` rounds halves up.
            format: |value| format!("{}%", (value * 100.0 + 0.5).floor()),
        },
        &["sound volume", "audio volume"],
    ),
    toggle(
        "Window title",
        "Terminal",
        &["terminal", "title"],
        "Whether the window title shows the current session",
        true,
        &["terminal title", "tab title"],
    ),
    choice(
        "Copy behavior",
        "Terminal",
        &["terminal", "copy"],
        "Whether selecting text copies it",
        if cfg!(windows) { S("manual") } else { S("select") },
        &[S("manual"), S("select")],
        &[],
        &["selection", "clipboard"],
    ),
    toggle(
        "Developer tools",
        "Debug",
        &["debug", "devtools"],
        "Whether the developer tools bar is shown",
        false,
        &["debug bar", "developer tools"],
    ),
];

/// Completion callbacks in write order.
type Done = Box<dyn FnOnce(&Tui)>;

pub struct Live {
    resolved: RefCell<Resolved>,
    auto: bool,
    config: Option<CliConfig>,
    /// Runs writes and reloads one at a time, in order, off the UI thread.
    serial: Option<Serial>,
    done: RefCell<VecDeque<Done>>,
    watch: RefCell<Option<Watch>>,
    listeners: Listeners<dyn Fn(&Tui)>,
    layers: RefCell<Vec<Disposer>>,
}

/// A write or reload that finished on the serial worker.
enum Loaded {
    Written(Result<Info, String>),
    Reloaded(Info),
}

/// The serial worker retries a full proxy queue with the same message. Only the settings receiver takes its result.
#[derive(Clone)]
struct LoadMessage(Arc<Mutex<Option<Loaded>>>);

impl LoadMessage {
    fn new(loaded: Loaded) -> Self {
        Self(Arc::new(Mutex::new(Some(loaded))))
    }

    fn take(&self) -> Option<Loaded> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Live {
    /// `config` is `None` without real roots: changes then stay in memory.
    pub fn new(mut resolved: Resolved, auto: bool, config: Option<CliConfig>) -> Self {
        if auto {
            resolved.permissions = Permissions::Autoaccept;
        }
        Self {
            resolved: RefCell::new(resolved),
            auto,
            serial: config.as_ref().map(|_| Serial::new("cli-config")),
            config,
            done: RefCell::default(),
            watch: RefCell::default(),
            listeners: Listeners::default(),
            layers: RefCell::default(),
        }
    }

    /// Borrow the current configuration briefly; a change replaces it.
    pub fn config(&self) -> Ref<'_, Resolved> {
        self.resolved.borrow()
    }

    pub fn info(&self) -> Info {
        self.resolved.borrow().info.clone()
    }

    pub fn experiment(&self, name: &str) -> bool {
        self.resolved.borrow().info.experiment(name)
    }

    /// Calls `listener` after each config change, for the life of the TUI.
    pub fn on_change(&self, listener: impl Fn(&Tui) + 'static) {
        self.subscribe(listener).forget();
    }

    /// Calls `listener` after each config change, until the disposer is dropped.
    pub fn subscribe(&self, listener: impl Fn(&Tui) + 'static) -> Disposer {
        self.listeners.subscribe(Rc::new(listener))
    }

    #[doc(hidden)]
    pub fn listener_count(&self) -> usize {
        self.listeners.len()
    }

    #[doc(hidden)]
    pub fn pending_writes(&self) -> usize {
        self.done.borrow().len()
    }

    fn resolve(&self, info: Info) -> Resolved {
        let mut resolved = self.resolved.borrow().with_info(info);
        if self.auto {
            resolved.permissions = Permissions::Autoaccept;
        }
        resolved
    }
}

/// `config.update(draft => ...)` by JSON path, then [`apply`]. Writes queue behind each other off the UI thread,
/// so none is dropped. A failed write shows an error toast.
pub fn update(tui: &Tui, change: impl FnOnce(&mut Value) + Send + 'static) {
    write(tui, change, |_| {});
}

/// [`update`], then `done` once the write landed or failed.
pub(super) fn write(tui: &Tui, change: impl FnOnce(&mut Value) + Send + 'static, done: impl FnOnce(&Tui) + 'static) {
    let live = &tui.settings;
    let (Some(config), Some(serial)) = (live.config.clone(), live.serial.as_ref()) else {
        let mut value = live.info().to_value();
        change(&mut value);
        apply(tui, merge(&[Some(value)]));
        done(tui);
        return;
    };
    live.done.borrow_mut().push_back(Box::new(done));
    let proxy = tui.app.proxy();
    serial.run(move || {
        let result = config.update_value(change).map_err(|error| error.to_string());
        deliver(&proxy, Loaded::Written(result));
    });
}

/// Sends `loaded` to the UI from the serial worker, waiting while its queue is full (a suspended terminal), so each
/// write's `done` runs, in order. Gives up once the app has ended.
fn deliver(proxy: &opentui::app::AppProxy, loaded: Loaded) {
    // The proxy consumes each attempt, including a full-queue rejection.
    // Keep one payload across retries instead of cloning the decoded configuration.
    let loaded = LoadMessage::new(loaded);
    let mut wait = std::time::Duration::from_millis(1);
    while let Err(opentui::app::ProxyError::Full) = proxy.send(loaded.clone()) {
        std::thread::sleep(wait);
        wait = (wait * 2).min(std::time::Duration::from_millis(50));
    }
}

pub fn set_path(root: &mut Value, path: &[&str], value: Value) {
    let Some((last, parents)) = path.split_last() else { return };
    let parent = parents.iter().fold(root, |node, key| {
        if !node.is_object() {
            *node = Value::Object(Map::new());
        }
        let map = node.as_object_mut().expect("an object");
        let child = map.entry((*key).to_owned()).or_insert_with(|| Value::Object(Map::new()));
        if !child.is_object() {
            *child = Value::Object(Map::new());
        }
        child
    });
    if let Some(map) = parent.as_object_mut() {
        map.insert((*last).to_owned(), value);
    }
}

fn apply(tui: &Tui, info: Info) {
    let next = tui.settings.resolve(info);
    if *tui.settings.config() == next {
        return;
    }
    let before = tui.settings.resolved.replace(next);
    let theme = |info: &Info| info.theme.clone().unwrap_or_default();
    let (old, new, animations, scroll) = {
        let accepted = tui.settings.config();
        let info = &accepted.info;
        (theme(&before.info), theme(info), info.animations, scroll_config(info))
    };
    let mut changed = false;
    {
        let mut state = tui.theme.borrow_mut();
        if new.name != old.name {
            state.config_name(new.name.as_deref().unwrap_or("opencode"));
            changed = true;
        }
        if new.mode != old.mode
            && let Some(setting) = ModeSetting::parse(new.mode.map_or("system", |mode| mode.as_str()))
        {
            state.config_mode(setting);
            changed = true;
        }
    }
    if changed {
        tui.theme_changed();
    }
    opencode_ui::motion::set_running(&tui.app, opencode_ui::motion::enabled(animations));
    tui.dialogs.set_scroll(scroll);
    let leader = tui.settings.config().leader_timeout;
    tui.keymap.set_leader_timeout(leader);
    let keybinds = {
        let accepted = tui.settings.config();
        let empty = Map::new();
        let keybinds = accepted.info.keybinds.as_ref().map(|keys| keys.map()).unwrap_or(&empty);
        let previous = before.info.keybinds.as_ref().map(|keys| keys.map()).unwrap_or(&empty);
        (keybinds != previous).then(|| opencode_ui::keymap::Keybinds::resolve(keybinds, !cfg!(windows)))
    };
    if let Some(keybinds) = keybinds {
        tui.keymap.set_keybinds(keybinds.unwrap_or_else(|error| {
            log::warn!("invalid keybinds config: {error}");
            opencode_ui::keymap::Keybinds::defaults()
        }));
    }
    crate::tabs::route_changed(tui);
    crate::frame::refresh(tui);
    tui.settings.listeners.notify(|listener| listener(tui));
    tui.app.request_redraw();
}

pub fn value(tui: &Tui, setting: &Setting) -> Value {
    value_in(tui, setting, None)
}

/// Serialize just the configuration roots displayed by these settings. The root's
/// existing typed serialization still determines the names and values within it.
fn display_config<'a>(info: &Info, paths: impl IntoIterator<Item = &'a [&'a str]>) -> Value {
    if info.plugins.is_none() && info.keybinds.is_none() && info.experimental.is_none() {
        return info.to_value();
    }

    let mut map = Map::new();
    for path in paths {
        let Some(root) = path.first().copied() else {
            return info.to_value();
        };
        if map.contains_key(root) {
            continue;
        }
        let value = match root {
            "theme" => serde_json::to_value(&info.theme),
            "animations" => serde_json::to_value(&info.animations),
            "session" => serde_json::to_value(&info.session),
            "tabs" => serde_json::to_value(&info.tabs),
            "diffs" => serde_json::to_value(&info.diffs),
            "scroll" => serde_json::to_value(&info.scroll),
            "mouse" => serde_json::to_value(&info.mouse),
            "prompt" => serde_json::to_value(&info.prompt),
            "leader" => serde_json::to_value(&info.leader),
            "attention" => serde_json::to_value(&info.attention),
            "terminal" => serde_json::to_value(&info.terminal),
            "debug" => serde_json::to_value(&info.debug),
            _ => return info.to_value(),
        };
        let Ok(value) = value else {
            return info.to_value();
        };
        map.insert(root.to_owned(), value);
    }
    // The typed Info omits absent optional fields.
    map.retain(|_, value| !value.is_null());
    Value::Object(map)
}

fn value_in(tui: &Tui, setting: &Setting, config: Option<&Value>) -> Value {
    // The theme state resolves aliases and missing themes, so it names what is actually shown.
    if setting.is_theme() {
        return Value::from(tui.theme.borrow().selected());
    }
    let owned;
    let config = match config {
        Some(config) => config,
        None => {
            owned = display_config(&tui.settings.config().info, [setting.path]);
            &owned
        }
    };
    let current =
        setting.path.iter().try_fold(config, |node, key| node.get(*key)).filter(|value| !value.is_null()).cloned();
    match current {
        Some(value) => value,
        None => setting.rich_media_default.filter(|_| tui.rich_media()).unwrap_or(setting.default).value(),
    }
}

fn step_index(mut matches: impl ExactSizeIterator<Item = bool>, direction: i32) -> Option<usize> {
    let len = matches.len() as i64;
    if len == 0 {
        return None;
    }
    let at = matches.position(|is_current| is_current).map_or(-1, |at| at as i64);
    Some((at + i64::from(direction) + len).rem_euclid(len) as usize)
}

fn choice_step(tui: &Tui, setting: &Setting, current: &Value, direction: i32) -> Option<Value> {
    if setting.is_theme() {
        // The same case-insensitive order as the theme list.
        let mut names = tui.theme.borrow().names();
        names.sort_by_key(|name| name.to_lowercase());
        let index = step_index(names.iter().map(|name| current.as_str() == Some(name.as_str())), direction)?;
        return Some(Value::from(names.swap_remove(index)));
    }
    let index = step_index(setting.values.iter().map(|lit| lit.value() == *current), direction)?;
    Some(setting.values[index].value())
}

pub fn display(tui: &Tui, setting: &Setting) -> String {
    display_value(setting, value(tui, setting))
}

fn display_value(setting: &Setting, current: Value) -> String {
    if let Some(range) = setting.range {
        return (range.format)(current.as_f64().unwrap_or(f64::NAN));
    }
    setting
        .values
        .iter()
        .position(|lit| lit.value() == current)
        .and_then(|index| setting.labels.get(index))
        .map_or_else(|| js_string(&current), |label| (*label).to_owned())
}

/// Step the selected value and save it. Ignore additional steps until the write completes.
fn change(tui: &Tui, saving: &Rc<Cell<bool>>, index: usize, direction: i32) {
    if saving.get() {
        return;
    }
    let Some(setting) = SETTINGS.get(index) else { return };
    let current = value(tui, setting);
    let next = match (choice_step(tui, setting, &current, direction), setting.range) {
        (Some(choice), _) => choice,
        (_, Some(range)) => {
            let number = current.as_f64().unwrap_or(f64::NAN) + f64::from(direction) * range.step;
            number_value(range.min.max(number).min(range.max))
        }
        _ => return,
    };
    if next == current || matches!((next.as_f64(), current.as_f64()), (Some(a), Some(b)) if a == b) {
        return;
    }
    let path = setting.path;
    saving.set(true);
    let saving = saving.clone();
    write(tui, move |draft| set_path(draft, path, next), move |_| saving.set(false));
}

fn options(tui: &Tui) -> Vec<SelectOption<usize>> {
    let config = display_config(&tui.settings.config().info, SETTINGS.iter().map(|setting| setting.path));
    SETTINGS
        .iter()
        .enumerate()
        .map(|(index, setting)| {
            let mut option = SelectOption::new(setting.title, index).category(setting.category);
            let current = value_in(tui, setting, Some(&config));
            option.choice = Some(Choice { value: display_value(setting, current), open: setting.is_theme() });
            option.detail = Some(Detail::Text(setting.description.to_owned()));
            if !setting.keywords.is_empty() {
                option.search_text = Some(setting.keywords.join(" "));
            }
            option
        })
        .collect()
}

/// Settings commands shown while filtering the palette.
pub fn palette_options(tui: &Tui) -> Vec<SelectOption<String>> {
    SETTINGS
        .iter()
        .map(|setting| {
            let id = setting.id();
            let open = id.clone();
            let mut option = SelectOption::new(setting.title, format!("setting:{id}"))
                .category(setting.category)
                .on_select(bind!(tui, |tui, _| show(&tui, Some(&open))));
            if !setting.keywords.is_empty() {
                option.search_text = Some(setting.keywords.join(" "));
            }
            option.search_footer = Some(format!("Settings · {}", setting.category));
            option
        })
        .collect()
}

/// `DialogConfig`, opened on the setting with id `current` (the first one otherwise), in place of any open
/// dialog.
pub fn show(tui: &Tui, current: Option<&str>) {
    let current = current.and_then(|id| SETTINGS.iter().position(|setting| setting.id() == id)).unwrap_or(0);
    let weak = tui.weak();
    // Outside the build: a build in a new theme, as a theme step makes, keeps ignoring steps until the write ends.
    let saving = Rc::new(Cell::new(false));
    tui.dialogs.replace(
        bind!(weak, |tui, cx| {
            let selected = Rc::new(Cell::new(current));
            let step = |direction: i32| {
                let (weak, selected, saving) = (weak.clone(), selected.clone(), saving.clone());
                bind!(weak, |tui, _: Option<&str>, _: Option<&opentui::prelude::KeyEvent>| change(&tui, &saving, selected.get(), direction))
            };
            let mut props = SelectProps::new("Settings", options(&tui));
            props.search_in_title = true;
            props.title_placeholder = Some("Search settings".to_owned());
            // The opening setting is focused without the current-item marker; changing a value keeps the
            // selection where it is.
            props.focus_target = Some(current);
            props.preserve_selection = true;
            props.filter_threshold = 0.7;
            props.on_move = Some(Rc::new({
                let selected = selected.clone();
                move |option| selected.set(option.value)
            }));
            props.on_select = Some(Rc::new({
                let (weak, saving) = (weak.clone(), saving.clone());
                bind!(weak, |tui, option| {
                    if SETTINGS[option.value].is_theme() {
                        let back: Rc<dyn Fn()> = Rc::new(bind!(weak, |tui| show(&tui, Some("theme.name"))));
                        super::theme_list::show(&tui, Some(back));
                        return;
                    }
                    change(&tui, &saving, option.value, 1);
                })
            }));
            props.bindings = vec![
                TuiCommand::inline("left", step(-1)).title("Previous value").group("Settings"),
                TuiCommand::inline("right", step(1)).title("Next value").group("Settings"),
            ];
            let (view, handle) = select(cx, props);
            selected.set(handle.selected().map_or(current, |option| option.value));
            refresh_on_change(&tui, Rc::downgrade(cx), move |tui| handle.set_options(options(tui)));
            view
        }, else opentui::prelude::View::new(&cx.app)),
        None,
        DialogOptions::default(),
    );
}

/// Calls `refresh` after each config change while the dialog of `cx` is open.
pub(crate) fn refresh_on_change(tui: &Tui, cx: Weak<opencode_ui::dialog::DialogCx>, refresh: impl Fn(&Tui) + 'static) {
    if let Some(cx) = cx.upgrade() {
        cx.on_close(tui.settings.subscribe(refresh));
    }
}

pub fn install(tui: &Rc<Tui>) {
    let command = |id: &str, title: &str, slash: &str, run: fn(&Tui)| {
        TuiCommand::new(id, bind!(tui, |tui, _, _| run(&tui)))
            .bind(Bind::Off)
            .title(title)
            .group("System")
            .palette()
            .slash(slash)
    };
    let layer = KeymapLayer::global(vec![
        command("opencode.settings", "Open settings", "settings", |tui| show(tui, None))
            .suggested(opentui::keymap::Condition::Always),
        command("opencode.debug", "View debug info", "debug", super::debug::show),
    ]);
    match tui.keymap.layer(layer) {
        Ok(disposer) => tui.settings.layers.borrow_mut().push(disposer),
        Err(error) => log::error!("settings keymap layer: {error}"),
    }
    install_reload(tui);
}

/// Applies what the serial worker finished, and reloads `cli.json` after its directory changed, as
/// `ConfigProvider`'s watch does. A reload runs on the same worker as the writes, so it never lands out of order.
fn install_reload(tui: &Rc<Tui>) {
    tui.app.on_message(bind!(tui, |tui, _, loaded: &LoadMessage| {
        let Some(loaded) = loaded.take() else { return };
        match loaded {
            Loaded::Written(result) => {
                match result {
                    Ok(info) => apply(&tui, info),
                    Err(error) => tui.toasts.error(error),
                }
                let done = tui.settings.done.borrow_mut().pop_front();
                if let Some(done) = done {
                    done(&tui);
                }
            }
            Loaded::Reloaded(info) => apply(&tui, info),
        }
    }));
    let live = &tui.settings;
    let (Some(config), Some(serial)) = (live.config.clone(), live.serial.clone()) else { return };
    let proxy = tui.app.proxy();
    let watch = config.clone().watch(move || {
        let (config, proxy) = (config.clone(), proxy.clone());
        serial.run(move || {
            if let Ok(info) = config.get() {
                deliver(&proxy, Loaded::Reloaded(info));
            }
        });
    });
    *live.watch.borrow_mut() = watch;
}

/// A JSON number as JS writes it: whole numbers without a fraction.
fn number_value(number: f64) -> Value {
    if number.fract() == 0.0 && number.abs() < 9.0e15 {
        return Value::from(number as i64);
    }
    serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number)
}

/// `String(value)` for the values settings hold.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "undefined".to_owned(),
        Value::Number(number) => number.as_f64().map_or_else(|| number.to_string(), number_to_string),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod mailbox_tests {
    use super::*;
    use opencode_local::cli_config::Plugin;

    #[test]
    fn proxy_retries_share_one_owned_configuration_result() {
        let info = opencode_local::cli_config::decode_text(&format!(
            r#"{{"plugins":[{{"package":"p","options":{{"payload":"{}"}}}}]}}"#,
            "x".repeat(256 * 1024),
        )).unwrap();
        let payload = |info: &Info| match &info.plugins.as_ref().unwrap()[0] {
            Plugin::Package { options: Some(options), .. } => options["payload"].as_str().unwrap().as_ptr(),
            _ => panic!("expected package"),
        };
        let backing = payload(&info);
        let message = LoadMessage::new(Loaded::Written(Ok(info)));
        let retry = message.clone();
        let Some(Loaded::Written(Ok(info))) = retry.take() else { panic!("expected write") };
        assert_eq!(payload(&info), backing);
        assert!(message.take().is_none());
        assert!(retry.take().is_none());
    }
}

#[cfg(test)]
mod display_config_tests {
    use super::*;

    #[test]
    fn setting_projection_keeps_values_and_absence() {
        let info = opencode_local::cli_config::decode_text(&format!(
            r#"{{"theme":{{"name":"dark","mode":"light"}},"plugins":[{{"package":"p","options":{{"payload":"{}"}}}}],"session":{{"scrollbar":false}},"prompt":{{}},"scroll":{{"speed":0.375}},"debug":{{"devtools":true}}}}"#,
            "x".repeat(256 * 1024),
        )).unwrap();
        let full = info.to_value();
        let projected = display_config(&info, SETTINGS.iter().map(|setting| setting.path));
        assert!(projected.get("plugins").is_none());
        for setting in SETTINGS {
            let root = setting.path[0];
            assert_eq!(projected.get(root), full.get(root), "root {root}");
            let single = display_config(&info, [setting.path]);
            assert_eq!(single.get(root), full.get(root), "{}", setting.id());
        }
        assert_eq!(display_config(&info, [&["plugins"][..]]), full);
        assert_eq!(display_config(&info, [&[][..]]), full);
        assert_eq!(display_config(&info, [&["future_setting"][..]]), full);
    }
}
