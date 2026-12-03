//! Application state, actions, and streaming lifecycle.
//!
//! `RelayApp` owns the database handle, preferences, the open conversation, and
//! every focusable control. Rendering is split across `sidebar`, `chat`, and
//! `settings`; this module holds the behavior they share.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::{
    ActiveTheme as _, StyledExt as _, TitleBar, WindowExt as _, h_flex,
    input::{InputEvent, InputState, TextareaState},
    notification::Notification,
    select::{SearchableVec, SelectEvent, SelectState},
    text::TextViewState,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FollowMode, InteractiveElement as _, IntoElement,
    KeyDownEvent, ListAlignment, ListState, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Task, Window, div, px,
};
use relay_core::{
    AppSettings, ChatMessage, ContentBlock, ConversationSummary, ModelSelection, PersonalityPreset,
    Provider, ReasoningEffort, ReasoningKind,
};
use relay_engine::turn::attachments::{self, AttachmentError, PendingAttachments};
use relay_engine::turn::{self, TurnAccumulator, TurnOutcome, TurnUpdate};
use relay_providers::StreamEvent;
use relay_store::Store;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use crate::chat::block_key;
use crate::coalesce::{Coalescer, Decision, STREAM_RENDER_INTERVAL};
use crate::image_cache::{BoundedCache, IMAGE_CACHE_BYTES};
use crate::keys;
use crate::models::{self, ModelSelect};
use crate::settings::{SettingsEvent, SettingsView};
use crate::streaming::{self, StartedStream};
use crate::theme;

/// Read one conversation and its messages. Runs off the UI thread at startup.
type LoadedConversation = (
    ConversationSummary,
    Vec<ChatMessage>,
    Vec<relay_core::Compaction>,
);

fn fetch_conversation(store: &Store, id: &str) -> Result<LoadedConversation, String> {
    let summary = store.conversation(id).map_err(|error| error.to_string())?;
    let messages = store.messages(id).map_err(|error| error.to_string())?;
    let compactions = store.compactions(id).map_err(|error| error.to_string())?;
    Ok((summary, messages, compactions))
}

/// Which primary surface is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Conversation transcript and composer.
    Chat,
    /// Full-page preferences.
    Settings,
}

/// Sidebar state kept separate from the transcript.
pub struct SidebarState {
    pub(crate) search: Entity<InputState>,
    pub(crate) scroll: gpui_kit::ScrollHandle,
}

/// Chat surface state: composer, pickers, and render caches.
pub struct ChatState {
    pub(crate) composer: Entity<TextareaState>,
    pub(crate) model_select: ModelSelect,
    pub(crate) reasoning_select: Option<Entity<SelectState<SearchableVec<SharedString>>>>,
    pub(crate) approval_select: Entity<SelectState<SearchableVec<SharedString>>>,
    /// Markdown state per text block of an assistant message, keyed by
    /// [`crate::chat::block_key`].
    pub(crate) text_states: HashMap<String, Entity<TextViewState>>,
    /// Decoded images keyed by (message id, image index within the message),
    /// bounded by total bytes. Staged attachments use their own key space.
    pub(crate) image_cache: BoundedCache<ImageKey, Arc<gpui_kit::Image>>,
    /// Markdown state per reasoning block, keyed like `text_states`.
    pub(crate) thinking_states: HashMap<String, Entity<TextViewState>>,
    /// Reasoning blocks (by block key) that are expanded.
    pub(crate) expanded: HashSet<String>,
    /// Virtualized transcript: one list item per message.
    pub(crate) transcript: ListState,
    pub(crate) presets: Vec<PersonalityPreset>,
    pub(crate) terminal_open: bool,
    pub(crate) terminal: Option<crate::terminal::ShellSession>,
    pub(crate) terminal_input: Entity<InputState>,
    pub(crate) terminal_scroll: gpui_kit::ScrollHandle,
    pub(crate) terminal_task: Option<Task<()>>,
}

/// Cache key of a decoded image: the owning message (or `"staged"`) and the
/// image's position within it.
pub(crate) type ImageKey = (String, usize);

impl ChatState {
    fn clear_caches(&mut self, cx: &mut App) {
        self.text_states.clear();
        self.thinking_states.clear();
        for image in self.image_cache.drain() {
            gpui_kit::ImageSource::Image(image).remove_asset(cx);
        }
        self.expanded.clear();
    }

    /// Point the transcript at a conversation of `len` messages, scrolled to
    /// the end and following new content.
    pub(crate) fn reset_transcript(&mut self, len: usize) {
        self.transcript.reset(len);
        self.transcript.set_follow_mode(FollowMode::Tail);
    }

    /// Forget the render state of every block of one message.
    fn drop_message_states(&mut self, message_id: &str) {
        let prefix = format!("{message_id}#");
        self.text_states.retain(|key, _| !key.starts_with(&prefix));
        self.thinking_states
            .retain(|key, _| !key.starts_with(&prefix));
        self.expanded.retain(|key| !key.starts_with(&prefix));
    }
}

/// A stream owned by the app. Dropping the task cancels the UI consumer; the
/// cancel token stops the network request.
struct ActiveStream {
    conversation_id: String,
    message_id: String,
    /// Folds stream events into the assistant message for this turn.
    acc: TurnAccumulator,
    cancel: CancellationToken,
    _task: Task<()>,
}

/// Relay's main view.
/// What the agent just did to its memories, for the banner above the composer.
#[derive(Debug, Clone)]
pub(crate) struct MemoryNotice {
    /// One-line description.
    pub text: String,
    /// Reverses the change; `None` when there is nothing to undo.
    pub undo: Option<relay_core::UndoToken>,
}

pub struct RelayApp {
    pub(crate) store: Store,
    pub(crate) runtime: Handle,
    pub(crate) settings: AppSettings,
    pub(crate) view: View,
    pub(crate) conversations: Vec<ConversationSummary>,
    pub(crate) conversation_id: Option<String>,
    pub(crate) conversation_title: String,
    /// Shared so rendering and the stream mirror never deep-copy a message.
    pub(crate) messages: Vec<Arc<ChatMessage>>,
    /// The open conversation's compactions, oldest boundary first. Each draws
    /// a "Context compacted" divider after the message it covers through.
    pub(crate) compactions: Vec<relay_core::Compaction>,
    /// A manual "Compact context" request is running.
    pub(crate) compacting: bool,
    /// The latest conversation is still being read from disk (first frame is
    /// already up); the transcript shows a blank pane instead of the welcome.
    pub(crate) restoring: bool,
    /// The sidebar list is still being read from disk.
    pub(crate) conversations_loading: bool,
    /// Files staged in the composer but not yet sent.
    pub(crate) pending_attachments: PendingAttachments,
    /// Model used when no conversation has been saved yet.
    pub(crate) draft_model: String,
    /// Folder the agent tools work in for the open conversation (or the
    /// draft). Saved on the conversation when the first message is sent.
    pub(crate) workspace_folder: std::path::PathBuf,
    /// What kind of folder `workspace_folder` is; cached so rendering does no IO.
    pub(crate) folder_kind: crate::welcome::FolderKind,
    pub(crate) sidebar: SidebarState,
    pub(crate) sidebar_collapsed: bool,
    pub(crate) bulk_select_mode: bool,
    pub(crate) selected_conversations: HashSet<String>,
    pub(crate) renaming_conversation: Option<(String, Entity<InputState>)>,
    pub(crate) chat: ChatState,
    pub(crate) settings_view: Option<Entity<SettingsView>>,
    stream: Option<ActiveStream>,
    /// Rate limit for re-rendering while a response streams in.
    stream_render: Coalescer,
    stream_render_task: Option<Task<()>>,
    first_frame_traced: bool,
    /// Last computed context meter and session totals, keyed by a fingerprint
    /// of the transcript (see `chat::messages_fingerprint`).
    pub(crate) usage_cache: std::cell::Cell<
        Option<(
            u64,
            relay_engine::turn::context::ContextUsage,
            relay_engine::turn::context::SessionTokens,
        )>,
    >,
    /// A dismissible message shown above the composer.
    pub(crate) notice: Option<String>,
    /// The agent's latest memory change, shown above the composer with an Undo
    /// button (`None` once dismissed, undone, or superseded).
    pub(crate) memory_notice: Option<MemoryNotice>,
    /// Message currently being edited: (message_id, input_state).
    pub(crate) editing: Option<(String, gpui_kit::Entity<InputState>)>,
    /// Whether any cloud provider has a usable credential.
    pub(crate) cloud_keys_ready: bool,
    model_subscription: Option<Subscription>,
    reasoning_subscription: Option<Subscription>,
    approval_subscription: Option<Subscription>,
    settings_subscription: Option<Subscription>,
    bundled: Arc<Mutex<crate::bundled::BundledState>>,
    bundled_applied: bool,
    /// Wakes the memory summarizer when settings or the bundled server change.
    summarizer_wake: Arc<tokio::sync::Notify>,
    close_guard: crate::close::CloseGuard,
    /// The conversation the first window restores; kept so a window that is
    /// closed before the restore lands can start it again.
    startup_latest: Option<String>,
    bundled_needs_refresh: bool,
    pub(crate) pending_approval: Option<crate::streaming::ApprovalRequest>,
    pub(crate) pending_bundled_download: Option<crate::bundled::BundledVariant>,
    pub(crate) pending_ollama_install: Option<String>,
    _subscriptions: Vec<Subscription>,
}

