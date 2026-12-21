//! Rename a session or generate its title.

use opencode_api::generated::SessionUpdateInput;
use opencode_ui::prompt::{Prompt, PromptProps, prompt};

use crate::prelude::*;

pub fn show(tui: &Tui, session: SessionID, title: Option<String>) {
    let rename = Rc::new(Rename {
        tui: tui.weak(),
        session,
        prompt: RefCell::default(),
        pending: Cell::new(false),
    });
    tui.dialogs.replace(
        move |cx| {
            let weak = Rc::downgrade(&rename);
            let (view, handle) = prompt(
                cx,
                PromptProps {
                    title: "Rename session".into(),
                    placeholder: Some("Session title".into()),
                    value: title.clone(),
                    busy: rename.pending.get(),
                    busy_text: Some("Renaming session…".into()),
                    on_confirm: Some(Rc::new(bind!(weak, |rename, title: &str| rename.submit(title)))),
                    ..PromptProps::default()
                },
            );
            *rename.prompt.borrow_mut() = Some(handle);
            let owner = rename.clone();
            // Restyling binds the new prompt to the same pending rename. Closing
            // the dialog retires the handle, so a late reply cannot clear a replacement.
            cx.on_close(Disposer::new(move || {
                owner.prompt.borrow_mut().take();
            }));
            view
        },
        None,
        DialogOptions::default(),
    );
}

struct Rename {
    tui: Weak<Tui>,
    session: SessionID,
    prompt: RefCell<Option<Prompt>>,
    pending: Cell<bool>,
}

impl Rename {
    fn submit(self: &Rc<Self>, title: &str) {
        let title = title.trim();
        if title.is_empty() || self.pending.get() {
            return;
        }
        let (Some(tui), Some(prompt)) = (self.tui.upgrade(), self.prompt.borrow().clone()) else { return };
        self.pending.set(true);
        prompt.set_busy(true);

        let client = tui.data.client().clone();
        let input = SessionUpdateInput {
            session_id: self.session.clone(),
            title: Some(title.to_owned()),
            ..SessionUpdateInput::default()
        };
        let owner = Rc::downgrade(self);
        tui.app.spawn(
            async move { client.session_update(&input).await },
            bind!(tui, |tui, _, result| {
                let current = owner.upgrade().and_then(|owner| {
                    owner.pending.set(false);
                    owner.prompt.borrow().clone()
                });
                match result {
                    Ok(()) if current.is_some() => tui.dialogs.clear(),
                    Ok(()) => {}
                    Err(error) => {
                        if let Some(current) = current {
                            current.set_busy(false);
                        }
                        tui.toasts.show(
                            ToastOptions::new(Variant::Error, format!("Failed to rename session: {error}"))
                                .duration(Duration::from_millis(5000)),
                        );
                    }
                }
            }),
        );
    }
}
