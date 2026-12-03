use std::{
    env,
    fs::{self, File},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use chrono::{DateTime, SecondsFormat, Utc};
use directories::BaseDirs;
use relay_core::{
    AppSettings, ChatMessage, Compaction, ContentBlock, ConversationSummary, MAX_MEMORY_CHARS,
    Memory, MemoryKind, MemoryScope, MemorySource, PersonalityPreset, Role, Usage, builtin_presets,
    conversation_markdown, title_from_prompt,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use zeroize::Zeroizing;

use crate::{DatabaseKey, Result, StoreError};

const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

const SCHEMA_VERSION: i32 = 6;

/// The result of appending a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendOutcome {
    /// Zero-based position in the conversation.
    pub position: i64,
    /// Set when this message caused the conversation title to be derived.
    pub title: Option<String>,
}

/// What the first frame needs to know about the conversation to reopen: its id
/// and model. Cheaper than a full [`ConversationSummary`], which also counts
/// messages and reads the last one for a preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestConversation {
    /// Conversation id.
    pub id: String,
    /// Model the conversation last used.
    pub model_slug: String,
}

/// The conversation the sidebar lists first: pinned, then most recently active.
const LATEST_QUERY: &str = "SELECT id, model_slug FROM conversations
    WHERE archived = 0 ORDER BY pinned DESC, updated_at DESC LIMIT 1";

/// Aggregate counts shown in settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// Number of conversations.
    pub conversations: u32,
    /// Number of messages.
    pub messages: u32,
    /// Total stored tokens across usage records.
    pub tokens: u64,
}

/// A cloneable handle to Relay's local database.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    path: Arc<PathBuf>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("path", &self.path).finish()
    }
}

/// Resolve the data directory, honoring `RELAY_DATA_DIR` for portable installs
/// and tests.
pub fn default_data_dir() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("RELAY_DATA_DIR") {
        let dir = PathBuf::from(dir);
        if !dir.as_os_str().is_empty() {
            return Ok(dir);
        }
    }
    let base = BaseDirs::new().ok_or(StoreError::NoDataDirectory)?;
    Ok(base.data_dir().join("relay"))
}

/// Default database location: `~/.local/share/relay/relay.db` on Linux,
/// `~/Library/Application Support/relay/relay.db` on macOS, and
/// `%APPDATA%\relay\relay.db` on Windows.
pub fn default_database_path() -> Result<PathBuf> {
    Ok(default_data_dir()?.join("relay.db"))
}

impl Store {
    /// Open the default database, creating the data directory if necessary.
    pub fn open_default(key: &DatabaseKey) -> Result<Self> {
        Self::open(default_database_path()?, key)
    }

