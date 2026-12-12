//! Hold-to-scroll through real mouse capture, the transcript and the app's manual clock.

use std::sync::Arc;
use std::time::Duration;

use opencode_tui::dialogs::{palette, settings};
use opentui::input::{Event, MouseButton::Middle, MouseEventKind::*};
use serde_json::{Value, json};

use crate::support::{self, DIRECTORY, Fake, Harness};

const HEIGHT: u16 = 32;

fn history(tag: &str) -> Value {
    let body = (1..=80).map(|n| format!("{tag}-{n:03}")).collect::<Vec<_>>().join("\n\n");
    json!({
        "data": [{
            "id": format!("msg_{tag}_reply"), "type": "assistant", "agent": "build",
            "model": { "providerID": "p", "id": "m" },
            "time": { "created": 2000, "completed": 4000 }, "finish": "stop",
            "content": [{ "type": "text", "text": body }]
        }, support::user(&format!("msg_{tag}_start"), 1000, "Count")],
        "cursor": {}
    })
}

fn open() -> Harness {
    open_at_height(HEIGHT)
}

fn open_at_height(height: u16) -> Harness {
    let second = support::merge(support::catalog_session(), json!({ "id": "ses_b", "title": "Another session" }));
    let fake = Fake::new(move |seen| match seen.path.as_str() {
        "/api/session" => (200, json!({ "data": [support::catalog_session(), second], "cursor": {} })),
        "/api/session/ses_b" => (200, json!({ "data": second })),
        "/api/session/ses_a/message" => (200, history("row")),
        "/api/session/ses_b/message" => (200, history("other")),
        _ => support::base(seen, DIRECTORY),
    });
    let mut deps = support::deps(Arc::new(fake));
    deps.config = support::config(support::still());
    let h = support::mount_still(100, height, deps);
    h.wait_for_all(&["Model M", "row-080"]);
    h.app.idle(Duration::from_millis(50));
    h
}

/// Track both the number and the y coordinate of the first paragraph, so
/// even a single unwanted step is visible, without comparing unrelated UI.
fn first(h: &Harness) -> (u16, u16) {
    let screen = h.app.text();
    screen
        .lines()
        .enumerate()
        .find_map(|(y, line)| {
            let (_, tail) = line.split_once("row-")?;
            Some((tail.get(..3)?.parse().ok()?, y as u16))
        })
        .unwrap_or_else(|| panic!("no numbered rows:\n{screen}"))
}

fn hold(h: &Harness) -> (u16, u16) {
    let screen = h.app.text();
    let (x, y) = support::at(&screen, "row-080").expect("the newest paragraph");
    h.app.mouse(Down(Middle), x, y);
    let screen = h.app.text();
    assert!(screen.contains("▲▼"), "{screen}");
    (x, y)
}

fn quiet(h: &Harness) {
    let stopped = first(h);
    assert!(!h.app.text().contains("▲▼"));
    h.app.idle(Duration::from_secs(1));
    assert_eq!(first(h), stopped, "{}", h.app.text());
}

#[test]
fn one_drag_keeps_moving_until_release_outside_the_transcript() {
    let h = open();
    let initial = first(&h);
    let listeners = h.tui.settings.listener_count();
    let (x, y) = hold(&h);
    h.app.mouse(Drag(Middle), x, y - 1);
    h.app.idle(Duration::from_millis(500));
    assert_eq!(first(&h), initial);

    h.app.mouse(Drag(Middle), x, 0);
    h.app.idle(Duration::from_millis(250));
    let moved = first(&h);
    assert!(moved.0 < initial.0, "{}", h.app.text());
    // No more input while holding the button.
    h.app.idle(Duration::from_millis(250));
    let farther = first(&h);
    assert!(farther.0 < moved.0, "{}", h.app.text());
    h.app.mouse(Drag(Middle), x, HEIGHT - 1);
    h.app.idle(Duration::from_millis(300));
    assert!(first(&h).0 > farther.0, "{}", h.app.text());
    let held = h.app.text();
    let jump = support::at(&held, "Jump to latest").expect("the reader is still above the tail");
    let status = held.lines().nth(usize::from(jump.1)).unwrap();
    assert!(status.split_once("Jump to latest").unwrap().0.contains('▼'), "{held}");
    h.app.mouse(Up(Middle), 99, HEIGHT - 1);
    assert_eq!(h.tui.settings.listener_count(), listeners);
    assert_eq!(support::at(&h.app.text(), "Jump to latest"), Some(jump));
    quiet(&h);
}

#[test]
fn a_brief_excursion_is_not_a_step_and_a_small_offset_allows_single_steps() {
    let h = open();
    let initial = first(&h);
    let (x, y) = hold(&h);
    h.app.mouse(Drag(Middle), x, y - 2);
    h.app.idle(Duration::from_millis(20));
    h.app.mouse(Drag(Middle), x, y);
    h.app.idle(Duration::from_secs(1));
    assert_eq!(first(&h), initial);
    assert!(h.app.text().contains("▲▼"));

    h.app.mouse(Drag(Middle), x, y - 2);
    h.app.idle(Duration::from_millis(80));
    let single = first(&h);
    assert_ne!(single, initial, "{}", h.app.text());
    h.app.idle(Duration::from_millis(600));
    assert_eq!(first(&h), single);
    // Reverse directly across the dead zone. There must be no immediate
    // jump and the one opposite step must return to the original row.
    h.app.mouse(Drag(Middle), x, y + 2);
    h.app.idle(Duration::from_millis(20));
    assert_eq!(first(&h), single);
    h.app.idle(Duration::from_millis(70));
    assert_eq!(first(&h), initial);

    h.app.mouse(Drag(Middle), x, y - 2);
    h.app.idle(Duration::from_millis(10));
    h.app.mouse(Up(Middle), x, y - 2);
    quiet(&h);
    assert_eq!(first(&h), initial);
}

