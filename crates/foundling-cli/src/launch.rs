//! The front door: what `foundling` does before the subcommands.
//!
//! - In a terminal with nothing after it, it shows its short help and how
//!   to open the window instead.
//! - `foundling --gui [options…]` opens the window (`foundling-gui`,
//!   installed beside it) with those options, and gives the terminal back
//!   at once.
//! - Started with nothing after it and no terminal (from a file manager or
//!   a desktop launcher), it opens the window, as if `--gui` were given.
//! - `--cli` keeps it in the terminal whatever happens, for scripts; it is
//!   otherwise ignored.
//!
//! `$FOUNDLING_GUI_PATH` names the window program to run instead of
//! looking for it (development and tests).

use std::ffi::OsString;
use std::io::IsTerminal;
use std::ops::ControlFlow;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use clap::CommandFactory;
use foundling_sys::programs::{self, Program};

/// The line under the short help when `foundling` is run alone in a terminal.
pub const GUI_HINT: &str = "To use the window instead, run `foundling --gui`.";

/// Under the options in `--help`: the switches handled here, before clap.
pub const MODES_HELP: &str = "\
Window or terminal:
  --gui [OPTIONS]  Open Foundling's window instead, with these options (e.g. --demo)
  --cli            Never open the window (for scripts). Started with no command and
                   no terminal, as from a file manager, foundling opens the window";

/// What `foundling` was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Mode {
    /// The subcommands, with these arguments (without the program name).
    Cli(Vec<OsString>),
    /// Open the window with these arguments.
    Gui(Vec<OsString>),
    /// Show the short help and [`GUI_HINT`].
    Welcome,
}

/// Sort out `--gui` and `--cli` (anywhere before a `--`) from the rest of
/// the arguments. `terminal`: whether stdin or stdout is a terminal.
pub fn mode(args: Vec<OsString>, terminal: bool) -> Result<Mode, String> {
    let (mut gui, mut cli) = (false, false);
    let mut rest = Vec::with_capacity(args.len());
    let mut after_dashes = false;
    for a in args {
        if !after_dashes {
            if a == "--gui" {
                gui = true;
                continue;
            }
            if a == "--cli" {
                cli = true;
                continue;
            }
            after_dashes = a == "--";
        }
        rest.push(a);
    }
    match (gui, cli) {
        (true, true) => Err("--gui and --cli can't be used together. \
                             Use --gui to open the window, or --cli to stay in the terminal."
            .into()),
        (true, false) => Ok(Mode::Gui(rest)),
        (false, true) => Ok(Mode::Cli(rest)),
        (false, false) if rest.is_empty() => Ok(if terminal { Mode::Welcome } else { Mode::Gui(rest) }),
        (false, false) => Ok(Mode::Cli(rest)),
    }
}

/// The short help with [`GUI_HINT`] under it.
pub fn welcome(short_help: &str) -> String {
    format!("{}\n\n{GUI_HINT}\n", short_help.trim_end())
}

/// Decide from the real command line. `Continue` has the arguments for the
/// subcommands (program name first); `Break` the exit code when it's done.
pub fn front_door() -> ControlFlow<ExitCode, Vec<OsString>> {
    let mut args = std::env::args_os();
    let program = args.next().unwrap_or_else(|| "foundling".into());
    let terminal = std::io::stdin().is_terminal() || std::io::stdout().is_terminal();
    match mode(args.collect(), terminal) {
        Err(e) => {
            eprintln!("error: {e}");
            ControlFlow::Break(ExitCode::from(2))
        }
        Ok(Mode::Cli(rest)) => ControlFlow::Continue(std::iter::once(program).chain(rest).collect()),
        Ok(Mode::Welcome) => {
            print!("{}", welcome(&crate::Cli::command().render_help().to_string()));
            ControlFlow::Break(ExitCode::SUCCESS)
        }
        Ok(Mode::Gui(rest)) => ControlFlow::Break(open_window(&rest)),
    }
}

