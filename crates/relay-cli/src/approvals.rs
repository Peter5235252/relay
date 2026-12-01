//! In-memory "always allow for this session" tool approvals.
//!
//! Allowances live only in the running REPL process and are never persisted
//! to settings. The scope is deliberately narrow:
//!
//! - `run_command`: exactly the same command string,
//! - `write_file` / `edit_file`: that tool on exactly the same path string,
//! - every other tool (`read_file`, `grep`, `web_search`, `mcp__*`,
//!   `delegate`, ...): the tool name.
//!
//! A call whose own `path` is sensitive per [`relay_core::is_sensitive_path`]
//! (credentials, Relay's data dir, anything containing `..`; for `grep` and
//! `glob` the default root `.` counts as the path) never gets or uses an
//! allowance: it cannot be remembered, and an allowance granted for the same
//! tool on a normal path does not cover it, so the user is always prompted.
//! The same holds for a call that touches a path outside the workspace root
//! ([`relay_core::touches_outside_root`]).

use std::collections::BTreeSet;

use relay_core::{ToolCall, Workspace, touches_outside_root};

/// What one "always allow" answer covers.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Scope {
    /// `run_command` with exactly this command string.
    Command(String),
    /// `write_file` or `edit_file` on exactly this path.
    Path { tool: String, path: String },
    /// Any call of this tool.
    Tool(String),
}

impl Scope {
    /// Human-readable scope, as shown in the prompt and by `/approvals`.
    pub fn describe(&self) -> String {
        match self {
            Scope::Command(command) => {
                format!("`run_command` with exactly this command: {command}")
            }
            Scope::Path { tool, path } => format!("`{tool}` on exactly this path: {path}"),
            Scope::Tool(tool) => format!("every `{tool}` call"),
        }
    }
}

/// The scope an "always allow" answer to `call` would grant, or `None` when
/// the call lacks the argument that scopes it (so it cannot be remembered).
pub fn scope_for(call: &ToolCall, workspace: Option<&Workspace>) -> Option<Scope> {
    if touches_sensitive_path(call) || touches_outside_root(call, workspace) {
        return None;
    }
    let argument = |key: &str| {
        call.arguments
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    match call.name.as_str() {
        "run_command" => argument("command").map(Scope::Command),
        "write_file" | "edit_file" => argument("path").map(|path| Scope::Path {
            tool: call.name.clone(),
            path,
        }),
        name => Some(Scope::Tool(name.to_owned())),
    }
}

/// Whether the call's `path` argument is one the engine always prompts for.
fn touches_sensitive_path(call: &ToolCall) -> bool {
    let given = call
        .arguments
        .get("path")
        .and_then(serde_json::Value::as_str);
    let path = match call.name.as_str() {
        // Search tools default to the current directory.
        "grep" | "glob" => given
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or("."),
        _ => given.unwrap_or(""),
    };
    relay_core::is_sensitive_path(path)
}

/// The user's answer to an approval prompt.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    Allow,
    AllowAlways,
    Deny,
}

/// Interpret a typed answer. `a` only counts when the call can be remembered.
pub fn parse_answer(input: &str, can_remember: bool) -> Answer {
    match input.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Answer::Allow,
        "a" | "always" if can_remember => Answer::AllowAlways,
        _ => Answer::Deny,
    }
}

/// The set of allowances granted so far.
#[derive(Default, Debug)]
pub struct SessionAllowances {
    scopes: BTreeSet<Scope>,
}

impl SessionAllowances {
    /// Whether an earlier "always" answer covers this call.
    pub fn allows(&self, call: &ToolCall, workspace: Option<&Workspace>) -> bool {
        scope_for(call, workspace).is_some_and(|scope| self.scopes.contains(&scope))
    }

    pub fn grant(&mut self, scope: Scope) {
        self.scopes.insert(scope);
    }

    /// Remove every allowance, returning how many there were.
    pub fn clear(&mut self) -> usize {
        let count = self.scopes.len();
        self.scopes.clear();
        count
    }

