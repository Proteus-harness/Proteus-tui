//! The events as the connection hands them to the store. The connection decodes each event, as the stream's reader
//! did, except the streaming deltas, which nothing keeps: a delta that no listener wants, and whose strings have no
//! escape, it checks once, through a view that borrows its strings, and keeps their locations in the original JSON.
//! The store reads those slices directly. A listener that arrives meanwhile can still decode the original event.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use opencode_api::de::{Raw, Str};
use opencode_api::events::Event;
use opencode_api::generated::*;
use opencode_api::sse;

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
    Hot(Hot, Checked),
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
    /// not decode. A delta, when `wanted` does not want the deltas and its strings have no escape, is checked once,
    /// through the view that borrows its strings. Its byte coordinates then outlive that view.
    pub fn read(text: String, wanted: &Wanted) -> Result<Self, sse::Error> {
        let hot = Hot::of(&text);
        if let Some(hot) = hot
            && !wanted.deltas()
            && let Some(fields) = hot.checked(&text)
        {
            let bytes = text.len();
            return Ok(Self(Kind::Hot(hot, Checked { text, fields }), bytes));
        }
        decode(&text, hot).map(|event| Self(Kind::Event(event), text.len()))
    }

    /// The event, decoded in place if it is JSON; `None` for JSON that does not decode, which [`Payload::read`] did
    /// not let through.
    pub(crate) fn event(&mut self) -> Option<&mut V2Event> {
        if let Kind::Hot(hot, checked) = &self.0 {
            self.0 = Kind::Event(decode(&checked.text, Some(*hot)).ok()?);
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

    /// Validates the same borrowed view as before, retaining only the fields that apply a delta.
    fn checked(self, text: &str) -> Option<Fields> {
        match self {
            Self::Text => {
                let view: SessionTextDeltaView = serde_json::from_str(text).ok()?;
                view.borrowed().then(|| Fields::fragment(text, &view.data)).flatten()
            }
            Self::Reasoning => {
                let view: SessionReasoningDeltaView = serde_json::from_str(text).ok()?;
                view.borrowed().then(|| Fields::fragment(text, &view.data)).flatten()
            }
            Self::ToolInput => {
                let view: SessionToolInputDeltaView = serde_json::from_str(text).ok()?;
                if !view.borrowed() {
                    return None;
                }
                Some(Fields::Tool {
                    session: Span::of(text, &view.data.session_id)?,
                    message: Span::of(text, &view.data.assistant_message_id)?,
                    tool: Span::of(text, &view.data.id)?,
                    delta: Span::of(text, &view.data.delta)?,
                })
            }
            Self::Compaction => {
                let view: SessionCompactionDeltaView = serde_json::from_str(text).ok()?;
                if !view.borrowed() {
                    return None;
                }
                Some(Fields::Compaction {
                    session: Span::of(text, &view.data.session_id)?,
                    text: Span::of(text, &view.data.text)?,
                })
            }
        }
    }
}

/// Byte coordinates of a validated, unescaped JSON string. No reference or pointer outlives the view.
#[derive(Clone, Copy, Debug)]
struct Span {
    start: u32,
    end: u32,
}

impl Span {
    fn of(text: &str, value: &Str<'_>) -> Option<Self> {
        let Cow::Borrowed(value) = &value.0 else { return None };
        if value.is_empty() {
            return Some(Self { start: 0, end: 0 });
        }
        let start = (value.as_ptr() as usize).checked_sub(text.as_ptr() as usize)?;
        let end = start.checked_add(value.len())?;
        // Check the range and UTF-8 boundaries before taking its compact byte coordinates.
        text.get(start..end)?;
        Some(Self { start: u32::try_from(start).ok()?, end: u32::try_from(end).ok()? })
    }

    fn get(self, text: &str) -> Option<Str<'_>> {
        text.get(self.start as usize..self.end as usize).map(|value| Str(Cow::Borrowed(value)))
    }
}

#[derive(Clone, Copy, Debug)]
enum Fields {
    Fragment { session: Span, message: Span, ordinal: i64, delta: Span },
    Tool { session: Span, message: Span, tool: Span, delta: Span },
    Compaction { session: Span, text: Span },
}

