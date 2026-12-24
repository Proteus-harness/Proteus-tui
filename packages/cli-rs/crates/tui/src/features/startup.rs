//! Resolve the initial route, model, agent, and prompt. An unknown `--session` ID becomes the ID of the first session
//! created from home.

use indexmap::IndexMap;
use opencode_api::generated::{SessionForkInput, SessionListInput, SessionListInputOrder};
use opencode_local::model_pref::Model;

use crate::prelude::*;

#[derive(Clone, Debug)]
pub struct Args {
    pub version: String,
    pub prompt: Option<String>,
    /// `--session` names a session the server does not know: the first new session takes this ID.
    pub new_session_id: Option<SessionID>,
    pub session: Option<SessionID>,
    pub fork: bool,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub local: bool,
    /// `--standalone`.
    pub standalone: bool,
    /// The directory the client started in; none when it is not UTF-8.
    pub cwd: Option<String>,
    pub managed: bool,
    pub server_executable: Option<std::path::PathBuf>,
    pub auto: bool,
    pub environment: Option<IndexMap<String, String>>,
    /// `--no-plugins`: no external plugin loads, of any carrier; the built-ins do.
    pub no_plugins: bool,
    /// `OPENCODE_FLAGS` when the client started, which decides feature flags above any setting.
    pub flags: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            version: "local".to_owned(),
            prompt: None,
            new_session_id: None,
            session: None,
            fork: false,
            agent: None,
            model: None,
            local: false,
            standalone: false,
            cwd: None,
            managed: false,
            server_executable: None,
            auto: false,
            environment: None,
            no_plugins: false,
            flags: None,
        }
    }
}

pub struct Startup {
    pub args: Args,
    new_session_id: RefCell<Option<SessionID>>,
    prompt: RefCell<Option<Target>>,
    // Only delivery owns the text; startup eligibility remembers that it was supplied.
    prompt_text: RefCell<Option<String>>,
    had_prompt: bool,
}

/// Destination for `--prompt`: home or the session selected at startup.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    Home,
    Session(SessionID),
    Pending,
}

impl Startup {
    pub fn new(mut args: Args) -> Self {
        let prompt_text = args.prompt.take();
        Self {
            new_session_id: RefCell::new(args.new_session_id.clone()),
            prompt: RefCell::new(None),
            had_prompt: prompt_text.is_some(),
            prompt_text: RefCell::new(prompt_text),
            args,
        }
    }

    pub(super) fn had_prompt(&self) -> bool {
        self.had_prompt
    }

    /// Picks the prompt `--prompt` goes to, before the first route mounts.
    pub fn aim(&self, route: &Route, continue_: bool) {
        if self.prompt_text.borrow().is_none() {
            return;
        }
        let forked = self.args.fork && self.args.session.is_some();
        *self.prompt.borrow_mut() = match route {
            _ if continue_ || forked => Some(Target::Pending),
            Route::Home => Some(Target::Home),
            Route::Session { id } => Some(Target::Session(id.clone())),
            Route::Plugin { .. } => None,
        };
    }

    /// The startup prompt, once, for the prompt of `session` (`None` on home).
    pub fn take_prompt(&self, session: Option<&SessionID>) -> Option<String> {
        let mut target = self.prompt.borrow_mut();
        let matches = match (target.as_ref()?, session) {
            (Target::Home, None) => true,
            (Target::Session(id), Some(session)) => id == session,
            _ => false,
        };
        if !matches {
            return None;
        }
        *target = None;
        self.prompt_text.take()
    }

    /// `--continue` or `--fork` opens `id`, so the pending startup prompt goes there.
    fn arrive(&self, id: &SessionID) {
        let mut target = self.prompt.borrow_mut();
        if *target == Some(Target::Pending) {
            *target = Some(Target::Session(id.clone()));
        }
    }

    /// `takeNewSessionID`: the first new session created from home takes this ID; later ones mint their own.
    pub fn take_new_session_id(&self) -> Option<SessionID> {
        self.new_session_id.borrow_mut().take()
    }

    /// `restoreNewSessionID`: gives the ID back when creating the session failed.
    pub fn restore_new_session_id(&self, id: SessionID) {
        self.new_session_id.borrow_mut().get_or_insert(id);
    }

    /// Parse `--model` as `provider/model`.
    pub fn model(&self) -> Option<(String, String)> {
        parse_model(self.args.model.as_deref()?)
    }
}

