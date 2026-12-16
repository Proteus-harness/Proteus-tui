//! Replies and cancellations for built-in Rust plugins. A closed mount cannot receive a late answer.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use opencode_plugin_abi::{self as abi, HostRequest, Request};

use crate::{Host, defer};

#[cfg(test)]
thread_local! {
    /// The features a test's host tables state instead, as an older host's would: a library then lowers what that host
    /// lacks, and the host does what such a host does for a feature that changes its behavior ([`serves`]).
    pub(crate) static STATED: std::cell::Cell<Option<&'static [u8]>> = const { std::cell::Cell::new(None) };
}

/// Whether the host serves `feature`, which it states ([`HostApi::features`]): it does only what it states, as a host
/// that lacks the feature would not (`focus-input`'s focus of a field).
pub(crate) fn serves(feature: &str) -> bool {
    #[cfg(test)]
    if let Some(stated) = STATED.get() {
        return serde_json::from_slice::<Vec<String>>(stated)
            .is_ok_and(|stated| stated.iter().any(|name| name == feature));
    }
    abi::FEATURES.contains(&feature)
}

// The host ABI is exhaustive. A new request or field still requires a conscious review here.
/// Whether `request` asks for an effect, which a render may not. Every request is sorted, so a new one has to say.
#[allow(dead_code)]
fn effect(request: &HostRequest) -> bool {
    match request {
        HostRequest::Toast { variant: _, message: _, title: _, session: _ }
        | HostRequest::StorageSet { key: _, value: _ }
        | HostRequest::StorageMerge { key: _, fields: _ }
        | HostRequest::OpenRoute { name: _ }
        | HostRequest::Dispatch { name: _, input: _ }
        | HostRequest::SetEnabled { name: _, enabled: _ }
        | HostRequest::Attention(_)
        | HostRequest::Navigate { route: _ }
        | HostRequest::Fetch(_)
        | HostRequest::Dialog { dialog: _ }
        | HostRequest::Copy { text: _, then: _ }
        | HostRequest::ComposerEdit { edit: _ }
        | HostRequest::SetVariant { variant: _ }
        | HostRequest::SetModel { provider: _, model: _ }
        | HostRequest::Tab { edit: _ }
        | HostRequest::ClearSelection
        | HostRequest::Foreground(_)
        | HostRequest::Timer { ms: _ }
        | HostRequest::CancelTimer { id: _ }
        | HostRequest::Title { title: _ }
        | HostRequest::SetTheme { name: _ }
        | HostRequest::InstallTheme { name: _, theme: _ }
        | HostRequest::SetSetting { name: _, value: _ }
        | HostRequest::Scroll { target: _, verb: _ }
        | HostRequest::OpenPanel(_)
        | HostRequest::ClosePanel { surface: _ }
        | HostRequest::Overlay(_)
        | HostRequest::CloseOverlay { surface: _ }
        | HostRequest::Focus { node: _ }
        | HostRequest::Blur
        | HostRequest::SetMode { mode: _ }
        | HostRequest::ReleaseKeys => true,
        HostRequest::Log { level: _, message: _ }
        | HostRequest::StorageGet { key: _ }
        | HostRequest::StorageKey { key: _ }
        | HostRequest::Color { token: _ }
        | HostRequest::Session { id: _ }
        | HostRequest::Family { id: _ }
        | HostRequest::Messages { id: _ }
        | HostRequest::Message { session: _, message: _ }
        | HostRequest::Models { location: _ }
        | HostRequest::Model
        | HostRequest::Limits
        | HostRequest::Providers { location: _ }
        | HostRequest::Info
        | HostRequest::Plugins
        | HostRequest::Setting { name: _ }
        | HostRequest::ImageSize { bytes: _ }
        | HostRequest::ImageBounds
        | HostRequest::UtcOffset { at: _ }
        | HostRequest::Measure { text: _ }
        | HostRequest::McpServers { location: _ }
        | HostRequest::Integrations { location: _ }
        | HostRequest::Vcs { location: _ }
        | HostRequest::Route
        | HostRequest::Interactive
        | HostRequest::Shortcut { name: _ }
        | HostRequest::DialogOpen { key: _ }
        | HostRequest::Composer
        | HostRequest::Checkpoint
        | HostRequest::Rollback { mark: _ }
        | HostRequest::Variants
        | HostRequest::TabsEnabled
        | HostRequest::Tabs
        | HostRequest::KeymapPending
        | HostRequest::KeymapActive
        | HostRequest::KeymapCommands
        | HostRequest::Shortcuts { name: _ }
        | HostRequest::Selection
        | HostRequest::Owner
        | HostRequest::SetOwner { owner: _ }
        | HostRequest::Theme
        | HostRequest::Themes
        | HostRequest::ScrollState { target: _ }
        | HostRequest::Anchors { target: _, group: _ }
        | HostRequest::TopAnchor { target: _, group: _, inset: _ }
        | HostRequest::Transcript
        | HostRequest::Rect { node: _ }
        | HostRequest::Focused
        | HostRequest::InputMode
        | HostRequest::Sessions
        | HostRequest::Pending { id: _ } => false,
    }
}