// The controls below are bound to the window they were created in (focus,
// blink timers, subscriptions), so `RelayApp::rebind` builds them again for a
// new window and carries the typed text over.

fn new_search_input(text: &str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    let text = text.to_owned();
    cx.new(|cx| {
        let mut state = InputState::new(window, cx).placeholder("Search conversations…");
        if !text.is_empty() {
            state.set_value(text, window, cx);
        }
        state
    })
}

fn new_composer(
    text: &str,
    send_on_enter: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TextareaState> {
    let text = text.to_owned();
    cx.new(|cx| {
        let mut state = TextareaState::new(window, cx)
            .placeholder("Message Relay…")
            .auto_grow(1, 8)
            .submit_on_enter(send_on_enter);
        if !text.is_empty() {
            state.set_value(text, window, cx);
        }
        state
    })
}

fn new_terminal_input(text: &str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    let text = text.to_owned();
    cx.new(|cx| {
        let mut state = InputState::new(window, cx).placeholder("Run a command in your shell…");
        if !text.is_empty() {
            state.set_value(text, window, cx);
        }
        state
    })
}

impl RelayApp {
    /// Build the application, restoring the most recent conversation.
    pub fn new(
        store: Store,
        runtime: Handle,
        settings: AppSettings,
        bundled: Arc<Mutex<crate::bundled::BundledState>>,
        latest: Option<relay_store::LatestConversation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Only what the first frame needs is used here, and `latest` was read
        // on the boot thread. The sidebar list and the latest conversation's
        // messages load right after the first frame.
        crate::startup::mark("latest conversation found");
        let presets = store
            .presets()
            .unwrap_or_else(|_| relay_core::builtin_presets());

        let search = new_search_input("", window, cx);
        let composer = new_composer("", settings.send_on_enter, window, cx);

        let initial_model = latest
            .as_ref()
            .map(|summary| summary.model_slug.clone())
            .unwrap_or_else(|| settings.default_model.clone());
        let model_select = models::model_select(&settings, &initial_model, window, cx);
        let reasoning_select = if models::resolve(&initial_model).reasoning == ReasoningKind::None {
            None
        } else {
            Some(models::string_select(
                &reasoning_labels(),
                settings.reasoning.label(),
                window,
                cx,
            ))
        };
        let approval_select = models::string_select(
            &approval_labels(),
            settings.tool_approval.label(),
            window,
            cx,
        );
        let terminal_input = new_terminal_input("", window, cx);

        let mut app = Self {
            store,
            runtime,
            settings,
            view: View::Chat,
            conversations: Vec::new(),
            conversation_id: None,
            conversation_title: "New chat".to_owned(),
            messages: Vec::new(),
            restoring: latest.is_some(),
            conversations_loading: true,
            pending_attachments: PendingAttachments::new(),
            draft_model: initial_model,
            workspace_folder: PathBuf::new(),
            folder_kind: crate::welcome::FolderKind::default(),
            sidebar: SidebarState {
                search,
                scroll: gpui_kit::ScrollHandle::new(),
            },
            sidebar_collapsed: false,
            bulk_select_mode: false,
            selected_conversations: HashSet::new(),
            renaming_conversation: None,
            chat: ChatState {
                composer,
                model_select,
                reasoning_select,
                approval_select,
                text_states: HashMap::new(),
                image_cache: BoundedCache::new(IMAGE_CACHE_BYTES),
                thinking_states: HashMap::new(),
                expanded: HashSet::new(),
                transcript: ListState::new(0, ListAlignment::Top, px(300.)),
                presets,
                terminal_open: false,
                terminal: None,
                terminal_input,
                terminal_scroll: gpui_kit::ScrollHandle::new(),
                terminal_task: None,
            },
            settings_view: None,
            stream: None,
            stream_render: Coalescer::new(STREAM_RENDER_INTERVAL),
            stream_render_task: None,
            first_frame_traced: false,
            compactions: Vec::new(),
            compacting: false,
            usage_cache: std::cell::Cell::new(None),
            notice: None,
            memory_notice: None,
            editing: None,
            // Optimistic until the keyring answers (see `check_cloud_keys`), so
            // the welcome screen does not flash a "no key" hint at users who
            // have one.
            cloud_keys_ready: true,
            model_subscription: None,
            reasoning_subscription: None,
            approval_subscription: None,
            settings_subscription: None,
            close_guard: crate::close::CloseGuard::new(bundled.clone()),
            startup_latest: latest.as_ref().map(|latest| latest.id.clone()),
            bundled,
            bundled_applied: false,
            summarizer_wake: Arc::new(tokio::sync::Notify::new()),
            bundled_needs_refresh: false,
            pending_approval: None,
            pending_bundled_download: None,
            pending_ollama_install: None,
            _subscriptions: Vec::new(),
        };

        app.reset_draft_workspace();
        app.attach_subscriptions(window, cx);
        app.close_guard.install(window, cx);
        // Bundled model is prepared lazily (on demand) to keep idle RAM low;
        // its status is only watched while a prepare task runs.
        app.spawn_memory_summarizer();
        app.restore_after_first_frame(latest.map(|latest| latest.id), window, cx);
        app.check_cloud_keys(cx);
        crate::startup::mark("app view built");
        app
    }

    /// The guard shared by every way of closing or quitting.
    pub(crate) fn close_guard(&self) -> &crate::close::CloseGuard {
        &self.close_guard
    }

    /// Take over a new window after the previous one was closed to the tray.
    ///
    /// This entity (and with it every stream, tool loop, and the conversation)
    /// outlived the old window. What does not survive is whatever was created
    /// with that window: the input and select controls and their
    /// subscriptions, open dialogs, and the close hook. Those are rebuilt here;
    /// typed text, the open conversation, and running turns are untouched.
    pub(crate) fn rebind(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_guard.reset();
        self.close_guard.install(window, cx);

        let search = self.sidebar.search.read(cx).value();
        let composer = self.chat.composer.read(cx).value();
        let terminal = self.chat.terminal_input.read(cx).value();
        self.sidebar.search = new_search_input(&search, window, cx);
        self.chat.composer = new_composer(&composer, self.settings.send_on_enter, window, cx);
        self.chat.terminal_input = new_terminal_input(&terminal, window, cx);
        self.editing = None;
        self.renaming_conversation = None;

        self.rebuild_model_select(window, cx);
        self.rebuild_reasoning_select(window, cx);
        self.rebuild_approval_select(window, cx);
        self._subscriptions.clear();
        self.attach_subscriptions(window, cx);

        // The settings screen's inputs belonged to the old window too.
        self.settings_view = None;
        self.settings_subscription = None;
        if self.view == View::Settings {
            self.open_settings(window, cx);
        }

        // The first window may have closed before its restore finished.
        if self.conversations_loading || self.restoring {
            self.restore_after_first_frame(self.startup_latest.clone(), window, cx);
        }
        if self.view == View::Chat {
            self.focus_composer(window, cx);
        }
        cx.notify();
    }

    /// Read the sidebar list and the latest conversation on a worker thread
    /// once the first frame is up, then apply them.
    fn restore_after_first_frame(
        &self,
        latest: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let runtime = self.runtime.clone();
        cx.spawn_in(window, async move |this, cx| {
            // Let the first frame render before touching the database again.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1))
                .await;
            let job = runtime.spawn_blocking(move || {
                let list = store.list_conversations().unwrap_or_default();
                let conversation = latest.map(|id| fetch_conversation(&store, &id));
                (list, conversation)
            });
            let Ok((list, conversation)) = job.await else {
                return;
            };
            crate::startup::mark("conversations read");
            let _ = this.update_in(cx, |this, window, cx| {
                // The user may already have searched, opened a chat, or
                // started one while this was loading.
                if this.conversations_loading {
                    this.conversations_loading = false;
                    if this.sidebar.search.read(cx).value().trim().is_empty() {
                        this.conversations = list;
                    } else {
                        this.refresh_conversations(cx);
                    }
                }
                if this.restoring {
                    this.restoring = false;
                    if let Some(Ok((summary, messages, compactions))) = conversation {
                        this.apply_loaded_conversation(summary, messages, compactions, window, cx);
                        this.rebuild_model_select(window, cx);
                        this.rebuild_reasoning_select(window, cx);
                    }
                }
                cx.notify();
                crate::startup::mark("conversation applied");
            });
        })
        .detach();
    }

    /// Whether any cloud provider has a usable credential. This can reach the
    /// OS keyring over D-Bus, so it runs off the UI thread.
    fn check_cloud_keys(&self, cx: &mut Context<Self>) {
        let job = self.runtime.spawn_blocking(|| {
            Provider::CLOUD
                .iter()
                .any(|provider| keys::source(*provider).is_set())
        });
        cx.spawn(async move |this, cx| {
            if let Ok(ready) = job.await {
                let _ = this.update(cx, |this, cx| {
                    if this.cloud_keys_ready != ready {
                        this.cloud_keys_ready = ready;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn spawn_memory_summarizer(&self) {
        use crate::schedule::{
            SUMMARIZER_FIRST_RUN_DELAY, SUMMARIZER_INTERVAL, SummarizerStep, summarizer_step,
        };
        let store = self.store.clone();
        let bundled = self.bundled.clone();
        let wake = self.summarizer_wake.clone();
        self.runtime.spawn(async move {
            // Stay out of the way while the app starts.
            tokio::time::sleep(SUMMARIZER_FIRST_RUN_DELAY).await;
            loop {
                let settings = store.load_settings().unwrap_or_default();
                let status = bundled.lock().map(|s| s.status()).unwrap_or_default();
                let bundled_endpoint = if status.ready {
                    status.endpoint.as_deref()
                } else {
                    None
                };
                let configured =
                    relay_engine::memory::configured_endpoint(&settings, bundled_endpoint);
                match summarizer_step(configured.is_some()) {
                    SummarizerStep::RunThenSleep => {
                        if let Some((endpoint, model)) = configured {
                            let _ = relay_engine::memory::maybe_summarize(
                                &store,
                                Some(&endpoint),
                                &model,
                                false,
                            )
                            .await;
                        }
                        tokio::time::sleep(SUMMARIZER_INTERVAL).await;
                    }
                    SummarizerStep::WaitForChange => wake.notified().await,
                }
            }
        });
    }

    /// Whether the last cloud request failed to reach the network. Advisory
    /// only; sending is never blocked on it.
    pub(crate) fn is_offline(&self) -> bool {
        relay_providers::network::is_offline()
    }

    pub(crate) fn bundled_status(&self) -> crate::bundled::BundledStatus {
        self.bundled.lock().map(|s| s.status()).unwrap_or_default()
    }

    fn selected_bundled_variant(&self) -> crate::bundled::BundledVariant {
        crate::bundled::BundledVariant::from_id(&self.settings.bundled_model_variant)
            .or_else(|| crate::bundled::BundledVariant::from_model_slug(&self.settings.local_model))
            .unwrap_or(crate::bundled::DEFAULT_VARIANT)
    }

    fn bundled_variant_for_slug(slug: &str) -> Option<crate::bundled::BundledVariant> {
        crate::bundled::BundledVariant::from_model_slug(slug)
    }

    fn start_bundled_for_settings(&self, cx: &mut Context<Self>) {
        let variant = self.selected_bundled_variant();
        let ctx = self.settings.bundled_context_size;
        self.run_bundled(variant, ctx, cx);
    }

    /// Prepare `variant` in the background and watch its status for exactly as
    /// long as that takes. Nothing polls while the bundled model is idle.
    fn run_bundled(
        &self,
        variant: crate::bundled::BundledVariant,
        ctx: u32,
        cx: &mut Context<Self>,
    ) {
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bundled = self.bundled.clone();
        let done = finished.clone();
        self.runtime.spawn(async move {
            crate::bundled::ensure_ready(bundled, variant, ctx).await;
            done.store(true, std::sync::atomic::Ordering::Release);
        });
        self.watch_bundled(finished, cx);
    }

    pub(crate) fn ensure_bundled_variant(
        &mut self,
        variant: crate::bundled::BundledVariant,
        cx: &mut Context<Self>,
    ) {
        let status = self.bundled.lock().map(|s| s.status()).unwrap_or_default();
        let needs = status.active_variant.as_deref() != Some(variant.id())
            || !status.ready
            || status.endpoint.is_none();
        if needs {
            let ctx = self.settings.bundled_context_size;
            self.run_bundled(variant, ctx, cx);
            if let Ok(mut s) = self.bundled.lock()
                && s.status.active_variant.as_deref() != Some(variant.id())
            {
                s.status.ready = false;
                s.status.endpoint = None;
                s.status.message = format!("Preparing {}…", variant.display_name());
                s.status.error = None;
            }
            cx.notify();
        }
    }

    /// Follow the bundled status while a prepare/download/start task runs:
    /// redraw whenever it changes, wire settings to the server once it is
    /// ready, and stop when the task is done (ready, failed, or nothing to do).
    fn watch_bundled(&self, finished: Arc<std::sync::atomic::AtomicBool>, cx: &mut Context<Self>) {
        let bundled = self.bundled.clone();
        cx.spawn(async move |weak_self, cx| {
            let mut last = None;
            loop {
                // Read the flag first so the status seen below is at least as
                // new as the finished task.
                let done = finished.load(std::sync::atomic::Ordering::Acquire);
                let status = bundled.lock().map(|s| s.status()).unwrap_or_default();
                let snapshot = crate::bundled::StatusSnapshot::of(&status);
                let changed = last.as_ref() != Some(&snapshot);
                last = Some(snapshot);
                let alive = weak_self
                    .update(cx, |this, cx| {
                        if status.ready && status.endpoint.is_some() {
                            this.apply_ready_status(&status, cx);
                        } else if changed {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if alive && done {
                    // The server may just have started: the tray menu offers
                    // to stop it.
                    cx.update(crate::lifecycle::refresh_tray_menu);
                }
                if !alive || !crate::bundled::should_keep_polling(done) {
                    break;
                }
                smol::Timer::after(crate::bundled::POLL_INTERVAL).await;
            }
        })
        .detach();
    }

    /// Point settings at the bundled server that just became ready.
    fn apply_ready_status(
        &mut self,
        status: &crate::bundled::BundledStatus,
        cx: &mut Context<Self>,
    ) {
        let endpoint = status.endpoint.clone().unwrap_or_default();
        let active = status.active_variant.clone().unwrap_or_default();
        if self.bundled_applied
            && self.settings.local_base_url == endpoint
            && self.settings.local_model == active
        {
            return;
        }
        self.bundled_applied = true;
        let desired = self.selected_bundled_variant();
        // If the ready variant matches desired/selected bundled, wire settings to it.
        if active == desired.id()
            || self.settings.local_model.trim().is_empty()
            || crate::bundled::BundledVariant::from_id(&self.settings.local_model).is_some()
        {
            self.settings.local_base_url = endpoint;
            self.settings.local_model = active.clone();
            self.settings.bundled_model_variant = active.clone();
        }
        if !self.cloud_keys_ready && self.conversation_id.is_none() {
            let v = crate::bundled::BundledVariant::from_id(&active)
                .unwrap_or(crate::bundled::DEFAULT_VARIANT);
            self.draft_model = format!("local/{}", v.id());
            self.settings.default_model = self.draft_model.clone();
        }
        self.persist_settings();
        self.summarizer_wake.notify_one();
        self.bundled_needs_refresh = true;
        cx.notify();
    }

    fn apply_bundled_ready(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bundled_needs_refresh = false;
        self.rebuild_model_select(window, cx);
        self.rebuild_reasoning_select(window, cx);
        let status = self.bundled.lock().map(|s| s.status()).unwrap_or_default();
        if status.ready {
            self.notice = Some(status.message.clone());
        }
        cx.notify();
    }

    // MARK: Subscriptions

    fn attach_subscriptions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.attach_model_subscription(window, cx);
        self.attach_reasoning_subscription(window, cx);
        self.attach_approval_subscription(window, cx);

        let terminal_input = self.chat.terminal_input.clone();
        self._subscriptions.push(cx.subscribe_in(
            &terminal_input,
            window,
            |this, _, event, window, cx| {
                if let gpui_kit::component::input::InputEvent::PressEnter { .. } = event {
                    this.send_terminal_command(window, cx);
                }
            },
        ));

        let search = self.sidebar.search.clone();
        self._subscriptions
            .push(cx.subscribe_in(&search, window, |this, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_conversations(cx);
                }
            }));

        let composer = self.chat.composer.clone();
        self._subscriptions.push(cx.subscribe_in(
            &composer,
            window,
            |this, _, event, window, cx| {
                if let InputEvent::PressEnter { shift, .. } = event
                    && !shift
                {
                    this.send(window, cx);
                }
            },
        ));
    }

    fn attach_model_subscription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let select = self.chat.model_select.clone();
        self.model_subscription =
            Some(
                cx.subscribe_in(&select, window, |this, _, event, window, cx| {
                    if let SelectEvent::Confirm(Some(slug)) = event {
                        this.choose_model(slug.clone(), window, cx);
                    }
                }),
            );
    }

    fn attach_reasoning_subscription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reasoning_subscription = None;
        let Some(select) = self.chat.reasoning_select.clone() else {
            return;
        };
        self.reasoning_subscription =
            Some(
                cx.subscribe_in(&select, window, |this, _, event, _window, cx| {
                    if let SelectEvent::Confirm(Some(label)) = event
                        && let Some(effort) = ReasoningEffort::ALL
                            .iter()
                            .find(|effort| effort.label() == label.as_ref())
                    {
                        this.settings.reasoning = *effort;
                        this.persist_settings();
                        cx.notify();
                    }
                }),
            );
    }

    fn attach_approval_subscription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let select = self.chat.approval_select.clone();
        self.approval_subscription = Some(cx.subscribe_in(
            &select,
            window,
            |this, _, event, _window, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if label.as_ref() == relay_core::ToolApproval::None.label() {
                        this.set_tool_approval(relay_core::ToolApproval::None, cx);
                    } else if label.as_ref() == relay_core::ToolApproval::NonDestructive.label() {
                        this.set_tool_approval(relay_core::ToolApproval::NonDestructive, cx);
                    } else if label.as_ref() == relay_core::ToolApproval::All.label() {
                        this.set_tool_approval(relay_core::ToolApproval::All, cx);
                    }
                }
            },
        ));
    }

    // MARK: Conversation state

    /// Refresh the sidebar list, honoring the current search query.
    pub(crate) fn refresh_conversations(&mut self, cx: &mut Context<Self>) {
        let query = self.sidebar.search.read(cx).value().trim().to_owned();
        let result = if query.is_empty() {
            self.store.list_conversations()
        } else {
            self.store.search_conversations(&query)
        };
        match result {
            Ok(items) => self.conversations = items,
            Err(error) => tracing::warn!(%error, "could not refresh conversation list"),
        }
        self.conversations_loading = false;
        cx.notify();
    }

    fn load_conversation_data(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (summary, messages, compactions) = match fetch_conversation(&self.store, id) {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::warn!(%error, "could not open conversation");
                return;
            }
        };
        self.apply_loaded_conversation(summary, messages, compactions, window, cx);
    }

    fn apply_loaded_conversation(
        &mut self,
        summary: ConversationSummary,
        messages: Vec<ChatMessage>,
        compactions: Vec<relay_core::Compaction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restoring = false;
        self.conversation_id = Some(summary.id.clone());
        self.conversation_title = summary.title.clone();
        self.draft_model = summary.model_slug.clone();
        let folder = crate::workspace_folder::effective_folder(
            summary.workspace.as_deref(),
            relay_core::platform::home_dir().as_deref(),
        );
        self.apply_workspace_folder(folder);
        self.messages = messages.into_iter().map(Arc::new).collect();
        self.compactions = compactions;
        self.compacting = false;
        // Markdown state for each message is built when it first renders.
        self.chat.clear_caches(cx);
        self.chat.reset_transcript(self.messages.len());
        self.notice = None;

        let slug = summary.model_slug.clone();
        self.chat.model_select.update(cx, |state, cx| {
            state.set_selected_value(&slug, window, cx);
        });
        cx.notify();
    }

    /// Open a conversation and synchronize the pickers.
    pub(crate) fn open_conversation(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.abandon_stream();
        self.load_conversation_data(&id, window, cx);
        self.rebuild_model_select(window, cx);
        self.rebuild_reasoning_select(window, cx);
        cx.notify();
    }

    /// A notification was clicked. Switching conversations ends a running turn
    /// (see `open_conversation`), so only switch when nothing is running; the
    /// conversation a turn notifies about is already the one on screen.
    pub(crate) fn open_conversation_from_notification(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_streaming() || self.conversation_id.as_deref() == Some(id) {
            return;
        }
        if self.conversations.iter().any(|item| item.id == id) {
            self.open_conversation(id.to_owned(), window, cx);
        }
    }

    /// Re-read the conversation's compactions from the store, which drops
    /// the ones whose boundary message was deleted (edit or regenerate).
    pub(crate) fn reload_compactions(&mut self, conversation_id: &str) {
        self.compactions = self.store.compactions(conversation_id).unwrap_or_default();
    }

    /// Remember a compaction and redraw the row it ends on, which now shows a
    /// "Context compacted" divider.
    pub(crate) fn add_compaction(&mut self, compaction: relay_core::Compaction) {
        let row = self
            .messages
            .iter()
            .position(|message| message.id == compaction.covers_through_message_id);
        self.compactions
            .retain(|existing| existing.id != compaction.id);
        self.compactions.push(compaction);
        if let Some(row) = row {
            self.chat.transcript.splice(row..row + 1, 1);
        }
    }

    /// Summarize the open conversation's older messages now ("Compact
    /// context"). The full transcript stays; only what the next request is
    /// built from changes.
    pub(crate) fn compact_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.compacting || self.is_streaming() || self.messages.is_empty() {
            return;
        }
        let Some(conversation_id) = self.conversation_id.clone() else {
            return;
        };
        if !self.workspace_folder_ready(cx) {
            return;
        }
        let model = self.current_model();
        let settings = self.settings.clone();
        let messages: Vec<ChatMessage> = self.messages.iter().map(|m| (**m).clone()).collect();
        let latest = self.compactions.last().cloned();
        let store = self.store.clone();
        let workspace = relay_core::Workspace::new(&self.workspace_folder).ok();
        let runtime = self.runtime.clone();
        self.compacting = true;
        self.notice = Some("Compacting the conversation context…".to_owned());
        cx.notify();
        let id = conversation_id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let job = runtime.spawn(async move {
                relay_engine::compaction::compact_conversation(
                    &settings,
                    &model,
                    &messages,
                    latest.as_ref(),
                    Some((store, id)),
                    workspace.as_ref(),
                    relay_core::FrontEnd::Desktop,
                    &CancellationToken::new(),
                )
                .await
            });
            let result = job.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.compacting = false;
                if this.conversation_id.as_deref() != Some(conversation_id.as_str()) {
                    return;
                }
                this.notice = match result {
                    Ok(Ok(Some(done))) => {
                        let note = format!(
                            "Context compacted: about {} → {} tokens. The full conversation is still saved.",
                            relay_core::format_tokens_exact(done.before_tokens),
                            relay_core::format_tokens_exact(done.after_tokens),
                        );
                        if let Some(record) = done.to_record(&conversation_id) {
                            this.add_compaction(record);
                        }
                        Some(note)
                    }
                    Ok(Ok(None)) => Some(
                        "Nothing to compact yet: there is nothing older than the most recent messages."
                            .to_owned(),
                    ),
                    Ok(Err(error)) => Some(format!("Could not compact the context: {error}")),
                    Err(error) => Some(format!("Could not compact the context: {error}")),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Start a blank conversation. Nothing is written until the first prompt.
    pub(crate) fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.abandon_stream();
        self.conversation_id = None;
        self.conversation_title = "New chat".to_owned();
        self.restoring = false;
        self.messages.clear();
        self.compactions.clear();
        self.chat.clear_caches(cx);
        self.chat.reset_transcript(0);
        self.draft_model = self.settings.default_model.clone();
        self.reset_draft_workspace();
        self.notice = None;
        self.rebuild_model_select(window, cx);
        self.rebuild_reasoning_select(window, cx);
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(crate) fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat
            .composer
            .update(cx, |composer, cx| composer.focus(window, cx));
    }

    /// Fill the composer with a suggested prompt and focus it.
    pub(crate) fn set_prompt(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chat
            .composer
            .update(cx, |composer, cx| composer.set_value(prompt, window, cx));
        self.focus_composer(window, cx);
        cx.notify();
    }

    fn abandon_stream(&mut self) {
        if let Some(req) = self.pending_approval.take() {
            let _ = req.respond.send(false);
        }
        if let Some(stream) = self.stream.take() {
            stream.cancel.cancel();
        }
        self.stream_render_task = None;
        self.stream_render.reset();
    }

    pub(crate) fn respond_tool_approval(&mut self, allow: bool, cx: &mut Context<Self>) {
        if let Some(req) = self.pending_approval.take() {
            let _ = req.respond.send(allow);
            cx.notify();
        }
    }

    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat.terminal_open = !self.chat.terminal_open;
        if self.chat.terminal_open {
            if self.chat.terminal.is_none() {
                match crate::terminal::ShellSession::spawn(24, 100) {
                    Ok(session) => {
                        self.chat.terminal = Some(session);
                        self.start_terminal_pump(cx);
                    }
                    Err(err) => {
                        self.notice = Some(format!("Could not start terminal: {err}"));
                        self.chat.terminal_open = false;
                    }
                }
            }
            self.chat
                .terminal_input
                .update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.chat
                .composer
                .update(cx, |composer, cx| composer.focus(window, cx));
        }
        cx.notify();
    }

    fn start_terminal_pump(&mut self, cx: &mut Context<Self>) {
        let Some(term) = self.chat.terminal.as_ref() else {
            return;
        };
        let rx = term.events.clone();
        let task = cx.spawn(async move |weak, cx| {
            while let Ok(event) = rx.recv().await {
                let keep = weak
                    .update(cx, |this, cx| {
                        match event {
                            crate::terminal::ShellEvent::Output(chunk) => {
                                if let Some(t) = this.chat.terminal.as_mut() {
                                    t.push_output(&chunk);
                                }
                                this.chat.terminal_scroll.scroll_to_bottom();
                            }
                            crate::terminal::ShellEvent::Exited => {
                                if let Some(t) = this.chat.terminal.as_mut() {
                                    t.exited = true;
                                    t.push_output("\r\n[process exited]\r\n");
                                }
                                this.chat.terminal_task = None;
                            }
                        }
                        cx.notify();
                    })
                    .is_ok();
                if !keep {
                    break;
                }
            }
        });
        self.chat.terminal_task = Some(task);
    }

    pub(crate) fn send_terminal_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = self.chat.terminal_input.read(cx).value().to_string();
        if let Some(t) = self.chat.terminal.as_mut() {
            let mut data = cmd;
            if !data.ends_with('\n') && !data.ends_with('\r') {
                // ConPTY expects a real Enter keypress (`\r`); POSIX PTYs
                // translate `\n` through the terminal line discipline.
                data.push(if cfg!(windows) { '\r' } else { '\n' });
            }
            if let Err(err) = t.write(&data) {
                t.push_output(&format!("\r\n[write error: {err}]\r\n"));
            }
        }
        self.chat
            .terminal_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(crate) fn close_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat.terminal_task = None;
        self.chat.terminal = None;
        self.chat.terminal_open = false;
        self.chat
            .composer
            .update(cx, |composer, cx| composer.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn clear_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = self.chat.terminal.as_mut() {
            t.clear();
        }
        cx.notify();
    }

    pub(crate) fn toggle_agent_mode(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let mode = match self.settings.agent_mode {
            relay_core::AgentMode::Plan => relay_core::AgentMode::Build,
            relay_core::AgentMode::Build => relay_core::AgentMode::Plan,
        };
        self.set_agent_mode(mode, cx);
    }

    pub(crate) fn set_agent_mode(&mut self, mode: relay_core::AgentMode, cx: &mut Context<Self>) {
        if self.settings.agent_mode != mode {
            self.settings.agent_mode = mode;
            self.persist_settings();
        }
        cx.notify();
    }

    pub(crate) fn set_tool_approval(
        &mut self,
        approval: relay_core::ToolApproval,
        cx: &mut Context<Self>,
    ) {
        self.settings.tool_approval = approval;
        self.persist_settings();
        cx.notify();
    }

    // MARK: Pickers

    /// The selected model slug, or the draft model before the first save.
    pub(crate) fn current_model_slug(&self) -> String {
        if let Some(id) = &self.conversation_id
            && let Some(summary) = self.conversations.iter().find(|item| &item.id == id)
        {
            return summary.model_slug.clone();
        }
        self.draft_model.clone()
    }

    /// Resolve the selected slug to full model metadata.
    pub(crate) fn current_model(&self) -> ModelSelection {
        models::resolve(&self.current_model_slug())
    }

    fn choose_model(&mut self, slug: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.conversation_id.clone() {
            match self.store.set_conversation_model(&id, &slug) {
                Ok(()) => {
                    if let Some(summary) = self.conversations.iter_mut().find(|item| item.id == id)
                    {
                        summary.model_slug = slug.clone();
                    }
                }
                Err(error) => {
                    window.push_notification(
                        Notification::error(format!("Could not switch model: {error}")),
                        cx,
                    );
                    return;
                }
            }
        }
        self.draft_model = slug.clone();
        if let Some(variant) = Self::bundled_variant_for_slug(&slug) {
            self.settings.bundled_model_variant = variant.id().to_owned();
            self.persist_settings();
            // Strictly opt-in: ask before downloading.
            self.pending_bundled_download = Some(variant);
            cx.notify();
        } else if let Some(tag) = slug.strip_prefix("ollama/") {
            let curated = [
                "deepseek-v4.1:flash",
                "reflection-beam",
                "glm-5.3",
                "glm-5.3:flash",
                "mistral-small-4",
            ];
            if curated.contains(&tag) {
                self.pending_ollama_install = Some(tag.to_owned());
                self.settings.ollama_model = tag.to_owned();
                self.persist_settings();
                cx.notify();
            }
        }
        self.rebuild_reasoning_select(window, cx);
        cx.notify();
    }

    pub(crate) fn rebuild_model_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slug = self.current_model_slug();
        let select = models::model_select(&self.settings, &slug, window, cx);
        self.chat.model_select = select;
        self.attach_model_subscription(window, cx);
    }

    fn rebuild_reasoning_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.current_model();
        if model.reasoning == ReasoningKind::None {
            self.chat.reasoning_select = None;
            self.reasoning_subscription = None;
            return;
        }
        let select = models::string_select(
            &reasoning_labels(),
            self.settings.reasoning.label(),
            window,
            cx,
        );
        self.chat.reasoning_select = Some(select);
        self.attach_reasoning_subscription(window, cx);
    }

    fn rebuild_approval_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let select = models::string_select(
            &approval_labels(),
            self.settings.tool_approval.label(),
            window,
            cx,
        );
        self.chat.approval_select = select;
        self.attach_approval_subscription(window, cx);
    }

    // MARK: Settings

    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let settings = self.settings.clone();
        let view = cx.new(|cx| SettingsView::new(store, settings, window, cx));
        self.settings_subscription =
            Some(
                cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
                    SettingsEvent::Close => {
                        this.settings_view = None;
                        this.view = View::Chat;
                        cx.notify();
                    }
                    SettingsEvent::Saved(settings) => {
                        this.apply_settings(settings.as_ref().clone(), window, cx);
                    }
                    SettingsEvent::KeysChanged => {
                        this.check_cloud_keys(cx);
                        cx.notify();
                    }
                    SettingsEvent::Cleared => {
                        this.abandon_stream();
                        this.conversation_id = None;
                        this.conversation_title = "New chat".to_owned();
                        this.messages.clear();
                        this.compactions.clear();
                        this.chat.clear_caches(cx);
                        this.chat.reset_transcript(0);
                        this.draft_model = this.settings.default_model.clone();
                        this.reset_draft_workspace();
                        this.refresh_conversations(cx);
                        this.rebuild_model_select(window, cx);
                        this.rebuild_reasoning_select(window, cx);
                        cx.notify();
                    }
                }),
            );
        self.settings_view = Some(view);
        self.view = View::Settings;
        cx.notify();
    }

    fn apply_settings(
        &mut self,
        settings: AppSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The settings screen has no folder picker; keep the app's value.
        let last_workspace = self.settings.last_workspace.take();
        let start_at_login_before = self.settings.start_at_login;
        self.settings = settings;
        self.settings.last_workspace = last_workspace;
        self.persist_settings();
        self.check_cloud_keys(cx);
        if self.conversation_id.is_none() {
            self.draft_model = self.settings.default_model.clone();
        }
        self.chat.presets = self
            .store
            .presets()
            .unwrap_or_else(|_| relay_core::builtin_presets());
        self.chat.composer.update(cx, |composer, cx| {
            composer.set_submit_on_enter(self.settings.send_on_enter, cx);
        });
        theme::apply_theme(&self.settings, window, cx);
        crate::lifecycle::set_background_setting(self.settings.background_on_close, cx);
        crate::lifecycle::set_notifications_setting(self.settings.notify_in_background, cx);
        if self.settings.start_at_login != start_at_login_before {
            self.sync_start_at_login(window, cx);
        }
        self.rebuild_model_select(window, cx);
        self.rebuild_reasoning_select(window, cx);
        self.rebuild_approval_select(window, cx);
        self.summarizer_wake.notify_one();
        self.start_bundled_for_settings(cx);
        window.push_notification("Settings saved", cx);
        cx.notify();
    }

    /// Create or remove the OS login entry to match the saved setting. A
    /// failure is reported and the setting is turned back off or on so the
    /// toggle never claims something the system does not have.
    fn sync_start_at_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted = self.settings.start_at_login;
        if let Err(error) = crate::autostart::sync(wanted) {
            tracing::warn!(%error, wanted, "could not update the login entry");
            self.settings.start_at_login = !wanted;
            self.persist_settings();
            window.push_notification(
                Notification::error(format!(
                    "Could not {} the login entry: {error}",
                    if wanted { "create" } else { "remove" }
                )),
                cx,
            );
        }
    }

    pub(crate) fn persist_settings(&self) {
        if let Err(error) = self.store.save_settings(&self.settings) {
            tracing::warn!(%error, "could not save settings");
        }
    }

    // MARK: Sending

    /// Check that a bundled model's own server is ready before anything is
    /// sent, and point the local endpoint at it. Returns false (with a notice
    /// and the download banner) when it is not; the endpoint is never taken
    /// from a server that is ready for a different variant.
    fn bundled_preflight(&mut self, model: &ModelSelection, cx: &mut Context<Self>) -> bool {
        let Some(variant) = Self::bundled_variant_for_slug(&model.slug) else {
            return true;
        };
        let status = self.bundled.lock().map(|s| s.status()).unwrap_or_default();
        match crate::bundled::route_send(&status, variant) {
            crate::bundled::SendRoute::Ready { endpoint } => {
                self.settings.local_base_url = endpoint;
                self.settings.local_model = variant.id().to_owned();
                self.settings.bundled_model_variant = variant.id().to_owned();
                self.persist_settings();
                true
            }
            crate::bundled::SendRoute::NotReady { notice } => {
                self.pending_bundled_download = Some(variant);
                self.notice = Some(notice);
                cx.notify();
                false
            }
        }
    }

    /// Send the composer contents to the selected model.
    pub(crate) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.restoring {
            // The last conversation is still being read; the draft stays in
            // the composer and a second press goes through.
            return;
        }
        if self.stream.is_some() {
            window.push_notification(
                Notification::info("Relay is still answering. Stop the response first."),
                cx,
            );
            return;
        }
        let prompt = self.chat.composer.read(cx).value().trim().to_owned();
        // Attachments stay staged until the message is saved, so any refusal
        // below leaves the composer and the attachments exactly as they were.
        if prompt.is_empty() && self.pending_attachments.is_empty() {
            return;
        }

        let model = self.current_model();
        if !self.bundled_preflight(&model, cx) {
            return;
        }
        if model.provider.requires_api_key() && keys::resolve(model.provider).is_none() {
            self.notice = Some(format!(
                "Add a {} API key in Settings to talk to {}.",
                model.provider.label(),
                model.name
            ));
            cx.notify();
            return;
        }

        if !self.workspace_folder_ready(cx) {
            return;
        }

        let conversation_id = match self.conversation_id.clone() {
            Some(id) => id,
            None => match self.store.create_conversation_in(
                &model.slug,
                Some(self.workspace_folder.to_string_lossy().as_ref()),
            ) {
                Ok(id) => {
                    self.conversation_id = Some(id.clone());
                    id
                }
                Err(error) => {
                    window.push_notification(
                        Notification::error(format!("Could not start a conversation: {error}")),
                        cx,
                    );
                    return;
                }
            },
        };

        let user = ChatMessage::user_blocks(attachments::user_blocks(
            &prompt,
            self.pending_attachments.items().to_vec(),
        ));
        let outcome = match self.store.append_message(&conversation_id, &user) {
            Ok(outcome) => outcome,
            Err(error) => {
                window.push_notification(
                    Notification::error(format!("Could not save your message: {error}")),
                    cx,
                );
                return;
            }
        };
        if let Some(title) = outcome.title {
            self.conversation_title = title;
        }
        self.messages.push(Arc::new(user));
        // The message is saved: now the attachments are spent.
        self.pending_attachments.take();
        self.chat
            .composer
            .update(cx, |c, cx| c.set_value(String::new(), window, cx));
        self.refresh_conversations(cx);

        self.generate(conversation_id, window, cx);
    }

    /// Start a new draft in the last folder chosen, or home if it is gone.
    fn reset_draft_workspace(&mut self) {
        let folder = crate::workspace_folder::draft_folder(
            self.settings.last_workspace.as_deref(),
            relay_core::platform::home_dir().as_deref(),
            Path::is_dir,
        );
        self.apply_workspace_folder(folder);
    }

    /// The one place the workspace folder changes: also refreshes its kind.
    fn apply_workspace_folder(&mut self, folder: PathBuf) {
        self.folder_kind =
            crate::welcome::classify(&folder, relay_core::platform::home_dir().as_deref());
        self.workspace_folder = folder;
    }

    /// Whether the conversation's folder still exists. When it does not, the
    /// send is refused with a notice; the composer and attachments are kept.
    fn workspace_folder_ready(&mut self, cx: &mut Context<Self>) -> bool {
        if self.workspace_folder.is_dir() {
            return true;
        }
        self.notice = Some(crate::workspace_folder::missing_message(
            &self.workspace_folder,
        ));
        cx.notify();
        false
    }

    /// Ask for a folder and make it the conversation's workspace.
    pub(crate) fn open_workspace_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stream.is_some() {
            return;
        }
        use gpui_kit::PathPromptOptions;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose workspace folder".into()),
        });
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                if let Ok(Ok(Some(paths))) = rx.await
                    && let Some(path) = paths.into_iter().next()
                {
                    let _ = this.update(cx, |this, cx| this.set_workspace_folder(path, cx));
                }
            },
        )
        .detach();
        let _ = window;
    }

    fn set_workspace_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        if self.stream.is_some() {
            return;
        }
        let text = folder.to_string_lossy().into_owned();
        if let Some(id) = self.conversation_id.as_deref()
            && let Err(error) = self.store.set_conversation_workspace(id, Some(&text))
        {
            self.notice = Some(format!("Could not save the workspace folder: {error}"));
            cx.notify();
            return;
        }
        self.apply_workspace_folder(folder);
        self.settings.last_workspace = Some(text);
        self.persist_settings();
        self.notice = None;
        self.refresh_conversations(cx);
    }

    pub(crate) fn attach_files(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if let Some(notice) = attach_paths(&mut self.pending_attachments, &paths) {
            self.notice = Some(notice);
        }
        cx.notify();
    }

    pub(crate) fn remove_pending_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.pending_attachments.remove(index).is_some() {
            cx.notify();
        }
    }

    /// Decode (once) and cache an image for rendering. The caller supplies a
    /// stable key (see [`ImageKey`]), so nothing is hashed per render. The cache
    /// is bounded; evicted images also release GPUI's decoded copy.
    pub(crate) fn cached_image(
        &mut self,
        key: ImageKey,
        media_type: &str,
        data: &str,
        cx: &mut App,
    ) -> Arc<gpui_kit::Image> {
        if let Some(image) = self.chat.image_cache.get(&key) {
            return image;
        }
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap_or_default();
        let format = match media_type {
            "image/jpeg" => gpui_kit::ImageFormat::Jpeg,
            "image/webp" => gpui_kit::ImageFormat::Webp,
            "image/gif" => gpui_kit::ImageFormat::Gif,
            _ => gpui_kit::ImageFormat::Png,
        };
        // `from_bytes` gives the image a content id. GPUI keys its decoded
        // texture by that id, so distinct images must not share one.
        let size = bytes.len();
        let image = Arc::new(gpui_kit::Image::from_bytes(format, bytes));
        for evicted in self.chat.image_cache.insert(key, image.clone(), size) {
            gpui_kit::ImageSource::Image(evicted).remove_asset(cx);
        }
        image
    }

    pub(crate) fn open_attach_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::PathPromptOptions;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach images".into()),
        });
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                if let Ok(Ok(Some(paths))) = rx.await {
                    let _ = this.update(cx, |this, cx| this.attach_files(paths, cx));
                }
            },
        )
        .detach();
        let _ = window;
    }

    pub(crate) fn edit_user_message(
        &mut self,
        message_id: String,
        new_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.stream.is_some() {
            window.push_notification(Notification::info("Stop the response first."), cx);
            return;
        }
        let Some(conversation_id) = self.conversation_id.clone() else {
            return;
        };
        let model = self.current_model();
        if !self.bundled_preflight(&model, cx) {
            return;
        }
        if !self.workspace_folder_ready(cx) {
            return;
        }
        if let Err(error) = self
            .store
            .update_message_text(&conversation_id, &message_id, &new_text)
        {
            window.push_notification(Notification::error(format!("{error}")), cx);
            return;
        }
        if let Err(error) = self
            .store
            .delete_messages_after(&conversation_id, &message_id)
        {
            window.push_notification(Notification::error(format!("{error}")), cx);
            return;
        }
        // update in-memory
        if let Some(idx) = self.messages.iter().position(|m| m.id == message_id) {
            let message = Arc::make_mut(&mut self.messages[idx]);
            if let Some(block) = message.blocks.first_mut() {
                if let ContentBlock::Text { text } = block {
                    *text = new_text.clone();
                }
            } else {
                message.blocks = vec![ContentBlock::text(new_text.clone())];
            }
            self.messages.truncate(idx + 1);
        }
        // The store dropped compactions whose boundary was deleted.
        self.reload_compactions(&conversation_id);
        self.refresh_conversations(cx);
        self.generate(conversation_id, window, cx);
    }

    pub(crate) fn generate(
        &mut self,
        conversation_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model = self.current_model();
        let workspace = relay_core::Workspace::new(&self.workspace_folder).ok();
        let memories = relay_engine::memory::prompt_memories(&self.store, workspace.as_ref());
        let history: Vec<ChatMessage> = self.messages.iter().map(|m| (**m).clone()).collect();
        self.reload_compactions(&conversation_id);
        let prepared = relay_engine::agent::prepare_request_compacting(
            &self.settings,
            &model,
            &history,
            self.compactions.last(),
            &self.chat.presets,
            &memories,
            workspace.as_ref(),
            relay_core::FrontEnd::Desktop,
            true,
        );
        let request = prepared.request;
        relay_engine::memory::touch_injected(&self.store, &memories);
        tracing::debug!(
            mode = ?self.settings.agent_mode,
            tools = request.tools.len(),
            "generating reply"
        );

        let acc = TurnAccumulator::for_model(&model);
        let assistant = acc.message().clone();
        let message_id = assistant.id.clone();
        self.messages.push(Arc::new(assistant));
        self.chat
            .composer
            .update(cx, |composer, cx| composer.set_value("", window, cx));
        self.focus_composer(window, cx);
        self.notice = None;
        self.memory_notice = None;

        let started = match streaming::start(
            &self.runtime,
            request,
            streaming::AgentOptions::from_settings(&self.settings)
                .with_workspace(workspace)
                .with_memory(Some(self.store.clone()))
                .with_compaction(
                    prepared
                        .compaction
                        .with_store(Some(self.store.clone()), Some(conversation_id.clone())),
                ),
        ) {
            Ok(started) => started,
            Err(error) => {
                self.messages.retain(|message| message.id != message_id);
                self.chat.drop_message_states(&message_id);
                window.push_notification(
                    Notification::error(format!("Could not start the request: {error}")),
                    cx,
                );
                cx.notify();
                return;
            }
        };
        let StartedStream {
            events,
            error: error_rx,
            approvals,
            cancel,
        } = started;

        let consumer_id = message_id.clone();
        let task = cx.spawn(async move |weak_self, cx| {
            while let Ok(event) = events.recv().await {
                let id = consumer_id.clone();
                if weak_self
                    .update(cx, move |this, cx| {
                        this.handle_stream_event(&id, event, cx);
                    })
                    .is_err()
                {
                    return;
                }
            }
            let error = error_rx.recv().await.ok();
            weak_self
                .update(cx, |this, cx| {
                    this.finish_stream(&consumer_id, error, cx);
                })
                .ok();
        });

        cx.spawn(async move |weak_self, cx| {
            while let Ok(req) = approvals.recv().await {
                let _ = weak_self.update(cx, |this, cx| {
                    // Only the tool's name leaves the app, never its arguments.
                    let tool = req.call.name.clone();
                    this.pending_approval = Some(req);
                    if let Some(stream) = &this.stream {
                        crate::lifecycle::notify(
                            crate::notify::Event::ApprovalRequested {
                                title: &this.conversation_title,
                                tool: &tool,
                            },
                            &stream.conversation_id,
                            cx,
                        );
                    }
                    cx.notify();
                });
            }
        })
        .detach();

        self.stream = Some(ActiveStream {
            conversation_id,
            message_id,
            acc,
            cancel,
            _task: task,
        });
        self.stream_render.reset();
        self.chat.transcript.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    fn handle_stream_event(
        &mut self,
        message_id: &str,
        event: StreamEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(stream) = self
            .stream
            .as_mut()
            .filter(|stream| stream.message_id == message_id)
        else {
            return;
        };
        let update = stream.acc.apply(&event);
        let mut render = true;
        match update {
            TurnUpdate::Text(chunk) => {
                // The accumulator just extended (or started) the last block,
                // so that block's view is the one to feed.
                let key = block_key(message_id, stream.acc.message().blocks.len() - 1);
                let state = match self.chat.text_states.get(&key) {
                    Some(state) => state.clone(),
                    None => {
                        let state = cx.new(|cx| TextViewState::markdown("", cx));
                        self.chat.text_states.insert(key, state.clone());
                        state
                    }
                };
                state.update(cx, |state, cx| state.push_str(chunk, cx));
            }
            TurnUpdate::Thinking(chunk) => {
                let key = block_key(message_id, stream.acc.message().blocks.len() - 1);
                let state = match self.chat.thinking_states.get(&key) {
                    Some(state) => state.clone(),
                    None => {
                        let state = cx.new(|cx| TextViewState::markdown("", cx));
                        self.chat.thinking_states.insert(key, state.clone());
                        state
                    }
                };
                state.update(cx, |state, cx| state.push_str(chunk, cx));
            }
            TurnUpdate::Usage(_) | TurnUpdate::ToolCall(_) | TurnUpdate::ToolResult { .. } => {}
            TurnUpdate::Notice(notice) => {
                self.notice = Some(notice.to_owned());
                cx.notify();
                render = false;
            }
            TurnUpdate::MemoryChanged {
                action,
                summary,
                undo,
                ..
            } => {
                let noop = undo.undo() == Ok(relay_core::MemoryUndo::Noop);
                self.memory_notice = Some(MemoryNotice {
                    text: relay_engine::memory::change_notice(action, summary, undo),
                    undo: (!noop).then(|| undo.clone()),
                });
                cx.notify();
                render = false;
            }
            TurnUpdate::Compacted {
                id,
                before_tokens,
                after_tokens,
                summarized_messages,
                automatic,
                summary,
                covers_through_message_id,
            } => {
                let conversation_id = stream.conversation_id.clone();
                if let Some(covers) = covers_through_message_id {
                    self.add_compaction(relay_core::Compaction {
                        id: id.to_owned(),
                        conversation_id,
                        summary: summary.to_owned(),
                        covers_through_message_id: covers.to_owned(),
                        model: self.current_model_slug(),
                        tokens_before: before_tokens,
                        tokens_after: after_tokens,
                        summarized_messages,
                        automatic,
                        created_at: chrono::Utc::now(),
                    });
                }
                cx.notify();
                render = false;
            }
            TurnUpdate::Done { .. } => render = false,
        }
        if render {
            self.request_stream_render(cx);
        }
    }

    /// Re-render for new streamed content, at most about once per frame. The
    /// accumulator's message is mirrored into `messages` only when the render
    /// actually happens, so a burst of deltas costs one copy, not one each.
    /// Reverse the change the memory banner shows.
    pub(crate) fn undo_memory_change(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.memory_notice.take().and_then(|notice| notice.undo) else {
            return;
        };
        match relay_engine::memory::apply_undo(&self.store, &token) {
            Ok(message) => {
                self.memory_notice = Some(MemoryNotice {
                    text: message,
                    undo: None,
                });
            }
            Err(error) => self.notice = Some(format!("Could not undo the memory change: {error}")),
        }
        cx.notify();
    }

    fn request_stream_render(&mut self, cx: &mut Context<Self>) {
        match self.stream_render.request(std::time::Instant::now()) {
            Decision::FlushNow => self.flush_stream_render(cx),
            Decision::FlushAfter(delay) => {
                self.stream_render_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update(cx, |this, cx| {
                        this.stream_render_task = None;
                        this.flush_stream_render(cx);
                    });
                }));
            }
            Decision::Pending => {}
        }
    }

    fn flush_stream_render(&mut self, cx: &mut Context<Self>) {
        self.stream_render.flushed(std::time::Instant::now());
        if let Some(stream) = &self.stream
            && let Some(slot) = self
                .messages
                .iter_mut()
                .rev()
                .find(|message| message.id == stream.message_id)
        {
            // The accumulator owns the message; mirror it for rendering.
            *slot = Arc::new(stream.acc.message().clone());
        }
        cx.notify();
    }

    fn finish_stream(&mut self, message_id: &str, error: Option<String>, cx: &mut Context<Self>) {
        let matches_current = self
            .stream
            .as_ref()
            .is_some_and(|stream| stream.message_id == message_id);
        if !matches_current {
            return;
        }
        let Some(stream) = self.stream.take() else {
            return;
        };
        // The final state is rendered below; a pending coalesced render is moot.
        self.stream_render_task = None;
        self.stream_render.reset();
        if let Some(req) = self.pending_approval.take() {
            let _ = req.respond.send(false);
        }
        let cancelled = stream.cancel.is_cancelled();
        let conversation_id = stream.conversation_id.clone();
        let finished = stream.acc.finish(TurnOutcome { error, cancelled });
        // What to tell the user once the turn is saved: a failure, or the end
        // of the reply's last text block. A cancelled turn says nothing.
        let outcome_note = if cancelled {
            None
        } else if let Some(error) = &finished.error {
            Some(Err(error.clone()))
        } else if finished.should_persist() {
            Some(Ok(finished
                .message
                .blocks
                .iter()
                .rev()
                .find_map(|block| block.as_text().filter(|text| !text.trim().is_empty()))
                .unwrap_or_default()
                .to_owned()))
        } else {
            None
        };

        let Some(index) = self
            .messages
            .iter()
            .position(|message| message.id == message_id)
        else {
            cx.notify();
            return;
        };

        if finished.should_persist() {
            if let Err(error) =
                turn::persist_finished_turn(&self.store, &conversation_id, &finished)
            {
                tracing::warn!(%error, "could not save assistant message");
            }
            self.messages[index] = Arc::new(finished.message);
        } else {
            self.messages.remove(index);
            self.chat.drop_message_states(message_id);
        }

        if let Ok(summary) = self.store.conversation(&conversation_id) {
            self.conversation_title = summary.title;
        }
        self.refresh_conversations(cx);
        if let Some(note) = &outcome_note {
            let title = self.conversation_title.clone();
            let event = match note {
                Ok(text) => crate::notify::Event::ReplyFinished {
                    title: &title,
                    text,
                },
                Err(error) => crate::notify::Event::TurnFailed {
                    title: &title,
                    error,
                },
            };
            crate::lifecycle::notify(event, &conversation_id, cx);
        }
        cx.notify();
    }

    /// Ask the provider to stop. Partial output is kept.
    pub(crate) fn stop_stream(&mut self, cx: &mut Context<Self>) {
        if let Some(stream) = &self.stream {
            stream.cancel.cancel();
        }
        cx.notify();
    }

    pub(crate) fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }

    pub(crate) fn streaming_message_id(&self) -> Option<&str> {
        self.stream
            .as_ref()
            .map(|stream| stream.message_id.as_str())
    }

    // MARK: Deletion

    pub(crate) fn confirm_delete_conversation(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = self
            .conversations
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.title.clone())
            .unwrap_or_else(|| "this conversation".to_owned());
        let store = self.store.clone();
        let this = cx.entity();
        let delete_id = id.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let store = store.clone();
            let this = this.clone();
            let delete_id = delete_id.clone();
            alert
                .title("Delete conversation")
                .description(format!(
                    "“{title}” and all of its messages will be removed. This cannot be undone."
                ))
                .confirm()
                .ok_text("Delete")
                .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    match store.delete_conversation(&delete_id) {
                        Ok(()) => {
                            let this = this.clone();
                            let delete_id = delete_id.clone();
                            this.update(cx, |app, cx| {
                                if app.conversation_id.as_deref() == Some(delete_id.as_str()) {
                                    app.view = View::Chat;
                                    app.settings_view = None;
                                    app.abandon_stream();
                                    app.conversation_id = None;
                                    app.conversation_title = "New chat".to_owned();
                                    app.messages.clear();
                                    app.compactions.clear();
                                    app.chat.clear_caches(cx);
                                    app.chat.reset_transcript(0);
                                    app.draft_model = app.settings.default_model.clone();
                                    app.reset_draft_workspace();
                                }
                                app.refresh_conversations(cx);
                            });
                            window.push_notification("Conversation deleted", cx);
                        }
                        Err(error) => {
                            window.push_notification(
                                Notification::error(format!("Could not delete: {error}")),
                                cx,
                            );
                        }
                    }
                    true
                })
        });
    }

    // MARK: Rendering

    fn render_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.view == View::Settings
            && let Some(view) = self.settings_view.clone()
        {
            return view.into_any_element();
        }
        self.render_chat(window, cx).into_any_element()
    }
}

