//! Shell commands with their collapsible output and exit status.

use opencode_api::generated::{
    SessionMessageInfo, SessionMessageShell, SessionMessageShellExit, SessionMessageShellStatus, ShellID,
};
use opencode_store::{Data, MessageKey};

use super::list::Context;
use crate::routes::session::shell_output::Output;
pub use crate::routes::session::shell_output::{Collapsed, collapse_shell_output};
use crate::routes::session::tools::output::{Command, CommandRow, visible_command_suffix};

use crate::prelude::*;

pub struct Shell(Rc<Inner>);

struct Inner {
    app: App,
    data: Data,
    session: SessionID,
    key: MessageKey,
    row: CommandRow,
    props: RefCell<Option<Props>>,
    /// Exact comparison for open rows whose recorded bytes aren't already in their result block (e.g. ANSI).
    displayed_printed: RefCell<Option<String>>,
    read: RefCell<Read>,
    this: Weak<Inner>,
}

#[derive(PartialEq)]
struct Props {
    id: String,
    shell: ShellID,
    title_command: String,
    running: bool,
    error: Option<String>,
    background: bool,
    location: Option<String>,
    width: usize,
    printed: bool,
    printed_has_text: bool,
}

#[derive(Default)]
struct Read {
    output: Output,
    was_running: bool,
    timer: Option<TimerId>,
}

impl Shell {
    pub fn new(cx: &Context<'_>, key: MessageKey) -> Self {
        let inner = Rc::new_cyclic(|this| Inner {
            app: cx.app.clone(),
            data: cx.tui.data.clone(),
            session: cx.session.clone(),
            key,
            row: CommandRow::new(cx),
            props: RefCell::default(),
            displayed_printed: RefCell::default(),
            read: RefCell::default(),
            this: this.clone(),
        });
        inner.row.header.on_click(bind!(inner, |inner| {
            let Some(expanded) = inner.row.toggle() else { return };
            if expanded {
                let background = inner.props.borrow().as_ref().is_some_and(|props| props.background);
                inner.load(!background);
            }
            inner.render_current();
        }));
        Self(inner)
    }

    pub fn root(&self) -> &View {
        self.0.row.root()
    }

    pub fn restyle(&self) {
        self.0.row.restyle();
    }

    pub fn update(&self, cx: &Context<'_>, message: &SessionMessageShell) {
        let error = match &message.status {
            SessionMessageShellStatus::Killed => Some("Command cancelled".to_owned()),
            SessionMessageShellStatus::Timeout => Some("Command timed out".to_owned()),
            _ => match &message.exit {
                Some(SessionMessageShellExit::Number(code)) if *code != 0.0 => {
                    Some(format!("Command exited with code {code}"))
                }
                Some(SessionMessageShellExit::String(code)) => Some(format!("Command exited with code {code}")),
                _ => None,
            },
        };
        let shell = cx.state.shell(&message.shell_id);
        let printed = message.output.as_ref().map(|output| output.output.as_str());
        let running = message.status == SessionMessageShellStatus::Running;
        let background = shell.is_some();
        let width = cx.content_width();
        // The stored command remains authoritative for future width/status
        // changes; this row only owns what both title previews can show.
        let prefix = if running || background { "" } else { "$ " };
        let title_command = visible_command_suffix(prefix, &message.command, width, background).to_owned();
        let props = Props {
            id: message.id.0.clone(),
            shell: message.shell_id.clone(),
            title_command,
            running,
            error,
            background,
            // A session can move while its shell still runs in the original location.
            location: shell.map(|shell| shell.location.directory.clone()).or_else(|| cx.directory.map(str::to_owned)),
            width,
            printed: printed.is_some(),
            printed_has_text: printed.is_some_and(|text| !text.trim().is_empty()),
        };
        // A folded row only needs the presence of output for its disclosure.
        if self.0.props.borrow().as_ref() == Some(&props)
            && (!self.0.row.expanded.get()
                || self.0.displayed_printed.borrow().as_deref() == printed
                || (!props.running && printed.is_some_and(|text| self.0.row.shows_result(&props.id, text))))
        {
            return;
        }
        let background = props.background;
        let first = self.0.props.replace(Some(props)).is_none();
        self.0.row.expanded.key(format!("shell {}", message.id));
        // A row built again for a shell the reader opened reads its output, as the click that opened it did.
        if first && self.0.row.expanded.get() {
            self.0.load(!background);
        }
        self.0.poll(background);
        self.0.render(printed);
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if let Some(timer) = self.0.read.borrow_mut().timer.take() {
            self.0.app.cancel_timer(timer);
        }
    }
}

