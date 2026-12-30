//! The events as the connection hands them to the store. The connection decodes each event, as the stream's reader
//! did, except the streaming deltas, which nothing keeps: a delta that no listener wants, and whose strings have no
//! escape, it only checks, through a view that borrows its strings. The store decodes that view again where it applies
//! it, which allocates nothing.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use opencode_api::de::Raw;
use opencode_api::events::Event;
use opencode_api::generated::*;
use opencode_api::sse;
use serde::Deserialize;

use crate::core::Delta;
use crate::messages::StreamPart;
use crate::state::State;

/// An event as the store's connection hands it over: decoded, or the JSON of a delta that the connection checked; and
/// the bytes of JSON it was read from, none for an event made in process.
#[derive(Debug)]
pub struct Payload(pub(crate) Kind, pub(crate) usize);

// The event unboxed, as the connection's batches held events before: a box would cost an allocation per event.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum Kind {
    Hot(Hot, String),
    Event(V2Event),
    // Only edits accepted by a head read become shared. The batch still owns
    // one reference until its post-flush signal listeners have been checked.
    Retained(Arc<V2Event>),
    Moving,
}

impl From<V2Event> for Payload {
    fn from(event: V2Event) -> Self {
        Self(Kind::Event(event), 0)
    }
}

impl Event for Payload {
    fn connected(&self) -> bool {
        matches!(&self.0, Kind::Event(event) if event.connected())
    }

    /// Joins decoded deltas, preserving the source bytes charged to the mailbox.
    fn merge(&mut self, next: &Self) -> bool {
        let merged = match (&mut self.0, &next.0) {
            (Kind::Event(last), Kind::Event(next)) => last.merge(next),
            _ => false,
        };
        if merged {
            self.1 += next.1;
        }
        merged
    }
}

/// Whether a listener of the store wants the deltas as owned events, which its connection then decodes. The store sets
/// it as listeners come and go; one that comes meanwhile gets the deltas decoded where they are applied.
#[derive(Debug, Clone, Default)]
pub struct Wanted(Arc<AtomicBool>);

impl Wanted {
    fn deltas(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Sets whether the deltas are wanted.
    pub(crate) fn set(&self, wanted: bool) {
        self.0.store(wanted, Ordering::Relaxed);
    }
}

impl Payload {
    /// Reads one event's payload, its `data:` text, as the stream's reader decodes it, with the same error when it does
    /// not decode. A delta, when `wanted` does not want the deltas and its strings have no escape, is only checked,
    /// through the view that borrows its strings.
    pub fn read(text: String, wanted: &Wanted) -> Result<Self, sse::Error> {
        let hot = Hot::of(&text);
        if let Some(hot) = hot
            && !wanted.deltas()
            && hot.borrows(&text)
        {
            let bytes = text.len();
            return Ok(Self(Kind::Hot(hot, text), bytes));
        }
        decode(&text, hot).map(|event| Self(Kind::Event(event), text.len()))
    }

    /// The event, decoded in place if it is JSON; `None` for JSON that does not decode, which [`Payload::read`] did
    /// not let through.
    pub(crate) fn event(&mut self) -> Option<&mut V2Event> {
        if let Kind::Hot(hot, text) = &self.0 {
            self.0 = Kind::Event(decode(text, Some(*hot)).ok()?);
        }
        match &mut self.0 {
            Kind::Event(event) => Some(event),
            Kind::Retained(event) => Some(Arc::make_mut(event)),
            Kind::Hot(..) | Kind::Moving => None,
        }
    }

    /// Retain a decoded edit without copying its payload.
    pub(crate) fn share_edit(&mut self) -> &Arc<V2Event> {
        if !matches!(self.0, Kind::Retained(_)) {
            let Kind::Event(event) = std::mem::replace(&mut self.0, Kind::Moving) else {
                unreachable!("retaining requires a decoded event");
            };
            self.0 = Kind::Retained(Arc::new(event));
        }
        let Kind::Retained(event) = &self.0 else { unreachable!("edit was retained") };
        event
    }

