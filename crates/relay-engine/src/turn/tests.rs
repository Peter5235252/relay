#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use relay_core::{ContentBlock, Provider, ToolCall, Usage};
use relay_providers::StreamEvent;

use super::*;

fn acc() -> TurnAccumulator {
    TurnAccumulator::new("model-x", Provider::Anthropic)
}

fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "read_file".into(),
        arguments: serde_json::json!({"path": "a.txt"}),
    }
}

fn result(id: &str, output: &str) -> StreamEvent {
    StreamEvent::ToolResult {
        id: id.into(),
        name: "read_file".into(),
        output: output.into(),
    }
}

fn run(acc: &mut TurnAccumulator, events: &[StreamEvent]) {
    for event in events {
        acc.apply(event);
    }
}

#[test]
fn updates_describe_each_event() {
    let mut acc = acc();
    let text = StreamEvent::Text("hi".into());
    assert_eq!(acc.apply(&text), TurnUpdate::Text("hi"));
    let thinking = StreamEvent::Thinking("hm".into());
    assert_eq!(acc.apply(&thinking), TurnUpdate::Thinking("hm"));
    let tool_call = StreamEvent::ToolCall(call("c1"));
    assert_eq!(acc.apply(&tool_call), TurnUpdate::ToolCall(&call("c1")));
    let ok = result("c1", "fine");
    assert_eq!(
        acc.apply(&ok),
        TurnUpdate::ToolResult {
            id: "c1",
            name: "read_file",
            output: "fine",
            is_error: false
        }
    );
    let notice = StreamEvent::Notice("careful".into());
    assert_eq!(acc.apply(&notice), TurnUpdate::Notice("careful"));
    let done = StreamEvent::Done {
        stop_reason: Some("end_turn".into()),
    };
    assert_eq!(
        acc.apply(&done),
        TurnUpdate::Done {
            stop_reason: Some("end_turn")
        }
    );
}

#[test]
fn text_and_thinking_interleaving_starts_new_blocks() {
    let mut acc = acc();
    run(
        &mut acc,
        &[
            StreamEvent::Thinking("a".into()),
            StreamEvent::Text("Hel".into()),
            StreamEvent::Thinking("b".into()),
            StreamEvent::Text("lo".into()),
        ],
    );
    // Thinking and text interleave, so each switch starts a new block.
    assert_eq!(acc.text(), "Hel\n\nlo");
    assert_eq!(acc.thinking(), "a\n\nb");
    let message = acc.message();
    assert_eq!(message.text(), "Hel\n\nlo");
    assert_eq!(message.thinking(), "a\n\nb");
    assert_eq!(message.blocks.len(), 4);
    assert_eq!(message.model.as_deref(), Some("model-x"));
    match &message.blocks[0] {
        ContentBlock::Thinking { provider, .. } => {
            assert_eq!(provider.as_deref(), Some("anthropic"));
        }
        other => panic!("expected thinking first, got {other:?}"),
    }
}

#[test]
fn tool_calls_and_results_keep_arrival_order() {
    let mut acc = acc();
    run(
        &mut acc,
        &[
            StreamEvent::Text("before ".into()),
            StreamEvent::ToolCall(call("c1")),
            StreamEvent::ToolCall(call("c2")),
            result("c1", "one"),
            result("c2", "two"),
            StreamEvent::Text("after".into()),
        ],
    );
    let ids: Vec<String> = acc
        .message()
        .blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { .. } => "text".to_owned(),
            ContentBlock::ToolUse { id, .. } => format!("use:{id}"),
            ContentBlock::ToolResult { id, .. } => format!("result:{id}"),
            _ => "other".to_owned(),
        })
        .collect();
    // Text after the tool calls starts its own block.
    assert_eq!(
        ids,
        ["text", "use:c1", "use:c2", "result:c1", "result:c2", "text"]
    );
    assert_eq!(acc.message().text(), "before \n\nafter");
    assert_eq!(acc.text(), "before \n\nafter");
}

fn kinds(acc: &TurnAccumulator) -> Vec<&'static str> {
    acc.message()
        .blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { .. } => "text",
            ContentBlock::Thinking { .. } => "thinking",
            ContentBlock::ToolUse { .. } => "use",
            ContentBlock::ToolResult { .. } => "result",
            _ => "other",
        })
        .collect()
}

#[test]
fn text_tool_text_yields_four_chronological_blocks() {
    let mut acc = acc();
    run(
        &mut acc,
        &[
            StreamEvent::Text("I'll check ".into()),
            StreamEvent::Text("that file first.".into()),
            StreamEvent::ToolCall(call("c1")),
            result("c1", "error: no such file"),
            StreamEvent::Text("The file ".into()),
            StreamEvent::Text("doesn't exist.".into()),
        ],
    );
    assert_eq!(kinds(&acc), ["text", "use", "result", "text"]);
    let texts: Vec<&str> = acc
        .message()
        .blocks
        .iter()
        .filter_map(ContentBlock::as_text)
        .collect();
    assert_eq!(
        texts,
        ["I'll check that file first.", "The file doesn't exist."]
    );
    let turn = acc.finish(TurnOutcome::default());
    assert_eq!(
        turn.text,
        "I'll check that file first.\n\nThe file doesn't exist."
    );
    assert_eq!(turn.message.text(), turn.text);
    assert!(turn.should_persist());
}

