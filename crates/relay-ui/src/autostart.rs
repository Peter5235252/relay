//! "Start Relay at login": one OS entry per platform that launches the desktop
//! binary with `--hidden`, so Relay comes up in the tray without a window.
//!
//! - Linux: `$XDG_CONFIG_HOME/autostart/io.github.csemanpeter.Relay.desktop`
//!   (falling back to `~/.config`).
//! - macOS: a LaunchAgent, `~/Library/LaunchAgents/io.github.csemanpeter.Relay.plist`.
//! - Windows: the value `Relay` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//!
//! The setting drives the entry: toggling it creates or removes the entry, and
//! Relay re-syncs the entry to the setting on every start (which also keeps the
//! recorded executable path current after an update). Removal only ever deletes
//! a file Relay wrote, recognized by a marker, never one the user made.
//!
//! Every file location is a parameter of the functions below so tests use
//! temporary directories. Nothing here is called from tests with real paths,
//! and the Windows registry code is not compiled into tests at all.

use std::io;
use std::path::Path;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;

/// The flag every login entry passes: start in the tray, no window.
pub(crate) const HIDDEN_FLAG: &str = "--hidden";

/// Also the desktop-entry basename and the launchd label.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
const APP_ID: &str = "io.github.csemanpeter.Relay";

/// Whether this platform can start Relay at login.
pub(crate) fn supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos", windows))
}

/// Make the OS entry match `enabled`.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn sync(enabled: bool) -> io::Result<()> {
    if !enabled {
        return platform::disable();
    }
    let exe = std::env::current_exe()?;
    if is_temporary_path(&exe, &std::env::temp_dir()) {
        tracing::warn!(
            path = %exe.display(),
            "Relay is starting at login from a temporary location; the entry breaks when it is removed"
        );
    }
    platform::enable(&exe)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn sync(_enabled: bool) -> io::Result<()> {
    Ok(())
}

/// Whether `exe` sits in a scratch location that will not survive.
#[cfg(any(test, target_os = "linux", target_os = "macos", windows))]
fn is_temporary_path(exe: &Path, temp_dir: &Path) -> bool {
    exe.starts_with(temp_dir)
        || exe.starts_with("/tmp")
        || exe.starts_with("/var/tmp")
        || exe.starts_with("/private/tmp")
        || exe.starts_with("/var/folders")
}

// MARK: Linux

/// Marks a desktop entry as Relay's own.
#[cfg(any(test, target_os = "linux"))]
const LINUX_MARKER: &str = "X-Relay-Autostart=true";

#[cfg(any(test, target_os = "linux"))]
fn linux_entry_path(config_home: &Path) -> PathBuf {
    config_home
        .join("autostart")
        .join(format!("{APP_ID}.desktop"))
}

/// Quote a program path for a desktop-entry `Exec` line (Desktop Entry
/// Specification, "The Exec key"): reserved characters force double quotes,
/// and inside them `"`, `` ` ``, `$` and `\` take a backslash, which the
/// string-value escaping then doubles. `%` is a field code and doubles.
#[cfg(any(test, target_os = "linux"))]
fn desktop_exec_quote(path: &str) -> String {
    const RESERVED: &str = " \t\n\"'\\><~|&;$*?#()`";
    let mut quoted = String::with_capacity(path.len() + 2);
    for ch in path.chars() {
        match ch {
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(ch);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            other => quoted.push(other),
        }
    }
    if path.chars().any(|ch| RESERVED.contains(ch)) {
        format!("\"{quoted}\"")
    } else {
        quoted
    }
}

/// The autostart desktop entry for `exe`.
#[cfg(any(test, target_os = "linux"))]
fn linux_entry(exe: &Path) -> io::Result<String> {
    let exe = exe.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the Relay executable path is not valid UTF-8",
        )
    })?;
    if exe.contains('\n') || exe.contains('\r') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the Relay executable path contains a line break",
        ));
    }
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Relay\n\
         Comment=One conversation, every frontier model\n\
         Exec={exec} {HIDDEN_FLAG}\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n\
         {LINUX_MARKER}\n",
        exec = desktop_exec_quote(exe),
    ))
}

#[cfg(any(test, target_os = "linux"))]
fn is_ours_linux(contents: &str) -> bool {
    contents.lines().any(|line| line.trim() == LINUX_MARKER)
}