#[test]
fn holding_farther_than_fourteen_rows_keeps_increasing_the_speed() {
    // There is room to move the pointer 28 rows in this terminal and plenty
    // of history above it. For equal hold times each throw must cover more.
    let mut previous = None;
    for offset in [2u16, 14, 22, 28] {
        let h = open_at_height(56);
        let initial = first(&h);
        let (x, y) = hold(&h);
        assert!(y >= 28);
        h.app.mouse(Drag(Middle), x, y - offset);
        h.app.idle(Duration::from_secs(1));
        let moved = first(&h);
        assert!(moved.0 < initial.0 || moved.0 == initial.0 && moved.1 > initial.1, "{offset} {initial:?} {moved:?}");
        let progress = (initial.0 - moved.0, i32::from(moved.1) - i32::from(initial.1));
        if let Some(earlier) = previous {
            assert!(progress > earlier, "{offset} rows: {progress:?} after {earlier:?}");
        }
        previous = Some(progress);
        h.app.mouse(Drag(Middle), x, y + 1);
        h.app.idle(Duration::from_secs(1));
        assert_eq!(first(&h), moved, "neutral must cancel the repeat at distance {offset}");
        h.app.mouse(Up(Middle), x, y);
        quiet(&h);
    }
}

#[test]
fn dragging_without_pausing_does_not_restart_the_first_step() {
    let h = open();
    let initial = first(&h);
    let (x, y) = hold(&h);
    // Each pointer report arrives sooner than the first step's grace period.
    for offset in 2..=10 {
        h.app.mouse(Drag(Middle), x, y - offset);
        h.app.idle(Duration::from_millis(10));
    }
    assert_ne!(first(&h), initial);
    h.app.mouse(Up(Middle), x, y - 10);
    quiet(&h);
}

#[test]
fn losing_focus_or_opening_a_dialog_ends_the_gesture_without_a_release() {
    for blur in [true, false] {
        let h = open();
        let listeners = h.tui.settings.listener_count();
        let (x, _) = hold(&h);
        h.app.mouse(Drag(Middle), x, 0);
        h.app.idle(Duration::from_millis(200));
        let before = first(&h);
        if blur {
            h.app.event(Event::Focus(false));
            h.app.event(Event::Focus(true));
        } else {
            // Open without a key or mouse event to test overlay cancellation itself.
            palette::show(&h.tui);
            assert!(h.tui.dialogs.is_open());
            h.app.idle(Duration::from_millis(200));
            h.tui.dialogs.clear();
        }
        assert_eq!(h.tui.settings.listener_count(), listeners);
        assert_eq!(first(&h), before);
        quiet(&h);
    }
}

#[test]
fn a_floating_sidebar_ends_a_hold_even_without_a_key_or_mouse_event() {
    let h = open();
    let (x, _) = hold(&h);
    h.app.mouse(Drag(Middle), x, 0);
    h.app.idle(Duration::from_millis(200));
    let before = first(&h);
    assert!(!h.tui.frame.sidebar_shown());
    h.tui.keymap.dispatch("session.sidebar.toggle", None);
    assert!(h.tui.frame.sidebar_shown());
    h.app.idle(Duration::from_millis(250));
    h.tui.keymap.dispatch("session.sidebar.toggle", None);
    assert!(!h.tui.frame.sidebar_shown());
    assert_eq!(first(&h), before);
    quiet(&h);
}

#[test]
fn pressing_outside_or_disabling_the_setting_does_not_capture_the_mouse() {
    let h = open();
    let initial = first(&h);
    h.app.mouse(Down(Middle), 99, HEIGHT - 1);
    h.app.mouse(Drag(Middle), 5, 1);
    h.app.idle(Duration::from_millis(300));
    h.app.mouse(Up(Middle), 5, 1);
    assert_eq!(first(&h), initial);

    let (x, y) = hold(&h);
    h.app.mouse(Drag(Middle), x, 0);
    h.app.idle(Duration::from_millis(200));
    // The fake harness has no roots. This change lives only in the mounted test.
    settings::update(&h.tui, |draft| settings::set_path(draft, &["scroll", "middle_button"], json!(false)));
    assert!(!h.tui.config().info.middle_button_scroll());
    quiet(&h);
    h.app.mouse(Up(Middle), x, 0);
    let stopped = first(&h);
    h.app.mouse(Down(Middle), x, y);
    h.app.mouse(Drag(Middle), x, 0);
    h.app.idle(Duration::from_millis(300));
    assert_eq!(first(&h), stopped);
    h.app.mouse(Up(Middle), x, 0);
}

#[test]
fn a_held_button_cannot_move_a_different_session() {
    let h = open();
    let (x, _) = hold(&h);
    h.app.mouse(Drag(Middle), x, 0);
    h.app.idle(Duration::from_millis(200));
    h.tui.navigate(support::session_route("ses_b"));
    let screen = h.wait_for("other-080");
    let last = support::at(&screen, "other-080").unwrap();
    h.app.mouse(Drag(Middle), x, 1);
    h.app.idle(Duration::from_secs(1));
    let screen = h.app.text();
    assert_eq!(support::at(&screen, "other-080"), Some(last), "{screen}");
    assert!(!screen.contains("▲▼") && !screen.contains("Jump to latest"), "{screen}");
    h.app.mouse(Up(Middle), x, 1);
}