    /// The streaming delta it holds, decoded in place; `None` for any other event.
    pub(crate) fn delta(&mut self) -> Option<&mut V2Event> {
        self.event().filter(|event| Delta::of(event).is_some())
    }
}

/// Decodes the event `text` holds, as the stream's reader does; `hot` says whether it is one of those, and which. That
/// reader checks the whole text, reads its tag, then decodes the member the tag names; this decodes that member at
/// once, and leaves text it cannot decode to that reader, for the same event or the same error.
fn decode(text: &str, hot: Option<Hot>) -> Result<V2Event, sse::Error> {
    let event = match hot {
        Some(Hot::Text) => serde_json::from_str(text).map(V2Event::SessionTextDelta),
        Some(Hot::Reasoning) => serde_json::from_str(text).map(V2Event::SessionReasoningDelta),
        Some(Hot::ToolInput) => serde_json::from_str(text).map(V2Event::SessionToolInputDelta),
        Some(Hot::Compaction) => serde_json::from_str(text).map(V2Event::SessionCompactionDelta),
        None => V2Event::from_raw(&Raw::Text(Cow::Borrowed(text))),
    };
    event.or_else(|_| sse::decode(text))
}

/// The events a view decodes: the streaming deltas, which nothing keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hot {
    Text,
    Reasoning,
    ToolInput,
    Compaction,
}

impl Hot {
    /// The one `text` holds, read from its tag alone; `None` for any other event.
    fn of(text: &str) -> Option<Self> {
        Some(match Raw::Text(Cow::Borrowed(text)).field("type").as_str()? {
            "session.text.delta" => Self::Text,
            "session.reasoning.delta" => Self::Reasoning,
            "session.tool.input.delta" => Self::ToolInput,
            "session.compaction.delta" => Self::Compaction,
            _ => return None,
        })
    }

    /// Whether `text` decodes as its view, which accepts nothing its owned event rejects, with every string borrowed.
    fn borrows(self, text: &str) -> bool {
        match self {
            Self::Text => serde_json::from_str(text).is_ok_and(|view: SessionTextDeltaView| view.borrowed()),
            Self::Reasoning => serde_json::from_str(text).is_ok_and(|view: SessionReasoningDeltaView| view.borrowed()),
            Self::ToolInput => serde_json::from_str(text).is_ok_and(|view: SessionToolInputDeltaView| view.borrowed()),
            Self::Compaction => {
                serde_json::from_str(text).is_ok_and(|view: SessionCompactionDeltaView| view.borrowed())
            }
        }
    }
}

impl State {
    /// Applies adjacent JSON of `hot` through views that borrow their strings. Adjacent
    /// deltas of one part append in one store edit, as the connection joins decoded ones.
    pub(crate) fn apply_borrowed(&mut self, hot: Hot, payloads: &[Payload]) {
        match hot {
            Hot::Text => self.apply_fragments(
                views::<SessionTextDeltaView>(payloads).map(|view| view.map(|view| view.data)),
                StreamPart::Text,
            ),
            Hot::Reasoning => self.apply_fragments(
                views::<SessionReasoningDeltaView>(payloads).map(|view| view.map(|view| view.data)),
                StreamPart::Reasoning,
            ),
            Hot::ToolInput => apply_runs(
                views::<SessionToolInputDeltaView>(payloads).map(|view| view.map(|view| view.data)),
                |first, next| {
                    (&next.session_id, &next.assistant_message_id, &next.id)
                        == (&first.session_id, &first.assistant_message_id, &first.id)
                },
                |first, rest| {
                    self.apply_delta_with(
                        Delta::ToolInput {
                            session: &first.session_id,
                            message: &first.assistant_message_id,
                            tool: &first.id,
                            delta: &first.delta,
                        },
                        |target| append_run(target, &first.delta, rest, |next| &next.delta),
                    );
                },
            ),
            Hot::Compaction => {
                for SessionCompactionDeltaView { data, .. } in views(payloads).flatten() {
                    self.apply_delta(Delta::Compaction { session: &data.session_id, text: &data.text });
                }
            }
        }
    }

