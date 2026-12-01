//! Content of the empty-conversation welcome screen: what kind of folder the
//! agent is about to work in, and the starter cards that suit it.
//!
//! Everything here is pure (the folder check reads one directory listing) so
//! it can be tested without a window.

use std::path::Path;

use relay_core::AgentMode;

/// Most directory entries looked at when classifying a folder.
const MAX_ENTRIES: usize = 500;

/// Project files that mark a folder as a code project.
const PROJECT_FILES: &[&str] = &[
    ".git",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Gemfile",
    "composer.json",
    "CMakeLists.txt",
    "Makefile",
    "deno.json",
];

/// Suffixes of project files whose names vary.
const PROJECT_SUFFIXES: &[&str] = &[".sln", ".csproj"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FolderKind {
    /// The home directory itself: no particular project.
    Home,
    /// A code project (repository or known project file at the top level).
    Code,
    /// Any other folder, treated as documents and notes.
    #[default]
    Documents,
}

/// Classify `folder` by its top-level entry names only. Never recurses and
/// treats any read error as `Documents`.
pub fn classify(folder: &Path, home: Option<&Path>) -> FolderKind {
    if home.is_some_and(|home| home == folder) {
        return FolderKind::Home;
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return FolderKind::Documents;
    };
    let is_code = entries
        .take(MAX_ENTRIES)
        .filter_map(Result::ok)
        .any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            PROJECT_FILES.contains(&name.as_ref())
                || PROJECT_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        });
    if is_code {
        FolderKind::Code
    } else {
        FolderKind::Documents
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardAction {
    /// Put the prompt in the composer (never sends).
    FillPrompt,
    /// Open the folder picker.
    ChooseFolder,
}

#[derive(Clone, Copy, Debug)]
pub struct Card {
    pub title: &'static str,
    pub detail: &'static str,
    pub prompt: &'static str,
    pub mode: AgentMode,
    pub action: CardAction,
}

const fn card(
    title: &'static str,
    detail: &'static str,
    prompt: &'static str,
    mode: AgentMode,
) -> Card {
    Card {
        title,
        detail,
        prompt,
        mode,
        action: CardAction::FillPrompt,
    }
}

static HOME_CARDS: [Card; 4] = [
    Card {
        title: "Choose a project folder",
        detail: "Point Relay at the work you want help with.",
        prompt: "",
        mode: AgentMode::Plan,
        action: CardAction::ChooseFolder,
    },
    card(
        "Research a topic",
        "Search the web and answer with sources.",
        "Research this topic using web search and give me a clear answer with sources. \
         Don't create any files: ",
        AgentMode::Plan,
    ),
    card(
        "Plan a project",
        "Turn an idea into steps, with questions first.",
        "Help me plan a project. Ask me clarifying questions first, then propose a step-by-step \
         plan. The project: ",
        AgentMode::Plan,
    ),
    card(
        "Organize a folder",
        "Get a proposed structure without moving anything.",
        "Look at the folder I name below and propose a cleaner structure for it. Don't move, \
         rename, or delete anything. The folder: ",
        AgentMode::Plan,
    ),
];

static CODE_CARDS: [Card; 4] = [
    card(
        "Get oriented",
        "Map the project and find where to start.",
        "Give me a tour of this project: its structure, how to build and test it, and where a \
         newcomer should start reading.",
        AgentMode::Plan,
    ),
    card(
        "Review my changes",
        "Check uncommitted changes for bugs.",
        "Run git status and git diff, then review the uncommitted changes in this project for \
         bugs and risky spots. Don't edit anything.",
        AgentMode::Build,
    ),
    card(
        "Fix a failing test",
        "Find a failure and apply a minimal fix.",
        "Run this project's test suite and find a failing test. Explain the cause, apply a \
         minimal fix, and show me the diff.",
        AgentMode::Build,
    ),
    card(
        "Add tests",
        "Cover an under-tested module.",
        "Pick an under-tested module in this project and propose tests for it. Wait for my \
         go-ahead, then write them.",
        AgentMode::Build,
    ),
];

static DOCUMENT_CARDS: [Card; 4] = [
    card(
        "Summarize what's here",
        "Get an overview of this folder's contents.",
        "Look through this folder and summarize what's here: the main topics, the key files, \
         and anything that looks unfinished.",
        AgentMode::Plan,
    ),
    card(
        "Organize these files",
        "Get a proposed structure without moving anything.",
        "Look at the files in this folder and propose a better structure for them. Don't move, \
         rename, or delete anything.",
        AgentMode::Plan,
    ),
    card(
        "Write a report",
        "Draft REPORT.md from the notes here.",
        "Read the notes in this folder and draft a clear report from them as REPORT.md. Ask me \
         before overwriting any existing file.",
        AgentMode::Build,
    ),
    card(
        "Research and save notes",
        "Research a topic and keep the notes.",
        "Research a topic using web search and save your notes to a new markdown file in this \
         folder. The topic: ",
        AgentMode::Build,
    ),
];

pub fn cards(kind: FolderKind) -> &'static [Card] {
    match kind {
        FolderKind::Home => &HOME_CARDS,
        FolderKind::Code => &CODE_CARDS,
        FolderKind::Documents => &DOCUMENT_CARDS,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "relay-welcome-{name}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_folder_is_documents() {
        let dir = temp_dir("empty");
        assert_eq!(classify(&dir, None), FolderKind::Documents);
    }

    #[test]
    fn git_folder_is_code() {
        let dir = temp_dir("git");
        std::fs::create_dir(dir.join(".git")).unwrap();
        assert_eq!(classify(&dir, None), FolderKind::Code);
    }

    #[test]
    fn project_files_are_code() {
        let dir = temp_dir("cargo");
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        assert_eq!(classify(&dir, None), FolderKind::Code);
        let dir = temp_dir("sln");
        std::fs::write(dir.join("App.sln"), "").unwrap();
        assert_eq!(classify(&dir, None), FolderKind::Code);
    }

    #[test]
    fn plain_files_are_documents() {
        let dir = temp_dir("notes");
        std::fs::write(dir.join("notes.md"), "").unwrap();
        assert_eq!(classify(&dir, None), FolderKind::Documents);
    }

    #[test]
    fn home_wins_even_with_project_files() {
        let dir = temp_dir("home");
        std::fs::write(dir.join("Cargo.toml"), "").unwrap();
        assert_eq!(classify(&dir, Some(&dir)), FolderKind::Home);
    }

    #[test]
    fn missing_folder_is_documents() {
        let dir = temp_dir("missing").join("does-not-exist");
        assert_eq!(classify(&dir, None), FolderKind::Documents);
    }

    #[test]
    fn every_kind_has_four_cards() {
        for kind in [FolderKind::Home, FolderKind::Code, FolderKind::Documents] {
            assert_eq!(cards(kind).len(), 4);
        }
    }

    #[test]
    fn home_starts_with_choose_folder() {
        assert_eq!(cards(FolderKind::Home)[0].action, CardAction::ChooseFolder);
        for kind in [FolderKind::Code, FolderKind::Documents] {
            assert!(
                cards(kind)
                    .iter()
                    .all(|card| card.action == CardAction::FillPrompt)
            );
        }
    }

    #[test]
    fn modes_match_what_the_cards_ask_for() {
        let modes = |kind| cards(kind).iter().map(|card| card.mode).collect::<Vec<_>>();
        use AgentMode::{Build, Plan};
        assert_eq!(modes(FolderKind::Home), [Plan, Plan, Plan, Plan]);
        assert_eq!(modes(FolderKind::Code), [Plan, Build, Build, Build]);
        assert_eq!(modes(FolderKind::Documents), [Plan, Plan, Build, Build]);
    }
}
