//! Move a pending steer back into the queue or delete it.

use crate::prelude::*;
use crate::routes::session::queued::{self, Action};

pub fn show(tui: &Tui, session: SessionID, message: String) {
    let options = vec![SelectOption::new("Move to queue", Action::Queue), SelectOption::new("Delete", Action::Cancel)];
    let weak = tui.weak();
    let open = Rc::new(Cell::new(true));
    let dismiss = open.clone();
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new("Pending steer", options.clone());
            props.render_filter = false;
            let open = open.clone();
            let (weak, session, message) = (weak.clone(), session.clone(), message.clone());
            props.on_select = Some(Rc::new(bind!(weak, |tui, option: &SelectOption<Action>| {
                let open = open.clone();
                queued::mutate(&tui, &session, option.value, &message, None, move |tui, done| {
                    if done && open.get() {
                        tui.dialogs.clear();
                    }
                });
            })));
            select::select(cx, props).0
        },
        // Tie the reply to this entry, not a specific theme build.
        Some(Box::new(move || dismiss.set(false))),
        DialogOptions::default(),
    );
}
