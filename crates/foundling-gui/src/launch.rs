//! `foundling-gui --cli …`: run the command line (`foundling`, installed
//! beside the window) with the other arguments, wait for it and end with its
//! exit code. `--gui` is accepted and ignored, the mirror of `foundling --gui`.
//!
//! On Windows the window is a GUI program without a console, so the command
//! line started from it gets a console window of its own; in a console,
//! `foundling` (which runs `foundling.com`) is the way. See
//! `packaging/README.md`.

use std::ffi::OsString;
use std::process::Command;

use foundling_sys::programs::{self, Program};

use crate::tr::trf;

/// What the window's own switches ask for.
#[derive(Debug, PartialEq, Eq)]
pub enum Switch {
    /// Run the command line with these arguments.
    Cli(Vec<OsString>),
    /// Open the window; these are its own arguments, `--gui` taken out.
    Window(Vec<OsString>),
}

/// `--cli` and `--gui`, anywhere before `--`. Both together is an error.
pub fn switch(args: Vec<OsString>) -> Result<Switch, &'static str> {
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
        (true, true) => Err("--gui and --cli can't be used together."),
        (_, true) => Ok(Switch::Cli(rest)),
        _ => Ok(Switch::Window(rest)),
    }
}

/// Run `foundling` with `args`, wait, and return its exit code.
pub fn run_cli(args: &[OsString]) -> i32 {
    // Only the error messages here need it; the window isn't made.
    crate::tr::init();
    let cli = match programs::find(Program::CommandLine) {
        Ok(p) => p,
        Err(looked) => {
            let looked: Vec<String> = looked.iter().map(|p| p.display().to_string()).collect();
            eprintln!(
                "{}",
                trf(
                    "Foundling's command-line program (foundling) isn't installed next to this one \
                     (looked for: {places}). Please reinstall Foundling.",
                    &[("places", &looked.join(", "))]
                )
            );
            return 1;
        }
    };
    match Command::new(&cli).args(args).status() {
        // Killed by a signal: no code, so a plain failure.
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!(
                "{}",
                trf(
                    "Foundling's command-line program couldn't be started ({path}): {error}",
                    &[("path", &cli.display().to_string()), ("error", &e.to_string())]
                )
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn switches() {
        assert_eq!(switch(args(&["--demo"])), Ok(Switch::Window(args(&["--demo"]))));
        assert_eq!(switch(args(&["--gui", "--demo"])), Ok(Switch::Window(args(&["--demo"]))));
        assert_eq!(switch(args(&["--cli", "scan", "a.img"])), Ok(Switch::Cli(args(&["scan", "a.img"]))));
        assert_eq!(switch(args(&["--cli"])), Ok(Switch::Cli(vec![])));
        assert!(switch(args(&["--cli", "--gui"])).is_err());
        assert_eq!(switch(args(&["--cli", "scan", "--", "--gui"])), Ok(Switch::Cli(args(&["scan", "--", "--gui"]))));
    }
}