    /// Open a database at a specific path.
    ///
    /// New databases are created encrypted. An existing plaintext SQLite
    /// database is exported to a keyed SQLCipher database and replaced
    /// atomically, so its conversations survive the upgrade.
    pub fn open(path: impl AsRef<Path>, key: &DatabaseKey) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            restrict_dir(parent)?;
        }

        if database_state(&path)? == DatabaseState::Plaintext {
            encrypt_plaintext(&path, key)?;
        } else {
            create_private_file(&path)?;
        }

        let conn = Connection::open(&path)?;
        prepare_connection(&conn, key)?;
        Self::from_connection(conn, path)
    }

    /// Open an in-memory database. Used by tests and `relay --demo`.
    pub fn open_in_memory(key: &DatabaseKey) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        prepare_connection(&conn, key)?;
        Self::from_connection(conn, PathBuf::from(":memory:"))
    }

    fn from_connection(mut conn: Connection, path: PathBuf) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate(&mut conn)?;
        sync_builtin_presets(&conn)?;
        if path.as_os_str() != ":memory:" {
            restrict_database_files(&path)?;
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Arc::new(path),
        })
    }

    /// Path shown in the settings screen.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| StoreError::Lock)
    }

    // MARK: Conversations

    /// List conversations, newest activity first.
    pub fn list_conversations(&self) -> Result<Vec<ConversationSummary>> {
        self.list_conversations_limited(300)
    }

    /// The conversation that comes first in [`Store::list_conversations`],
    /// without its message count or preview. Touches only `conversations`.
    pub fn latest_conversation_head(&self) -> Result<Option<LatestConversation>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(LATEST_QUERY, [], |row| {
                Ok(LatestConversation {
                    id: row.get(0)?,
                    model_slug: row.get(1)?,
                })
            })
            .optional()?)
    }

    fn list_conversations_limited(&self, limit: u32) -> Result<Vec<ConversationSummary>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(SUMMARY_QUERY)?;
        let rows = stmt.query_map(params![limit], RawSummary::from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(RawSummary::into_summary)
            .collect()
    }

    /// Create an empty conversation and return its id.
    pub fn create_conversation(&self, model_slug: &str) -> Result<String> {
        self.create_conversation_in(model_slug, None)
    }

    /// Create an empty conversation with a workspace folder and return its id.
    pub fn create_conversation_in(
        &self,
        model_slug: &str,
        workspace: Option<&str>,
    ) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = timestamp();
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO conversations (id, title, model_slug, created_at, updated_at, workspace_path)
             VALUES (?1, 'New chat', ?2, ?3, ?3, ?4)",
            params![id, model_slug, now, workspace],
        )?;
        Ok(id)
    }

    /// Set or clear the workspace folder of a conversation.
    pub fn set_conversation_workspace(&self, id: &str, workspace: Option<&str>) -> Result<()> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE conversations SET workspace_path = ?1 WHERE id = ?2",
            params![workspace, id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.to_owned()));
        }
        Ok(())
    }

    /// Load one conversation summary.
    pub fn conversation(&self, id: &str) -> Result<ConversationSummary> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT c.id, c.title, c.model_slug, c.created_at, c.updated_at,
                    (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = c.id),
                    (SELECT m.search_text FROM messages m
                     WHERE m.conversation_id = c.id
                     ORDER BY m.position DESC LIMIT 1),
                    c.pinned, c.archived, c.workspace_path
             FROM conversations c WHERE c.id = ?1",
        )?;
        let raw = stmt
            .query_row(params![id], RawSummary::from_row)
            .optional()?
            .ok_or_else(|| StoreError::NotFound(id.to_owned()))?;
        raw.into_summary()
    }

    /// Find the most recently updated conversation.
    pub fn latest_conversation(&self) -> Result<Option<ConversationSummary>> {
        Ok(self.list_conversations_limited(1)?.into_iter().next())
    }

    /// Rename a conversation.
    pub fn rename_conversation(&self, id: &str, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(());
        }
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE conversations SET title = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, title, timestamp()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.to_owned()));
        }
        Ok(())
    }

    /// Record the model currently selected for a conversation.
    pub fn set_conversation_model(&self, id: &str, model_slug: &str) -> Result<()> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE conversations SET model_slug = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, model_slug, timestamp()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.to_owned()));
        }
        Ok(())
    }

    /// Delete a conversation and, through the foreign key cascade, its messages.
    pub fn delete_conversation(&self, id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM conversations WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Pin or unpin a conversation.
    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE conversations SET pinned = ?1 WHERE id = ?2",
            params![pinned as i64, id],
        )?;
        Ok(())
    }

    /// Archive or unarchive a conversation.
    pub fn set_archived(&self, id: &str, archived: bool) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE conversations SET archived = ?1 WHERE id = ?2",
            params![archived as i64, id],
        )?;
        Ok(())
    }

    /// List archived conversations.
    pub fn list_archived_conversations(&self) -> Result<Vec<ConversationSummary>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT c.id, c.title, c.model_slug, c.created_at, c.updated_at,
                    (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = c.id),
                    (SELECT m.search_text FROM messages m WHERE m.conversation_id = c.id ORDER BY m.position DESC LIMIT 1),
                    c.pinned, c.archived, c.workspace_path
             FROM conversations c WHERE c.archived = 1 ORDER BY c.updated_at DESC LIMIT 300",
        )?;
        let rows = stmt.query_map([], RawSummary::from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(RawSummary::into_summary)
            .collect()
    }

    /// Export all conversations as a single Markdown document.
    pub fn export_all_markdown(&self) -> Result<String> {
        let mut out = String::new();
        for c in self.list_conversations()? {
            out.push_str(&format!("# {}\n\n", c.title));
            out.push_str(&self.export_markdown(&c.id)?);
            out.push_str("\n\n---\n\n");
        }
        Ok(out)
    }

    /// Delete every conversation. Presets and settings are retained.
    pub fn delete_all_conversations(&self) -> Result<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM conversations", [])?;
        Ok(())
    }

    // MARK: Messages

    /// Load canonical messages in order.
    pub fn messages(&self, conversation_id: &str) -> Result<Vec<ChatMessage>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, role, content_json, model_slug, usage_json, error, created_at
             FROM messages WHERE conversation_id = ?1 ORDER BY position ASC",
        )?;
        let rows = stmt.query_map(params![conversation_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?;

        let mut messages = Vec::new();
        for row in rows {
            let (id, role, content_json, model_slug, usage_json, error, created_at) = row?;
            let role = Role::parse(&role).ok_or_else(|| StoreError::InvalidRole(role.clone()))?;
            let blocks = serde_json::from_str(&content_json)?;
            let usage: Option<Usage> = usage_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            messages.push(ChatMessage {
                id,
                role,
                blocks,
                model: model_slug,
                usage,
                error,
                created_at: parse_timestamp(&created_at)?,
            });
        }
        Ok(messages)
    }

    /// The text of the most recent user messages across all conversations
    /// (archived ones included), oldest first, at most `limit` entries.
    ///
    /// Messages without text (attachment-only) are skipped. This feeds
    /// in-memory prompt recall in the CLI, so nothing here is written out.
    pub fn recent_user_texts(&self, limit: usize) -> Result<Vec<String>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT content_json FROM messages WHERE role = 'user'
             ORDER BY created_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.saturating_mul(2) as i64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut texts = Vec::new();
        for row in rows {
            let blocks: Vec<ContentBlock> = serde_json::from_str(&row?)?;
            let text = blocks
                .iter()
                .filter_map(ContentBlock::as_text)
                .collect::<Vec<_>>()
                .join("\n\n");
            if !text.trim().is_empty() {
                texts.push(text);
            }
            if texts.len() >= limit {
                break;
            }
        }
        texts.reverse();
        Ok(texts)
    }

    /// Append a message and touch the conversation.
    pub fn append_message(
        &self,
        conversation_id: &str,
        message: &ChatMessage,
    ) -> Result<AppendOutcome> {
        let content_json = serde_json::to_string(&message.blocks)?;
        let usage_json = message
            .usage
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let search_text = if message.text().trim().is_empty() {
            message
                .blocks
                .iter()
                .filter_map(|block| match block {
                    relay_core::ContentBlock::Image(image) => {
                        Some(image.name.clone().unwrap_or_else(|| "[image]".to_owned()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            message.text()
        };
        let created_at = message
            .created_at
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let now = timestamp();

        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
            params![conversation_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StoreError::NotFound(conversation_id.to_owned()));
        }

        let position: i64 = tx.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM messages WHERE conversation_id = ?1",
            params![conversation_id],
            |row| row.get(0),
        )?;

        tx.execute(
            "INSERT INTO messages
             (id, conversation_id, role, content_json, search_text, model_slug,
              usage_json, error, created_at, position)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                message.id,
                conversation_id,
                message.role.as_str(),
                content_json,
                search_text,
                message.model,
                usage_json,
                message.error,
                created_at,
                position,
            ],
        )?;

        let current_title: String = tx.query_row(
            "SELECT title FROM conversations WHERE id = ?1",
            params![conversation_id],
            |row| row.get(0),
        )?;
        let mut new_title = None;
        if message.role == Role::User && current_title == "New chat" {
            let title = title_from_prompt(&search_text);
            if title != "New chat" {
                tx.execute(
                    "UPDATE conversations SET title = ?2 WHERE id = ?1",
                    params![conversation_id, title],
                )?;
                new_title = Some(title);
            }
        }
        tx.execute(
            "UPDATE conversations SET updated_at = ?2 WHERE id = ?1",
            params![conversation_id, now],
        )?;
        tx.commit()?;

        Ok(AppendOutcome {
            position,
            title: new_title,
        })
    }

    /// Update the text of a stored message.
    pub fn update_message_text(
        &self,
        conversation_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        let content_json = serde_json::to_string(&vec![ContentBlock::text(text)])?;
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE messages SET content_json = ?3, search_text = ?4
             WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id, message_id, content_json, text],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(message_id.to_owned()));
        }
        Ok(())
    }

    /// Delete all messages after the given message (by position).
    ///
    /// A compaction whose boundary message is deleted goes with it (its
    /// summary would describe messages that no longer exist); earlier ones stay.
    pub fn delete_messages_after(&self, conversation_id: &str, message_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM compactions WHERE conversation_id = ?1 AND covers_through_message_id IN \
             (SELECT id FROM messages WHERE conversation_id = ?1 AND position > \
              (SELECT position FROM messages WHERE conversation_id = ?1 AND id = ?2))",
            params![conversation_id, message_id],
        )?;
        conn.execute(
            "DELETE FROM messages WHERE conversation_id = ?1 AND position > \
             (SELECT position FROM messages WHERE conversation_id = ?1 AND id = ?2)",
            params![conversation_id, message_id],
        )?;
        Ok(())
    }

    // MARK: Compactions

    /// Record a compaction. The message it covers through must be stored in
    /// the conversation. Nothing is deleted: the covered messages stay.
    pub fn add_compaction(&self, compaction: &Compaction) -> Result<()> {
        let conn = self.conn()?;
        let covered: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE conversation_id = ?1 AND id = ?2)",
            params![
                compaction.conversation_id,
                compaction.covers_through_message_id
            ],
            |row| row.get(0),
        )?;
        if !covered {
            return Err(StoreError::NotFound(
                compaction.covers_through_message_id.clone(),
            ));
        }
        conn.execute(
            "INSERT INTO compactions
             (id, conversation_id, summary, covers_through_message_id, model_slug,
              tokens_before, tokens_after, summarized_messages, automatic, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                compaction.id,
                compaction.conversation_id,
                compaction.summary,
                compaction.covers_through_message_id,
                compaction.model,
                i64::try_from(compaction.tokens_before).unwrap_or(i64::MAX),
                i64::try_from(compaction.tokens_after).unwrap_or(i64::MAX),
                i64::from(compaction.summarized_messages),
                compaction.automatic,
                compaction
                    .created_at
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
            ],
        )?;
        Ok(())
    }

    /// A conversation's compactions, oldest boundary first. Only compactions
    /// whose boundary message still exists are returned.
    pub fn compactions(&self, conversation_id: &str) -> Result<Vec<Compaction>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT c.id, c.conversation_id, c.summary, c.covers_through_message_id,
                    c.model_slug, c.tokens_before, c.tokens_after, c.summarized_messages,
                    c.automatic, c.created_at
             FROM compactions c
             JOIN messages m
               ON m.conversation_id = c.conversation_id AND m.id = c.covers_through_message_id
             WHERE c.conversation_id = ?1
             ORDER BY m.position ASC, c.created_at ASC, c.rowid ASC",
        )?;
        let rows = stmt.query_map(params![conversation_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, bool>(8)?,
                row.get::<_, String>(9)?,
            ))
        })?;
        let mut compactions = Vec::new();
        for row in rows {
            let (id, conversation_id, summary, covers, model, before, after, count, auto, at) =
                row?;
            compactions.push(Compaction {
                id,
                conversation_id,
                summary,
                covers_through_message_id: covers,
                model,
                tokens_before: u64::try_from(before).unwrap_or(0),
                tokens_after: u64::try_from(after).unwrap_or(0),
                summarized_messages: u32::try_from(count).unwrap_or(0),
                automatic: auto,
                created_at: parse_timestamp(&at)?,
            });
        }
        Ok(compactions)
    }

    /// The compaction a new request should start from: the one covering the
    /// most messages.
    pub fn latest_compaction(&self, conversation_id: &str) -> Result<Option<Compaction>> {
        Ok(self.compactions(conversation_id)?.pop())
    }

    /// Add a cross-session memory.
    ///
    /// The content is trimmed; empty content and content over
    /// [`MAX_MEMORY_CHARS`] characters are rejected. Identical trimmed content
    /// in the same scope returns the existing memory with `updated_at` bumped
    /// (and pinned, if the new request pins it) instead of adding a copy.
    pub fn add_memory(&self, new: NewMemory) -> Result<Memory> {
        let content = validate_memory_content(&new.content)?;
        let scope = normalize_scope(&new.scope);
        let scope_text = scope.to_db_string();
        let now = timestamp();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM memories WHERE scope = ?1 AND content = ?2 LIMIT 1",
                params![scope_text, content],
                |row| row.get(0),
            )
            .optional()?;
        let id = if let Some(id) = existing {
            tx.execute(
                "UPDATE memories SET updated_at = ?2, pinned = MAX(pinned, ?3) WHERE id = ?1",
                params![id, now, i64::from(new.pinned)],
            )?;
            id
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO memories
                 (id, content, created_at, scope, kind, source, pinned, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?3)",
                params![
                    id,
                    content,
                    now,
                    scope_text,
                    new.kind.as_str(),
                    new.source.as_str(),
                    i64::from(new.pinned)
                ],
            )?;
            id
        };
        let memory = query_memory(&tx, &id)?.ok_or_else(|| StoreError::MemoryNotFound(id))?;
        tx.commit()?;
        Ok(memory)
    }

    /// Apply a patch to a memory and bump its `updated_at`.
    pub fn update_memory(&self, id: &str, patch: MemoryPatch) -> Result<Memory> {
        let content = patch
            .content
            .as_deref()
            .map(validate_memory_content)
            .transpose()?;
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        if query_memory(&tx, id)?.is_none() {
            return Err(StoreError::MemoryNotFound(id.to_owned()));
        }
        let now = timestamp();
        tx.execute(
            "UPDATE memories SET
                content = COALESCE(?2, content),
                scope = COALESCE(?3, scope),
                kind = COALESCE(?4, kind),
                pinned = COALESCE(?5, pinned),
                updated_at = ?6
             WHERE id = ?1",
            params![
                id,
                content,
                patch
                    .scope
                    .as_ref()
                    .map(|scope| normalize_scope(scope).to_db_string()),
                patch.kind.map(MemoryKind::as_str),
                patch.pinned.map(i64::from),
                now
            ],
        )?;
        let memory = query_memory(&tx, id)?.ok_or_else(|| StoreError::MemoryNotFound(id.into()))?;
        tx.commit()?;
        Ok(memory)
    }

    /// Write `memory` exactly as given, keeping its id and timestamps: it
    /// replaces the row with that id, or is inserted when there is none.
    /// This is how an undo puts back an edited or deleted memory.
    pub fn restore_memory(&self, memory: &Memory) -> Result<Memory> {
        let content = validate_memory_content(&memory.content)?;
        let scope = normalize_scope(&memory.scope);
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO memories
             (id, content, created_at, scope, kind, source, pinned, updated_at, last_used_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                memory.id,
                content,
                memory.created_at,
                scope.to_db_string(),
                memory.kind.as_str(),
                memory.source.as_str(),
                i64::from(memory.pinned),
                memory.updated_at,
                memory.last_used_at
            ],
        )?;
        query_memory(&conn, &memory.id)?
            .ok_or_else(|| StoreError::MemoryNotFound(memory.id.clone()))
    }

    /// Delete a memory. Deleting a missing id is not an error.
    pub fn delete_memory(&self, id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// One memory by id.
    pub fn get_memory(&self, id: &str) -> Result<Option<Memory>> {
        let conn = self.conn()?;
        query_memory(&conn, id)
    }

    /// List memories matching `filter`: pinned first, then newest update first.
    pub fn list_memories(&self, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {MEMORY_COLUMNS} FROM memories ORDER BY pinned DESC, updated_at DESC, rowid DESC"
        ))?;
        let rows = stmt.query_map([], memory_from_row)?;
        let needle = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(str::to_lowercase);
        let wanted = filter.scope.as_ref().map(normalize_scope);
        let mut out = Vec::new();
        for row in rows {
            let memory = row?;
            let in_scope = match &wanted {
                None => true,
                Some(scope) => {
                    memory.scope == *scope
                        || (filter.include_global && memory.scope == MemoryScope::Global)
                }
            };
            if in_scope
                && needle
                    .as_deref()
                    .is_none_or(|needle| memory.content.to_lowercase().contains(needle))
            {
                out.push(memory);
            }
        }
        Ok(out)
    }

    /// Record that these memories were just put in a prompt.
    pub fn touch_memories<S: AsRef<str>>(&self, ids: &[S]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let now = timestamp();
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE memories SET last_used_at = ?2 WHERE id = ?1")?;
            for id in ids {
                stmt.execute(params![id.as_ref(), now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The memories to inject into a system prompt for `workspace`.
    ///
    /// Candidates are all global memories plus those scoped to `workspace`
    /// (global only when there is none); another workspace's memories are
    /// never returned. Ranking: pinned, then preferences, then workspace
    /// before global, then most recently updated or used. Items are taken in
    /// that order while their content fits in `budget_chars`; an item is never
    /// cut, and the first non-pinned item that does not fit ends the list.
    /// Pinned items ignore the budget but stop at a hard cap of twice it.
    pub fn memories_for_prompt(
        &self,
        workspace: Option<&Path>,
        budget_chars: usize,
    ) -> Result<Vec<Memory>> {
        let workspace_scope = workspace.map(MemoryScope::workspace);
        let mut candidates = {
            let conn = self.conn()?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {MEMORY_COLUMNS} FROM memories WHERE scope = 'global' OR scope = ?1"
            ))?;
            let scope_text = workspace_scope
                .as_ref()
                .map_or_else(|| "global".to_owned(), MemoryScope::to_db_string);
            let rows = stmt.query_map(params![scope_text], memory_from_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        candidates.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| {
                    (b.kind == MemoryKind::Preference).cmp(&(a.kind == MemoryKind::Preference))
                })
                .then_with(|| {
                    (b.scope != MemoryScope::Global).cmp(&(a.scope != MemoryScope::Global))
                })
                .then_with(|| b.recency().cmp(a.recency()))
                .then_with(|| a.id.cmp(&b.id))
        });
        let hard_cap = budget_chars.saturating_mul(2);
        let mut used = 0usize;
        let mut picked = Vec::new();
        for memory in candidates {
            let cost = memory.content.chars().count();
            let limit = if memory.pinned {
                hard_cap
            } else {
                budget_chars
            };
            if used.saturating_add(cost) > limit {
                break;
            }
            used += cost;
            picked.push(memory);
        }
        Ok(picked)
    }

    /// Export a conversation as Markdown.
    pub fn export_markdown(&self, conversation_id: &str) -> Result<String> {
        let conversation = self.conversation(conversation_id)?;
        let messages = self.messages(conversation_id)?;
        Ok(conversation_markdown(&conversation.title, &messages))
    }

    // MARK: Search

    /// Search conversation titles and message text.
    ///
    /// Message search uses SQLite FTS5 with prefix matching. Query operators are
    /// stripped so arbitrary user input can never produce an FTS syntax error.
    pub fn search_conversations(&self, query: &str) -> Result<Vec<ConversationSummary>> {
        let query = query.trim();
        if query.is_empty() {
            return self.list_conversations();
        }
        let Some(fts_query) = fts_query(query) else {
            return self.list_conversations();
        };
        let like = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );

        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT c.id, c.title, c.model_slug, c.created_at, c.updated_at,
                    (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = c.id),
                    (SELECT m.search_text FROM messages m
                     WHERE m.conversation_id = c.id
                     ORDER BY m.position DESC LIMIT 1),
                    c.pinned, c.archived, c.workspace_path
             FROM conversations c
             WHERE c.id IN (
                 SELECT conversation_id FROM messages_fts WHERE messages_fts MATCH ?1
                 UNION
                 SELECT id FROM conversations WHERE title LIKE ?2 ESCAPE '\\'
             )
             ORDER BY c.updated_at DESC LIMIT 100",
        )?;
        let rows = stmt.query_map(params![fts_query, like], RawSummary::from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(RawSummary::into_summary)
            .collect()
    }

    // MARK: Settings

    /// Load preferences, falling back to defaults for missing or corrupt data.
    pub fn load_settings(&self) -> Result<AppSettings> {
        let conn = self.conn()?;
        let value: Option<String> = conn
            .query_row("SELECT value FROM settings WHERE key = 'app'", [], |row| {
                row.get(0)
            })
            .optional()?;
        let Some(value) = value else {
            return Ok(AppSettings::default());
        };
        let mut settings: AppSettings = serde_json::from_str(&value).unwrap_or_default();
        settings.normalize();
        Ok(settings)
    }

    /// Persist preferences.
    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        let mut settings = settings.clone();
        settings.normalize();
        let json = serde_json::to_string(&settings)?;
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('app', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![json],
        )?;
        Ok(())
    }

    // MARK: Presets

    /// Built-in presets followed by user presets.
    pub fn presets(&self) -> Result<Vec<PersonalityPreset>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, description, instructions, builtin
             FROM presets ORDER BY builtin DESC, rowid ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(PersonalityPreset {
                id: row.get(0)?,
                name: row.get(1)?,
                description: row.get(2)?,
                instructions: row.get(3)?,
                builtin: row.get::<_, i64>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Create or update a user preset. Built-in ids are rejected.
    pub fn save_preset(&self, preset: &PersonalityPreset) -> Result<()> {
        if preset.builtin || relay_core::find_builtin_preset(&preset.id).is_some() {
            return Err(StoreError::BuiltinPreset(preset.id.clone()));
        }
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO presets (id, name, description, instructions, builtin, created_at)
             VALUES (?1, ?2, ?3, ?4, 0, ?5)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                instructions = excluded.instructions
             WHERE builtin = 0",
            params![
                preset.id,
                preset.name,
                preset.description,
                preset.instructions,
                timestamp()
            ],
        )?;
        Ok(())
    }

    /// Delete a user preset.
    pub fn delete_preset(&self, id: &str) -> Result<()> {
        if relay_core::find_builtin_preset(id).is_some() {
            return Err(StoreError::BuiltinPreset(id.to_owned()));
        }
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM presets WHERE id = ?1 AND builtin = 0",
            params![id],
        )?;
        Ok(())
    }

    /// Aggregate counts for the settings screen.
    pub fn stats(&self) -> Result<StoreStats> {
        let conn = self.conn()?;
        let conversations: u32 =
            conn.query_row("SELECT COUNT(*) FROM conversations", [], |row| row.get(0))?;
        let messages: u32 =
            conn.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;
        let mut stmt =
            conn.prepare("SELECT usage_json FROM messages WHERE usage_json IS NOT NULL")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut tokens = 0;
        for row in rows {
            if let Ok(usage) = serde_json::from_str::<Usage>(&row?) {
                tokens += usage.total_tokens();
            }
        }
        Ok(StoreStats {
            conversations,
            messages,
            tokens,
        })
    }
}

