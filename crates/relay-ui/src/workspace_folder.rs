//! Which folder a conversation's agent tools work in, and how it is shown.
//!
//! Pure helpers: they take the home directory and an existence check as
//! arguments so they can be tested without touching the filesystem.

use std::path::{Path, PathBuf};

/// Folder for a stored conversation. Conversations created before workspaces
/// existed have none saved and keep working in the home directory.
pub fn effective_folder(saved: Option<&str>, home: Option<&Path>) -> PathBuf {
    match saved.map(str::trim).filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => home.map(Path::to_path_buf).unwrap_or_default(),
    }
}

/// Folder a new, unsaved conversation starts with: the last folder chosen,
/// if it still exists, otherwise the home directory.
pub fn draft_folder(
    last: Option<&str>,
    home: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(path) = last.map(str::trim).filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        if exists(&path) {
            return path;
        }
    }
    home.map(Path::to_path_buf).unwrap_or_default()
}

/// Path text for the composer chip, with the home directory shown as `~`.
pub fn display_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Ok(rest) = path.strip_prefix(home)
    {
        if rest.as_os_str().is_empty() {
            return "~".to_owned();
        }
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

/// Short name for the composer chip: the folder's own name, `~` for the home
/// directory itself, or the whole path when it has no final component.
pub fn folder_basename(path: &Path, home: Option<&Path>) -> String {
    if home == Some(path) {
        return "~".to_owned();
    }
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Error shown when a conversation's folder has been removed or renamed.
pub fn missing_message(path: &Path) -> String {
    format!(
        "Workspace folder {} no longer exists — pick another folder",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/home/ada")
    }

    #[test]
    fn missing_saved_folder_means_home() {
        assert_eq!(effective_folder(None, Some(&home())), home());
        assert_eq!(effective_folder(Some("  "), Some(&home())), home());
    }

    #[test]
    fn saved_folder_is_used_as_is() {
        assert_eq!(
            effective_folder(Some("/srv/app"), Some(&home())),
            PathBuf::from("/srv/app")
        );
    }

    #[test]
    fn draft_uses_last_folder_only_when_it_exists() {
        let exists = |path: &Path| path == Path::new("/srv/app");
        assert_eq!(
            draft_folder(Some("/srv/app"), Some(&home()), exists),
            PathBuf::from("/srv/app")
        );
        assert_eq!(draft_folder(Some("/gone"), Some(&home()), exists), home());
        assert_eq!(draft_folder(None, Some(&home()), exists), home());
    }

    #[test]
    fn basename_is_the_folder_name_with_tilde_for_home() {
        let h = home();
        assert_eq!(folder_basename(&h, Some(&h)), "~");
        assert_eq!(
            folder_basename(Path::new("/home/ada/code/relay"), Some(&h)),
            "relay"
        );
        assert_eq!(folder_basename(Path::new("/"), Some(&h)), "/");
    }

    #[test]
    fn display_shortens_home_to_tilde() {
        let h = home();
        assert_eq!(display_path(&h, Some(&h)), "~");
        assert_eq!(
            display_path(Path::new("/home/ada/code/relay"), Some(&h)),
            "~/code/relay"
        );
        assert_eq!(display_path(Path::new("/srv/app"), Some(&h)), "/srv/app");
        assert_eq!(
            display_path(Path::new("/home/adam/x"), Some(&h)),
            "/home/adam/x"
        );
        assert_eq!(display_path(Path::new("/srv/app"), None), "/srv/app");
    }

    #[test]
    fn missing_message_names_the_folder() {
        assert_eq!(
            missing_message(Path::new("/gone")),
            "Workspace folder /gone no longer exists — pick another folder"
        );
    }
}
