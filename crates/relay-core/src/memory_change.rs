//! What a memory tool did, and how to take it back.
//!
//! Every memory the agent writes is reversible: the tool records the state it
//! replaced as a [`MemoryUndo`], wrapped in an opaque [`UndoToken`] that front
//! ends hold on to (and the daemon sends over the wire). The token is
//! self-contained, so undoing works without any server-side bookkeeping.
//!
//! This module also holds the secret detector that keeps credentials out of
//! memory, since memories are re-injected into future prompts.

use serde::{Deserialize, Serialize};

use crate::{Memory, MemoryKind, MemoryScope, MemorySource};

/// What a memory tool call did to the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryAction {
    /// A memory was saved.
    Saved,
    /// A memory was edited.
    Updated,
    /// A memory was deleted.
    Forgotten,
}

impl MemoryAction {
    /// Stable lowercase name used in notifications.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Updated => "updated",
            Self::Forgotten => "forgotten",
        }
    }

    /// Parse [`MemoryAction::as_str`].
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "saved" => Some(Self::Saved),
            "updated" => Some(Self::Updated),
            "forgotten" => Some(Self::Forgotten),
            _ => None,
        }
    }
}

/// A stored memory as plain serializable data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    /// Unique id.
    pub id: String,
    /// The remembered text.
    pub content: String,
    /// `global` or `workspace:<path>`.
    pub scope: String,
    /// Kind name.
    pub kind: String,
    /// Source name.
    pub source: String,
    /// Whether the memory is pinned.
    pub pinned: bool,
    /// RFC 3339 creation time.
    pub created_at: String,
    /// RFC 3339 time of the last edit.
    pub updated_at: String,
    /// RFC 3339 time of last use, when it was used.
    pub last_used_at: Option<String>,
}

impl From<&Memory> for MemoryRecord {
    fn from(memory: &Memory) -> Self {
        Self {
            id: memory.id.clone(),
            content: memory.content.clone(),
            scope: memory.scope.to_db_string(),
            kind: memory.kind.as_str().to_owned(),
            source: memory.source.as_str().to_owned(),
            pinned: memory.pinned,
            created_at: memory.created_at.clone(),
            updated_at: memory.updated_at.clone(),
            last_used_at: memory.last_used_at.clone(),
        }
    }
}

impl TryFrom<MemoryRecord> for Memory {
    type Error = String;

    fn try_from(record: MemoryRecord) -> Result<Self, Self::Error> {
        Ok(Self {
            scope: MemoryScope::from_db_string(&record.scope)
                .ok_or_else(|| format!("unreadable memory scope “{}”", record.scope))?,
            kind: record.kind.parse::<MemoryKind>()?,
            source: record.source.parse::<MemorySource>()?,
            id: record.id,
            content: record.content,
            pinned: record.pinned,
            created_at: record.created_at,
            updated_at: record.updated_at,
            last_used_at: record.last_used_at,
        })
    }
}

/// How to reverse one memory change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MemoryUndo {
    /// Nothing to reverse (a save that matched an existing memory).
    Noop,
    /// Delete the row a save created.
    Delete {
        /// Id of the created memory.
        id: String,
    },
    /// Put the fields an update replaced back.
    Restore {
        /// The row as it was before the update.
        memory: MemoryRecord,
    },
    /// Re-insert a deleted row, with its id and timestamps.
    Reinsert {
        /// The row as it was before it was deleted.
        memory: MemoryRecord,
    },
}

/// An opaque, self-contained handle that reverses one memory change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UndoToken(String);

impl UndoToken {
    /// Wrap `undo` in a token.
    pub fn new(undo: &MemoryUndo) -> Self {
        // Serializing plain data cannot fail; fall back to a no-op token.
        Self(serde_json::to_string(undo).unwrap_or_else(|_| r#"{"op":"noop"}"#.to_owned()))
    }

    /// The token as text, for the wire.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Rebuild a token from [`UndoToken::as_str`] text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let token = Self(text.to_owned());
        token.undo()?;
        Ok(token)
    }

    /// The reversal this token holds.
    pub fn undo(&self) -> Result<MemoryUndo, String> {
        serde_json::from_str(&self.0).map_err(|error| format!("invalid undo token: {error}"))
    }
}

impl std::fmt::Display for UndoToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why `content` looks like a credential, or `None` when it does not.
///
/// Heuristic: private-key blocks, well-known API key and token shapes, and
/// long high-entropy tokens. It errs toward refusing; the error tells the
/// model to describe the fact without the secret.
pub fn memory_secret_reason(content: &str) -> Option<&'static str> {
    if content.contains("-----BEGIN") {
        return Some("a private key or certificate block");
    }
    let tokens = content.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\''
                    | '`'
                    | ','
                    | ';'
                    | '('
                    | ')'
                    | '<'
                    | '>'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '='
                    | ':'
            )
    });
    for token in tokens {
        let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if let Some(reason) = token_secret_reason(token) {
            return Some(reason);
        }
    }
    None
}