/// Whether a database path is empty and new, plaintext SQLite, or encrypted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DatabaseState {
    Missing,
    Plaintext,
    Encrypted,
}

fn database_state(path: &Path) -> Result<DatabaseState> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(DatabaseState::Missing),
        Err(error) => return Err(error.into()),
    };
    if metadata.len() == 0 {
        return Ok(DatabaseState::Missing);
    }

    let mut file = File::open(path)?;
    let mut header = [0u8; 16];
    let mut read = 0;
    while read < header.len() {
        match file.read(&mut header[read..])? {
            0 => break,
            count => read += count,
        }
    }
    if header.as_slice() == SQLITE_HEADER {
        Ok(DatabaseState::Plaintext)
    } else {
        Ok(DatabaseState::Encrypted)
    }
}

/// Create a new database file with owner-only permissions, or tighten an
/// existing empty file.
#[cfg(unix)]
fn create_private_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    if let Ok(metadata) = fs::metadata(path) {
        let mut permissions = metadata.permissions();
        if permissions.mode() & 0o777 != 0o600 {
            permissions.set_mode(0o600);
            fs::set_permissions(path, permissions)?;
        }
        return Ok(());
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(unix))]
fn create_private_file(_path: &Path) -> Result<()> {
    Ok(())
}

/// Restrict the data directory to its owner.
#[cfg(unix)]
fn restrict_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let metadata = fs::metadata(path)?;
    let mut permissions = metadata.permissions();
    if permissions.mode() & 0o777 != 0o700 {
        permissions.set_mode(0o700);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_dir(_path: &Path) -> Result<()> {
    Ok(())
}

fn restrict_database_files(path: &Path) -> Result<()> {
    restrict_file(path)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        restrict_file(&sidecar(path, suffix))?;
    }
    Ok(())
}

