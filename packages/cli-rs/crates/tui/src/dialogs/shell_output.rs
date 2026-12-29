//! Interactive shell output with paging, live follow, and copy actions.

use opencode_api::client::Client;
use opencode_api::error::Error;
use opencode_api::generated::{
    LocationQueryInput, SessionMessageShellOutput, SessionMessageShellStatus, ShellGetInput, ShellID, ShellInfo,
    ShellOutputInput,
};
use opencode_store::Location;
use opencode_ui::dialog::{DIALOG_INSET, DialogCx, FooterAction, FooterProps, footer, layout_view};
use opentui::widget::ScrollEdge;

use opencode_util::text_boundary;

use crate::features::terminal_text;
use crate::prelude::*;

const PAGE_BYTES: i64 = 64 * 1024;
const END: i64 = 9_007_199_254_740_991;

pub fn show(tui: &Tui, shell: ShellInfo, location: Location) {
    let weak = tui.weak();
    let phase = ShellPhase::from_info(&shell);
    let finalized = shell.time.completed.is_some();
    let ShellInfo { id, command, .. } = shell;
    tui.dialogs.replace(
        move |cx| build(&weak, cx, &id, &command, (phase, finalized), location.clone()),
        None,
        DialogOptions::new(DialogSize::XLarge).key("shell-output"),
    );
    tui.dialogs.set_centered(true);
}

struct Poll {
    tui: Weak<Tui>,
    cx: Weak<DialogCx>,
    id: opencode_api::generated::ShellID,
    command: String,
    location: Location,
    phase: Cell<ShellPhase>,
    finalized: Cell<bool>,
    output: RefCell<Option<String>>,
    omitted: Cell<bool>,
    error: RefCell<String>,
    cursor: Cell<Option<i64>>,
    disposed: Cell<bool>,
    timer: Cell<Option<TimerId>>,
    copied: Cell<Option<Copied>>,
    status: Text,
    note: Text,
    text: Text,
    failure: Text,
    painted: RefCell<Option<(ShellPhase, bool, String)>>,
    scroll: ScrollBox,
    foot: View,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Copied {
    Command,
    Output,
}

#[derive(Clone, Copy)]
enum ShellPhase {
    Running,
    Timeout,
    Killed,
    Exited(Option<f64>),
}

impl ShellPhase {
    fn from_info(info: &ShellInfo) -> Self {
        match &info.status {
            SessionMessageShellStatus::Running => Self::Running,
            SessionMessageShellStatus::Timeout => Self::Timeout,
            SessionMessageShellStatus::Killed => Self::Killed,
            _ => Self::Exited(info.exit),
        }
    }

    fn same_caption(self, other: Self) -> bool {
        match (self, other) {
            (Self::Running, Self::Running) | (Self::Timeout, Self::Timeout) | (Self::Killed, Self::Killed) => true,
            (Self::Exited(a), Self::Exited(b)) => a.map(f64::to_bits) == b.map(f64::to_bits),
            _ => false,
        }
    }

