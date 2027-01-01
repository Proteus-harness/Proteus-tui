//! Only Core's explicit call IDs imply a parent. A parallel call can be
//! interleaved with a script and must stay visible when the script folds.
use super::*;
use crate::routes::session::messages::list::Toggles;

pub(crate) fn parent(tool: &SessionMessageAssistantTool) -> Option<&str> {
    let metadata = match &tool.state {
        SessionMessageAssistantToolState::Running(s) => &s.metadata,
        SessionMessageAssistantToolState::Completed(s) => s.metadata.as_ref()?,
        SessionMessageAssistantToolState::Error(s) => s.metadata.as_ref()?,
        _ => return None,
    };
    metadata.get("proteus")?.get("parentCallId")?.as_str().filter(|id| !id.is_empty())
}

const CALL_SPAN: usize = 512;
const CALL_LIMIT: usize = 2 * CALL_SPAN;

#[derive(Clone, Copy)]
struct Branch {
    position: usize,
    depth: u16,
    folded: bool,
}

// After this position these calls cannot be the parent of any later row.
#[cold]
fn discard_expired(calls: &mut HashMap<&str, Branch>, position: usize) {
    calls.retain(|_, branch| position - branch.position <= CALL_SPAN);
}

impl Settings {
    /// The walk is linear in the projected page and precedes virtualization.
    /// A child that arrived without its parent still appears. Never hide a
    /// request waiting for a decision, even under a collapsed ancestor.
    pub(crate) fn nest(&self, rows: &mut Vec<Spec>, lookup: Messages<'_>, toggles: &Toggles, blocked: &HashSet<&str>) {
        // Preserve the short, non-pruning path.
        if rows.len() <= CALL_LIMIT {
            self.nest_rows::<false>(rows, lookup, toggles, blocked, 0);
            return;
        }
        // Without a parent reference, no row can be folded or acquire a depth.
        // Earlier independent calls matter only within the first child's horizon.
        let Some(first_child) = rows.iter().position(|spec| {
            matches!(spec, Spec::Part { message, part: part @ Part::Tool(_) }
                if tool(lookup, *message, part).and_then(parent).is_some())
        }) else {
            self.depths.borrow_mut().clear();
            return;
        };
        let skip = first_child.saturating_sub(CALL_SPAN);
        self.nest_rows::<true>(rows, lookup, toggles, blocked, skip);
    }

    fn nest_rows<const PRUNE: bool>(
        &self,
        rows: &mut Vec<Spec>,
        lookup: Messages<'_>,
        toggles: &Toggles,
        blocked: &HashSet<&str>,
        skip: usize,
    ) {
        let mut depths = self.depths.borrow_mut();
        depths.clear();
        let mut calls = HashMap::<&str, Branch>::new();
        let mut position = 0;
        rows.retain(|spec| {
            position += 1;
            if PRUNE && position <= skip {
                return true;
            }
            if let Spec::Message(key) = spec
                && matches!(lookup.get(*key), Some(SessionMessageInfo::User(_)))
            {
                calls.clear();
            }
            let Spec::Part { message, part: part @ Part::Tool(_) } = spec else { return true };
            let Some(tool) = tool(lookup, *message, part) else { return true };
            // There is at most one insertion per row. A full index can retain at most one horizon after
            // dropping older calls, so another sweep takes at least a horizon of new IDs.
            if PRUNE && calls.len() >= CALL_LIMIT {
                discard_expired(&mut calls, position);
            }
            let id = parent(tool);
            let caller = id.and_then(|id| calls.get(id)).filter(|p| position - p.position <= CALL_SPAN);
            let depth = caller.map_or(u16::from(id.is_some()), |p| (p.depth + 1).min(4));
            let hidden = caller.is_some_and(|p| p.folded);
            let folded = hidden
                || (tool.name == "code_mode"
                    && !lookup.assistant(*message).is_some_and(|msg| toggles.details(&msg.id.0, &tool.id).get()));
            calls.insert(&tool.id, Branch { position, depth, folded });
            if hidden && !blocked.contains(tool.id.as_str()) {
                return false;
            }
            if depth > 0 {
                depths.insert((*message, *part), depth);
            }
            true
        });
    }

