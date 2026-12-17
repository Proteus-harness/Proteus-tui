//! Shell commands with their collapsible output and exit status.

use opencode_api::generated::{SessionMessageShell, SessionMessageShellExit, SessionMessageShellStatus, ShellID};
use opencode_store::Data;

use super::list::Context;
use crate::routes::session::shell_output::Output;
pub use crate::routes::session::shell_output::{Collapsed, collapse_shell_output};
use crate::routes::session::tools::output::{Command, CommandRow};

use crate::prelude::*;

pub struct Shell(Rc<Inner>);

struct Inner {
    app: App,
    data: Data,
    row: CommandRow,
    props: RefCell<Option<Props>>,
    /// The message's output once the shell ended: kept apart from [`Props`], so an update that changes nothing
    /// compares it instead of copying it.
    printed: RefCell<Option<String>>,
    read: RefCell<Read>,
    this: Weak<Inner>,
}

#[derive(PartialEq)]
struct Props {
    id: String,
    shell: ShellID,
    command: String,
    running: bool,
    error: Option<String>,
    background: bool,
    location: Option<String>,
    width: usize,
}

#[derive(Default)]
struct Read {
    output: Output,
    was_running: bool,
    timer: Option<TimerId>,
}

impl Shell {
    pub fn new(cx: &Context<'_>) -> Self {
        let inner = Rc::new_cyclic(|this| Inner {
            app: cx.app.clone(),
            data: cx.tui.data.clone(),
            row: CommandRow::new(cx),
            props: RefCell::default(),
            printed: RefCell::default(),
            read: RefCell::default(),
            this: this.clone(),
        });
        inner.row.header.on_click(bind!(inner, |inner| {
            let Some(expanded) = inner.row.toggle() else { return };
            if expanded {
                let background = inner.props.borrow().as_ref().is_some_and(|props| props.background);
                inner.load(!background);
            }
            inner.render();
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
        let props = Props {
            id: message.id.0.clone(),
            shell: message.shell_id.clone(),
            command: message.command.clone(),
            running: message.status == SessionMessageShellStatus::Running,
            error,
            background: shell.is_some(),
            // A session can move while its shell still runs in the original location.
            location: shell.map(|shell| shell.location.directory.clone()).or_else(|| cx.directory.map(str::to_owned)),
            width: cx.content_width(),
        };
        let printed = message.output.as_ref().map(|output| output.output.as_str());
        if self.0.printed.borrow().as_deref() != printed {
            *self.0.printed.borrow_mut() = printed.map(str::to_owned);
        } else if self.0.props.borrow().as_ref() == Some(&props) {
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
        self.0.render();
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
            if !props.running && self.printed.borrow().is_some() {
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
                    inner.render();
                }
                if read.again {
                    inner.load(true);
                }
            }),
        );
    }

    fn render(&self) {
        let props = self.props.borrow();
        let Some(props) = props.as_ref() else { return };
        let running = props.running || props.background;
        let printed = self.printed.borrow();
        let read = self.read.borrow();
        let use_page = props.running || printed.is_none();
        let output = read.output.display(printed.as_deref(), use_page, || self.row.expanded.get());
        let command = format!("{}{}", if running { "" } else { "$ " }, props.command);
        self.row.paint(Command {
            id: &props.id,
            text: &command,
            width: props.width,
            running,
            background: props.background,
            permission: false,
            has_pages: printed.is_none(),
            output: &output,
            error: props.error.as_deref(),
        });
    }
}