    fn caption(self) -> String {
        match self {
            Self::Running => "Running".to_owned(),
            Self::Timeout => "Timed out".to_owned(),
            Self::Killed => "Killed".to_owned(),
            Self::Exited(Some(code)) => format!("Exited · code {code}"),
            Self::Exited(None) => "Exited".to_owned(),
        }
    }
}

/// What one load read: the info while the shell ran, the first cursor on the first load, and a page.
struct Loaded {
    info: Option<ShellInfo>,
    start: Option<i64>,
    page: SessionMessageShellOutput,
}

fn build(
    tui: &Weak<Tui>,
    cx: &Rc<DialogCx>,
    id: &ShellID,
    command: &str,
    (phase, finalized): (ShellPhase, bool),
    location: Location,
) -> View {
    let app = &cx.app;
    let theme = &cx.theme;
    let height = (i32::from(app.size().1) * 6 / 10 - 6).max(3) as u32;

    let status = Text::new(app, "").fg(theme.text.muted);
    let close = Text::new(app, "esc").fg(theme.text.muted).shrink(0.0);
    let dialogs = cx.dialogs.clone();
    close.mouse_pointer(MousePointer::POINTER).on_mouse(move |_, event| {
        if matches!(event.kind, MouseEventKind::Up(_)) {
            dialogs.clear();
        }
    });
    let header = View::new(app)
        .row()
        .justify(Justify::SpaceBetween)
        .gap(if cx.width() < 60 { 1 } else { 2 })
        .child(&Text::new(app, "Shell output").fg(theme.text.base).bold().grow(1.0))
        .child(&status)
        .child(&close);

    let note = Text::new(app, "Earlier output omitted · showing recent output").fg(theme.text.muted).visible(false);
    let text = Text::new(app, "").fg(theme.text.base).wrap(WrapMode::Word);
    let scroll = cx.scroll_box().scrollbars(false).sticky(true).sticky_start(ScrollEdge::Bottom).height(height);
    scroll.add(&text);
    let failure = Text::new(app, "").fg(theme.text.feedback.error.base).visible(false);
    let body = View::new(app)
        .gap(1)
        .child(&Text::new(app, command.to_owned()).fg(theme.text.muted).max_height(3).wrap(WrapMode::Word))
        .child(&note)
        .child(&scroll)
        .child(&failure);

    let poll = Rc::new(Poll {
        tui: tui.clone(),
        cx: Rc::downgrade(cx),
        id: id.clone(),
        command: command.to_owned(),
        location,
        phase: Cell::new(phase),
        finalized: Cell::new(finalized),
        output: RefCell::new(None),
        omitted: Cell::new(false),
        error: RefCell::new(String::new()),
        cursor: Cell::new(None),
        disposed: Cell::new(false),
        timer: Cell::new(None),
        copied: Cell::new(None),
        status,
        note,
        text,
        failure,
        painted: RefCell::default(),
        scroll: scroll.clone(),
        foot: View::new(app),
    });
    let kept = cx.keep(bind!(poll, |poll| {
        let read = (poll.phase.get(), poll.output.borrow().clone(), poll.omitted.get());
        Some((read, poll.error.borrow().clone(), poll.cursor.get(), poll.copied.get(), poll.scroll.scroll_position()))
    }));
    if let Some(((phase, output, omitted), error, cursor, copied, (x, y))) = kept.flatten() {
        poll.phase.set(phase);
        *poll.output.borrow_mut() = output;
        poll.omitted.set(omitted);
        *poll.error.borrow_mut() = error;
        poll.cursor.set(cursor);
        poll.copied.set(copied);
        scroll.scroll_to(x, y);
    }

    let page = f64::from(height);
    let scroll_command = |key: &str, title: &str, run: fn(&ScrollBox, f64)| {
        let scroll = scroll.clone();
        TuiCommand::inline(key, move |_, _| run(&scroll, page)).title(title).group("Shell")
    };
    let copy_command = |key: &str, title: &str, kind: Copied| {
        TuiCommand::inline(key, bind!(poll, |poll, _, _| poll.copy(kind))).title(title).group("Shell")
    };
    cx.layer(KeymapLayer::new(vec![
        copy_command("c", "Copy command", Copied::Command),
        copy_command("o", "Copy output", Copied::Output),
        scroll_command("up", "Scroll output up", |scroll, _| {
            scroll.scroll_by(0.0, -1.0);
        }),
        scroll_command("down", "Scroll output down", |scroll, _| {
            scroll.scroll_by(0.0, 1.0);
        }),
        scroll_command("pageup", "Previous output page", |scroll, page| {
            scroll.scroll_by(0.0, -page);
        }),
        scroll_command("pagedown", "Next output page", |scroll, page| {
            scroll.scroll_by(0.0, page);
        }),
        scroll_command("home", "First loaded output", |scroll, _| {
            scroll.scroll_to(0.0, 0.0);
        }),
        scroll_command("end", "Follow shell output", |scroll, _| {
            scroll.scroll_to_bottom();
        }),
    ]));

    poll.render(true);
    poll.draw_footer();
    let stop = poll.clone();
    let app_for_stop = app.clone();
    cx.on_close(Disposer::new(move || {
        stop.disposed.set(true);
        if let Some(timer) = stop.timer.take() {
            app_for_stop.cancel_timer(timer);
        }
    }));
    poll.poll();
    layout_view(cx, &header, &body, Some(&poll.foot), DIALOG_INSET, 1)
}

impl Poll {
    /// Reads once, then schedules the next read: at once while pages remain, after a second once caught up, and never
    /// after the shell is gone or its final output has been displayed.
    fn poll(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let client = tui.data.client().clone();
        let running = matches!(self.phase.get(), ShellPhase::Running);
        let future = load(client, self.id.clone(), self.location.directory.clone(), running, self.cursor.get());
        // The close disposer owns the mounted dialog. Pending I/O must not retain its widgets or output.
        let poll = Rc::downgrade(self);
        tui.app.spawn(future, move |cx, result| {
            let Some(poll) = poll.upgrade() else { return };
            if poll.disposed.get() {
                return;
            }
            let (more, done, output_changed) = match result {
                Ok(loaded) => {
                    let caught_up = loaded.page.cursor >= loaded.page.size;
                    let (more, output_changed) = poll.apply(loaded);
                    let done = caught_up && poll.finalized.get() && !matches!(poll.phase.get(), ShellPhase::Running);
                    (more, done, output_changed)
                }
                Err(error) => {
                    let missing = error.reason() == "ShellNotFoundError";
                    *poll.error.borrow_mut() = if missing {
                        "Shell output is no longer available.".to_owned()
                    } else {
                        "Unable to read shell output. Retrying…".to_owned()
                    };
                    (false, missing, false)
                }
            };
            poll.render(output_changed);
            if done {
                return;
            }
            let next = Rc::downgrade(&poll);
            let delay = if more { Duration::ZERO } else { Duration::from_secs(1) };
            poll.timer.set(Some(cx.set_timeout(delay, move |_| {
                if let Some(next) = next.upgrade().filter(|next| !next.disposed.get()) {
                    next.poll();
                }
            })));
        });
    }