#[cfg(unix)]
fn restrict_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut permissions = metadata.permissions();
    if permissions.mode() & 0o777 != 0o600 {
        permissions.set_mode(0o600);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_file(_path: &Path) -> Result<()> {
    Ok(())
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn ensure_sqlcipher(conn: &Connection) -> Result<()> {
    match conn.query_row("PRAGMA cipher_version", [], |row| {
        row.get::<_, Option<String>>(0)
    }) {
        Ok(Some(version)) if !version.trim().is_empty() => Ok(()),
        Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => Err(StoreError::Encryption(
            "this build does not include SQLCipher support".to_owned(),
        )),
        Err(error) => Err(error.into()),
    }
}

fn set_key_pragma(conn: &Connection, pragma: &str, key: &DatabaseKey) -> Result<()> {
    let literal = key.sqlcipher_literal();
    let statement = Zeroizing::new(format!("PRAGMA {pragma} = {};", literal.as_str()));
    conn.execute_batch(&statement)?;
    Ok(())
}

/// Apply the SQLCipher key and prove that it can read the database.
fn prepare_connection(conn: &Connection, key: &DatabaseKey) -> Result<()> {
    ensure_sqlcipher(conn)?;
    set_key_pragma(conn, "key", key)?;
    match conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    }) {
        Ok(_) => Ok(()),
        Err(error) => Err(StoreError::Unlock(error.to_string())),
    }
}