/// Decode the initial route from `OPENCODE_ROUTE`, ignoring invalid values.
pub fn env_route(value: &str) -> Option<Route> {
    let value: serde_json::Value =
        serde_json::from_str(value).inspect_err(|error| log::warn!("OPENCODE_ROUTE is not JSON: {error}")).ok()?;
    let text = |key: &str| value.get(key)?.as_str().map(str::to_owned);
    match value.get("type")?.as_str()? {
        "home" => Some(Route::Home),
        "session" => Some(Route::Session { id: SessionID(text("sessionID")?) }),
        "plugin" => Some(Route::Plugin { id: text("id")?, name: text("name")? }),
        _ => None,
    }
}

/// Apply startup arguments after the first route mounts.
pub fn run(tui: &Tui, continue_: bool) {
    if let Some(model) = tui.startup.args.model.as_deref()
        && parse_model(model).is_none()
    {
        tui.toasts.show(
            ToastOptions::new(Variant::Warning, format!("Invalid model format: {model}"))
                .duration(Duration::from_millis(3000)),
        );
    }
    crate::dialogs::model::startup(
        &tui.local,
        tui.startup.args.agent.clone(),
        tui.startup.model().map(|(provider, model)| Model::new(&provider, &model)),
    );
    if continue_ {
        continue_latest(tui, tui.startup.args.fork);
        return;
    }
    if let Some(id) = tui.startup.args.session.clone().filter(|_| tui.startup.args.fork) {
        fork(tui, id, tui.route());
    }
}

fn continue_latest(tui: &Tui, fork_it: bool) {
    let source = tui.route();
    let client = tui.data.client().clone();
    let input = SessionListInput {
        limit: Some(1),
        order: Some(SessionListInputOrder::Desc),
        parent_id: Some(None),
        archived: Some(false),
        directory: Some(tui.directory.clone().into()),
        ..SessionListInput::default()
    };
    tui.request(async move { client.session_list(&input).await }, move |tui, response| {
        let Some(session) = response.data.into_iter().next() else { return };
        if fork_it {
            return fork(tui, session.id, source);
        }
        let id = session.id.clone();
        tui.data.remember(session);
        finish(tui, &source, id);
    });
}

fn fork(tui: &Tui, id: SessionID, source: Rc<Route>) {
    let client = tui.data.client().clone();
    tui.request(
        async move { client.session_fork(&SessionForkInput { session_id: id, before: None }).await },
        move |tui, session| {
            let id = session.id.clone();
            tui.data.remember(session);
            finish(tui, &source, id);
        },
    );
}

// The startup request may finish after the person already picked a different route.
fn finish(tui: &Tui, source: &Route, id: SessionID) {
    if tui.route().as_ref() == source {
        tui.startup.arrive(&id);
        tui.navigate(Route::Session { id });
    }
}

/// `Model.parse`: the provider before the first `/`, the model after it; both must be present.
fn parse_model(value: &str) -> Option<(String, String)> {
    let (provider, model) = value.split_once('/')?;
    (!provider.is_empty() && !model.is_empty()).then(|| (provider.to_owned(), model.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_moves_the_prompt_buffer_once_and_remembers_the_request() {
        let text = "🧭".repeat(24_576);
        let address = text.as_ptr();
        let startup = Startup::new(Args { prompt: Some(text), ..Args::default() });
        startup.aim(&Route::Home, false);
        assert!(startup.take_prompt(Some(&SessionID("wrong".into()))).is_none());
        let text = startup.take_prompt(None).unwrap();
        assert_eq!(text.as_ptr(), address);
        assert!(startup.had_prompt());
        assert!(startup.args.prompt.is_none());
        startup.aim(&Route::Home, false);
        assert!(startup.take_prompt(None).is_none());
    }

    #[test]
    fn continued_prompt_waits_for_the_final_session_even_if_empty() {
        let startup = Startup::new(Args { prompt: Some(String::new()), ..Args::default() });
        startup.aim(&Route::Home, true);
        let wanted = SessionID("continued".into());
        assert!(startup.take_prompt(None).is_none());
        assert!(startup.take_prompt(Some(&wanted)).is_none());
        startup.arrive(&wanted);
        assert!(startup.take_prompt(Some(&SessionID("wrong".into()))).is_none());
        assert_eq!(startup.take_prompt(Some(&wanted)).as_deref(), Some(""));
        assert!(startup.had_prompt());
        assert!(startup.take_prompt(Some(&wanted)).is_none());
    }
}
