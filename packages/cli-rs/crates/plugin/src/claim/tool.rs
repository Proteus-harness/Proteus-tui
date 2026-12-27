//! Builds the ABI's small tool snapshot without first copying body content.

use std::io::{self, Write};

use opencode_plugin_abi::claim::{METADATA_BYTES, State, ToolPart};
use opencode_plugin_abi::types::{
    SessionMessageAssistantTool, SessionMessageAssistantToolState as ToolState, SessionMessageToolStateCompleted,
    SessionMessageToolStateError, SessionMessageToolStateRunning,
};

/// Use the exact compact JSON byte budget, but do not allocate a serialized copy to measure it.
pub(super) fn oversized(value: &impl serde::Serialize) -> bool {
    struct Budget {
        remaining: usize,
        exceeded: bool,
    }

    impl Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let Some(left) = self.remaining.checked_sub(bytes.len()) else {
                self.exceeded = true;
                return Err(io::ErrorKind::WriteZero.into());
            };
            self.remaining = left;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut budget = Budget { remaining: METADATA_BYTES, exceeded: false };
    let _ = serde_json::to_writer(&mut budget, value);
    budget.exceeded
}

fn metadata<T: serde::Serialize + Clone + Default>(value: &T) -> T {
    if oversized(value) { T::default() } else { value.clone() }
}