#[test]
fn consecutive_deltas_extend_one_block() {
    let mut acc = acc();
    run(
        &mut acc,
        &[
            StreamEvent::Thinking("a".into()),
            StreamEvent::Thinking("b".into()),
            StreamEvent::Text("x".into()),
            StreamEvent::Text("y".into()),
            StreamEvent::Text("z".into()),
        ],
    );
    assert_eq!(kinds(&acc), ["thinking", "text"]);
    assert_eq!(acc.thinking(), "ab");
    assert_eq!(acc.text(), "xyz");
}

#[test]
fn thinking_after_a_tool_starts_a_new_thinking_block() {
    let mut acc = acc();
    run(
        &mut acc,
        &[
            StreamEvent::Thinking("plan".into()),
            StreamEvent::ToolCall(call("c1")),
            result("c1", "ok"),
            StreamEvent::Thinking("reflect".into()),
            StreamEvent::Text("done".into()),
        ],
    );
    assert_eq!(
        kinds(&acc),
        ["thinking", "use", "result", "thinking", "text"]
    );
    assert_eq!(acc.thinking(), "plan\n\nreflect");
}

#[test]
fn multiple_tool_rounds_alternate_text_and_tools() {
    let mut acc = acc();
    run(
        &mut acc,
        &[
            StreamEvent::Text("one".into()),
            StreamEvent::ToolCall(call("c1")),
            result("c1", "r1"),
            StreamEvent::Text("two".into()),
            StreamEvent::ToolCall(call("c2")),
            StreamEvent::ToolCall(call("c3")),
            result("c2", "r2"),
            result("c3", "r3"),
            StreamEvent::Text("three".into()),
        ],
    );
    assert_eq!(
        kinds(&acc),
        [
            "text", "use", "result", "text", "use", "use", "result", "result", "text"
        ]
    );
    assert_eq!(acc.text(), "one\n\ntwo\n\nthree");
}

#[test]
fn tool_use_keeps_name_and_arguments() {
    let mut acc = acc();
    run(&mut acc, &[StreamEvent::ToolCall(call("c1"))]);
    assert_eq!(
        acc.message().blocks,
        vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "a.txt"}),
        }]
    );
}

#[test]
fn tool_result_error_flag_follows_the_error_prefix() {
    assert!(tool_output_is_error("error: denied by user"));
    assert!(tool_output_is_error("error: cancelled"));
    assert!(!tool_output_is_error("file contents"));
    assert!(!tool_output_is_error("no error: here"));
    assert!(!tool_output_is_error(""));

    let mut acc = acc();
    let denied = result("c1", "error: denied by user");
    assert!(matches!(
        acc.apply(&denied),
        TurnUpdate::ToolResult { is_error: true, .. }
    ));
    run(&mut acc, &[result("c2", "ok")]);
    let flags: Vec<bool> = acc
        .message()
        .blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { is_error, .. } => Some(*is_error),
            _ => None,
        })
        .collect();
    assert_eq!(flags, [true, false]);
}

#[test]
fn usage_events_merge_with_max() {
    let mut acc = acc();
    assert_eq!(acc.usage(), None);
    let first = StreamEvent::Usage(Usage::new(100, 5, 20, 0));
    assert_eq!(
        acc.apply(&first),
        TurnUpdate::Usage(Usage::new(100, 5, 20, 0))
    );
    // A later report with a smaller input and a larger output merges, it does
    // not overwrite.
    let second = StreamEvent::Usage(Usage::new(60, 40, 0, 7));
    assert_eq!(
        acc.apply(&second),
        TurnUpdate::Usage(Usage::new(100, 40, 20, 7))
    );
    assert_eq!(acc.usage(), Some(Usage::new(100, 40, 20, 7)));
    assert_eq!(acc.message().usage, Some(Usage::new(100, 40, 20, 7)));
    let turn = acc.finish(TurnOutcome::default());
    assert_eq!(turn.usage, Some(Usage::new(100, 40, 20, 7)));
    assert_eq!(turn.message.usage, turn.usage);
}

#[test]
fn notices_and_done_do_not_touch_the_message() {
    let mut acc = acc();
    run(
        &mut acc,
        &[
            StreamEvent::Notice("limit".into()),
            StreamEvent::Done { stop_reason: None },
        ],
    );
    assert!(acc.message().blocks.is_empty());
    assert_eq!(acc.text(), "");
}