/// A linked plugin that receives replies and cancellations.
pub(crate) trait Answers {
    /// Whether a reply may still reach it: it lives and its activation did not end.
    fn live(&self) -> bool;
    fn owner(&self) -> Weak<dyn Host>;
    /// Hands it the reply, as its `on-reply` call.
    fn answer(self: Rc<Self>, request: Request);
    /// The owning mount closed. Notify the plugin once, never after its reply.
    fn cancel(self: Rc<Self>, request: abi::RequestId);
    /// Whether [`Answers::cancel`] tells it anything, so a mount's close queues a cancel for it at all.
    fn cancels(&self) -> bool;
    /// Lets go at once of what the host holds for `request`, which its mount's close cancelled: a timer's schedule.
    fn release(&self, _request: abi::RequestId) {}
}

/// Calls `send` unless the instance `guest` names is destroyed or its activation ended, as a call that panicked after
/// the one that asked for it ends it, or the mount that owns it closed: a fetch or a program in the foreground. Its
/// reply goes to the instance as `request` on the effect queue, unless the instance is destroyed or that mount closed
/// by then, as in process: a reply never reaches a mount opened again.
pub(crate) fn reply_to(
    guest: &Weak<dyn Answers>,
    host: &dyn Host,
    request: abi::RequestId,
    mount: Option<Weak<()>>,
    send: impl FnOnce(&dyn Host, crate::Reply),
) {
    let Some(running) = guest.upgrade().filter(|guest| guest.live()) else { return };
    if let Some(mount) = &mount {
        if mount.upgrade().is_none() {
            return running.cancel(request);
        }
        // Past the cap the request is not sent, and its reply is that refusal.
        if !wait(mount, guest, request) {
            let error = format!("more than {MOUNT_REQUESTS} requests of the plugin's mounts wait");
            return running.answer(Request::Reply { id: request, result: Err(error) });
        }
    }
    let (guest, owner) = (guest.clone(), running.owner());
    send(
        host,
        Box::new(move |result| {
            defer(&owner, move |_| {
                // A mount's request its mount's close cancelled already ([`cancel_closed`]) waits no more.
                let waiting = mount.is_none() || take_inflight(request);
                let Some(guest) = guest.upgrade().filter(|_| waiting) else { return };
                match mount.as_ref().is_none_or(|mount| mount.upgrade().is_some()) {
                    true => guest.answer(Request::Reply { id: request, result }),
                    false => guest.cancel(request),
                }
            });
        }),
    );
}

/// The most requests of one instance's mounts that wait for their reply at once: so many cancels fit in one frame's
/// effects (`FRAME_EFFECTS`) when its mounts close.
pub(crate) const MOUNT_REQUESTS: usize = 1024;