fn token_secret_reason(token: &str) -> Option<&'static str> {
    let long_tail = |prefix: &str, min: usize| {
        token
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.len() >= min && rest.chars().all(is_key_char))
    };
    if long_tail("sk-", 16) || long_tail("sk_", 16) {
        return Some("an API key (sk-...)");
    }
    if ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"]
        .iter()
        .any(|prefix| long_tail(prefix, 20))
        || long_tail("github_pat_", 20)
    {
        return Some("a GitHub token");
    }
    if (token.starts_with("AKIA") || token.starts_with("ASIA"))
        && token.len() == 20
        && token
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Some("an AWS access key");
    }
    if ["xoxb-", "xoxp-", "xoxa-", "xoxs-"]
        .iter()
        .any(|prefix| long_tail(prefix, 10))
    {
        return Some("a Slack token");
    }
    if long_tail("AIza", 30) {
        return Some("a Google API key");
    }
    if token.starts_with("eyJ") && token.len() >= 30 {
        return Some("a JSON web token");
    }
    if token.len() >= 32
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && token.chars().any(|c| c.is_ascii_digit())
        && token.chars().any(|c| c.is_ascii_alphabetic())
        && !is_git_hash(token)
        && entropy(token) >= 4.0
    {
        return Some("a long random token");
    }
    None
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn is_git_hash(token: &str) -> bool {
    token.len() == 40 && token.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// Shannon entropy in bits per character.
fn entropy(text: &str) -> f64 {
    let mut counts = std::collections::HashMap::new();
    for c in text.chars() {
        *counts.entry(c).or_insert(0usize) += 1;
    }
    let total = text.chars().count() as f64;
    counts
        .values()
        .map(|&count| {
            let p = count as f64 / total;
            -p * p.log2()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_detected() {
        for text in [
            "my key is sk-abcdEFGH1234567890abcd",
            "token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "aws AKIAIOSFODNN7EXAMPLE here",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "secret=Zk3pQ9vL2xR7mT5wY8bN1cD4fG6hJ0aS",
            "slack xoxb-1234567890-abcdefghij",
            "jwt eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc",
        ] {
            assert!(memory_secret_reason(text).is_some(), "{text}");
        }
    }

    #[test]
    fn ordinary_text_is_not_a_secret() {
        for text in [
            "Prefers tabs over spaces",
            "Run cargo test before committing; the sk-flag is unrelated",
            "Deploys from /home/user/projects/relay-engine-core/src/streaming",
            "Commit 3f786850e387550fdab836ed7e6dc881de23001b fixed it",
            "a-very-long-hyphenated-descriptive-name-without-digits",
            "Lives in Budapest, uses Arch Linux",
        ] {
            assert_eq!(memory_secret_reason(text), None, "{text}");
        }
    }

    #[test]
    fn undo_token_round_trips() {
        let mut memory = Memory::new("abc", "x");
        memory.scope = MemoryScope::Global;
        let undo = MemoryUndo::Restore {
            memory: MemoryRecord::from(&memory),
        };
        let token = UndoToken::new(&undo);
        let parsed = UndoToken::parse(token.as_str()).unwrap();
        assert_eq!(parsed.undo().unwrap(), undo);
        assert!(UndoToken::parse("nope").is_err());
        let MemoryUndo::Restore { memory: record } = parsed.undo().unwrap() else {
            panic!("restore");
        };
        assert_eq!(Memory::try_from(record).unwrap(), memory);
        assert_eq!(MemoryAction::parse("saved"), Some(MemoryAction::Saved));
    }
}
