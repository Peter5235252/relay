//! Project instruction files (`AGENTS.md`, `RELAY.md`).
//!
//! At the start of a turn the agent reads these files from the workspace root
//! and its parent directories, up to and including the nearest directory that
//! contains `.git` (when no `.git` is found, only the workspace root is
//! read). The text is capped so a huge file cannot crowd out the conversation.

use std::io::Read;
use std::path::{Path, PathBuf};

/// File names read in each directory, in this order.
pub const INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", "RELAY.md"];
/// Most bytes kept from any one file.
pub const MAX_FILE_BYTES: usize = 16 * 1024;
/// Most bytes kept across all files.
pub const MAX_TOTAL_BYTES: usize = 32 * 1024;

/// Loaded instruction files, rendered for the system prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectInstructions {
    /// Each file under a `### <path>` heading, outermost directory first.
    pub text: String,
    /// The files that contributed, outermost first.
    pub files: Vec<PathBuf>,
}

/// Directories to read: `root` and its parents up to the nearest `.git`
/// directory (inclusive), outermost first.
fn walked_dirs(root: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    for dir in root.ancestors() {
        chain.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            chain.reverse();
            return chain;
        }
    }
    vec![root.to_path_buf()]
}

/// Read one instruction file, skipping symlinks that leave `allowed`.
/// Returns the (possibly truncated) text and whether it was truncated.
fn read_capped(path: &Path, allowed: &[PathBuf], limit: usize) -> Option<(String, bool)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        let target = std::fs::canonicalize(path).ok()?;
        if !allowed.iter().any(|dir| target.starts_with(dir)) {
            return None;
        }
    }
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    let truncated = bytes.len() > limit;
    bytes.truncate(limit);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        // Drop a partial multi-byte character at the cut.
        while text.ends_with('\u{fffd}') {
            text.pop();
        }
    }
    Some((text, truncated))
}

/// Load the project instruction files for a workspace `root`.
pub fn load_project_instructions(root: &Path) -> Option<ProjectInstructions> {
    let dirs = walked_dirs(root);
    let allowed: Vec<PathBuf> = dirs
        .iter()
        .map(|dir| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone()))
        .collect();
    // The budget is spent from the workspace root outward, so the most
    // specific instructions survive when the total cap is reached.
    let mut budget = MAX_TOTAL_BYTES;
    let mut sections: Vec<(PathBuf, String)> = Vec::new();
    for dir in dirs.iter().rev() {
        for name in INSTRUCTION_FILES.iter().rev() {
            let path = dir.join(name);
            if budget == 0 {
                if path.is_file() {
                    sections.push((
                        path,
                        "[skipped: the project instruction size limit was reached]".to_owned(),
                    ));
                }
                continue;
            }
            let Some((text, truncated)) = read_capped(&path, &allowed, MAX_FILE_BYTES.min(budget))
            else {
                continue;
            };
            let text = text.trim().to_owned();
            if text.is_empty() {
                continue;
            }
            budget = budget.saturating_sub(text.len());
            let mut body = text;
            if truncated {
                body.push_str("\n[truncated: this file exceeds the size limit]");
            }
            sections.push((path, body));
        }
    }
    if sections.is_empty() {
        return None;
    }
    sections.reverse();
    let mut text = String::new();
    let mut files = Vec::new();
    for (path, body) in sections {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&format!("### {}\n{}", path.display(), body));
        files.push(path);
    }
    Some(ProjectInstructions { text, files })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn canon(dir: &tempfile::TempDir) -> PathBuf {
        std::fs::canonicalize(dir.path()).unwrap()
    }

    #[test]
    fn no_files_means_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_project_instructions(&canon(&dir)), None);
    }

    #[test]
    fn reads_both_files_from_the_root_only_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = canon(&dir).join("ws");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(canon(&dir).join("AGENTS.md"), "parent rules").unwrap();
        std::fs::write(root.join("AGENTS.md"), "agents rules").unwrap();
        std::fs::write(root.join("RELAY.md"), "relay rules").unwrap();
        let loaded = load_project_instructions(&root).unwrap();
        // The parent is only walked when it (or an ancestor) holds `.git`; a
        // temp dir normally has none, but guard against one that does.
        if !walked_dirs(&root).contains(&canon(&dir)) {
            assert!(!loaded.text.contains("parent rules"));
        }
        assert!(loaded.text.contains("agents rules"));
        assert!(loaded.text.contains("relay rules"));
        assert!(loaded.text.find("agents rules") < loaded.text.find("relay rules"));
    }

    #[test]
    fn walks_parents_up_to_the_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        let top = canon(&dir);
        let repo = top.join("repo");
        let sub = repo.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(top.join("AGENTS.md"), "above the repo").unwrap();
        std::fs::write(repo.join("AGENTS.md"), "repo rules").unwrap();
        std::fs::write(repo.join("a/RELAY.md"), "mid rules").unwrap();
        std::fs::write(sub.join("AGENTS.md"), "leaf rules").unwrap();
        let loaded = load_project_instructions(&sub).unwrap();
        assert!(!loaded.text.contains("above the repo"));
        let order: Vec<usize> = ["repo rules", "mid rules", "leaf rules"]
            .iter()
            .map(|needle| loaded.text.find(needle).unwrap())
            .collect();
        assert!(order[0] < order[1] && order[1] < order[2]);
        assert_eq!(loaded.files.len(), 3);
        assert!(loaded.files[0].starts_with(&repo) && loaded.files[2].starts_with(&sub));
    }

    #[test]
    fn caps_each_file_and_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let top = canon(&dir);
        let repo = top.join("repo");
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(sub.join("AGENTS.md"), "x".repeat(MAX_FILE_BYTES * 2)).unwrap();
        let loaded = load_project_instructions(&sub).unwrap();
        assert!(loaded.text.contains("[truncated"));
        assert!(loaded.text.len() < MAX_FILE_BYTES + 512);

        // Three full files exceed the 32 KiB total; the root keeps its share.
        std::fs::write(sub.join("RELAY.md"), "y".repeat(MAX_FILE_BYTES)).unwrap();
        std::fs::write(repo.join("AGENTS.md"), "z".repeat(MAX_FILE_BYTES)).unwrap();
        let loaded = load_project_instructions(&sub).unwrap();
        assert!(
            loaded.text.len() <= MAX_TOTAL_BYTES + 1024,
            "{}",
            loaded.text.len()
        );
        assert!(loaded.text.contains("skipped") || loaded.text.contains("truncated"));
        assert!(loaded.text.contains('x') && loaded.text.contains('y'));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_outside_the_walked_directories_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let top = canon(&dir);
        let ws = top.join("ws");
        let outside = top.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.md"), "secret").unwrap();
        std::fs::write(ws.join("real.md"), "inside").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.md"), ws.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink(ws.join("real.md"), ws.join("RELAY.md")).unwrap();
        let loaded = load_project_instructions(&ws).unwrap();
        assert!(!loaded.text.contains("secret"));
        assert!(loaded.text.contains("inside"));
    }
}
