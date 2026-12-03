#![allow(clippy::expect_used, clippy::unwrap_used)]

use relay_core::{
    AppSettings, ChatMessage, Compaction, ContentBlock, MemoryKind, MemoryScope, MemorySource,
    PersonalityPreset, ReasoningEffort, Usage,
};
use relay_store::{DatabaseKey, MemoryFilter, MemoryPatch, NewMemory, Store};

fn key() -> DatabaseKey {
    DatabaseKey::new([0x5a; 32])
}

fn store() -> Store {
    Store::open_in_memory(&key()).expect("open in-memory store")
}

#[test]
fn builtins_are_seeded_and_ordered() {
    let store = store();
    let presets = store.presets().expect("presets");
    assert_eq!(presets.len(), 6);
    assert!(presets.iter().all(|preset| preset.builtin));
    assert_eq!(presets[0].id, "balanced");
    assert_eq!(presets[5].id, "engineer");
}

#[test]
fn creating_and_listing_conversations_works() {
    let store = store();
    let id = store
        .create_conversation("claude-sonnet-5-5")
        .expect("create conversation");
    let summary = store.conversation(&id).expect("load conversation");
    assert_eq!(summary.title, "New chat");
    assert_eq!(summary.model_slug, "claude-sonnet-5-5");
    assert_eq!(summary.message_count, 0);

    let stored = store
        .append_message(
            &id,
            &ChatMessage::user("Explain SQLite WAL mode in two paragraphs."),
        )
        .expect("append");
    assert_eq!(stored.position, 0);
    assert_eq!(
        stored.title.as_deref(),
        Some("Explain SQLite WAL mode in two paragraphs.")
    );

    let summaries = store.list_conversations().expect("list");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].message_count, 1);
    assert_eq!(
        summaries[0].preview.as_deref(),
        Some("Explain SQLite WAL mode in two paragraphs.")
    );
}

#[test]
fn messages_round_trip_with_blocks_and_usage() {
    let store = store();
    let id = store
        .create_conversation("gpt-6.2-sol")
        .expect("create conversation");
    store
        .append_message(&id, &ChatMessage::user("Hello"))
        .expect("user message");

    let mut assistant = ChatMessage::assistant(
        "gpt-6.2-sol",
        vec![ContentBlock::text("Hi there")],
        Some(Usage::new(12, 4, 0, 2)),
    );
    assistant.append_thinking("A short internal note", "openai");
    assistant.error = Some("interrupted".to_owned());
    store
        .append_message(&id, &assistant)
        .expect("assistant message");

    let messages = store.messages(&id).expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, relay_core::Role::User);
    assert_eq!(messages[1].text(), "Hi there");
    assert_eq!(messages[1].thinking(), "A short internal note");
    assert_eq!(messages[1].usage, Some(Usage::new(12, 4, 0, 2)));
    assert_eq!(messages[1].error.as_deref(), Some("interrupted"));
    assert_eq!(messages[1].model.as_deref(), Some("gpt-6.2-sol"));
}

#[test]
fn full_text_search_finds_message_text_and_titles() {
    let store = store();
    let first = store
        .create_conversation("claude-opus-5-5")
        .expect("conversation");
    store
        .append_message(
            &first,
            &ChatMessage::user("The borrow checker rejected my iterator."),
        )
        .expect("message");

    let second = store
        .create_conversation("claude-sonnet-5-5")
        .expect("conversation");
    store
        .append_message(&second, &ChatMessage::user("Kubernetes ingress notes"))
        .expect("message");

    let hits = store.search_conversations("borrow").expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, first);

    let hits = store.search_conversations("kubernetes").expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, second);

    let hits = store
        .search_conversations("does-not-exist")
        .expect("search");
    assert!(hits.is_empty());

    // Operators and punctuation must never produce an FTS syntax error.
    assert!(!store.search_conversations("OR").is_err());
    assert!(!store.search_conversations("\" * ( )").is_err());
}

#[test]
fn search_can_match_conversation_titles() {
    let store = store();
    let id = store
        .create_conversation("gemini-4-hydrogen")
        .expect("conversation");
    store
        .rename_conversation(&id, "Wayland flicker notes")
        .expect("rename");
    let hits = store.search_conversations("wayland").expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, id);
}