impl Inner {
    /// Reads output every second while the shell runs, and everything left once it stops.
    fn poll(&self, running: bool) {
        let mut read = self.read.borrow_mut();
        if !running {
            if let Some(timer) = read.timer.take() {
                self.app.cancel_timer(timer);
            }
            let drain = std::mem::take(&mut read.was_running);
            drop(read);
            if drain {
                self.load(true);
            }
            return;
        }
        read.was_running = true;
        if read.timer.is_some() {
            return;
        }
        read.timer =
            Some(self.app.set_interval(Duration::from_secs(1), bind!(self.this, |inner, _| inner.load(false))));
        drop(read);
        self.load(false);
    }

    fn load(&self, drain: bool) {
        let (shell, location) = {
            let props = self.props.borrow();
            let Some(props) = props.as_ref() else { return };
            if !props.running && props.printed {
                return;
            }
            (props.shell.clone(), props.location.clone())
        };
        let pages = self.read.borrow_mut().output.start(self.data.client(), shell, location, drain);
        let Some(pages) = pages else { return };
        self.app.spawn(
            pages,
            bind!(self.this, |inner, _, pages| {
                let read = inner.read.borrow_mut().output.finish(pages);
                // A poll of a running shell that read nothing shows nothing new.
                if read.changed {
                    inner.render_current();
                }
                if read.again {
                    inner.load(true);
                }
            }),
        );
    }

    /// Borrow the mounted message for deferred reads and clicks. A replaced window may reuse the key.
    fn render_current(&self) {
        if !self.row.expanded.get() {
            self.displayed_printed.take();
        }
        let props = self.props.borrow();
        let Some(props) = props.as_ref() else { return };
        self.data.read(|state| {
            if let Some(SessionMessageInfo::Shell(message)) =
                state.transcript(&self.session).and_then(|transcript| transcript.by_key(self.key))
                && message.id.as_str() == props.id
                && message.shell_id == props.shell
            {
                self.render(message.output.as_ref().map(|output| output.output.as_str()));
            }
        });
    }

    fn render(&self, printed: Option<&str>) {
        let props = self.props.borrow();
        let Some(props) = props.as_ref() else { return };
        let expanded = self.row.expanded.get();
        let cached = self.displayed_printed.borrow().as_deref() == printed;
        if !expanded || !cached {
            self.displayed_printed.take();
        }
        let running = props.running || props.background;
        let read = self.read.borrow();
        let use_page = props.running || printed.is_none();
        let output = read.output.display(printed, use_page, || self.row.expanded.get());
        let command = format!("{}{}", if running { "" } else { "$ " }, props.title_command);
        self.row.paint(Command {
            id: &props.id,
            text: &command,
            width: props.width,
            running,
            background: props.background,
            permission: false,
            has_pages: printed.is_none(),
            output,
            shared_output: None,
            error: props.error.as_deref(),
        });
        // For finished plain output, Copy already owns every byte. Keep a separate raw snapshot only if
        // the panel uses a live page or doesn't represent those exact bytes (ANSI stripping, blank output).
        let separate = printed.filter(|text| expanded && (use_page || !self.row.shows_result(&props.id, text)));
        if separate.is_none() || !cached {
            self.displayed_printed.replace(separate.map(str::to_owned));
        }
    }
}