    /// Takes a load in; reports whether more output is waiting and whether the text needs rebuilding.
    fn apply(&self, loaded: Loaded) -> (bool, bool) {
        if let Some(info) = loaded.info {
            self.finalized.set(info.time.completed.is_some());
            self.phase.set(ShellPhase::from_info(&info));
        }
        if let Some(start) = loaded.start {
            self.omitted.set(start > 0);
        }
        // A live shell's last character may be incomplete: the server then keeps the cursor, and the next read waits.
        let advanced = self.cursor.get().or(loaded.start).is_none_or(|cursor| loaded.page.cursor > cursor);
        self.cursor.set(Some(loaded.page.cursor));
        let mut output = self.output.borrow_mut();
        let changed = output.is_none() || !loaded.page.output.is_empty();
        if changed {
            let limit = PAGE_BYTES as usize;
            let dropped = match output.as_mut() {
                Some(next) => append_tail(next, &loaded.page.output, limit),
                None => {
                    let (first, dropped) = first_page(loaded.page.output, limit);
                    *output = Some(first);
                    dropped
                }
            };
            if dropped {
                self.omitted.set(true);
            }
        }
        self.error.borrow_mut().clear();
        (advanced && loaded.page.cursor < loaded.page.size, changed)
    }

    fn render(&self, output_changed: bool) {
        let (phase, omitted) = (self.phase.get(), self.omitted.get());
        let error = self.error.borrow();
        let metadata_changed = {
            let mut painted = self.painted.borrow_mut();
            if painted.as_ref().is_some_and(|(shown_phase, shown_omitted, shown_error)| {
                shown_phase.same_caption(phase) && *shown_omitted == omitted && shown_error == error.as_str()
            }) {
                false
            } else {
                self.status.set_text(phase.caption());
                self.note.visible(omitted);
                self.failure.set_text(error.as_str());
                self.failure.visible(!error.is_empty());
                *painted = Some((phase, omitted, error.clone()));
                true
            }
        };
        if !output_changed && !metadata_changed {
            return;
        }
        if output_changed {
            let text = self.shown();
            self.text.set_text(if !text.is_empty() {
                text
            } else if self.output.borrow().is_none() {
                "Loading output…".to_owned()
            } else {
                "No captured output. Output redirected to files is not shown here.".to_owned()
            });
        }
        if let Some(tui) = self.tui.upgrade() {
            tui.app.request_redraw();
        }
    }