#[cfg(any(test, target_os = "linux"))]
fn linux_enable(config_home: &Path, exe: &Path) -> io::Result<()> {
    let path = linux_entry_path(config_home);
    let entry = linux_entry(exe)?;
    match std::fs::read_to_string(&path) {
        Ok(existing) if existing == entry => return Ok(()),
        Ok(existing) if !is_ours_linux(&existing) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and was not created by Relay", path.display()),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, entry)
}

/// Remove Relay's entry. A file that is not ours stays.
#[cfg(any(test, target_os = "linux"))]
fn linux_disable(config_home: &Path) -> io::Result<()> {
    let path = linux_entry_path(config_home);
    match std::fs::read_to_string(&path) {
        Ok(existing) if is_ours_linux(&existing) => std::fs::remove_file(&path),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

// MARK: macOS

/// Marks a LaunchAgent as Relay's own.
#[cfg(any(test, target_os = "macos"))]
const MACOS_MARKER: &str = "<key>X-Relay-Autostart</key>";

#[cfg(any(test, target_os = "macos"))]
fn macos_plist_path(launch_agents: &Path) -> PathBuf {
    launch_agents.join(format!("{APP_ID}.plist"))
}

#[cfg(any(test, target_os = "macos"))]
fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// The LaunchAgent property list for `exe`.
#[cfg(any(test, target_os = "macos"))]
fn macos_plist(exe: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>{APP_ID}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n\
         \t\t<string>{exe}</string>\n\
         \t\t<string>{HIDDEN_FLAG}</string>\n\
         \t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         \t{MACOS_MARKER}\n\
         \t<true/>\n\
         </dict>\n\
         </plist>\n",
        exe = xml_escape(&exe.to_string_lossy()),
    )
}

#[cfg(any(test, target_os = "macos"))]
fn is_ours_macos(contents: &str) -> bool {
    contents.contains(MACOS_MARKER)
}

#[cfg(any(test, target_os = "macos"))]
fn macos_enable(launch_agents: &Path, exe: &Path) -> io::Result<()> {
    let path = macos_plist_path(launch_agents);
    let plist = macos_plist(exe);
    match std::fs::read_to_string(&path) {
        Ok(existing) if existing == plist => return Ok(()),
        Ok(existing) if !is_ours_macos(&existing) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and was not created by Relay", path.display()),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::create_dir_all(launch_agents)?;
    std::fs::write(&path, plist)
}

#[cfg(any(test, target_os = "macos"))]
fn macos_disable(launch_agents: &Path) -> io::Result<()> {
    let path = macos_plist_path(launch_agents);
    match std::fs::read_to_string(&path) {
        Ok(existing) if is_ours_macos(&existing) => std::fs::remove_file(&path),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

// MARK: Windows

/// The `Run` value: the quoted executable and the flag.
#[cfg(any(test, windows))]
fn windows_run_value(exe: &Path) -> String {
    format!("\"{}\" {HIDDEN_FLAG}", exe.display())
}

// MARK: Real locations

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    fn config_home() -> io::Result<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
            && dir.is_absolute()
        {
            return Ok(dir);
        }
        relay_core::platform::home_dir()
            .map(|home| home.join(".config"))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))
    }

    pub(super) fn enable(exe: &Path) -> io::Result<()> {
        linux_enable(&config_home()?, exe)
    }

    pub(super) fn disable() -> io::Result<()> {
        linux_disable(&config_home()?)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    fn launch_agents() -> io::Result<PathBuf> {
        relay_core::platform::home_dir()
            .map(|home| home.join("Library").join("LaunchAgents"))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))
    }

    pub(super) fn enable(exe: &Path) -> io::Result<()> {
        macos_enable(&launch_agents()?, exe)
    }

    pub(super) fn disable() -> io::Result<()> {
        macos_disable(&launch_agents()?)
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use winreg::enums::KEY_SET_VALUE;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "Relay";

    pub(super) fn enable(exe: &Path) -> io::Result<()> {
        let (key, _) = winreg::HKCU.create_subkey(RUN_KEY)?;
        key.set_value(VALUE_NAME, &windows_run_value(exe))
    }

    pub(super) fn disable() -> io::Result<()> {
        let key = match winreg::HKCU.open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE) {
            Ok(key) => key,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        match key.delete_value(VALUE_NAME) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn exe() -> PathBuf {
        PathBuf::from("/opt/relay/bin/relay")
    }

    #[test]
    fn hidden_flag_is_the_documented_one() {
        assert_eq!(HIDDEN_FLAG, "--hidden");
    }

    #[test]
    fn linux_entry_has_the_login_fields() {
        let entry = linux_entry(&exe()).expect("entry");
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("\nType=Application\n"));
        assert!(entry.contains("\nName=Relay\n"));
        assert!(entry.contains("\nExec=/opt/relay/bin/relay --hidden\n"));
        assert!(entry.contains("\nIcon=io.github.csemanpeter.Relay\n"));
        assert!(entry.contains("\nX-GNOME-Autostart-enabled=true\n"));
        assert!(entry.contains("\nX-Relay-Autostart=true\n"));
        assert!(is_ours_linux(&entry));
    }

    #[test]
    fn exec_quoting_follows_the_desktop_entry_spec() {
        assert_eq!(desktop_exec_quote("/usr/bin/relay"), "/usr/bin/relay");
        assert_eq!(
            desktop_exec_quote("/home/me/My Apps/relay"),
            "\"/home/me/My Apps/relay\""
        );
        assert_eq!(desktop_exec_quote("/a/$b"), "\"/a/\\\\$b\"");
        assert_eq!(desktop_exec_quote("/a/100%"), "/a/100%%");
        assert_eq!(desktop_exec_quote("/a b\\c"), "\"/a b\\\\\\\\c\"");
    }

    #[test]
    fn linux_entry_rejects_a_path_with_a_line_break() {
        assert!(linux_entry(Path::new("/a\n[Desktop Entry]")).is_err());
    }

    #[test]
    fn linux_enable_then_disable_in_a_temp_xdg_dir() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = linux_entry_path(dir.path());
        assert_eq!(
            path,
            dir.path()
                .join("autostart")
                .join("io.github.csemanpeter.Relay.desktop")
        );

        linux_enable(dir.path(), &exe()).expect("enable");
        let written = std::fs::read_to_string(&path).expect("entry written");
        assert_eq!(written, linux_entry(&exe()).expect("entry"));

        // Enabling again is idempotent, and a new executable path replaces ours.
        linux_enable(dir.path(), &exe()).expect("enable again");
        let moved = PathBuf::from("/usr/local/bin/relay");
        linux_enable(dir.path(), &moved).expect("update");
        assert!(
            std::fs::read_to_string(&path)
                .expect("entry")
                .contains("Exec=/usr/local/bin/relay --hidden")
        );

        linux_disable(dir.path()).expect("disable");
        assert!(!path.exists());
        // Disabling when nothing is there is fine.
        linux_disable(dir.path()).expect("disable again");
    }

    #[test]
    fn linux_never_touches_an_entry_that_is_not_ours() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = linux_entry_path(dir.path());
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        let theirs = "[Desktop Entry]\nType=Application\nName=Mine\nExec=relay\n";
        std::fs::write(&path, theirs).expect("write");

        linux_disable(dir.path()).expect("disable leaves it");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), theirs);

        let error = linux_enable(dir.path(), &exe()).expect_err("must not overwrite");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), theirs);
    }

    #[test]
    fn macos_plist_runs_the_binary_hidden_at_load() {
        let plist = macos_plist(&exe());
        assert!(plist.contains("<key>Label</key>\n\t<string>io.github.csemanpeter.Relay</string>"));
        assert!(plist.contains(
            "<array>\n\t\t<string>/opt/relay/bin/relay</string>\n\t\t<string>--hidden</string>\n\t</array>"
        ));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(is_ours_macos(&plist));
    }

    #[test]
    fn macos_plist_escapes_the_path() {
        let plist = macos_plist(Path::new("/Apps/R&D <x>/relay"));
        assert!(plist.contains("<string>/Apps/R&amp;D &lt;x&gt;/relay</string>"));
    }

    #[test]
    fn macos_enable_and_disable_only_touch_our_plist() {
        let dir = tempfile::tempdir().expect("temp dir");
        let agents = dir.path().join("Library").join("LaunchAgents");
        let path = macos_plist_path(&agents);
        assert!(path.ends_with("io.github.csemanpeter.Relay.plist"));

        macos_enable(&agents, &exe()).expect("enable");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            macos_plist(&exe())
        );
        macos_disable(&agents).expect("disable");
        assert!(!path.exists());

        std::fs::create_dir_all(&agents).expect("mkdir");
        std::fs::write(&path, "<plist><dict/></plist>").expect("write");
        macos_disable(&agents).expect("disable leaves it");
        assert!(path.exists());
        assert_eq!(
            macos_enable(&agents, &exe())
                .expect_err("must not overwrite")
                .kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn windows_run_value_quotes_the_path() {
        assert_eq!(
            windows_run_value(Path::new(r"C:\Program Files\Relay\relay.exe")),
            r#""C:\Program Files\Relay\relay.exe" --hidden"#
        );
    }

    #[test]
    fn scratch_locations_are_flagged() {
        let temp = Path::new("/var/tmp/custom");
        assert!(is_temporary_path(Path::new("/tmp/relay"), temp));
        assert!(is_temporary_path(
            Path::new("/var/tmp/custom/x/relay"),
            temp
        ));
        assert!(is_temporary_path(Path::new("/var/folders/ab/relay"), temp));
        assert!(!is_temporary_path(Path::new("/usr/bin/relay"), temp));
        assert!(!is_temporary_path(
            Path::new("/home/me/.cargo/bin/relay"),
            temp
        ));
    }
}