#[test]
fn an_error_is_kept_unless_the_turn_was_cancelled() {
    let failed = acc().finish(TurnOutcome {
        error: Some("HTTP 529".into()),
        cancelled: false,
    });
    assert_eq!(failed.error.as_deref(), Some("HTTP 529"));
    assert_eq!(failed.message.error.as_deref(), Some("HTTP 529"));
    assert!(!failed.cancelled);

    let cancelled = acc().finish(TurnOutcome {
        error: Some("cancelled".into()),
        cancelled: true,
    });
    assert_eq!(cancelled.error, None);
    assert_eq!(cancelled.message.error, None);
    assert!(cancelled.cancelled);
}

#[test]
fn should_persist_rules() {
    let nothing = acc().finish(TurnOutcome::default());
    assert!(!nothing.should_persist());

    let mut blank = acc();
    run(&mut blank, &[StreamEvent::Text("  \n".into())]);
    assert!(!blank.finish(TurnOutcome::default()).should_persist());

    let mut text = acc();
    run(&mut text, &[StreamEvent::Text("hi".into())]);
    assert!(text.finish(TurnOutcome::default()).should_persist());

    let mut thinking = acc();
    run(&mut thinking, &[StreamEvent::Thinking("hm".into())]);
    assert!(thinking.finish(TurnOutcome::default()).should_persist());

    // An error alone is worth keeping...
    let errored = acc().finish(TurnOutcome {
        error: Some("boom".into()),
        cancelled: false,
    });
    assert!(errored.should_persist());
    // ...but a cancellation with nothing else is not.
    let cancelled = acc().finish(TurnOutcome {
        error: Some("cancelled".into()),
        cancelled: true,
    });
    assert!(!cancelled.should_persist());

    // Tool-only turns and usage-only turns are not stored.
    let mut tools = acc();
    run(
        &mut tools,
        &[
            StreamEvent::ToolCall(call("c1")),
            result("c1", "x"),
            StreamEvent::Usage(Usage::new(1, 1, 0, 0)),
        ],
    );
    assert!(!tools.finish(TurnOutcome::default()).should_persist());

    // A cancelled turn with partial text is still stored.
    let mut partial = acc();
    run(&mut partial, &[StreamEvent::Text("part".into())]);
    let partial = partial.finish(TurnOutcome {
        error: None,
        cancelled: true,
    });
    assert!(partial.should_persist());
}

#[test]
fn cost_uses_the_models_pricing() {
    let model = relay_core::ModelSelection::from_spec(
        relay_core::find_model(relay_core::DEFAULT_MODEL_SLUG).expect("default model"),
    );
    let mut acc = TurnAccumulator::for_model(&model);
    assert_eq!(
        acc.apply(&StreamEvent::Text("x".into())),
        TurnUpdate::Text("x")
    );
    assert_eq!(acc.finish(TurnOutcome::default()).cost(&model), None);

    let mut priced = TurnAccumulator::for_model(&model);
    run(
        &mut priced,
        &[StreamEvent::Usage(Usage::new(1000, 1000, 0, 0))],
    );
    let turn = priced.finish(TurnOutcome::default());
    assert_eq!(
        turn.cost(&model),
        model.estimate_cost(&Usage::new(1000, 1000, 0, 0))
    );
}

#[test]
fn persist_writes_only_worthwhile_turns() {
    let store =
        relay_store::Store::open_in_memory(&relay_store::DatabaseKey::new([3; 32])).expect("store");
    let id = store.create_conversation("model-x").expect("conversation");

    let empty = acc().finish(TurnOutcome::default());
    assert!(
        persist_finished_turn(&store, &id, &empty)
            .expect("persist")
            .is_none()
    );
    assert!(store.messages(&id).expect("messages").is_empty());

    let mut with_text = acc();
    run(&mut with_text, &[StreamEvent::Text("hello".into())]);
    let turn = with_text.finish(TurnOutcome::default());
    assert!(
        persist_finished_turn(&store, &id, &turn)
            .expect("persist")
            .is_some()
    );
    let stored = store.messages(&id).expect("messages");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].text(), "hello");
}

#[test]
fn compaction_is_reported_but_never_stored_in_the_message() {
    let mut acc = acc();
    let event = StreamEvent::Compacted {
        id: "k1".into(),
        before_tokens: 900,
        after_tokens: 100,
        summarized_messages: 7,
        automatic: true,
        summary: "the summary".into(),
        covers_through_message_id: Some("m3".into()),
    };
    assert_eq!(
        acc.apply(&event),
        TurnUpdate::Compacted {
            id: "k1",
            before_tokens: 900,
            after_tokens: 100,
            summarized_messages: 7,
            automatic: true,
            summary: "the summary",
            covers_through_message_id: Some("m3"),
        }
    );
    assert!(acc.message().blocks.is_empty());
    assert_eq!(acc.text(), "");
}