#[test]
fn deleting_a_conversation_removes_messages_from_search() {
    let store = store();
    let id = store
        .create_conversation("gemini-4-argon")
        .expect("conversation");
    store
        .append_message(&id, &ChatMessage::user("ephemeral search token"))
        .expect("message");
    assert_eq!(
        store
            .search_conversations("ephemeral")
            .expect("search")
            .len(),
        1
    );
    store.delete_conversation(&id).expect("delete");
    assert!(
        store
            .search_conversations("ephemeral")
            .expect("search")
            .is_empty()
    );
    assert_eq!(store.stats().expect("stats").messages, 0);
}

#[test]
fn settings_round_trip_and_normalize() {
    let store = store();
    let defaults = store.load_settings().expect("defaults");
    assert_eq!(defaults.reasoning, ReasoningEffort::Medium);

    let mut settings = AppSettings {
        custom_instructions: "Prefer short answers.".to_owned(),
        reasoning: ReasoningEffort::High,
        temperature: 1.4,
        send_on_enter: false,
        appearance: relay_core::Appearance::Dark,
        ..Default::default()
    };
    settings.normalize();
    store.save_settings(&settings).expect("save");
    let loaded = store.load_settings().expect("load");
    assert_eq!(loaded, settings);
}

#[test]
fn user_presets_can_be_created_updated_and_deleted() {
    let store = store();
    let mut preset = PersonalityPreset {
        id: "3d85a3c2-4ad4-4b0e-a3d8-21fdc338db2d".to_owned(),
        name: "Research memo".to_owned(),
        description: "Structured research notes".to_owned(),
        instructions: "Separate evidence from inference.".to_owned(),
        builtin: false,
    };
    store.save_preset(&preset).expect("save preset");
    let presets = store.presets().expect("presets");
    assert_eq!(presets.len(), 7);
    assert!(presets.iter().any(|item| item.id == preset.id));

    preset.name = "Research brief".to_owned();
    store.save_preset(&preset).expect("update preset");
    assert!(
        store
            .presets()
            .expect("presets")
            .iter()
            .any(|item| item.name == "Research brief")
    );

    store.delete_preset(&preset.id).expect("delete preset");
    assert_eq!(store.presets().expect("presets").len(), 6);

    let builtin = relay_core::find_builtin_preset("concise").expect("builtin");
    assert!(store.save_preset(&builtin).is_err());
    assert!(store.delete_preset("concise").is_err());
}

#[test]
fn markdown_export_contains_roles_and_metadata() {
    let store = store();
    let id = store
        .create_conversation("claude-fable-5-2")
        .expect("conversation");
    store
        .append_message(&id, &ChatMessage::user("Write a haiku"))
        .expect("user");
    store
        .append_message(
            &id,
            &ChatMessage::assistant(
                "claude-fable-5-2",
                vec![ContentBlock::text(
                    "Silent router hums\nmodels answer one by one\ncontext stays intact",
                )],
                Some(Usage::new(10, 20, 0, 0)),
            ),
        )
        .expect("assistant");
    let export = store.export_markdown(&id).expect("export");
    assert!(export.contains("Write a haiku"));
    assert!(export.contains("## Relay · claude-fable-5-2"));
    assert!(export.contains("Silent router hums"));
}

#[test]
fn stats_count_conversations_messages_and_tokens() {
    let store = store();
    let id = store
        .create_conversation("gpt-6-luna")
        .expect("conversation");
    store
        .append_message(&id, &ChatMessage::user("hello"))
        .expect("user");
    store
        .append_message(
            &id,
            &ChatMessage::assistant(
                "gpt-6-luna",
                vec![ContentBlock::text("hi")],
                Some(Usage::new(100, 50, 0, 0)),
            ),
        )
        .expect("assistant");
    let stats = store.stats().expect("stats");
    assert_eq!(stats.conversations, 1);
    assert_eq!(stats.messages, 2);
    assert_eq!(stats.tokens, 150);
}