    /// Remove the per-path allowances (`write_file` / `edit_file` on one
    /// path), returning how many there were. They were granted for one
    /// workspace root and must not carry over to another.
    pub fn clear_paths(&mut self) -> usize {
        let before = self.scopes.len();
        self.scopes
            .retain(|scope| !matches!(scope, Scope::Path { .. }));
        before - self.scopes.len()
    }

    pub fn describe(&self) -> Vec<String> {
        self.scopes.iter().map(Scope::describe).collect()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "1".to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }

    #[test]
    fn run_command_matches_only_the_exact_string() {
        let mut allowances = SessionAllowances::default();
        let ls = call("run_command", json!({"command": "ls -la"}));
        assert!(!allowances.allows(&ls, None));
        allowances.grant(scope_for(&ls, None).expect("scope"));
        assert!(allowances.allows(&ls, None));
        assert!(!allowances.allows(&call("run_command", json!({"command": "ls -la "})), None));
        assert!(!allowances.allows(&call("run_command", json!({"command": "ls"})), None));
        assert!(!allowances.allows(&call("run_command", json!({"command": "rm -rf /"})), None));
        assert!(!allowances.allows(&call("run_command", json!({})), None));
    }

    #[test]
    fn file_writes_match_tool_and_exact_path() {
        let mut allowances = SessionAllowances::default();
        let write = call("write_file", json!({"path": "a.txt", "content": "x"}));
        allowances.grant(scope_for(&write, None).expect("scope"));
        // Different content is still the same path.
        assert!(allowances.allows(
            &call("write_file", json!({"path": "a.txt", "content": "y"})),
            None
        ));
        assert!(!allowances.allows(&call("write_file", json!({"path": "b.txt"})), None));
        // The allowance is per tool: editing the same path still asks.
        assert!(!allowances.allows(&call("edit_file", json!({"path": "a.txt"})), None));
        assert!(!allowances.allows(&call("write_file", json!({})), None));
    }

    #[test]
    fn other_tools_match_by_name() {
        let mut allowances = SessionAllowances::default();
        for name in [
            "read_file",
            "grep",
            "web_search",
            "mcp__srv__tool",
            "delegate",
        ] {
            let first = call(name, json!({"query": "a"}));
            assert!(!allowances.allows(&first, None));
            allowances.grant(scope_for(&first, None).expect("scope"));
            assert!(allowances.allows(&call(name, json!({"query": "b"})), None));
        }
        assert!(!allowances.allows(&call("fetch_url", json!({})), None));
        assert!(!allowances.allows(&call("mcp__srv__other", json!({})), None));
    }

    #[test]
    fn sensitive_paths_are_never_remembered_or_covered() {
        let mut allowances = SessionAllowances::default();
        let normal = call("read_file", json!({"path": "README.md"}));
        allowances.grant(scope_for(&normal, None).expect("scope"));
        assert!(allowances.allows(&call("read_file", json!({"path": "src/main.rs"})), None));
        for path in [
            "~/.ssh/id_rsa",
            "/home/u/.env",
            "../secret",
            "a/.aws/credentials",
        ] {
            let sensitive = call("read_file", json!({"path": path}));
            assert!(!allowances.allows(&sensitive, None), "{path}");
            assert_eq!(scope_for(&sensitive, None), None, "{path}");
        }
        let edit = call("edit_file", json!({"path": "/home/u/.ssh/config"}));
        assert_eq!(scope_for(&edit, None), None);
        assert_eq!(
            scope_for(&call("write_file", json!({"path": "k.pem"})), None),
            None
        );
    }

    #[test]
    fn search_tools_check_their_root() {
        let mut allowances = SessionAllowances::default();
        allowances.grant(Scope::Tool("grep".to_owned()));
        allowances.grant(Scope::Tool("glob".to_owned()));
        assert!(allowances.allows(&call("grep", json!({"pattern": "x"})), None));
        assert!(allowances.allows(&call("glob", json!({"pattern": "*", "path": "src"})), None));
        assert!(!allowances.allows(
            &call("grep", json!({"pattern": "x", "path": "~/.ssh"})),
            None
        ));
        assert!(!allowances.allows(
            &call("glob", json!({"pattern": "*", "path": "../.."})),
            None
        ));
        assert_eq!(
            scope_for(
                &call("grep", json!({"pattern": "x", "path": "/h/.gnupg"})),
                None
            ),
            None
        );
    }