/// Encrypt an existing plaintext SQLite database.
///
/// SQLCipher can only `rekey` a database that is already encrypted, so the
/// supported plaintext migration is to export into a new keyed database and
/// atomically replace the original once the export is complete.
fn encrypt_plaintext(path: &Path, key: &DatabaseKey) -> Result<()> {
    let temporary = sidecar(path, ".encrypted");
    match fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    if let Err(error) = write_encrypted_copy(path, &temporary, key) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }

    remove_sidecars(path)?;
    fs::rename(&temporary, path)?;
    restrict_database_files(path)?;
    if database_state(path)? != DatabaseState::Encrypted {
        return Err(StoreError::Encryption(
            "the plaintext database was not encrypted".to_owned(),
        ));
    }
    Ok(())
}

fn write_encrypted_copy(path: &Path, temporary: &Path, key: &DatabaseKey) -> Result<()> {
    let conn = Connection::open(path)?;
    ensure_sqlcipher(&conn)?;

    // Switching modes checkpoints and removes any plaintext WAL that earlier
    // Relay versions created, so the export sees a single complete database.
    let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(StoreError::Encryption(format!(
            "could not leave WAL mode before encryption (journal mode: {mode})"
        )));
    }

    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let temporary = temporary.to_str().ok_or_else(|| {
        StoreError::Encryption("the database path is not valid Unicode".to_owned())
    })?;
    let escaped = temporary.replace('\'', "''");
    let literal = key.sqlcipher_literal();
    let attach = Zeroizing::new(format!(
        "ATTACH DATABASE '{escaped}' AS encrypted KEY {};",
        literal.as_str()
    ));
    conn.execute_batch(&attach)?;
    conn.execute_batch("SELECT sqlcipher_export('encrypted');")?;
    conn.pragma_update(Some("encrypted"), "user_version", version)?;
    conn.execute_batch("DETACH DATABASE encrypted;")?;
    conn.close().map_err(|(_, error)| error)?;

    if database_state(Path::new(temporary))? != DatabaseState::Encrypted {
        return Err(StoreError::Encryption(
            "the encrypted export did not produce a SQLCipher database".to_owned(),
        ));
    }
    Ok(())
}

fn remove_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sidecar(path, suffix);
        match fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Newest-activity conversation summaries. The inner query picks the page of
/// conversations first, so the per-row subqueries (message count and preview)
/// run for those rows only, and the preview reads a bounded prefix of the last
/// message rather than all of it.
const SUMMARY_QUERY: &str = "SELECT c.id, c.title, c.model_slug, c.created_at, c.updated_at,
        (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = c.id),
        (SELECT substr(m.search_text, 1, 2000) FROM messages m
         WHERE m.conversation_id = c.id
         ORDER BY m.position DESC LIMIT 1),
        c.pinned, c.archived, c.workspace_path
    FROM (SELECT * FROM conversations WHERE archived = 0
          ORDER BY pinned DESC, updated_at DESC LIMIT ?1) c
    ORDER BY c.pinned DESC, c.updated_at DESC";

struct RawSummary {
    id: String,
    title: String,
    model_slug: String,
    created_at: String,
    updated_at: String,
    message_count: u32,
    preview: Option<String>,
    pinned: i64,
    archived: i64,
    workspace: Option<String>,
}

