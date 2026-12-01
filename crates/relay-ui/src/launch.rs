//! Command-line flags of the desktop binary.
//!
//! `--daemon` / `--background` mean "headless daemon" and never open a window.
//! `--hidden` is a different thing: a normal windowed Relay that starts in the
//! tray without showing its window (used by "Start Relay at login").

/// What the command line asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Parsed {
    Version,
    Help,
    Run(Flags),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Flags {
    /// Serve the engine over local IPC without a window.
    pub(crate) daemon: bool,
    /// Start in the tray without showing the window.
    pub(crate) hidden: bool,
}

/// Parse the arguments after the program name. `Err` carries the first option
/// that is not recognized.
pub(crate) fn parse<I, S>(args: I) -> Result<Parsed, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut flags = Flags::default();
    for argument in args {
        match argument.as_ref() {
            "--version" | "-V" => return Ok(Parsed::Version),
            "--help" | "-h" => return Ok(Parsed::Help),
            "--daemon" | "--background" => flags.daemon = true,
            crate::autostart::HIDDEN_FLAG => flags.hidden = true,
            other => return Err(other.to_owned()),
        }
    }
    Ok(Parsed::Run(flags))
}

/// What a second launch does when another instance already runs. A normal
/// launch brings the running window up; a `--hidden` launch (the login entry
/// firing while Relay is already open) leaves it alone.
pub(crate) fn second_launch_shows_window(flags: Flags) -> bool {
    !flags.hidden
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Parsed, String> {
        parse(args.iter().copied())
    }

    #[test]
    fn no_arguments_is_a_plain_windowed_launch() {
        assert_eq!(run(&[]), Ok(Parsed::Run(Flags::default())));
    }

    #[test]
    fn hidden_is_recognized_and_is_not_the_daemon() {
        assert_eq!(
            run(&["--hidden"]),
            Ok(Parsed::Run(Flags {
                daemon: false,
                hidden: true
            }))
        );
    }

    #[test]
    fn daemon_flags_stay_distinct_from_hidden() {
        for flag in ["--daemon", "--background"] {
            assert_eq!(
                run(&[flag]),
                Ok(Parsed::Run(Flags {
                    daemon: true,
                    hidden: false
                }))
            );
        }
    }

    #[test]
    fn flags_combine_in_any_order() {
        let both = Ok(Parsed::Run(Flags {
            daemon: true,
            hidden: true,
        }));
        assert_eq!(run(&["--daemon", "--hidden"]), both);
        assert_eq!(run(&["--hidden", "--daemon"]), both);
    }

    #[test]
    fn version_and_help_win() {
        assert_eq!(run(&["--version"]), Ok(Parsed::Version));
        assert_eq!(run(&["-V"]), Ok(Parsed::Version));
        assert_eq!(run(&["--hidden", "--help"]), Ok(Parsed::Help));
        assert_eq!(run(&["-h"]), Ok(Parsed::Help));
    }

    #[test]
    fn unknown_options_are_reported() {
        assert_eq!(run(&["--hide"]), Err("--hide".to_owned()));
        assert_eq!(run(&["--hidden", "--nope"]), Err("--nope".to_owned()));
    }

    #[test]
    fn only_a_normal_second_launch_shows_the_running_window() {
        assert!(second_launch_shows_window(Flags::default()));
        assert!(!second_launch_shows_window(Flags {
            daemon: false,
            hidden: true
        }));
    }
}