#[test]
fn recent_user_texts_are_oldest_first_and_skip_other_roles() {
    let store = store();
    let first = store.create_conversation("claude-sonnet-5-5").expect("c1");
    let second = store.create_conversation("claude-sonnet-5-5").expect("c2");
    store
        .append_message(&first, &ChatMessage::user("one"))
        .expect("append");
    store
        .append_message(&first, &ChatMessage::assistant("reply", Vec::new(), None))
        .expect("append");
    store
        .append_message(&second, &ChatMessage::user("two"))
        .expect("append");
    store
        .append_message(&second, &ChatMessage::user_blocks(Vec::new()))
        .expect("append");
    store
        .append_message(&first, &ChatMessage::user("three"))
        .expect("append");

    let all = store.recent_user_texts(10).expect("recent");
    assert_eq!(all, ["one", "two", "three"]);
    let last_two = store.recent_user_texts(2).expect("recent");
    assert_eq!(last_two, ["two", "three"]);
    assert!(store.recent_user_texts(0).expect("recent").is_empty());
}

fn multi_part_assistant() -> ChatMessage {
    ChatMessage::assistant(
        "gpt-6.2-sol",
        vec![
            ContentBlock::text("I'll check that file first."),
            ContentBlock::ToolUse {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "a.txt"}),
            },
            ContentBlock::ToolResult {
                id: "c1".into(),
                output: "error: no such file".into(),
                is_error: true,
            },
            ContentBlock::text("The file doesn't exist."),
        ],
        None,
    )
}

#[test]
fn multi_part_messages_keep_block_order_and_separate_search_text() {
    let store = store();
    let id = store.create_conversation("gpt-6.2-sol").expect("create");
    store
        .append_message(&id, &ChatMessage::user("Is there an a.txt?"))
        .expect("user");
    store
        .append_message(&id, &multi_part_assistant())
        .expect("assistant");

    // Blocks come back in the stored order.
    let messages = store.messages(&id).expect("messages");
    assert_eq!(messages[1].blocks, multi_part_assistant().blocks);
    assert_eq!(
        messages[1].text(),
        "I'll check that file first.\n\nThe file doesn't exist."
    );

    // The sidebar preview is derived from search_text: the parts are separated
    // (whitespace-collapsed), never run together.
    let summaries = store.list_conversations().expect("list");
    assert_eq!(
        summaries[0].preview.as_deref(),
        Some("I'll check that file first. The file doesn't exist.")
    );

    // Words from either part are searchable.
    assert_eq!(
        store.search_conversations("exist").expect("search").len(),
        1
    );
    assert_eq!(
        store.search_conversations("first").expect("search").len(),
        1
    );
}

#[test]
fn single_block_messages_from_older_versions_still_load() {
    let store = store();
    let id = store.create_conversation("gpt-6.2-sol").expect("create");
    let old = ChatMessage::assistant(
        "gpt-6.2-sol",
        vec![ContentBlock::text("I'll check.The file is gone.")],
        None,
    );
    store.append_message(&id, &old).expect("append");
    let messages = store.messages(&id).expect("messages");
    assert_eq!(messages[0].text(), "I'll check.The file is gone.");
}

#[test]
fn new_conversations_have_no_workspace_until_set() {
    let store = store();
    let id = store
        .create_conversation("claude-sonnet-5-5")
        .expect("create");
    assert_eq!(store.conversation(&id).expect("load").workspace, None);

    store
        .set_conversation_workspace(&id, Some("/work/project"))
        .expect("set");
    assert_eq!(
        store.conversation(&id).expect("load").workspace.as_deref(),
        Some("/work/project")
    );
    let listed = store.list_conversations().expect("list");
    assert_eq!(listed[0].workspace.as_deref(), Some("/work/project"));

    store.set_conversation_workspace(&id, None).expect("clear");
    assert_eq!(store.conversation(&id).expect("load").workspace, None);
    assert!(store.set_conversation_workspace("missing", None).is_err());
}

#[test]
fn conversation_can_be_created_with_a_workspace() {
    let store = store();
    let id = store
        .create_conversation_in("claude-sonnet-5-5", Some("/work/a"))
        .expect("create");
    assert_eq!(
        store.conversation(&id).expect("load").workspace.as_deref(),
        Some("/work/a")
    );
    store.set_pinned(&id, true).expect("pin");
    store.set_archived(&id, true).expect("archive");
    let archived = store.list_archived_conversations().expect("archived");
    assert_eq!(archived[0].workspace.as_deref(), Some("/work/a"));
}

