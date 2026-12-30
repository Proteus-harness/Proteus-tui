//! Shell tool view with paged output for named shells.

use std::borrow::Cow;

use opencode_api::generated::ShellID;
use opencode_ui::tool_info::ShellInput;

use super::dispatch::{Props, Status, format_path};
use super::output::{Command, CommandRow, ResultText};
use crate::prelude::*;
use crate::routes::session::messages::list::Context;
use crate::routes::session::shell_output::Output;

pub struct Shell(Rc<Inner>);

struct Inner {
    tui: Weak<Tui>,
    app: App,
    row: CommandRow,
    call: RefCell<Option<Call>>,
    /// The output of a call without a shell ID, or of a stopped one: kept apart from [`Call`], so an update that
    /// changes nothing compares it instead of copying it.
    printed: RefCell<Option<ResultText>>,
    output: RefCell<Output>,
    was_running: Cell<bool>,
    listed: Cell<bool>,
    interval: Cell<Option<TimerId>>,
}

#[derive(Clone, PartialEq)]
struct Call {
    id: String,
    exec: bool,
    shell: Option<String>,
    command: Option<String>,
    workdir: String,
    status: Status,
    background: bool,
    permission: bool,
    error: Option<String>,
    width: usize,
    directory: Option<String>,
}

impl Call {
    /// The new call has no command or error yet. Compare the remaining fields
    /// and move equal text from the previous call, even on a sibling's update.
    fn reuse_text(&mut self, previous: Option<Self>, command: Option<&str>, error: Option<&str>) -> bool {
        let (same_command, same_error, same_rest, old_command, old_error) = match previous {
            Some(mut old) => {
                let (same_command, same_error) = (old.command.as_deref() == command, old.error.as_deref() == error);
                let (old_command, old_error) = (old.command.take(), old.error.take());
                (same_command, same_error, same_command && same_error && old == *self, old_command, old_error)
            }
            None => (false, false, false, None, None),
        };
        self.command = if same_command { old_command } else { command.map(str::to_owned) };
        self.error = if same_error { old_error } else { error.map(str::to_owned) };
        same_command && same_error && same_rest
    }
}

impl Shell {
    pub fn new(cx: &Context<'_>) -> Self {
        let inner = Rc::new(Inner {
            tui: cx.tui.weak(),
            app: cx.app.clone(),
            row: CommandRow::new(cx),
            call: RefCell::default(),
            printed: RefCell::default(),
            output: RefCell::default(),
            was_running: Cell::new(false),
            listed: Cell::new(false),
            interval: Cell::new(None),
        });
        inner.row.header.on_click(bind!(inner, |inner| {
            let Some(expanded) = inner.row.toggle() else { return };
            inner.refresh();
            if expanded {
                inner.load(!inner.background_running());
            }
            inner.watch();
            inner.paint();
        }));
        Self(inner)
    }

    pub fn root(&self) -> &View {
        self.0.row.root()
    }

    pub fn restyle(&self, _cx: &Context<'_>) {
        self.0.row.restyle();
    }

    pub fn update(&self, cx: &Context<'_>, props: &Props<'_>) {
        let shell = props.metadata.get("shellID").and_then(serde_json::Value::as_str).map(str::to_owned);
        let status = props.status();
        // A session can move while its shell still runs in the original location.
        let directory = shell
            .as_ref()
            .and_then(|id| cx.state.shell(&ShellID(id.clone())).map(|shell| shell.location.directory.clone()))
            .or(cx.directory.map(str::to_owned));
        let stopped = stopped(props);
        let printed = || match stopped {
            Some((output, _)) => Some(Cow::Borrowed(output)),
            None if shell.is_some() => None,
            None => props.output(),
        };
        // A sibling's update or a refit changes none of the output: compare it with what shows before copying it.
        let same = match stopped {
            None if shell.is_none() => props.output_is(self.0.printed.borrow().as_deref()),
            _ => self.0.printed.borrow().as_deref() == printed().as_deref(),
        };
        if !same {
            *self.0.printed.borrow_mut() = printed().map(|text| ResultText::printed(text.into_owned()));
        }
        let input = ShellInput(props.input);
        let exec = props.part.name == "exec_command";
        let command = if exec {
            input.cmd().non_empty().or(input.command().non_empty())
        } else {
            input.command().non_empty().or(input.cmd().non_empty())
        };
        let mut call = Call {
            id: props.part.id.clone(),
            exec,
            shell,
            command: None,
            workdir: format_path(cx, input.workdir().non_empty().or(input.cwd().non_empty())),
            status,
            background: status == Status::Completed
                && props.metadata.get("status").and_then(serde_json::Value::as_str) == Some("running"),
            permission: props.permission,
            error: None,
            width: cx.content_width(),
            directory,
        };
        let listed = call.shell.as_ref().is_some_and(|id| cx.state.shell(&ShellID(id.clone())).is_some());
        let error = stopped.map(|(_, notice)| notice).or(props.error());
        let previous = self.0.call.take();
        let first = previous.is_none();
        let same_call = call.reuse_text(previous, command, error);
        let unchanged = self.0.listed.replace(listed) == listed && same && same_call;
        self.0.call.replace(Some(call));
        self.0.row.expanded.key(format!("shell {}", props.part.id));
        // A row built again for a call the reader opened reads its output, as the click that opened it did.
        if first && self.0.row.expanded.get() {
            self.0.load(!self.0.background_running());
        }
        self.0.watch();
        // A change to another part of the message updates this row too: nothing it shows changed.
        if !unchanged {
            self.0.paint();
        }
    }
}