impl Render for RelayApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.first_frame_traced && crate::startup::enabled() {
            self.first_frame_traced = true;
            crate::startup::mark("first render started");
            // Runs once this frame has been drawn.
            window.on_next_frame(|_, _| crate::startup::mark("first frame drawn"));
        }
        if self.bundled_needs_refresh {
            self.apply_bundled_ready(window, cx);
        }
        let theme = cx.theme().clone();
        let sidebar_collapsed = self.sidebar_collapsed;
        let sidebar = if sidebar_collapsed {
            None
        } else {
            Some(self.render_sidebar(window, cx).into_any_element())
        };
        let main = self.render_main(window, cx).into_any_element();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let ks = &event.keystroke;
                if this.view == View::Chat
                    && ks.modifiers.control
                    && !ks.modifiers.shift
                    && ks.key == "`"
                {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.toggle_terminal(window, cx);
                }
            }))
            .child(
                TitleBar::new()
                    .on_close_window({
                        // Linux draws its own close button; route it through the
                        // same check as the window manager's close request.
                        let close_guard = self.close_guard.clone();
                        move |_, window, cx| close_guard.close_from_title_bar(window, cx)
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .size_5()
                                    .rounded(theme.radius)
                                    .bg(theme.primary)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_bold()
                                    .text_color(theme.primary_foreground)
                                    .child("R"),
                            )
                            .child(div().text_sm().font_semibold().child("Relay"))
                            .when(self.is_offline(), |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(gpui_kit::rgb(0xef4444))
                                        .child("Offline"),
                                )
                            })
                            .child(
                                gpui_kit::component::button::Button::new("toggle-sidebar")
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(if sidebar_collapsed {
                                        IconName::PanelLeft
                                    } else {
                                        IconName::PanelLeftClose
                                    }))
                                    .tooltip("Toggle sidebar (Ctrl+B)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sidebar_collapsed = !this.sidebar_collapsed;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .when_some(sidebar, |this, s| this.child(s))
                    .child(div().flex_1().min_w_0().h_full().child(main)),
            )
    }
}

