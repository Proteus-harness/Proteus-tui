# Proteus terminal commands

## Upstream

OpenCode 2.5.1 registers client and service actions in the same keymap. Slash completion also lists
commands advertised by the current location. Unknown slash text can reach the prompt endpoint.

## Proteus

The full terminal uses a filtered keymap. Local chat navigation, local tab names and pins, model
selection, variants, appearance, copying, and export stay available. The model picker accepts
`/model` and `/models`. The filter at layer registration also applies to dialog bindings and
subsequent shortcut changes. The default UI keymap constructor stays unfiltered.

The active location's `GET /api/command` response supplies server commands for both slash completion
and Ctrl+P. Choosing one in the palette prepares a draft. A nonempty draft is left alone. A command
such as `/compact` or `/skills` is only sent through the session command endpoint when advertised.
One whitespace separator is consumed and the remaining argument string is preserved.

Unknown slash commands stay in the draft. Type `//review` to send `/review` as ordinary text.
History retains the extra slash so resubmission is also literal. Leading `!` is ordinary text.
A restored shell-mode draft must return to normal editing before it can be submitted.

## Reason

The launcher uses Proteus Core for sessions, models, and tools. OpenCode service management,
account connections, cloud sharing, workspace operations, server shell, and goal RPCs have no
corresponding service in that configuration. These client controls are independent of backend
authorization. Recheck the local ID policy in `crates/tui/src/features/commands.rs` on upstream
updates, and run the `proteus_` unit and integration tests with the recording transport.