#[test]
fn search_results_carry_the_workspace() {
    let store = store();
    let id = store
        .create_conversation_in("claude-sonnet-5-5", Some("/work/b"))
        .expect("create");
    store
        .append_message(&id, &ChatMessage::user("zebrafish migration notes"))
        .expect("append");
    let hits = store.search_conversations("zebrafish").expect("search");
    assert_eq!(hits[0].workspace.as_deref(), Some("/work/b"));
}

// MARK: Memories

fn note(text: &str) -> NewMemory {
    NewMemory::new(text)
}

fn scoped(text: &str, scope: &MemoryScope, kind: MemoryKind) -> NewMemory {
    NewMemory {
        scope: scope.clone(),
        kind,
        ..note(text)
    }
}

#[test]
fn memory_add_get_update_delete() {
    let store = store();
    let memory = store.add_memory(note("  likes tea \n")).expect("add");
    assert_eq!(memory.content, "likes tea");
    assert_eq!(memory.scope, MemoryScope::Global);
    assert_eq!(memory.kind, MemoryKind::Note);
    assert_eq!(memory.source, MemorySource::User);
    assert!(!memory.pinned);
    assert_eq!(memory.created_at, memory.updated_at);
    assert_eq!(memory.last_used_at, None);
    assert_eq!(
        store.get_memory(&memory.id).expect("get"),
        Some(memory.clone())
    );

    std::thread::sleep(std::time::Duration::from_millis(3));
    let updated = store
        .update_memory(
            &memory.id,
            MemoryPatch {
                content: Some(" likes green tea ".to_owned()),
                kind: Some(MemoryKind::Preference),
                pinned: Some(true),
                ..MemoryPatch::default()
            },
        )
        .expect("update");
    assert_eq!(updated.content, "likes green tea");
    assert_eq!(updated.kind, MemoryKind::Preference);
    assert!(updated.pinned);
    assert_eq!(updated.scope, MemoryScope::Global);
    assert_eq!(updated.created_at, memory.created_at);
    assert!(updated.updated_at > memory.updated_at);

    assert!(
        store
            .update_memory("missing", MemoryPatch::default())
            .is_err()
    );
    assert!(
        store
            .update_memory(
                &memory.id,
                MemoryPatch {
                    content: Some("  ".to_owned()),
                    ..MemoryPatch::default()
                }
            )
            .is_err()
    );

    store.delete_memory(&memory.id).expect("delete");
    assert_eq!(store.get_memory(&memory.id).expect("get"), None);
    store.delete_memory(&memory.id).expect("delete again");
}

#[test]
fn memory_content_is_validated() {
    let store = store();
    let empty = store.add_memory(note("   ")).unwrap_err().to_string();
    assert!(empty.contains("empty"), "{empty}");
    let long = store
        .add_memory(note(&"x".repeat(2_001)))
        .unwrap_err()
        .to_string();
    assert!(long.contains("too long") && long.contains("2000"), "{long}");
    store.add_memory(note(&"x".repeat(2_000))).expect("limit");
    // The limit counts characters, not bytes.
    store.add_memory(note(&"é".repeat(2_000))).expect("chars");
}

#[test]
fn memory_dedupes_within_a_scope_only() {
    let store = store();
    let dir = tempfile::tempdir().expect("dir");
    let workspace = MemoryScope::workspace(dir.path());

    let first = store.add_memory(note("likes tea")).expect("add");
    std::thread::sleep(std::time::Duration::from_millis(3));
    let again = store.add_memory(note("  likes tea  ")).expect("again");
    assert_eq!(again.id, first.id);
    assert!(again.updated_at > first.updated_at);
    assert_eq!(store.list_memories(&MemoryFilter::all()).unwrap().len(), 1);

    let other = store
        .add_memory(scoped("likes tea", &workspace, MemoryKind::Note))
        .expect("workspace copy");
    assert_ne!(other.id, first.id);
    assert_eq!(store.list_memories(&MemoryFilter::all()).unwrap().len(), 2);
}