    fn apply_fragments<'a>(
        &mut self,
        views: impl Iterator<Item = Option<SessionTextDeltaDataView<'a>>>,
        part: impl Fn(i64) -> StreamPart,
    ) {
        apply_runs(views, same_text, |first, rest| {
            self.apply_delta_with(
                Delta::Fragment {
                    session: &first.session_id,
                    message: &first.assistant_message_id,
                    part: part(first.ordinal),
                    delta: &first.delta,
                },
                |target| append_run(target, &first.delta, rest, |next| &next.delta),
            );
        });
    }
}

/// Decode each view once, retaining an unreadable slot as a boundary.
fn views<'a, V: Deserialize<'a>>(payloads: &'a [Payload]) -> impl Iterator<Item = Option<V>> {
    payloads.iter().map(|payload| match &payload.0 {
        Kind::Hot(_, json) => serde_json::from_str(json).ok(),
        Kind::Event(_) | Kind::Retained(_) | Kind::Moving => None,
    })
}

/// Whether two text or reasoning deltas continue one part.
fn same_text(first: &SessionTextDeltaDataView, next: &SessionTextDeltaDataView) -> bool {
    (&next.session_id, &next.assistant_message_id, next.ordinal)
        == (&first.session_id, &first.assistant_message_id, first.ordinal)
}

/// Reserve the common two-fragment run as a unit, without making a second string of the joined bytes.
fn append_run<V>(
    target: &mut String,
    first: &str,
    mut rest: impl Iterator<Item = V>,
    fragment: impl Fn(&V) -> &str,
) {
    let Some(second) = rest.next() else {
        target.push_str(first);
        return;
    };
    let second = fragment(&second);
    target.reserve(first.len() + second.len());
    target.push_str(first);
    target.push_str(second);
    for next in rest {
        target.push_str(fragment(&next));
    }
}

/// Remaining views of one run. Peeking does not consume the first view of the next run.
struct Rest<'a, V, I: Iterator<Item = Option<V>>, S> {
    views: &'a mut std::iter::Peekable<I>,
    first: &'a V,
    same: &'a S,
}

impl<V, I: Iterator<Item = Option<V>>, S: Fn(&V, &V) -> bool> Iterator for Rest<'_, V, I, S> {
    type Item = V;

    fn next(&mut self) -> Option<V> {
        self.views.next_if(|next| next.as_ref().is_some_and(|next| (self.same)(self.first, next))).flatten()
    }
}

/// Apply consecutive views of the same part in one edit, leaving the next run's first view decoded.
fn apply_runs<V, I: Iterator<Item = Option<V>>, S: Fn(&V, &V) -> bool>(
    views: I,
    same: S,
    mut apply: impl FnMut(&V, &mut Rest<'_, V, I, S>),
) {
    let mut views = views.peekable();
    while let Some(view) = views.next() {
        let Some(first) = view else { continue };
        let mut rest = Rest { views: &mut views, first: &first, same: &same };
        apply(&first, &mut rest);
        // Missing or settled parts do not call the append closure. Consume their remaining views
        // without copying bytes and preserve the boundary to the next run.
        rest.for_each(drop);
    }
}

#[cfg(test)]
mod joined_tests {
    use super::apply_runs;

    #[test]
    fn an_unreadable_slot_and_a_skipped_run_do_not_merge_following_runs() {
        let views = [Some((1, "first")), Some((1, "discard")), Some((2, "a")), Some((2, "b")),
            None, Some((2, "c")), Some((3, "d"))].into_iter();
        let mut seen = Vec::new();
        apply_runs(views, |a, b| a.0 == b.0, |first, rest| {
            if first.0 == 1 { return; }
            let mut text = first.1.to_owned();
            for next in rest {
                text.push_str(next.1);
            }
            seen.push((first.0, text));
        });
        assert_eq!(seen, [(2, "ab".into()), (2, "c".into()), (3, "d".into())]);
    }
}