/// `stoppedShell`: a call the user stopped fails with its output followed by a notice, which its metadata names. Its
/// output shows like a finished call's and only the notice as the error. A plugin that rewrote the error gets it shown
/// as is.
fn stopped<'a>(props: &'a Props<'_>) -> Option<(&'a str, &'a str)> {
    if props.status() != Status::Error || props.metadata.get("interrupted") != Some(&serde_json::Value::Bool(true)) {
        return None;
    }
    let notice =
        props.metadata.get("notice").and_then(serde_json::Value::as_str).filter(|notice| !notice.is_empty())?;
    let output = props.error()?.strip_suffix(notice)?;
    Some((output.trim_end_matches('\n'), notice))
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl Inner {
    fn background_running(&self) -> bool {
        self.listed.get()
    }

    fn refresh(&self) {
        let Some(id) = self.call.borrow().as_ref().and_then(|call| call.shell.clone()) else { return };
        let listed = self.tui.upgrade().is_some_and(|tui| tui.data.read(|state| state.shell(&ShellID(id)).is_some()));
        self.listed.set(listed);
    }

    /// The polling effect: read the output every second while the shell runs (a background one only
    /// while expanded), and drain it once when the shell stops.
    fn watch(self: &Rc<Self>) {
        if !self.background_running() {
            self.stop();
            if self.was_running.replace(false) {
                self.load(true);
            }
            return;
        }
        let background = self.call.borrow().as_ref().is_some_and(|call| call.background);
        // A named foreground process already has a live stream. Show it once,
        // but let the reader close it while polling continues.
        if !self.was_running.replace(true) && !background && !self.row.expanded.get() {
            self.row.expanded.flip();
        }
        if background && !self.row.expanded.get() {
            self.stop();
            return;
        }
        if self.interval.get().is_some() {
            return;
        }
        self.load(false);
        let timer = self.app.set_interval(
            Duration::from_secs(1),
            bind!(self, |inner, _| {
                inner.refresh();
                if inner.background_running() {
                    inner.load(false);
                    return;
                }
                inner.watch();
                inner.paint();
            }),
        );
        self.interval.set(Some(timer));
    }

    fn stop(&self) {
        if let Some(timer) = self.interval.take() {
            self.app.cancel_timer(timer);
        }
    }

    fn load(self: &Rc<Self>, drain: bool) {
        let (id, directory) = {
            let call = self.call.borrow();
            let Some(call) = call.as_ref() else { return };
            if call.status == Status::Completed && self.printed.borrow().is_some() {
                return;
            }
            let Some(id) = &call.shell else { return };
            (ShellID(id.clone()), call.directory.clone())
        };
        let Some(tui) = self.tui.upgrade() else { return };
        let pages = self.output.borrow_mut().start(tui.data.client(), id, directory, drain);
        let Some(pages) = pages else { return };
        tui.app.spawn(
            pages,
            bind!(self, |inner, _, pages| {
                let read = inner.output.borrow_mut().finish(pages);
                if read.again {
                    inner.load(true);
                }
                // A poll of a running shell that read nothing shows nothing new.
                if read.changed {
                    inner.paint();
                }
            }),
        );
    }

    fn paint(&self) {
        let call = self.call.borrow();
        let Some(call) = call.as_ref() else { return };
        let running = matches!(call.status, Status::Running | Status::Streaming) || self.background_running();
        let mut label = if call.exec {
            "exec_command".to_owned()
        } else if running {
            String::new()
        } else {
            "$".to_owned()
        };
        if let Some(command) = &call.command {
            if !label.is_empty() {
                label.push(' ');
            }
            if !call.workdir.is_empty() && call.workdir != "." {
                label.push_str(&format!("cd {} && ", call.workdir));
            }
            let shown = super::output::visible_command_suffix(&label, command, call.width, call.background);
            label.push_str(shown);
        } else if !call.exec {
            label = if running { "Writing command…" } else { "shell" }.to_owned();
        }

        let printed = self.printed.borrow();
        let pages = self.output.borrow();
        let use_page = call.shell.is_some() && !(call.status == Status::Completed && printed.is_some());
        let output = pages.display(printed.as_deref(), use_page, || self.row.expanded.get());
        self.row.paint(Command {
            id: &call.id,
            text: &label,
            width: call.width,
            running,
            background: call.background,
            permission: call.permission,
            has_pages: call.shell.is_some(),
            output,
            shared_output: printed.as_ref().and_then(ResultText::shared),
            error: call.error.as_deref(),
        });
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn call() -> Call {
        Call {
            id: "c".into(), exec: true, shell: None, command: None, workdir: ".".into(),
            status: Status::Error, background: false, permission: false, error: None, width: 80, directory: None,
        }
    }

    #[test]
    fn shell_reuse_preserves_exact_text_and_every_other_field() {
        let command = "echo 😀".repeat(8192);
        let error = "error\n".repeat(32768);
        let mut old = call();
        old.command = Some(command.clone());
        old.error = Some(error.clone());
        let command_allocation = old.command.as_ref().unwrap().as_ptr();
        let error_allocation = old.error.as_ref().unwrap().as_ptr();
        let mut next = call();
        assert!(next.reuse_text(Some(old.clone()), Some(&command), Some(&error)));
        let mut resized = call();
        resized.width = 90;
        assert!(!resized.reuse_text(Some(old), Some(&command), Some(&error)));
        assert_eq!(resized.command.as_ref().unwrap().as_ptr(), command_allocation);
        assert_eq!(resized.error.as_ref().unwrap().as_ptr(), error_allocation);
        let mut changed = call();
        assert!(!changed.reuse_text(Some(resized), None, Some("another error")));
        assert_eq!(changed.command, None);
        assert_eq!(changed.error.as_deref(), Some("another error"));
        let mut first = call();
        assert!(!first.reuse_text(None, None, None));
        let mut blank = call();
        assert!(blank.reuse_text(Some(first), None, None));
    }
}