impl RawSummary {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            title: row.get(1)?,
            model_slug: row.get(2)?,
            created_at: row.get(3)?,
            updated_at: row.get(4)?,
            message_count: row.get(5)?,
            preview: row.get(6)?,
            pinned: row.get(7)?,
            archived: row.get(8)?,
            workspace: row.get(9)?,
        })
    }

    fn into_summary(self) -> Result<ConversationSummary> {
        Ok(ConversationSummary {
            id: self.id,
            title: self.title,
            model_slug: self.model_slug,
            created_at: parse_timestamp(&self.created_at)?,
            updated_at: parse_timestamp(&self.updated_at)?,
            message_count: self.message_count,
            preview: self.preview.map(|text| {
                let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if compact.chars().count() > 140 {
                    format!("{}…", compact.chars().take(139).collect::<String>())
                } else {
                    compact
                }
            }),
            pinned: self.pinned != 0,
            archived: self.archived != 0,
            workspace: self.workspace,
        })
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    let tx = conn.transaction()?;
    if version < 1 {
        tx.execute_batch(SCHEMA_V1)?;
    }
    if version < 2 {
        tx.execute_batch(SCHEMA_V2)?;
    }
    if version < 3 {
        let _ = tx.execute(
            "ALTER TABLE conversations ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = tx.execute(
            "ALTER TABLE conversations ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
            [],
        );
    }
    if version < 4 {
        // Guard on the column list so a half-applied upgrade stays idempotent.
        let has_column = {
            let mut stmt = tx.prepare("PRAGMA table_info(conversations)")?;
            let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
            let names = names.collect::<rusqlite::Result<Vec<_>>>()?;
            names.iter().any(|name| name == "workspace_path")
        };
        if !has_column {
            tx.execute(
                "ALTER TABLE conversations ADD COLUMN workspace_path TEXT",
                [],
            )?;
        }
    }
    if version < 5 {
        migrate_memories_v5(&tx)?;
    }
    if version < 6 {
        tx.execute_batch(SCHEMA_V6)?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// Prefix the old rolling summarizer put on its row.
const LEGACY_SUMMARY_PREFIX: &str = "[Auto-summary] ";

/// Memory storage v2: scope, kind, source, pin and timestamps. Each column is
/// added only if missing, and the data fix-ups run only when the column they
/// fill was just added, so a half-applied upgrade stays idempotent.
fn migrate_memories_v5(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let existing = {
        let mut stmt = tx.prepare("PRAGMA table_info(memories)")?;
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        names.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let missing = |name: &str| !existing.iter().any(|existing| existing == name);
    for (name, definition) in [
        ("scope", "TEXT NOT NULL DEFAULT 'global'"),
        ("kind", "TEXT NOT NULL DEFAULT 'note'"),
        ("source", "TEXT NOT NULL DEFAULT 'user'"),
        ("pinned", "INTEGER NOT NULL DEFAULT 0"),
        ("updated_at", "TEXT NOT NULL DEFAULT ''"),
        ("last_used_at", "TEXT"),
    ] {
        if missing(name) {
            tx.execute(
                &format!("ALTER TABLE memories ADD COLUMN {name} {definition}"),
                [],
            )?;
            match name {
                "updated_at" => {
                    tx.execute("UPDATE memories SET updated_at = created_at", [])?;
                }
                "source" => {
                    tx.execute(
                        "UPDATE memories SET content = substr(content, ?1), source = 'reflection'
                         WHERE substr(content, 1, ?2) = ?3",
                        params![
                            i64::try_from(LEGACY_SUMMARY_PREFIX.chars().count() + 1)
                                .unwrap_or(i64::MAX),
                            i64::try_from(LEGACY_SUMMARY_PREFIX.chars().count())
                                .unwrap_or(i64::MAX),
                            LEGACY_SUMMARY_PREFIX
                        ],
                    )?;
                }
                _ => {}
            }
        }
    }
    tx.execute(
        "CREATE INDEX IF NOT EXISTS memories_scope ON memories(scope)",
        [],
    )?;
    Ok(())
}

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS conversations (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    model_slug TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS conversations_updated
    ON conversations(updated_at DESC);

CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY NOT NULL,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('system', 'user', 'assistant', 'tool')),
    content_json TEXT NOT NULL,
    search_text TEXT NOT NULL DEFAULT '',
    model_slug TEXT,
    usage_json TEXT,
    error TEXT,
    created_at TEXT NOT NULL,
    position INTEGER NOT NULL,
    UNIQUE(conversation_id, position)
);
CREATE INDEX IF NOT EXISTS messages_conversation
    ON messages(conversation_id, position);

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    search_text,
    conversation_id UNINDEXED,
    message_id UNINDEXED,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS messages_fts_insert AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, search_text, conversation_id, message_id)
    VALUES (new.rowid, new.search_text, new.conversation_id, new.id);
END;

CREATE TRIGGER IF NOT EXISTS messages_fts_delete AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = old.rowid;
END;

CREATE TRIGGER IF NOT EXISTS messages_fts_update
AFTER UPDATE OF search_text ON messages BEGIN
    UPDATE messages_fts SET search_text = new.search_text WHERE rowid = new.rowid;
END;

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS presets (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    instructions TEXT NOT NULL,
    builtin INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS presets_order ON presets(builtin DESC, created_at ASC);
"#;

const SCHEMA_V2: &str = r#"
CREATE TABLE IF NOT EXISTS memories (
    id TEXT PRIMARY KEY NOT NULL,
    content TEXT NOT NULL,
    created_at TEXT NOT NULL
);
"#;

/// Context compactions: summaries of a conversation's older messages. The
/// messages stay in `messages`; a compaction only says which prefix a summary
/// stands in for when a request is built.
const SCHEMA_V6: &str = r#"
CREATE TABLE IF NOT EXISTS compactions (
    id TEXT PRIMARY KEY NOT NULL,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    summary TEXT NOT NULL,
    covers_through_message_id TEXT NOT NULL,
    model_slug TEXT NOT NULL,
    tokens_before INTEGER NOT NULL DEFAULT 0,
    tokens_after INTEGER NOT NULL DEFAULT 0,
    summarized_messages INTEGER NOT NULL DEFAULT 0,
    automatic INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS compactions_conversation
    ON compactions(conversation_id, created_at);
"#;

/// Settings key holding the fingerprint of the built-in presets last written.
const PRESETS_FINGERPRINT_KEY: &str = "builtin_presets_fingerprint";

/// A stable fingerprint of the built-in preset contents (FNV-1a, 64 bit).
fn builtin_presets_fingerprint(presets: &[PersonalityPreset]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes.iter().chain(&[0u8]) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for preset in presets {
        feed(preset.id.as_bytes());
        feed(preset.name.as_bytes());
        feed(preset.description.as_bytes());
        feed(preset.instructions.as_bytes());
    }
    format!("{hash:016x}")
}

/// Write the built-in presets, unless they are already up to date.
///
/// Returns whether anything was written. The built-ins cannot be edited or
/// deleted through the store, so an unchanged fingerprint and the expected row
/// count mean the table is already right, and opening the database does no
/// writes.
fn sync_builtin_presets(conn: &Connection) -> Result<bool> {
    let presets = builtin_presets();
    let fingerprint = builtin_presets_fingerprint(&presets);
    let stored: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![PRESETS_FINGERPRINT_KEY],
            |row| row.get(0),
        )
        .optional()?;
    if stored.as_deref() == Some(fingerprint.as_str()) {
        let rows: i64 = conn.query_row(
            "SELECT COUNT(*) FROM presets WHERE builtin = 1",
            [],
            |row| row.get(0),
        )?;
        if usize::try_from(rows).is_ok_and(|rows| rows == presets.len()) {
            return Ok(false);
        }
    }
    for preset in &presets {
        conn.execute(
            "INSERT INTO presets (id, name, description, instructions, builtin, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                instructions = excluded.instructions,
                builtin = 1",
            params![
                preset.id,
                preset.name,
                preset.description,
                preset.instructions,
                timestamp()
            ],
        )?;
    }
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![PRESETS_FINGERPRINT_KEY, fingerprint],
    )?;
    Ok(true)
}

fn fts_query(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .take(8)
        .map(|term| format!("{}*", term.to_lowercase()))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" AND "))
    }
}

fn parse_timestamp(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|_| StoreError::Timestamp(value.to_owned()))
}

/// A memory to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMemory {
    /// The text to remember.
    pub content: String,
    /// Where it applies.
    pub scope: MemoryScope,
    /// What it is about.
    pub kind: MemoryKind,
    /// Who is writing it.
    pub source: MemorySource,
    /// Whether it starts pinned.
    pub pinned: bool,
}

impl NewMemory {
    /// A global, unpinned note typed by the user.
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            scope: MemoryScope::Global,
            kind: MemoryKind::Note,
            source: MemorySource::User,
            pinned: false,
        }
    }
}

/// Fields of a memory to change; `None` leaves a field alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryPatch {
    /// New text.
    pub content: Option<String>,
    /// New scope.
    pub scope: Option<MemoryScope>,
    /// New kind.
    pub kind: Option<MemoryKind>,
    /// New pinned state.
    pub pinned: Option<bool>,
}

/// Which memories [`Store::list_memories`] returns.
///
/// `scope: None` means every scope. `Some(Global)` is global only.
/// `Some(Workspace(path))` is that workspace, plus global memories when
/// `include_global` is set. `query` is a case-insensitive substring match over
/// the content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryFilter {
    /// Scope restriction.
    pub scope: Option<MemoryScope>,
    /// Also return global memories when `scope` is a workspace.
    pub include_global: bool,
    /// Text the content must contain.
    pub query: Option<String>,
}

impl MemoryFilter {
    /// Everything, in every scope.
    pub fn all() -> Self {
        Self::default()
    }

    /// Global memories only.
    pub fn global() -> Self {
        Self {
            scope: Some(MemoryScope::Global),
            ..Self::default()
        }
    }
}

const MEMORY_COLUMNS: &str =
    "id, content, scope, kind, source, pinned, created_at, updated_at, last_used_at";

fn validate_memory_content(content: &str) -> Result<String> {
    let content = content.trim();
    if content.is_empty() {
        return Err(StoreError::InvalidMemory(
            "memory cannot be empty".to_owned(),
        ));
    }
    let chars = content.chars().count();
    if chars > MAX_MEMORY_CHARS {
        return Err(StoreError::InvalidMemory(format!(
            "memory is too long ({chars} characters; the limit is {MAX_MEMORY_CHARS})"
        )));
    }
    Ok(content.to_owned())
}