    #[test]
    fn unscoped_calls_cannot_be_remembered() {
        assert_eq!(scope_for(&call("run_command", json!({})), None), None);
        assert_eq!(
            scope_for(&call("edit_file", json!({"path": 3})), None),
            None
        );
    }

    #[test]
    fn clear_forgets_everything_and_counts() {
        let mut allowances = SessionAllowances::default();
        allowances.grant(Scope::Tool("grep".to_owned()));
        allowances.grant(Scope::Command("ls".to_owned()));
        allowances.grant(Scope::Command("ls".to_owned()));
        assert_eq!(allowances.describe().len(), 2);
        assert_eq!(allowances.clear(), 2);
        assert!(allowances.describe().is_empty());
        assert!(!allowances.allows(&call("grep", json!({})), None));
        assert_eq!(allowances.clear(), 0);
    }

    #[test]
    fn answers_parse() {
        assert_eq!(parse_answer("y", true), Answer::Allow);
        assert_eq!(parse_answer(" YES\n", false), Answer::Allow);
        assert_eq!(parse_answer("a", true), Answer::AllowAlways);
        assert_eq!(parse_answer("Always", true), Answer::AllowAlways);
        assert_eq!(parse_answer("a", false), Answer::Deny);
        assert_eq!(parse_answer("", true), Answer::Deny);
        assert_eq!(parse_answer("n", true), Answer::Deny);
        assert_eq!(parse_answer("ay", true), Answer::Deny);
    }

    fn workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = Workspace::new(dir.path()).expect("workspace");
        (dir, ws)
    }

    #[test]
    fn out_of_root_calls_are_never_remembered_or_covered() {
        let (dir, ws) = workspace();
        let ws = Some(&ws);
        let outside = dir
            .path()
            .parent()
            .expect("parent")
            .to_string_lossy()
            .into_owned();
        let mut allowances = SessionAllowances::default();
        allowances.grant(Scope::Tool("read_file".to_owned()));
        allowances.grant(Scope::Tool("grep".to_owned()));
        allowances.grant(Scope::Path {
            tool: "write_file".to_owned(),
            path: "x.txt".to_owned(),
        });
        // In-root calls keep working.
        assert!(allowances.allows(&call("read_file", json!({"path": "src/a.rs"})), ws));
        assert!(allowances.allows(&call("grep", json!({"pattern": "x"})), ws));
        assert!(allowances.allows(&call("write_file", json!({"path": "x.txt"})), ws));
        for name in [
            "read_file",
            "list_dir",
            "grep",
            "glob",
            "write_file",
            "edit_file",
        ] {
            let abs = call(name, json!({"path": outside}));
            assert_eq!(scope_for(&abs, ws), None, "{name} absolute");
            assert!(!allowances.allows(&abs, ws), "{name} absolute");
            let up = call(name, json!({"path": "sub/../../x"}));
            assert_eq!(scope_for(&up, ws), None, "{name} ..");
            assert!(!allowances.allows(&up, ws), "{name} ..");
        }
        // The Scope::Path allowance is exact, but still refuses outside paths.
        let mut outside_path = SessionAllowances::default();
        outside_path.grant(Scope::Path {
            tool: "write_file".to_owned(),
            path: outside.clone(),
        });
        assert!(!outside_path.allows(&call("write_file", json!({"path": outside})), ws));
        // Without a workspace, nothing is out of root.
        assert!(scope_for(&call("read_file", json!({"path": "/tmp/x"})), None).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_out_of_root_is_never_remembered() {
        let (dir, ws) = workspace();
        let other = tempfile::tempdir().expect("tempdir");
        std::os::unix::fs::symlink(other.path(), dir.path().join("link")).expect("symlink");
        let c = call("read_file", json!({"path": "link/f.txt"}));
        assert_eq!(scope_for(&c, Some(&ws)), None);
        let mut allowances = SessionAllowances::default();
        allowances.grant(Scope::Tool("read_file".to_owned()));
        assert!(!allowances.allows(&c, Some(&ws)));
    }
}