#[test]
fn memory_filter_and_search() {
    let store = store();
    let dir_a = tempfile::tempdir().expect("a");
    let dir_b = tempfile::tempdir().expect("b");
    let a = MemoryScope::workspace(dir_a.path());
    let b = MemoryScope::workspace(dir_b.path());
    store.add_memory(note("Global Tea")).unwrap();
    store
        .add_memory(scoped("project A uses tea", &a, MemoryKind::Project))
        .unwrap();
    store
        .add_memory(scoped("project B notes", &b, MemoryKind::Project))
        .unwrap();

    let texts = |filter: MemoryFilter| -> Vec<String> {
        let mut texts: Vec<String> = store
            .list_memories(&filter)
            .unwrap()
            .into_iter()
            .map(|m| m.content)
            .collect();
        texts.sort();
        texts
    };
    assert_eq!(texts(MemoryFilter::all()).len(), 3);
    assert_eq!(texts(MemoryFilter::global()), ["Global Tea"]);
    assert_eq!(
        texts(MemoryFilter {
            scope: Some(a.clone()),
            ..MemoryFilter::default()
        }),
        ["project A uses tea"]
    );
    assert_eq!(
        texts(MemoryFilter {
            scope: Some(a.clone()),
            include_global: true,
            query: None,
        }),
        ["Global Tea", "project A uses tea"]
    );
    assert_eq!(
        texts(MemoryFilter {
            query: Some("TEA".to_owned()),
            ..MemoryFilter::default()
        }),
        ["Global Tea", "project A uses tea"]
    );
    assert_eq!(
        texts(MemoryFilter {
            scope: Some(b),
            include_global: true,
            query: Some("tea".to_owned()),
        }),
        ["Global Tea"]
    );
}

#[test]
fn memory_list_puts_pinned_first_then_newest() {
    let store = store();
    let pause = || std::thread::sleep(std::time::Duration::from_millis(3));
    store.add_memory(note("old")).unwrap();
    pause();
    let pinned = store.add_memory(note("pinned")).unwrap();
    store
        .update_memory(
            &pinned.id,
            MemoryPatch {
                pinned: Some(true),
                ..MemoryPatch::default()
            },
        )
        .unwrap();
    pause();
    store.add_memory(note("new")).unwrap();
    let order: Vec<String> = store
        .list_memories(&MemoryFilter::all())
        .unwrap()
        .into_iter()
        .map(|m| m.content)
        .collect();
    assert_eq!(order, ["pinned", "new", "old"]);
}

#[test]
fn memory_touch_sets_last_used() {
    let store = store();
    let used = store.add_memory(note("used")).unwrap();
    let idle = store.add_memory(note("idle")).unwrap();
    store.touch_memories::<String>(&[]).expect("empty");
    store
        .touch_memories(std::slice::from_ref(&used.id))
        .expect("touch");
    assert!(
        store
            .get_memory(&used.id)
            .unwrap()
            .unwrap()
            .last_used_at
            .is_some()
    );
    assert_eq!(
        store.get_memory(&idle.id).unwrap().unwrap().last_used_at,
        None
    );
    // Touching does not count as an edit.
    assert_eq!(
        store.get_memory(&used.id).unwrap().unwrap().updated_at,
        used.updated_at
    );
}

fn prompt_texts(store: &Store, workspace: Option<&std::path::Path>, budget: usize) -> Vec<String> {
    store
        .memories_for_prompt(workspace, budget)
        .unwrap()
        .into_iter()
        .map(|m| m.content)
        .collect()
}

#[test]
fn prompt_memories_are_isolated_by_workspace() {
    let store = store();
    let dir_a = tempfile::tempdir().expect("a");
    let dir_b = tempfile::tempdir().expect("b");
    store.add_memory(note("global")).unwrap();
    store
        .add_memory(scoped(
            "only a",
            &MemoryScope::workspace(dir_a.path()),
            MemoryKind::Project,
        ))
        .unwrap();
    store
        .add_memory(scoped(
            "only b",
            &MemoryScope::workspace(dir_b.path()),
            MemoryKind::Project,
        ))
        .unwrap();

    assert_eq!(prompt_texts(&store, None, 6_000), ["global"]);
    let a = prompt_texts(&store, Some(dir_a.path()), 6_000);
    assert!(a.contains(&"only a".to_owned()) && a.contains(&"global".to_owned()));
    assert!(!a.contains(&"only b".to_owned()));
    let b = prompt_texts(&store, Some(dir_b.path()), 6_000);
    assert!(b.contains(&"only b".to_owned()) && !b.contains(&"only a".to_owned()));
    // A non-canonical spelling of the same directory finds the same memories.
    let dotted = dir_a.path().join(".");
    assert!(prompt_texts(&store, Some(&dotted), 6_000).contains(&"only a".to_owned()));
}