    /// The output without ANSI codes and with `\n` line ends.
    fn shown(&self) -> String {
        let output = self.output.borrow();
        terminal_text::plain(output.as_deref().unwrap_or_default())
    }

    fn copy(self: &Rc<Self>, kind: Copied) {
        let Some(tui) = self.tui.upgrade() else { return };
        let value = match kind {
            Copied::Command => self.command.clone(),
            Copied::Output => self.shown(),
        };
        if value.is_empty() {
            return;
        }
        if !crate::features::selection::put(&tui.app, &value) {
            tui.toasts.error("Failed to copy to clipboard");
            return;
        }
        self.copied.set(Some(kind));
        // A footer action runs inside the footer it replaces, so the redraw waits.
        tui.app.defer(bind!(self, |poll, _| poll.draw_footer()));
    }

    /// The new-designs footer: follow, then a copy action for the command and the output that reads `✓ copied`
    /// once it copied.
    fn draw_footer(self: &Rc<Self>) {
        let Some(cx) = self.cx.upgrade() else { return };
        let scroll = self.scroll.clone();
        let mut follow = FooterAction::new("follow").key("end");
        follow.on_trigger = Some(Rc::new(move || {
            scroll.scroll_to_bottom();
        }));
        let copies =
            [(Copied::Command, "copy command", "c"), (Copied::Output, "copy output", "o")].map(|(kind, title, key)| {
                let mut action = if self.copied.get() == Some(kind) {
                    let mut action = FooterAction::new("✓ copied");
                    action.color = Some(cx.theme.text.feedback.success.base);
                    action
                } else {
                    FooterAction::new(title).key(key)
                };
                action.on_trigger = Some(Rc::new(bind!(self, |poll| poll.copy(kind))));
                action
            });
        self.foot.clear();
        self.foot.add(&footer(
            &cx,
            FooterProps { primary: [vec![follow], copies.to_vec()].concat(), ..FooterProps::default() },
        ));
    }
}

/// Keep only the bounded tail, without ever growing the buffer to hold both full pages.
fn append_tail(buffer: &mut String, page: &str, limit: usize) -> bool {
    if buffer.len().saturating_add(page.len()) <= limit {
        buffer.push_str(page);
        return false;
    }
    if buffer.is_empty() {
        let tail = output_tail(page, limit);
        buffer.push_str(tail);
        return tail.len() != page.len();
    }
    let page_units = if page.is_ascii() { page.len() } else { page.encode_utf16().count() };
    let Some(left) = limit.checked_sub(page_units) else {
        buffer.clear();
        buffer.push_str(output_tail(page, limit));
        return true;
    };
    let old = output_tail(buffer, left);
    let drop = buffer.len() - old.len();
    if drop != 0 {
        buffer.drain(..drop);
    }
    buffer.push_str(page);
    drop != 0
}

/// The first reply already owns its text. Keep that allocation only
/// when all of it fits and it carries no unused capacity.
fn first_page(page: String, limit: usize) -> (String, bool) {
    let tail = output_tail(&page, limit);
    let dropped = tail.len() != page.len();
    if !dropped && page.capacity() == page.len() { (page, false) } else { (tail.to_owned(), dropped) }
}

/// An ASCII suffix uses one byte per unit. The prefix does not have to be ASCII.
fn output_tail(text: &str, limit: usize) -> &str {
    if limit >= 512 && text.len() > limit {
        let start = text.len() - limit;
        let suffix = &text.as_bytes()[start..];
        // Reject multilingual logs ending in non-ASCII without scanning the whole suffix.
        let (head, tail) = suffix.split_at(suffix.len() - 64);
        if tail.is_ascii() && head.is_ascii() {
            // The first ASCII byte cannot be inside a UTF-8 scalar.
            return &text[start..];
        }
    }
    text_boundary::tail(text, limit)
}

async fn load(
    client: Client,
    id: opencode_api::generated::ShellID,
    directory: String,
    running: bool,
    cursor: Option<i64>,
) -> Result<Loaded, Error> {
    let location = || Some(LocationQueryInput { directory: Some(directory.clone()) });
    let info = match running {
        true => Some(client.shell_get(&ShellGetInput { id: id.clone(), location: location() }).await?.data),
        false => None,
    };
    let (cursor, start) = match cursor {
        Some(cursor) => (cursor, None),
        None => {
            let head = client
                .shell_output(&ShellOutputInput {
                    id: id.clone(),
                    location: location(),
                    cursor: Some(END),
                    limit: None,
                })
                .await?;
            let start = (head.data.size - PAGE_BYTES).max(0);
            (start, Some(start))
        }
    };
    let page = client
        .shell_output(&ShellOutputInput { id, location: location(), cursor: Some(cursor), limit: Some(PAGE_BYTES) })
        .await?
        .data;
    Ok(Loaded { info, start, page })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_suffix_can_start_just_after_a_multibyte_prefix_or_cross_a_page() {
        let tail = "x".repeat(512);
        let page = format!("🦀{tail}");
        assert_eq!(output_tail(&page, 512), tail);
        let mut buffer = page;
        assert!(append_tail(&mut buffer, "ok", 514));
        assert_eq!(buffer, tail + "ok");
    }

    #[test]
    fn first_page_moves_fitted_storage_and_preserves_the_existing_tail() {
        let text = "猫".repeat(4096);
        let page = text.clone().into_boxed_str().into_string();
        let address = page.as_ptr();
        let (retained, dropped) = first_page(page, 4096);
        assert!(!dropped);
        assert_eq!(retained.as_ptr(), address);
        assert_eq!(retained, text);

        let mut spare = String::with_capacity(4096);
        spare.push_str("abc");
        let (trimmed, dropped) = first_page(spare, 64);
        assert_eq!(trimmed, "abc");
        assert!(!dropped);
        assert!(trimmed.capacity() < 4096);

        for text in ["", "a🦀", "é猫\x1b[", "ab\r\n"] {
            for limit in 0..=text.len() {
                let mut expected = String::new();
                let dropped = append_tail(&mut expected, text, limit);
                assert_eq!(first_page(text.to_owned(), limit), (expected, dropped));
            }
        }
    }

    #[test]
    fn output_pages_preserve_utf16_cuts_and_raw_escape_fragments() {
        let before = format!("{}末\x1b[", "é🐱e\u{301}".repeat(650));
        let page = format!("31m{}🐱", "warning\r\n".repeat(47));
        for limit in [0, 1, 2, 255, 256, 511, 512, 513, 1024, 4096] {
            let joined = format!("{before}{page}");
            let want = text_boundary::tail(&joined, limit);
            let mut buffer = before.clone();
            assert_eq!(append_tail(&mut buffer, &page, limit), want.len() != joined.len());
            assert_eq!(buffer, want);
        }
    }
}