    pub(crate) fn depth(&self, message: MessageKey, part: Part) -> u16 {
        self.depths.borrow().get(&(message, part)).copied().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::{Branch, CALL_SPAN, discard_expired};
    use std::collections::HashMap;

    #[test]
    fn first_parent_uses_only_the_inclusive_horizon_and_respects_blocked_rows() {
        use super::{Messages, Part, Settings, Spec, Toggles};
        use opencode_api::generated::SessionMessageInfo;
        use opencode_local::cli_config::Info;
        use opencode_store::MessageKey;
        use serde_json::json;
        use std::collections::HashSet;

        for distance in [CALL_SPAN - 1, CALL_SPAN, CALL_SPAN + 1] {
            let root = CALL_SPAN + 37;
            let child = root + distance;
            // More than CALL_LIMIT rows and a first child past the prune threshold.
            let content = (0..=child)
                .map(|i| {
                    let mut state = json!({"status":"completed","input":{},"content":[]});
                    if i == child {
                        state["metadata"] = json!({"proteus":{"parentCallId":"root"}});
                    } else if i % 11 == 0 {
                        state["metadata"] = json!({"proteus":{"parentCallId":""}});
                    }
                    json!({"type":"tool","id":if i == root { "root".to_owned() } else { format!("tool_{i}") },
                    "name":if i == root {"code_mode"} else {"read_file"},
                    "state":state,"time":{"created":1,"completed":2}})
                })
                .collect::<Vec<_>>();
            let messages: Vec<SessionMessageInfo> = serde_json::from_value(json!([
                {"type":"assistant","id":"msg_a","agent":"build","model":{"providerID":"p","id":"m"},
                 "time":{"created":1},"content":content},
                {"type":"user","id":"msg_user","time":{"created":1},"text":"boundary"}
            ]))
            .unwrap();
            let lookup = Messages::of(&messages);
            let original =
                (0..=child).map(|i| Spec::Part { message: MessageKey(0), part: Part::Tool(i) }).collect::<Vec<_>>();
            let settings = Settings::new(&Info::default());
            let toggles = Toggles::default();
            let child_key = format!("tool_{child}");
            let mut rows = original.clone();
            settings.nest(&mut rows, lookup, &toggles, &HashSet::new());
            let hidden = distance <= CALL_SPAN;
            assert_eq!(rows.len(), original.len() - usize::from(hidden));
            assert_eq!(settings.depth(MessageKey(0), Part::Tool(child)), u16::from(!hidden));

            // A permission request remains visible, even below a folded parent.
            rows.clone_from(&original);
            settings.nest(&mut rows, lookup, &toggles, &HashSet::from([child_key.as_str()]));
            assert_eq!(rows, original);
            assert_eq!(settings.depth(MessageKey(0), Part::Tool(child)), 1);

            // A user row clears earlier calls, and the child's missing parent
            // does not prevent showing it at depth one.
            rows.insert(child, Spec::Message(MessageKey(1)));
            let expected = rows.clone();
            settings.nest(&mut rows, lookup, &toggles, &HashSet::new());
            assert_eq!(rows, expected);
            assert_eq!(settings.depth(MessageKey(0), Part::Tool(child)), 1);

            // A newer duplicate call ID shadows the earlier folded call.
            let mut duplicate = messages.clone();
            let SessionMessageInfo::Assistant(assistant) = &mut duplicate[0] else { unreachable!() };
            let opencode_api::generated::SessionMessageAssistantContentItem::Tool(tool) =
                &mut assistant.content[child - 1]
            else {
                unreachable!()
            };
            tool.id = "root".into();
            rows.clone_from(&original);
            settings.nest(&mut rows, Messages::of(&duplicate), &toggles, &HashSet::new());
            assert_eq!(rows, original);
            assert_eq!(settings.depth(MessageKey(0), Part::Tool(child)), 1);

            // A no-child pass clears the old depth hints as before; it does
            // not consult the old map or hide the independent CodeMode row.
            let mut no_child = original[..child].to_vec();
            let expected = no_child.clone();
            settings.nest(&mut no_child, lookup, &toggles, &HashSet::new());
            assert_eq!(no_child, expected);
            assert_eq!(settings.depth(MessageKey(0), Part::Tool(child)), 0);
        }
    }

    #[test]
    fn branch_pruning_keeps_the_exact_parent_horizon() {
        let position = 2 * CALL_SPAN;
        let branch = |position| Branch { position, depth: 2, folded: true };
        let mut calls = HashMap::from([
            ("expired", branch(CALL_SPAN - 1)),
            ("edge", branch(CALL_SPAN)),
            ("new", branch(position - 1)),
        ]);
        discard_expired(&mut calls, position);
        assert_eq!(calls.len(), 2);
        assert!(!calls.contains_key("expired"));
        assert_eq!(calls["edge"].position, CALL_SPAN);
        assert_eq!(calls["new"].depth, 2);
        assert!(calls["new"].folded);
    }
}