/// Workspace scopes are stored canonical, whatever path the caller had.
fn normalize_scope(scope: &MemoryScope) -> MemoryScope {
    match scope {
        MemoryScope::Global => MemoryScope::Global,
        MemoryScope::Workspace(path) => MemoryScope::workspace(path),
    }
}

fn memory_from_row(row: &Row<'_>) -> rusqlite::Result<Memory> {
    let scope: String = row.get(2)?;
    let kind: String = row.get(3)?;
    let source: String = row.get(4)?;
    Ok(Memory {
        id: row.get(0)?,
        content: row.get(1)?,
        // An unreadable scope must never widen to global, so it becomes a
        // workspace scope that matches no real workspace.
        scope: MemoryScope::from_db_string(&scope)
            .unwrap_or_else(|| MemoryScope::Workspace(PathBuf::from(scope))),
        kind: kind.parse().unwrap_or_default(),
        source: source.parse().unwrap_or_default(),
        pinned: row.get::<_, i64>(5)? != 0,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        last_used_at: row.get(8)?,
    })
}

fn query_memory(conn: &Connection, id: &str) -> Result<Option<Memory>> {
    Ok(conn
        .query_row(
            &format!("SELECT {MEMORY_COLUMNS} FROM memories WHERE id = ?1"),
            params![id],
            memory_from_row,
        )
        .optional()?)
}

fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod legacy_settings_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use relay_core::AgentMode;

    fn put_raw(store: &Store, json: &str) {
        store
            .conn()
            .expect("conn")
            .execute(
                "INSERT INTO settings (key, value) VALUES ('app', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![json],
            )
            .expect("write raw settings");
    }

    fn raw(store: &Store) -> String {
        store
            .conn()
            .expect("conn")
            .query_row("SELECT value FROM settings WHERE key = 'app'", [], |row| {
                row.get(0)
            })
            .expect("read raw settings")
    }

    #[test]
    fn saved_chat_mode_loads_as_plan_and_key_disappears_on_save() {
        let store = Store::open_in_memory(&DatabaseKey::new([0x5a; 32])).expect("store");
        put_raw(
            &store,
            r#"{"agent_mode":"build","interaction_mode":"chat"}"#,
        );
        let settings = store.load_settings().expect("load");
        assert_eq!(settings.agent_mode, AgentMode::Plan);
        store.save_settings(&settings).expect("save");
        assert!(!raw(&store).contains("interaction_mode"));
    }

    #[test]
    fn saved_work_mode_keeps_agent_mode() {
        let store = Store::open_in_memory(&DatabaseKey::new([0x5a; 32])).expect("store");
        put_raw(
            &store,
            r#"{"agent_mode":"build","interaction_mode":"work"}"#,
        );
        let settings = store.load_settings().expect("load");
        assert_eq!(settings.agent_mode, AgentMode::Build);
    }
}

#[cfg(test)]
mod workspace_migration_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;

    /// A connection holding the schema as it was before `workspace_path`.
    fn old_connection(version: i32) -> Connection {
        let conn = Connection::open_in_memory().expect("memory db");
        prepare_connection(&conn, &DatabaseKey::new([0x5a; 32])).expect("key");
        conn.execute_batch(SCHEMA_V1).expect("v1");
        conn.execute_batch(SCHEMA_V2).expect("v2");
        conn.execute(
            "INSERT INTO conversations (id, title, model_slug, created_at, updated_at)
             VALUES ('old', 'Old chat', 'm', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("old row");
        conn.pragma_update(None, "user_version", version)
            .expect("version");
        conn
    }

    fn has_workspace_column(store: &Store) -> bool {
        let conn = store.conn().expect("conn");
        let mut stmt = conn
            .prepare("PRAGMA table_info(conversations)")
            .expect("info");
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .expect("rows")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("names");
        names.iter().any(|name| name == "workspace_path")
    }

    #[test]
    fn fresh_database_has_the_column_and_current_version() {
        let store = Store::open_in_memory(&DatabaseKey::new([0x5a; 32])).expect("store");
        assert!(has_workspace_column(&store));
        let version: i32 = store
            .conn()
            .expect("conn")
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn old_database_upgrades_and_existing_rows_get_null() {
        let conn = old_connection(3);
        let store = Store::from_connection(conn, PathBuf::from(":memory:")).expect("upgrade");
        assert!(has_workspace_column(&store));
        assert_eq!(store.conversation("old").expect("old").workspace, None);
        store
            .set_conversation_workspace("old", Some("/tmp/x"))
            .expect("set");
        assert_eq!(
            store.conversation("old").expect("old").workspace.as_deref(),
            Some("/tmp/x")
        );
    }

    #[test]
    fn migration_is_idempotent_when_the_column_already_exists() {
        let conn = old_connection(3);
        conn.execute(
            "ALTER TABLE conversations ADD COLUMN workspace_path TEXT",
            [],
        )
        .expect("pre-add");
        let store = Store::from_connection(conn, PathBuf::from(":memory:")).expect("upgrade");
        assert_eq!(store.conversation("old").expect("old").workspace, None);
    }

    fn has_compactions_table(store: &Store) -> bool {
        let conn = store.conn().expect("conn");
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'compactions')",
            [],
            |row| row.get(0),
        )
        .expect("lookup")
    }

    #[test]
    fn version_five_database_gains_the_compactions_table_and_keeps_its_data() {
        let conn = old_connection(5);
        conn.execute(
            "ALTER TABLE conversations ADD COLUMN workspace_path TEXT",
            [],
        )
        .expect("v4 column");
        let store = Store::from_connection(conn, PathBuf::from(":memory:")).expect("upgrade");
        assert!(has_compactions_table(&store));
        let version: i32 = store
            .conn()
            .expect("conn")
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("version");
        assert_eq!(version, 6);
        assert_eq!(store.conversation("old").expect("old").title, "Old chat");
        assert!(store.latest_compaction("old").expect("none").is_none());
    }

    #[test]
    fn compactions_migration_is_idempotent() {
        let conn = old_connection(5);
        conn.execute_batch(SCHEMA_V6).expect("pre-create");
        let store = Store::from_connection(conn, PathBuf::from(":memory:")).expect("upgrade");
        assert!(has_compactions_table(&store));
    }

    #[test]
    fn builtin_presets_sync_only_when_they_changed() {
        let conn = Connection::open_in_memory().expect("memory");
        let mut conn = conn;
        migrate(&mut conn).expect("migrate");
        assert!(
            sync_builtin_presets(&conn).expect("first"),
            "first open writes"
        );
        assert!(
            !sync_builtin_presets(&conn).expect("second"),
            "second open skips"
        );

        // A different fingerprint (new built-in text) forces a rewrite.
        conn.execute(
            "UPDATE settings SET value = 'old' WHERE key = ?1",
            params![PRESETS_FINGERPRINT_KEY],
        )
        .expect("age");
        assert!(sync_builtin_presets(&conn).expect("third"));
        assert!(!sync_builtin_presets(&conn).expect("fourth"));

        // A missing built-in row is repaired even if the fingerprint matches.
        conn.execute("DELETE FROM presets WHERE builtin = 1 AND rowid = (SELECT MIN(rowid) FROM presets WHERE builtin = 1)", [])
            .expect("delete one");
        assert!(sync_builtin_presets(&conn).expect("fifth"));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM presets WHERE builtin = 1", [], |r| {
                r.get(0)
            })
            .expect("count");
        assert_eq!(
            usize::try_from(count).expect("count"),
            builtin_presets().len()
        );
    }

    #[test]
    fn fingerprint_changes_with_preset_text() {
        let mut presets = builtin_presets();
        let before = builtin_presets_fingerprint(&presets);
        presets[0].instructions.push('!');
        assert_ne!(before, builtin_presets_fingerprint(&presets));
    }

    #[test]
    fn version_four_database_keeps_the_message_position_index() {
        let conn = old_connection(4);
        let store = Store::from_connection(conn, PathBuf::from(":memory:")).expect("open");
        let conn = store.conn().expect("conn");
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT m.search_text FROM messages m
                 WHERE m.conversation_id = 'x' ORDER BY m.position DESC LIMIT 1",
            )
            .expect("plan")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("collect");
        let plan = plan.join(" | ");
        assert!(
            plan.contains("USING INDEX") || plan.contains("USING COVERING INDEX"),
            "{plan}"
        );
        assert!(!plan.contains("SCAN"), "{plan}");
    }
}