/// The requests of mounts that wait for their reply ([`reply_to`]), by request and by mount, so that a reply and a
/// mount's close each touch only their own, and how many each instance has.
#[derive(Default)]
struct Inflight {
    /// Each request: its mount's key, and the instance that asked.
    requests: std::collections::HashMap<abi::RequestId, (usize, Weak<dyn Answers>)>,
    /// Each instance's requests that wait, by its address, at most [`MOUNT_REQUESTS`].
    instances: std::collections::HashMap<usize, usize>,
    /// Each mount's requests, by its key: the address of its token, which the weak reference here keeps from another
    /// mount while any of its requests waits.
    mounts: std::collections::HashMap<usize, (Weak<()>, std::collections::HashSet<abi::RequestId>)>,
}

thread_local! {
    static INFLIGHT: RefCell<Inflight> = RefCell::default();
}

/// The key of mount `mount` in [`Inflight`].
pub(crate) fn mount_key(mount: &Weak<()>) -> usize {
    mount.as_ptr() as usize
}

/// Keeps `request` of mount `mount`, which `guest` asked for, until its reply or the mount's close; `false`, and keeps
/// nothing, when [`MOUNT_REQUESTS`] of `guest` wait already.
fn wait(mount: &Weak<()>, guest: &Weak<dyn Answers>, request: abi::RequestId) -> bool {
    let key = mount_key(mount);
    INFLIGHT.with_borrow_mut(|inflight| {
        let count = inflight.instances.entry(instance(guest)).or_default();
        if *count >= MOUNT_REQUESTS {
            return false;
        }
        *count += 1;
        inflight.requests.insert(request, (key, guest.clone()));
        inflight.mounts.entry(key).or_insert_with(|| (mount.clone(), Default::default())).1.insert(request);
        true
    })
}

/// The key of instance `guest` in [`Inflight::instances`].
fn instance(guest: &Weak<dyn Answers>) -> usize {
    guest.as_ptr().cast::<()>() as usize
}

impl Inflight {
    /// Counts one request of `guest` less.
    fn release(&mut self, guest: &Weak<dyn Answers>) {
        let key = instance(guest);
        if let Some(count) = self.instances.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                self.instances.remove(&key);
            }
        }
    }
}

/// Forgets `request` of a mount: a timer let go of, whose reply never comes.
pub(crate) fn forget(request: abi::RequestId) {
    take_inflight(request);
}

/// Whether `request` waited for its reply, which it does no more.
fn take_inflight(request: abi::RequestId) -> bool {
    INFLIGHT.with_borrow_mut(|inflight| {
        let Some((key, guest)) = inflight.requests.remove(&request) else { return false };
        inflight.release(&guest);
        if let Some((_, waiting)) = inflight.mounts.get_mut(&key) {
            waiting.remove(&request);
            if waiting.is_empty() {
                inflight.mounts.remove(&key);
            }
        }
        true
    })
}

/// Release the requests of this mount immediately. Each cancellation uses one deferred effect.
pub(crate) fn cancel_closed(key: usize) -> usize {
    let cancelled: Vec<_> = INFLIGHT.with_borrow_mut(|inflight| {
        let Some((_, waiting)) = inflight.mounts.remove(&key) else { return Vec::new() };
        let cancelled: Vec<_> =
            waiting.into_iter().filter_map(|request| Some((request, inflight.requests.remove(&request)?.1))).collect();
        cancelled.iter().for_each(|(_, guest)| inflight.release(guest));
        cancelled
    });
    let count = cancelled.len();
    for (request, guest) in cancelled {
        let Some(running) = guest.upgrade() else { continue };
        running.release(request);
        if !running.cancels() {
            continue;
        }
        let owner = running.owner();
        defer(&owner, move |_| {
            if let Some(guest) = guest.upgrade() {
                guest.cancel(request);
            }
        });
    }
    count
}

/// The requests that wait, for the tests.
#[cfg(test)]
pub(crate) fn waiting() -> usize {
    INFLIGHT.with_borrow(|inflight| inflight.requests.len())
}

#[cfg(test)]
mod tests;
