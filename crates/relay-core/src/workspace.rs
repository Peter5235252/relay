//! The workspace root: the directory that relative tool paths resolve against
//! and that tool calls are expected to stay inside.
//!
//! A path outside the root is never auto-approved (except under
//! `ToolApproval::All`), so the model cannot silently reach into the rest of
//! the filesystem.

use std::io;
use std::path::{Component, Path, PathBuf};

use crate::tool::ToolCall;

/// A canonicalized workspace root directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// Canonicalize `root` (it must exist) and use it as the workspace root.
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            root: std::fs::canonicalize(root)?,
        })
    }

    /// The process working directory as a workspace, or `None` if it cannot
    /// be determined or canonicalized.
    pub fn from_current_dir() -> Option<Self> {
        Self::new(std::env::current_dir().ok()?).ok()
    }

    /// The canonical root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a tool path: absolute paths stay as they are, relative paths
    /// are joined onto the root.
    pub fn resolve(&self, path: &str) -> PathBuf {
        let p = Path::new(path);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root.join(p)
        }
    }

    /// Does `path` (as the model gave it) stay inside the root once symlinks
    /// are followed?
    pub fn contains(&self, path: &str) -> bool {
        is_within_root(&self.root, &self.resolve(path))
    }
}

/// Canonicalize `path`, following symlinks. A path that does not exist yet is
/// resolved through its nearest existing ancestor with the remaining
/// components appended. Returns `None` when the path cannot be resolved or
/// the not-yet-existing part contains `..`.
pub fn canonicalize_lenient(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let mut existing = path;
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        match existing.components().next_back()? {
            Component::ParentDir => return None,
            Component::Normal(name) => rest.push(name),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
        existing = existing.parent()?;
        if let Ok(mut canonical) = std::fs::canonicalize(existing) {
            // Any `..` in the unresolved tail was rejected above, but a `..`
            // earlier in `existing` is already resolved by canonicalize.
            for name in rest.iter().rev() {
                canonical.push(name);
            }
            return Some(canonical);
        }
    }
}

/// Is `path` inside `root`? `root` should already be canonical. Anything that
/// cannot be resolved counts as outside.
pub fn is_within_root(root: &Path, path: &Path) -> bool {
    canonicalize_lenient(path).is_some_and(|p| p.starts_with(root))
}

fn path_arg<'a>(call: &'a ToolCall, default: &'a str) -> &'a str {
    call.arguments
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(default)
}

/// Does this call target a path outside the workspace root? Only the
/// filesystem tools are considered (`read_file`, `list_dir`, `grep`, `glob`,
/// `write_file`, `edit_file`). Always `false` without a workspace.
pub fn touches_outside_root(call: &ToolCall, workspace: Option<&Workspace>) -> bool {
    let Some(ws) = workspace else {
        return false;
    };
    let path = match call.name.as_str() {
        "list_dir" | "grep" | "glob" => path_arg(call, "."),
        "read_file" | "write_file" | "edit_file" => path_arg(call, ""),
        _ => return false,
    };
    if path.is_empty() {
        return false;
    }
    !ws.contains(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "1".to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }

    fn ws() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::Builder::new()
            .prefix("relay-ws")
            .tempdir()
            .unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn relative_paths_resolve_against_root() {
        let (_dir, ws) = ws();
        assert_eq!(ws.resolve("a/b.txt"), ws.root().join("a/b.txt"));
        let abs = std::env::temp_dir().join("x");
        assert_eq!(ws.resolve(abs.to_str().unwrap()), abs);
    }

    #[test]
    fn containment() {
        let (dir, ws) = ws();
        std::fs::write(ws.root().join("f.txt"), "x").unwrap();
        assert!(ws.contains("f.txt"));
        assert!(ws.contains("."));
        // New file, and a new file under a not-yet-existing subdirectory.
        assert!(ws.contains("new.txt"));
        assert!(ws.contains("no/such/dir/new.txt"));
        // `..` escapes, existing or not.
        assert!(!ws.contains(".."));
        assert!(!ws.contains("../x"));
        assert!(!ws.contains("no/../../x"));
        assert!(!ws.contains("no/such/../../../x"));
        // Absolute outside path: the parent of the temp dir.
        let outside = dir.path().parent().unwrap().to_str().unwrap().to_owned();
        assert!(!ws.contains(&outside));
        // Absolute inside path.
        let inside = ws.root().join("f.txt");
        assert!(ws.contains(inside.to_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_outside_is_outside() {
        let (dir, ws) = ws();
        let other = tempfile::Builder::new()
            .prefix("relay-out")
            .tempdir()
            .unwrap();
        std::fs::write(other.path().join("s.txt"), "x").unwrap();
        std::os::unix::fs::symlink(other.path(), dir.path().join("link")).unwrap();
        assert!(!ws.contains("link"));
        assert!(!ws.contains("link/s.txt"));
        assert!(!ws.contains("link/new.txt"));
        // A symlink that stays inside is fine.
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("alias")).unwrap();
        assert!(ws.contains("alias/new.txt"));
    }

    #[test]
    fn touches_outside_root_by_tool() {
        let (dir, ws) = ws();
        let outside = dir.path().parent().unwrap().to_str().unwrap().to_owned();
        for name in [
            "read_file",
            "list_dir",
            "grep",
            "glob",
            "write_file",
            "edit_file",
        ] {
            let inside = call(name, json!({"path": "sub/f.txt"}));
            assert!(!touches_outside_root(&inside, Some(&ws)), "{name}");
            assert!(!touches_outside_root(&inside, None), "{name}");
            for p in [outside.as_str(), "../x"] {
                let c = call(name, json!({"path": p}));
                assert!(touches_outside_root(&c, Some(&ws)), "{name} {p}");
                assert!(!touches_outside_root(&c, None), "{name} {p}");
            }
        }
        // Default roots are the workspace itself.
        assert!(!touches_outside_root(
            &call("grep", json!({"pattern": "x"})),
            Some(&ws)
        ));
        assert!(!touches_outside_root(
            &call("list_dir", json!({})),
            Some(&ws)
        ));
        // Other tools are not path tools.
        assert!(!touches_outside_root(
            &call("run_command", json!({"path": "/etc"})),
            Some(&ws)
        ));
    }
}