#[cfg(test)]
mod memory_migration_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;

    fn v4_connection() -> Connection {
        let conn = Connection::open_in_memory().expect("memory db");
        prepare_connection(&conn, &DatabaseKey::new([0x5a; 32])).expect("key");
        conn.execute_batch(SCHEMA_V1).expect("v1");
        conn.execute_batch(SCHEMA_V2).expect("v2");
        for (id, content, at) in [
            ("a", "Prefers tabs", "2026-01-01T00:00:00.000Z"),
            (
                "b",
                "[Auto-summary] Works on relay.",
                "2026-02-01T00:00:00.000Z",
            ),
            (
                "c",
                "[Auto-summary]no space stays",
                "2026-03-01T00:00:00.000Z",
            ),
        ] {
            conn.execute(
                "INSERT INTO memories (id, content, created_at) VALUES (?1, ?2, ?3)",
                params![id, content, at],
            )
            .expect("row");
        }
        // The v4 schema also had the conversation workspace column.
        conn.execute(
            "ALTER TABLE conversations ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .ok();
        conn.pragma_update(None, "user_version", 4)
            .expect("version");
        conn
    }

    fn columns(conn: &Connection) -> Vec<String> {
        conn.prepare("PRAGMA table_info(memories)")
            .expect("info")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("names")
    }

    fn check_upgraded(store: &Store) {
        let all = store.list_memories(&MemoryFilter::all()).expect("list");
        assert_eq!(all.len(), 3);
        let by_id = |id: &str| store.get_memory(id).expect("get").expect("exists");

        let plain = by_id("a");
        assert_eq!(plain.content, "Prefers tabs");
        assert_eq!(plain.scope, MemoryScope::Global);
        assert_eq!(plain.kind, MemoryKind::Note);
        assert_eq!(plain.source, MemorySource::User);
        assert!(!plain.pinned);
        assert_eq!(plain.updated_at, plain.created_at);
        assert_eq!(plain.updated_at, "2026-01-01T00:00:00.000Z");
        assert_eq!(plain.last_used_at, None);

        let summary = by_id("b");
        assert_eq!(summary.content, "Works on relay.");
        assert_eq!(summary.source, MemorySource::Reflection);
        assert_eq!(summary.kind, MemoryKind::Note);
        assert_eq!(summary.scope, MemoryScope::Global);

        // Only the exact legacy prefix (with its space) is treated as a summary.
        let odd = by_id("c");
        assert_eq!(odd.content, "[Auto-summary]no space stays");
        assert_eq!(odd.source, MemorySource::User);
    }

    #[test]
    fn upgrades_a_v4_database_with_mixed_rows() {
        let store =
            Store::from_connection(v4_connection(), PathBuf::from(":memory:")).expect("upgrade");
        check_upgraded(&store);
        let conn = store.conn().expect("conn");
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        let index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'memories_scope'",
                [],
                |row| row.get(0),
            )
            .expect("index");
        assert_eq!(index, 1);
    }

    #[test]
    fn rerunning_the_migration_changes_nothing() {
        let mut conn = v4_connection();
        migrate(&mut conn).expect("first");
        let before = columns(&conn);
        // Force the migration to run again against the upgraded schema.
        conn.pragma_update(None, "user_version", 4).expect("rewind");
        migrate(&mut conn).expect("second");
        assert_eq!(columns(&conn), before);
        let store = Store::from_connection(conn, PathBuf::from(":memory:")).expect("open");
        check_upgraded(&store);
    }

    #[test]
    fn half_applied_upgrade_is_completed() {
        let conn = v4_connection();
        conn.execute(
            "ALTER TABLE memories ADD COLUMN scope TEXT NOT NULL DEFAULT 'global'",
            [],
        )
        .expect("pre-add");
        let store = Store::from_connection(conn, PathBuf::from(":memory:")).expect("upgrade");
        check_upgraded(&store);
    }

    #[test]
    fn fresh_database_has_the_memory_columns() {
        let store = Store::open_in_memory(&DatabaseKey::new([0x5a; 32])).expect("store");
        let conn = store.conn().expect("conn");
        let names = columns(&conn);
        for name in [
            "scope",
            "kind",
            "source",
            "pinned",
            "updated_at",
            "last_used_at",
        ] {
            assert!(names.iter().any(|n| n == name), "{name}");
        }
    }
}

#[cfg(test)]
mod latest_conversation_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;

    fn store() -> Store {
        Store::open_in_memory(&DatabaseKey::new([0x5a; 32])).expect("store")
    }

    #[test]
    fn empty_store_has_no_latest_conversation() {
        assert_eq!(store().latest_conversation_head().expect("head"), None);
    }

    #[test]
    fn head_matches_the_first_listed_conversation() {
        let store = store();
        let mut ids = Vec::new();
        for index in 0..40 {
            let id = store
                .create_conversation(&format!("model-{index}"))
                .unwrap();
            store
                .append_message(&id, &ChatMessage::user(format!("message {index}")))
                .unwrap();
            ids.push(id);
        }
        let head = store.latest_conversation_head().unwrap().unwrap();
        let first = store.latest_conversation().unwrap().unwrap();
        assert_eq!(head.id, first.id);
        assert_eq!(head.model_slug, first.model_slug);

        // Pinned conversations come first.
        store.set_pinned(&ids[3], true).unwrap();
        let head = store.latest_conversation_head().unwrap().unwrap();
        assert_eq!(head.id, ids[3]);
        assert_eq!(head.model_slug, "model-3");
        let first = store.latest_conversation().unwrap().unwrap();
        assert_eq!(head.id, first.id);
    }

    #[test]
    fn head_query_never_reads_messages() {
        let store = store();
        let conn = store.conn().expect("conn");
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {LATEST_QUERY}"))
            .expect("plan")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("rows")
            .collect::<rusqlite::Result<_>>()
            .expect("collect");
        let plan = plan.join(" | ");
        assert!(plan.contains("conversations"), "{plan}");
        assert!(!plan.contains("messages"), "{plan}");
    }

    #[test]
    fn head_agrees_with_the_summary_with_many_messages() {
        let store = store();
        for index in 0..300 {
            let id = store.create_conversation("m").unwrap();
            for message in 0..20 {
                let text = format!("c{index} m{message} {}", "x".repeat(3000));
                store.append_message(&id, &ChatMessage::user(text)).unwrap();
            }
        }
        let head = store.latest_conversation_head().unwrap();
        let full = store.latest_conversation().unwrap();
        assert_eq!(head.unwrap().id, full.unwrap().id);
    }
}
