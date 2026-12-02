//! Typed cross-session memories.
//!
//! A memory is a short note Relay carries between sessions. It has a scope
//! (everywhere, or one workspace), a kind that says what it is about, and a
//! source that says who wrote it. The store persists these values; the system
//! prompt renders them.

use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
};

use crate::Workspace;

/// Longest memory the store accepts, in characters.
pub const MAX_MEMORY_CHARS: usize = 2_000;

/// Character budget for memories injected into one system prompt (about
/// 1,500 tokens).
pub const PROMPT_MEMORY_BUDGET_CHARS: usize = 6_000;

const WORKSPACE_PREFIX: &str = "workspace:";

/// Where a memory applies.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MemoryScope {
    /// Every session.
    Global,
    /// Sessions whose workspace is this canonical absolute path.
    Workspace(PathBuf),
}

impl MemoryScope {
    /// A workspace scope for `path`, canonicalized the way
    /// [`Workspace::new`] does. A path that cannot be canonicalized (it no
    /// longer exists) is kept as given so its memories stay reachable.
    pub fn workspace(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        match Workspace::new(path) {
            Ok(workspace) => Self::Workspace(workspace.root().to_path_buf()),
            Err(_) => Self::Workspace(path.to_path_buf()),
        }
    }

    /// The stored form: `global` or `workspace:<path>`.
    pub fn to_db_string(&self) -> String {
        match self {
            Self::Global => "global".to_owned(),
            Self::Workspace(path) => format!("{WORKSPACE_PREFIX}{}", path.to_string_lossy()),
        }
    }

    /// Parse the stored form. The path is taken as stored, not canonicalized.
    pub fn from_db_string(text: &str) -> Option<Self> {
        if text == "global" {
            return Some(Self::Global);
        }
        let path = text.strip_prefix(WORKSPACE_PREFIX)?;
        (!path.is_empty()).then(|| Self::Workspace(PathBuf::from(path)))
    }

    /// The label shown in the system prompt.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace(_) => "this workspace",
        }
    }

    /// The workspace path, if this is a workspace scope.
    pub fn workspace_path(&self) -> Option<&Path> {
        match self {
            Self::Global => None,
            Self::Workspace(path) => Some(path),
        }
    }
}

impl fmt::Display for MemoryScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_db_string())
    }
}

/// What a memory is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MemoryKind {
    /// How the user likes things done.
    Preference,
    /// Something about the user or their environment.
    Fact,
    /// Something about a specific codebase or workspace.
    Project,
    /// Anything else.
    #[default]
    Note,
}

impl MemoryKind {
    /// Every kind, in display order.
    pub const ALL: [Self; 4] = [Self::Preference, Self::Fact, Self::Project, Self::Note];

    /// The stored and displayed name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preference => "preference",
            Self::Fact => "fact",
            Self::Project => "project",
            Self::Note => "note",
        }
    }
}

impl fmt::Display for MemoryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MemoryKind {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "preference" => Ok(Self::Preference),
            "fact" => Ok(Self::Fact),
            "project" => Ok(Self::Project),
            "note" => Ok(Self::Note),
            other => Err(format!(
                "unknown memory kind “{other}” (use preference, fact, project, or note)"
            )),
        }
    }
}

/// Who wrote a memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MemorySource {
    /// Typed by the user.
    #[default]
    User,
    /// Saved by the agent.
    Agent,
    /// Written by automatic reflection.
    Reflection,
}

impl MemorySource {
    /// The stored and displayed name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
            Self::Reflection => "reflection",
        }
    }
}

impl fmt::Display for MemorySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MemorySource {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(Self::User),
            "agent" => Ok(Self::Agent),
            "reflection" => Ok(Self::Reflection),
            other => Err(format!(
                "unknown memory source “{other}” (use user, agent, or reflection)"
            )),
        }
    }
}

/// A stored memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Memory {
    /// Unique id.
    pub id: String,
    /// The remembered text.
    pub content: String,
    /// Where it applies.
    pub scope: MemoryScope,
    /// What it is about.
    pub kind: MemoryKind,
    /// Who wrote it.
    pub source: MemorySource,
    /// Pinned memories are always injected and sort first.
    pub pinned: bool,
    /// RFC 3339 creation time.
    pub created_at: String,
    /// RFC 3339 time of the last edit or re-add.
    pub updated_at: String,
    /// RFC 3339 time the memory was last put in a prompt.
    pub last_used_at: Option<String>,
}

impl Memory {
    /// A global, unpinned user note that has never been stored. Handy for
    /// tests and previews.
    pub fn new(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            content: content.into(),
            scope: MemoryScope::Global,
            kind: MemoryKind::Note,
            source: MemorySource::User,
            pinned: false,
            created_at: String::new(),
            updated_at: String::new(),
            last_used_at: None,
        }
    }

    /// The most recent of `updated_at` and `last_used_at`.
    pub fn recency(&self) -> &str {
        match &self.last_used_at {
            Some(used) if used.as_str() > self.updated_at.as_str() => used,
            _ => &self.updated_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enums_round_trip() {
        for kind in MemoryKind::ALL {
            assert_eq!(kind.as_str().parse::<MemoryKind>().unwrap(), kind);
        }
        for source in [
            MemorySource::User,
            MemorySource::Agent,
            MemorySource::Reflection,
        ] {
            assert_eq!(source.as_str().parse::<MemorySource>().unwrap(), source);
        }
        assert!("nope".parse::<MemoryKind>().is_err());
        assert!("Fact".parse::<MemoryKind>().is_ok());
    }

    #[test]
    fn scope_round_trips_and_canonicalizes() {
        assert_eq!(MemoryScope::Global.to_db_string(), "global");
        assert_eq!(
            MemoryScope::from_db_string("global"),
            Some(MemoryScope::Global)
        );
        assert_eq!(MemoryScope::from_db_string("workspace:"), None);
        assert_eq!(MemoryScope::from_db_string("elsewhere"), None);

        let dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let dotted = dir.path().join(".");
        let scope = MemoryScope::workspace(&dotted);
        assert_eq!(scope, MemoryScope::Workspace(canonical));
        let stored = scope.to_db_string();
        assert!(stored.starts_with("workspace:/") || cfg!(windows));
        assert_eq!(MemoryScope::from_db_string(&stored), Some(scope));
    }

    #[test]
    fn recency_prefers_the_later_timestamp() {
        let mut memory = Memory::new("a", "x");
        memory.updated_at = "2026-01-02T00:00:00.000Z".to_owned();
        assert_eq!(memory.recency(), "2026-01-02T00:00:00.000Z");
        memory.last_used_at = Some("2026-01-03T00:00:00.000Z".to_owned());
        assert_eq!(memory.recency(), "2026-01-03T00:00:00.000Z");
    }
}