pub(super) fn snapshot(
    session: &str,
    message: &str,
    state: State,
    permission: bool,
    tool: &SessionMessageAssistantTool,
) -> ToolPart {
    let projected = match &tool.state {
        ToolState::Running(running) => ToolState::Running(SessionMessageToolStateRunning {
            status: running.status,
            input: running.input.clone(),
            metadata: metadata(&running.metadata),
            data: running.data.clone(),
        }),
        ToolState::Completed(done) => ToolState::Completed(SessionMessageToolStateCompleted {
            status: done.status,
            input: done.input.clone(),
            content: Vec::new(),
            // Some(empty) differs on the wire from absent metadata.
            metadata: done.metadata.as_ref().map(metadata),
        }),
        ToolState::Error(failed) => ToolState::Error(SessionMessageToolStateError {
            status: failed.status,
            input: failed.input.clone(),
            error: failed.error.clone(),
            content: None,
            metadata: failed.metadata.as_ref().map(metadata),
        }),
        ToolState::Streaming(_) | ToolState::Unknown(_) => tool.state.clone(),
    };
    ToolPart {
        session: session.to_owned(),
        message: message.to_owned(),
        state,
        permission,
        tool: SessionMessageAssistantTool {
            r#type: tool.r#type,
            id: tool.id.clone(),
            name: tool.name.clone(),
            executed: tool.executed,
            native: tool.native.clone(),
            state: projected,
            time: tool.time.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencode_plugin_abi::claim::Part;
    use serde_json::json;

    #[test]
    fn borrowed_snapshot_matches_the_owned_abi_for_every_state() {
        let at_limit = "\"".repeat((METADATA_BYTES - 8) / 2);
        let escaped = json!({"key": at_limit});
        let oversized_meta = json!({"key": "🌊".repeat(METADATA_BYTES)});
        let file = json!({"type":"file","mime":"image/png","uri":"data:image/png;base64,QQ=="});
        for (state, kind) in [
            (json!({"status":"streaming", "input":"{a:"}), State::Pending),
            (json!({"status":"running","input":{"x":1},"metadata":escaped,"data":{"visible":true}}), State::Running),
            (json!({"status":"running","input":{},"metadata":oversized_meta}), State::Running),
            (json!({"status":"completed","input":{},"content":[file],"metadata":oversized_meta}), State::Completed),
            (json!({"status":"completed","input":{},"content":[file]}), State::Completed),
            (
                json!({"status":"error","input":{},"error":{"type":"failure","message":"test"},"content":[file],"metadata":oversized_meta}),
                State::Error,
            ),
            (json!({"status":"future_state","nativeField":"unchanged"}), State::Pending),
        ] {
            let tool: SessionMessageAssistantTool = serde_json::from_value(json!({
                "type":"tool","name":"read","id":"call_1","executed":true,"native":{"v":"native"},
                "time":{"created":42,"ran":100,"completed":200}, "state":state,
            }))
            .unwrap();
            let owned = Part::Tool(Box::new(ToolPart {
                session: "ses_x".into(),
                message: "msg_y".into(),
                state: kind,
                permission: true,
                tool: tool.clone(),
            }));
            let projected = Part::Tool(Box::new(snapshot("ses_x", "msg_y", kind, true, &tool)));
            assert_eq!(projected, super::super::without_result(owned));
        }
    }

    #[test]
    fn borrowed_tool_updates_a_native_claim_without_exposing_its_result() {
        use opencode_plugin_abi::{self as abi, v2};
        use opentui::widget::Container;
        use std::rc::Rc;

        fn setup(api: &mut abi::Setup<'_>) -> Result<(), String> {
            api.claim(abi::claim::Claim::tool("read", |_, part| {
                let Part::Tool(tool) = part else { return None };
                let ToolState::Completed(done) = &tool.tool.state else { return None };
                assert!(done.content.is_empty());
                assert!(done.metadata.as_ref().is_some_and(|meta| meta.is_empty()));
                assert_eq!(done.input["path"], "src/main.rs");
                assert_eq!(
                    tool.output(),
                    v2::Source::PartOutput(v2::PartRef { session: "ses_x".into(), part: "call_1".into() })
                );
                let label = if tool.permission { "Needs permission" } else { "Read src/main.rs" };
                Some(v2::Node::text(vec![abi::Span::new(label)]))
            }));
            Ok(())
        }

        let host = crate::tests::host();
        let dynamic: Rc<dyn crate::Host> = host.clone();
        let registry =
            crate::Registry::define(vec![crate::Definition::from(abi::Plugin { id: "claim-fixture", setup })], []);
        registry.activate(&dynamic);
        let mount = registry.tool_claims().find("read").unwrap().mount(&host.app, "call_1", host.app.size().0);
        host.app.root().add(mount.root());
        let mut tool: SessionMessageAssistantTool = serde_json::from_value(json!({
            "type":"tool", "name":"read", "id":"call_1", "time":{"created":10, "completed":100},
            "state":{"status":"completed", "input":{"path":"src/main.rs"},
                "content":[{"type":"text","text":"large result".repeat(10_000)}],
                "metadata":{"log":"meta".repeat(10_000)}}
        }))
        .unwrap();
        assert!(mount.show_tool("ses_x", "msg_y", State::Completed, false, &tool));
        assert!(host.app.render().row(0).contains("Read src/main.rs"));
        host.app.render();
        let calls = crate::claim::ledger().views;
        if let ToolState::Completed(done) = &mut tool.state {
            done.content.clear();
            done.metadata.as_mut().unwrap().insert("log".into(), json!("next".repeat(20_000)));
        }
        assert!(mount.show_tool("ses_x", "msg_y", State::Completed, false, &tool));
        assert!(host.app.render().row(0).contains("Read src/main.rs"));
        assert_eq!(crate::claim::ledger().views, calls);
        assert!(mount.show_tool("ses_x", "msg_y", State::Completed, true, &tool));
        assert!(host.app.render().row(0).contains("Needs permission"));
        assert!(crate::claim::ledger().views > calls);
    }

    #[test]
    fn metadata_budget_uses_serialized_bytes_including_escapes_and_braces() {
        for n in [0, 63, METADATA_BYTES - 9, METADATA_BYTES - 8, METADATA_BYTES - 7, METADATA_BYTES + 1] {
            for s in ["x", "\\", "\"", "\t", "🧭"] {
                let value = json!({"k":s.repeat(n)});
                assert_eq!(oversized(&value), serde_json::to_vec(&value).unwrap().len() > METADATA_BYTES);
            }
        }
        let exact = json!({"k":"x".repeat(METADATA_BYTES - 8)});
        assert_eq!(serde_json::to_vec(&exact).unwrap().len(), METADATA_BYTES);
        assert!(!oversized(&exact));
    }
}