impl Fields {
    fn fragment(text: &str, data: &SessionTextDeltaDataView<'_>) -> Option<Self> {
        Some(Self::Fragment {
            session: Span::of(text, &data.session_id)?,
            message: Span::of(text, &data.assistant_message_id)?,
            ordinal: data.ordinal,
            delta: Span::of(text, &data.delta)?,
        })
    }
}

/// Still owns every byte for a delta listener that attached after the reader checked it.
#[derive(Debug)]
pub(crate) struct Checked {
    text: String,
    fields: Fields,
}

impl Checked {
    fn fragment(&self) -> Option<SessionTextDeltaDataView<'_>> {
        let Fields::Fragment { session, message, ordinal, delta } = self.fields else { return None };
        Some(SessionTextDeltaDataView {
            session_id: session.get(&self.text)?,
            assistant_message_id: message.get(&self.text)?,
            ordinal,
            delta: delta.get(&self.text)?,
        })
    }

    fn tool(&self) -> Option<SessionToolInputDeltaDataView<'_>> {
        let Fields::Tool { session, message, tool, delta } = self.fields else { return None };
        Some(SessionToolInputDeltaDataView {
            session_id: session.get(&self.text)?,
            assistant_message_id: message.get(&self.text)?,
            id: tool.get(&self.text)?,
            delta: delta.get(&self.text)?,
        })
    }

    fn compaction(&self) -> Option<SessionCompactionDeltaDataView<'_>> {
        let Fields::Compaction { session, text } = self.fields else { return None };
        Some(SessionCompactionDeltaDataView { session_id: session.get(&self.text)?, text: text.get(&self.text)? })
    }
}

fn checked(payload: &Payload) -> Option<&Checked> {
    match &payload.0 {
        Kind::Hot(_, checked) => Some(checked),
        Kind::Event(_) | Kind::Retained(_) | Kind::Moving => None,
    }
}

