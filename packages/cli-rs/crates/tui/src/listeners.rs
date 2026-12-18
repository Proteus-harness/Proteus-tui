//! Weakly disposed, ordered UI subscriptions. Publisher instances do not share listeners.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use opencode_ui::bind;
use opentui::keymap::Disposer;

type Entries<C> = Vec<(u64, Rc<C>)>;

pub(crate) struct Listeners<C: ?Sized> {
    entries: Rc<RefCell<Entries<C>>>,
    next: Cell<u64>,
}

impl<C: ?Sized> Default for Listeners<C> {
    fn default() -> Self {
        Self { entries: Rc::default(), next: Cell::default() }
    }
}

impl<C: ?Sized + 'static> Listeners<C> {
    pub(crate) fn subscribe(&self, listener: Rc<C>) -> Disposer {
        let id = self.next.get();
        self.next.set(id + 1);
        self.entries.borrow_mut().push((id, listener));
        let entries = Rc::downgrade(&self.entries);
        Disposer::new(bind!(entries, |entries| entries.borrow_mut().retain(|(other, _)| *other != id)))
    }

    pub(crate) fn notify(&self, mut call: impl FnMut(&C)) {
        // Take a snapshot so callbacks can add or dispose listeners (or publish recursively).
        let snapshot: Vec<_> = self.entries.borrow().iter().map(|(_, listener)| listener.clone()).collect();
        for listener in snapshot {
            call(&listener);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.borrow().len()
    }
}