pub(crate) fn reasoning_labels() -> Vec<SharedString> {
    ReasoningEffort::ALL
        .iter()
        .map(|effort| SharedString::from(effort.label()))
        .collect()
}

pub(crate) fn approval_labels() -> Vec<SharedString> {
    vec![
        SharedString::from(relay_core::ToolApproval::None.label()),
        SharedString::from(relay_core::ToolApproval::NonDestructive.label()),
        SharedString::from(relay_core::ToolApproval::All.label()),
    ]
}

/// Stage files from the attach picker or a drop. Returns a notice for the
/// composer when a file was rejected or the cap was hit; files before the
/// problem stay staged.
fn attach_paths(pending: &mut PendingAttachments, paths: &[std::path::PathBuf]) -> Option<String> {
    let mut notice = None;
    for path in paths {
        match pending.add_path(path) {
            Ok(()) => {}
            Err(AttachmentError::TooMany) => {
                notice = Some(AttachmentError::TooMany.to_string());
                break;
            }
            Err(error) => notice = Some(format!("{}: {error}", path.display())),
        }
    }
    notice
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use relay_engine::turn::attachments::MAX_ATTACHMENTS;

    fn file(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write");
        path
    }

    #[test]
    fn attach_paths_stages_good_files_and_reports_bad_ones() {
        let dir = tempfile::tempdir().expect("dir");
        let mut pending = PendingAttachments::new();
        let paths = [
            file(&dir, "a.txt", b"hello"),
            file(&dir, "empty.txt", b""),
            file(&dir, "p.png", &[0x89, b'P', b'N', b'G', 0]),
        ];
        let notice = attach_paths(&mut pending, &paths).expect("notice for the empty file");
        assert!(notice.contains("empty.txt") && notice.contains("empty file"));
        assert_eq!(pending.len(), 2);
        assert!(!pending.items()[0].is_image());
        assert!(pending.items()[1].is_image());
    }

    #[test]
    fn attach_paths_stops_at_the_cap() {
        let dir = tempfile::tempdir().expect("dir");
        let path = file(&dir, "a.txt", b"x");
        let paths = vec![path; MAX_ATTACHMENTS + 2];
        let mut pending = PendingAttachments::new();
        let notice = attach_paths(&mut pending, &paths).expect("cap notice");
        assert_eq!(pending.len(), MAX_ATTACHMENTS);
        assert_eq!(notice, "too many attachments (max 8)");
        assert_eq!(attach_paths(&mut pending, &[]), None);
    }
}
