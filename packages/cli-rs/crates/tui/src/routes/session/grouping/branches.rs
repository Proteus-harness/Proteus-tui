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
        // Short projections cannot fill the bounded index. Keep the lookup loop unchanged for those pages.
        if rows.len() <= CALL_LIMIT {
            self.nest_rows::<false>(rows, lookup, toggles, blocked);
        } else {
            self.nest_rows::<true>(rows, lookup, toggles, blocked);
        }
    }

    fn nest_rows<const PRUNE: bool>(
        &self,
        rows: &mut Vec<Spec>,
        lookup: Messages<'_>,
        toggles: &Toggles,
        blocked: &HashSet<&str>,
    ) {
        let mut depths = self.depths.borrow_mut();
        depths.clear();
        let mut calls = HashMap::<&str, Branch>::new();
        let mut position = 0;
        rows.retain(|spec| {
            position += 1;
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