#[test]
fn prompt_memories_rank_pinned_preference_workspace_recent() {
    let store = store();
    let dir = tempfile::tempdir().expect("dir");
    let ws = MemoryScope::workspace(dir.path());
    let pause = || std::thread::sleep(std::time::Duration::from_millis(3));

    store.add_memory(note("global old note")).unwrap();
    pause();
    store.add_memory(note("global new note")).unwrap();
    pause();
    store
        .add_memory(scoped("workspace note", &ws, MemoryKind::Note))
        .unwrap();
    pause();
    store
        .add_memory(scoped(
            "global preference",
            &MemoryScope::Global,
            MemoryKind::Preference,
        ))
        .unwrap();
    pause();
    store
        .add_memory(scoped("workspace preference", &ws, MemoryKind::Preference))
        .unwrap();
    pause();
    store
        .add_memory(NewMemory {
            pinned: true,
            ..note("pinned global note")
        })
        .unwrap();

    assert_eq!(
        prompt_texts(&store, Some(dir.path()), 6_000),
        [
            "pinned global note",
            "workspace preference",
            "global preference",
            "workspace note",
            "global new note",
            "global old note",
        ]
    );
}

#[test]
fn prompt_memories_recent_use_breaks_ties() {
    let store = store();
    let older = store.add_memory(note("older")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3));
    store.add_memory(note("newer")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3));
    store.touch_memories(&[older.id]).unwrap();
    assert_eq!(prompt_texts(&store, None, 6_000), ["older", "newer"]);
}

#[test]
fn prompt_memories_respect_the_budget_without_cutting_items() {
    let store = store();
    let pause = || std::thread::sleep(std::time::Duration::from_millis(3));
    store.add_memory(note(&"a".repeat(40))).unwrap();
    pause();
    store.add_memory(note(&"b".repeat(40))).unwrap();
    pause();
    store.add_memory(note(&"c".repeat(40))).unwrap();
    // Newest first; 100 chars hold two whole items, never two and a half.
    let texts = prompt_texts(&store, None, 100);
    assert_eq!(texts, ["c".repeat(40), "b".repeat(40)]);
    assert!(texts.iter().all(|t| t.len() == 40));
    assert!(prompt_texts(&store, None, 10).is_empty());
    assert!(prompt_texts(&store, None, 0).is_empty());
}

#[test]
fn prompt_memories_always_include_pinned_up_to_twice_the_budget() {
    let store = store();
    let pause = || std::thread::sleep(std::time::Duration::from_millis(3));
    for letter in ["a", "b", "c", "d"] {
        store
            .add_memory(NewMemory {
                pinned: true,
                ..note(&letter.repeat(60))
            })
            .unwrap();
        pause();
    }
    store.add_memory(note("unpinned")).unwrap();
    // Budget 100: pinned items go over it (up to 200 = three of four), and the
    // unpinned one no longer fits.
    let texts = prompt_texts(&store, None, 100);
    assert_eq!(texts.len(), 3);
    assert!(texts.iter().all(|t| t.len() == 60));
    // A pinned item alone larger than the budget is still included.
    let store = self::store();
    store
        .add_memory(NewMemory {
            pinned: true,
            ..note(&"p".repeat(150))
        })
        .unwrap();
    assert_eq!(prompt_texts(&store, None, 100).len(), 1);
    assert!(prompt_texts(&store, None, 50).is_empty());
}

#[test]
fn restore_memory_reinserts_with_original_id_and_timestamps() {
    let store = store();
    let original = store
        .add_memory(NewMemory {
            kind: MemoryKind::Preference,
            source: MemorySource::Agent,
            pinned: true,
            ..note("likes tea")
        })
        .expect("add");
    store
        .touch_memories(&[original.id.as_str()])
        .expect("touch");
    let original = store.get_memory(&original.id).expect("get").expect("row");
    assert!(original.last_used_at.is_some());

    // Reinsert after a delete.
    store.delete_memory(&original.id).expect("delete");
    assert_eq!(store.get_memory(&original.id).expect("get"), None);
    let back = store.restore_memory(&original).expect("restore");
    assert_eq!(back, original);
    assert_eq!(
        store
            .list_memories(&MemoryFilter::all())
            .expect("list")
            .len(),
        1
    );

    // Restore over an edited row, including the old updated_at.
    store
        .update_memory(
            &original.id,
            MemoryPatch {
                content: Some("likes coffee".to_owned()),
                kind: Some(MemoryKind::Fact),
                pinned: Some(false),
                ..MemoryPatch::default()
            },
        )
        .expect("update");
    let restored = store.restore_memory(&original).expect("restore");
    assert_eq!(restored, original);
    assert_eq!(store.get_memory(&original.id).expect("get"), Some(original));
    assert_eq!(
        store
            .list_memories(&MemoryFilter::all())
            .expect("list")
            .len(),
        1
    );
}