impl State {
    /// Applies adjacent checked JSON of `hot` through views that borrow their strings. Adjacent
    /// deltas of one part append in one store edit, as the connection joins decoded ones.
    pub(crate) fn apply_borrowed(&mut self, hot: Hot, payloads: &[Payload]) {
        match hot {
            Hot::Text => self.apply_fragments(
                payloads.iter().map(|payload| checked(payload).and_then(Checked::fragment)),
                StreamPart::Text,
            ),
            Hot::Reasoning => self.apply_fragments(
                payloads.iter().map(|payload| checked(payload).and_then(Checked::fragment)),
                StreamPart::Reasoning,
            ),
            Hot::ToolInput => apply_runs(
                payloads.iter().map(|payload| checked(payload).and_then(Checked::tool)),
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
                for data in payloads.iter().filter_map(|payload| checked(payload).and_then(Checked::compaction)) {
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
    use super::*;

    #[test]
    fn checked_deltas_match_the_generated_views_and_the_owned_event() {
        let cases = [
            ("session.text.delta", r#"{"sessionID":"ses_é","assistantMessageID":"msg_α","ordinal":-1,"delta":"日本語"}"#),
            ("session.reasoning.delta", r#"{"sessionID":"ses_é","assistantMessageID":"msg_α","ordinal":4,"delta":""}"#),
            ("session.tool.input.delta", r#"{"id":"call_1","sessionID":"ses_é","assistantMessageID":"msg_α","delta":"{}"}"#),
            ("session.compaction.delta", r#"{"text":"🧭","sessionID":""}"#),
        ];
        let wanted = Wanted::default();
        for (kind, data) in cases {
            let json = format!(r#"{{"data":{data},"id":"evt_one","created":1,"type":"{kind}","metadata":{{"nested":["x",1]}}}}"#);
            let original = decode(&json, Hot::of(&json)).unwrap();
            let mut payload = Payload::read(json.clone(), &wanted).unwrap();
            assert_eq!(payload.1, json.len());
            let Kind::Hot(hot, checked) = &payload.0 else { panic!("an unescaped delta stays borrowed") };
            match hot {
                Hot::Text | Hot::Reasoning => {
                    let expected = if *hot == Hot::Text {
                        serde_json::from_str::<SessionTextDeltaView>(&json).unwrap().data
                    } else {
                        serde_json::from_str::<SessionReasoningDeltaView>(&json).unwrap().data
                    };
                    let actual = checked.fragment().unwrap();
                    assert_eq!((actual.session_id, actual.assistant_message_id, actual.ordinal, actual.delta),
                        (expected.session_id, expected.assistant_message_id, expected.ordinal, expected.delta));
                }
                Hot::ToolInput => {
                    let expected = serde_json::from_str::<SessionToolInputDeltaView>(&json).unwrap().data;
                    let actual = checked.tool().unwrap();
                    assert_eq!((actual.session_id, actual.assistant_message_id, actual.id, actual.delta),
                        (expected.session_id, expected.assistant_message_id, expected.id, expected.delta));
                }
                Hot::Compaction => {
                    let expected = serde_json::from_str::<SessionCompactionDeltaView>(&json).unwrap().data;
                    let actual = checked.compaction().unwrap();
                    assert_eq!((actual.session_id, actual.text), (expected.session_id, expected.text));
                }
            }
            // A listener opened after the reader checked the payload sees exactly the same owned event.
            assert_eq!(&*payload.event().unwrap(), &original);
        }
    }

    #[test]
    fn checked_coordinates_stay_in_the_original_utf8_owner() {
        let raw = r#"{"id":"evt","created":1,"type":"session.text.delta","metadata":{"same":"old","same":"a\nb"},"data":{"sessionID":"ses","assistantMessageID":"msg","ordinal":0,"delta":"日本語"}}"#;
        let payload = Payload::read(raw.to_owned(), &Wanted::default()).unwrap();
        let Kind::Hot(_, checked) = &payload.0 else { panic!("escaping metadata does not make the data view owned") };
        assert_eq!(&*checked.fragment().unwrap().delta, "日本語");
        let Fields::Fragment { delta, .. } = checked.fields else { panic!("text fields") };
        assert!(Span { start: delta.start + 1, end: delta.end }.get(&checked.text).is_none());
        assert!(Span { start: delta.start, end: u32::MAX }.get(&checked.text).is_none());
        assert_eq!(payload.1, raw.len());
    }

    #[test]
    fn escaped_deltas_and_listened_deltas_keep_the_owned_route() {
        let escaped = r#"{"id":"evt","created":1,"type":"session.text.delta","data":{"sessionID":"ses","assistantMessageID":"msg","ordinal":0,"delta":"a\nb"}}"#;
        let plain = escaped.replace(r#"a\nb"#, "ab");
        let wanted = Wanted::default();
        assert!(matches!(Payload::read(escaped.to_owned(), &wanted).unwrap().0, Kind::Event(_)));
        assert!(matches!(Payload::read(plain.clone(), &wanted).unwrap().0, Kind::Hot(..)));
        wanted.set(true);
        assert!(matches!(Payload::read(plain, &wanted).unwrap().0, Kind::Event(_)));
    }

    #[test]
    fn checked_admission_preserves_errors_and_owned_fallbacks() {
        let cases = [
            r#"{"id":"evt","created":1,"type":"session.text.delta","data":{"sessionID":"ses","assistantMessageID":"msg","ordinal":0}}"#,
            r#"{"id":"evt","created":1,"type":"session.text.delta","data":{"sessionID":"ses","assistantMessageID":"msg","ordinal":0,"delta":"a","delta":"b"}}"#,
            r#"{"id":"evt","created":1,"type":"session.text.delta","type":"session.reasoning.delta","data":{"sessionID":"ses","assistantMessageID":"msg","ordinal":0,"delta":"x"}}"#,
            r#"{"id":"evt\u0061","created":1,"type":"session.text.delta","data":{"sessionID":"ses","assistantMessageID":"msg","ordinal":0,"delta":"x"}}"#,
            r#"{"id":"evt","created":1,"type":"session.text.delta","location":{"directory":"a\nb"},"data":{"sessionID":"ses","assistantMessageID":"msg","ordinal":0,"delta":"x"}}"#,
            r#"{"id":"evt","created":1,"type":"session.text.delta","data":{"sessionID":"ses","assistantMessageID":"msg","ordinal":0,"delta":"x"}"#,
        ];
        let wanted = Wanted::default();
        for json in cases {
            let expected = decode(json, Hot::of(json));
            let actual = Payload::read(json.to_owned(), &wanted);
            match (expected, actual) {
                (Ok(expected), Ok(mut actual)) => assert_eq!(&*actual.event().unwrap(), &expected),
                (Err(expected), Err(actual)) => assert_eq!(actual.to_string(), expected.to_string()),
                _ => panic!("the checked route changed acceptance of {json}"),
            }
        }
    }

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