/// Start the window with `args` and don't wait for it, except for its
/// `--help`, which is answered at once.
fn open_window(args: &[OsString]) -> ExitCode {
    let gui = match programs::find(Program::Window) {
        Ok(p) => p,
        Err(looked) => {
            eprint!("{}", missing_window(&looked));
            return ExitCode::FAILURE;
        }
    };
    let mut cmd = Command::new(&gui);
    // The terminal goes back to the person; what the window says on stdout
    // and stderr (its --help, problems starting) still shows there.
    cmd.args(args).stdin(Stdio::null());
    #[cfg(unix)]
    {
        // Its own process group: closing the terminal, or Ctrl+C in it,
        // doesn't close the window.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let help = args.iter().any(|a| a == "-h" || a == "--help");
    let result = if help { cmd.status().map(Some) } else { cmd.spawn().map(|_| None) };
    match result {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(status)) => status.code().and_then(|c| u8::try_from(c).ok()).map_or(ExitCode::FAILURE, ExitCode::from),
        Err(e) => {
            eprintln!("error: couldn't start the Foundling window ({}): {e}", gui.display());
            ExitCode::FAILURE
        }
    }
}

/// What to say when the window program isn't there.
fn missing_window(looked: &[std::path::PathBuf]) -> String {
    let places: Vec<String> = looked.iter().map(|p| p.display().to_string()).collect();
    let mut s = String::from("error: Foundling's window isn't installed here, so it can't be opened.\n");
    if !places.is_empty() {
        s += &format!("Looked for: {}\n", places.join(", "));
    }
    s += "\n";
    s += how_to_get_the_window(Path::new("/.flatpak-info").exists());
    s += "\nIf you built Foundling yourself, build the window too (cargo build --release -p foundling-gui) \
          and keep foundling-gui in the same folder as foundling.\n\
          Everything else works here in the terminal: run `foundling --help`.\n";
    s
}

fn how_to_get_the_window(flatpak: bool) -> &'static str {
    if cfg!(windows) {
        "To get it, run the Foundling installer again: it puts the window (foundling.exe) \
         and this command (foundling.com) in the same folder.\n"
    } else if cfg!(target_os = "macos") {
        "To get it, download Foundling for Mac and drag Foundling.app into Applications. \
         This command is inside it, at Foundling.app/Contents/MacOS/foundling.\n"
    } else if flatpak {
        "The Flatpak should include it: reinstall com.amazynk.Foundling.\n"
    } else {
        "To get it, install Foundling from your distribution's packages, or the Flatpak \
         (com.amazynk.Foundling from Flathub). Both include the window.\n"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn alone_in_a_terminal_welcomes_otherwise_opens_the_window() {
        assert_eq!(mode(vec![], true), Ok(Mode::Welcome));
        assert_eq!(mode(vec![], false), Ok(Mode::Gui(vec![])));
        let text = welcome("Usage: foundling <COMMAND>\n\n");
        assert!(text.starts_with("Usage: foundling <COMMAND>\n\nTo use the window instead"), "{text}");
        assert!(text.ends_with("run `foundling --gui`.\n"), "{text}");
    }

    #[test]
    fn real_help_ends_with_the_hint() {
        let text = welcome(&crate::Cli::command().render_help().to_string());
        assert!(text.contains("Commands:") && text.contains("--gui"), "{text}");
        assert!(text.trim_end().ends_with(GUI_HINT), "{text}");
    }

    #[test]
    fn gui_and_cli_flags() {
        assert_eq!(mode(args(&["--gui", "--demo"]), true), Ok(Mode::Gui(args(&["--demo"]))));
        assert_eq!(mode(args(&["--demo", "--gui"]), false), Ok(Mode::Gui(args(&["--demo"]))));
        assert_eq!(mode(args(&["--cli"]), false), Ok(Mode::Cli(vec![])));
        assert_eq!(mode(args(&["--cli", "devices"]), false), Ok(Mode::Cli(args(&["devices"]))));
        assert_eq!(mode(args(&["devices"]), false), Ok(Mode::Cli(args(&["devices"]))));
        assert!(mode(args(&["--gui", "--cli"]), true).is_err());
        assert!(mode(args(&["--cli", "scan", "x", "--gui"]), true).is_err());
        // After `--` they are names, not switches.
        assert_eq!(mode(args(&["scan", "--", "--gui"]), false), Ok(Mode::Cli(args(&["scan", "--", "--gui"]))));
    }

    #[test]
    fn missing_window_says_where_and_how() {
        let s = missing_window(&[std::path::PathBuf::from("/x/foundling-gui")]);
        assert!(s.contains("Looked for: /x/foundling-gui\n"), "{s}");
        assert!(s.contains("To get it") || s.contains("reinstall"), "{s}");
        assert!(s.contains("foundling --help"), "{s}");
    }
}