#[test]
fn restore_memory_rejects_invalid_content() {
    let store = store();
    let mut memory = relay_core::Memory::new("abc", "  ");
    memory.created_at = "2026-01-01T00:00:00.000Z".to_owned();
    memory.updated_at = memory.created_at.clone();
    assert!(store.restore_memory(&memory).is_err());
}

fn conversation_with_messages(store: &Store, count: usize) -> (String, Vec<ChatMessage>) {
    let id = store
        .create_conversation("claude-sonnet-5-5")
        .expect("create");
    let mut messages = Vec::new();
    for index in 0..count {
        let message = if index % 2 == 0 {
            ChatMessage::user(format!("question {index}"))
        } else {
            ChatMessage::assistant(
                "claude-sonnet-5-5",
                vec![ContentBlock::text(format!("answer {index}"))],
                None,
            )
        };
        store.append_message(&id, &message).expect("append");
        messages.push(message);
    }
    (id, messages)
}

#[test]
fn compactions_round_trip_and_keep_every_message() {
    let store = store();
    let (id, messages) = conversation_with_messages(&store, 6);
    assert!(store.latest_compaction(&id).expect("none yet").is_none());

    let first = Compaction::new(
        &id,
        "first summary",
        &messages[1].id,
        "m",
        900,
        100,
        2,
        true,
    );
    store.add_compaction(&first).expect("add");
    let second = Compaction::new(
        &id,
        "second summary",
        &messages[3].id,
        "m",
        1_500,
        150,
        4,
        false,
    );
    store.add_compaction(&second).expect("add");

    let all = store.compactions(&id).expect("list");
    assert_eq!(all, vec![first.clone(), second.clone()]);
    assert_eq!(store.latest_compaction(&id).expect("latest"), Some(second));

    // Nothing is deleted: the transcript is intact.
    assert_eq!(store.messages(&id).expect("messages").len(), 6);
    assert!(
        store
            .export_markdown(&id)
            .expect("export")
            .contains("question 0")
    );
}

#[test]
fn compaction_must_point_at_a_stored_message() {
    let store = store();
    let (id, _) = conversation_with_messages(&store, 2);
    let bad = Compaction::new(&id, "s", "no-such-message", "m", 1, 1, 1, true);
    assert!(store.add_compaction(&bad).is_err());
    let (other, other_messages) = conversation_with_messages(&store, 2);
    let crossed = Compaction::new(&id, "s", &other_messages[0].id, "m", 1, 1, 1, true);
    assert!(store.add_compaction(&crossed).is_err());
    assert!(store.compactions(&other).expect("list").is_empty());
}

#[test]
fn deleting_messages_after_a_boundary_drops_only_later_compactions() {
    let store = store();
    let (id, messages) = conversation_with_messages(&store, 6);
    let early = Compaction::new(&id, "early", &messages[1].id, "m", 1, 1, 2, true);
    let late = Compaction::new(&id, "late", &messages[4].id, "m", 1, 1, 5, true);
    store.add_compaction(&early).expect("add");
    store.add_compaction(&late).expect("add");
    store
        .delete_messages_after(&id, &messages[2].id)
        .expect("delete");
    let left = store.compactions(&id).expect("list");
    assert_eq!(left, vec![early]);
}

#[test]
fn deleting_a_conversation_removes_its_compactions() {
    let store = store();
    let (id, messages) = conversation_with_messages(&store, 2);
    store
        .add_compaction(&Compaction::new(
            &id,
            "s",
            &messages[0].id,
            "m",
            1,
            1,
            1,
            true,
        ))
        .expect("add");
    store.delete_conversation(&id).expect("delete");
    assert!(store.compactions(&id).expect("list").is_empty());
}
