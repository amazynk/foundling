//! Shell completion generation (`completions`) and Unix man page generation
//! (`man`) derived directly from the live `clap::Command` definition.

use std::fmt::Write as _;

use anyhow::Result;
use clap::{Arg, Command, ValueEnum};

/// Supported shells for `foundling completions <SHELL>`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

/// Print shell completion script to stdout.
pub fn completions_cmd(cmd: &Command, shell: Shell) -> Result<()> {
    let text = match shell {
        Shell::Bash => bash(cmd),
        Shell::Zsh => zsh(cmd),
        Shell::Fish => fish(cmd),
        Shell::Powershell => powershell(cmd),
    };
    print!("{text}");
    Ok(())
}

/// Print roff manual page `foundling(1)` to stdout.
pub fn man_cmd(cmd: &Command) -> Result<()> {
    print!("{}", render_man(cmd));
    Ok(())
}

fn opt_flags(arg: &Arg) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(s) = arg.get_short() {
        out.push(format!("-{s}"));
    }
    if let Some(l) = arg.get_long() {
        out.push(format!("--{l}"));
    }
    out
}

fn subcommands(cmd: &Command) -> Vec<&Command> {
    cmd.get_subcommands().filter(|s| !s.is_hide_set()).collect()
}

fn arg_takes_value(arg: &Arg) -> bool {
    arg.get_action().takes_values()
}

fn bash(cmd: &Command) -> String {
    let subs: Vec<String> = subcommands(cmd).into_iter().map(|s| s.get_name().to_string()).collect();
    let global_flags: Vec<String> = cmd
        .get_arguments()
        .filter(|a| !a.is_positional() && !a.is_hide_set())
        .flat_map(opt_flags)
        .chain(["-h".into(), "--help".into(), "-V".into(), "--version".into()])
        .collect();

    let mut out = String::new();
    let _ = writeln!(out, "# bash completion for foundling");
    let _ = writeln!(out, "_foundling() {{");
    let _ = writeln!(out, "    local cur prev sub=\"\" i");
    let _ = writeln!(out, "    COMPREPLY=()");
    let _ = writeln!(out, "    cur=\"${{COMP_WORDS[COMP_CWORD]}}\"");
    let _ = writeln!(out, "    prev=\"${{COMP_WORDS[COMP_CWORD-1]:-}}\"");
    let _ = writeln!(out, "    for ((i=1; i<COMP_CWORD; i++)); do");
    let _ = writeln!(out, "        case \"${{COMP_WORDS[i]}}\" in");
    let _ = writeln!(out, "            {}) sub=\"${{COMP_WORDS[i]}}\"; break ;;", subs.join("|"));
    let _ = writeln!(out, "        esac");
    let _ = writeln!(out, "    done");
    let _ = writeln!(out, "    if [[ -z \"$sub\" ]]; then");
    let _ = writeln!(out, "        if [[ \"$cur\" == -* ]]; then");
    let _ =
        writeln!(out, "            COMPREPLY=( $(compgen -W \"{} --gui --cli\" -- \"$cur\") )", global_flags.join(" "));
    let _ = writeln!(out, "        else");
    let _ = writeln!(out, "            COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") )", subs.join(" "));
    let _ = writeln!(out, "        fi");
    let _ = writeln!(out, "        return 0");
    let _ = writeln!(out, "    fi");
    let _ = writeln!(out, "    case \"$sub\" in");
    for s in subcommands(cmd) {
        let opts: Vec<String> = s
            .get_arguments()
            .filter(|a| !a.is_positional() && !a.is_hide_set())
            .flat_map(opt_flags)
            .chain(global_flags.iter().cloned())
            .chain(["-h".into(), "--help".into()])
            .collect();
        let _ = writeln!(out, "        {})", s.get_name());
        if s.get_name() == "completions" {
            let _ = writeln!(
                out,
                "            if [[ \"$cur\" != -* ]]; then COMPREPLY=( $(compgen -W \"bash zsh fish powershell\" -- \"$cur\") ); return 0; fi"
            );
        }
        let _ = writeln!(out, "            if [[ \"$cur\" == -* ]]; then");
        let _ = writeln!(out, "                COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") )", opts.join(" "));
        let _ = writeln!(out, "            else");
        let _ = writeln!(out, "                COMPREPLY=( $(compgen -f -- \"$cur\") )");
        let _ = writeln!(out, "            fi ;;");
    }
    let _ = writeln!(out, "    esac");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "complete -F _foundling foundling");
    out
}

fn zsh(cmd: &Command) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "#compdef foundling\n");
    let _ = writeln!(out, "_foundling() {{");
    let _ = writeln!(out, "    local -a commands");
    let _ = writeln!(out, "    commands=(");
    for s in subcommands(cmd) {
        let about = s.get_about().map(|a| a.to_string()).unwrap_or_default().replace('\'', "'\\''");
        let _ = writeln!(out, "        '{}:{about}'", s.get_name());
    }
    let _ = writeln!(out, "    )");
    let _ = writeln!(out, "    _arguments -C \\");
    let _ = writeln!(out, "        '(-v --verbose)'{{-v,--verbose}}'[Verbose diagnostic output]' \\");
    let _ = writeln!(out, "        '(-q --quiet)'{{-q,--quiet}}'[Suppress stderr progress output]' \\");
    let _ = writeln!(out, "        '--log-file[Write logs to file]:file:_files' \\");
    let _ = writeln!(out, "        '(--cli)--gui[Open the graphical app]' \\");
    let _ = writeln!(out, "        '(--gui)--cli[Force command-line mode]' \\");
    let _ = writeln!(out, "        '1:command:->cmd' \\");
    let _ = writeln!(out, "        '*::arg:->args'");
    let _ = writeln!(out, "    case \"$state\" in");
    let _ = writeln!(out, "        cmd) _describe -t commands 'foundling commands' commands ;;");
    let _ = writeln!(out, "        args) case \"$line[1]\" in");
    for s in subcommands(cmd) {
        let _ = writeln!(out, "            {}) _arguments \\", s.get_name());
        let _ = writeln!(out, "                '(-v --verbose)'{{-v,--verbose}}'[Verbose diagnostic output]' \\");
        let _ = writeln!(out, "                '(-q --quiet)'{{-q,--quiet}}'[Suppress stderr progress output]' \\");
        let _ = writeln!(out, "                '--log-file[Write logs to file]:file:_files' \\");
        for a in s.get_arguments().filter(|a| !a.is_positional() && !a.is_hide_set()) {
            let help = a.get_help().map(|h| h.to_string()).unwrap_or_default().replace(['\'', '[', ']'], " ");
            let vals = if arg_takes_value(a) { ":value:_files" } else { "" };
            let flags = opt_flags(a);
            if flags.len() > 1 {
                let list = flags.join(",");
                let excl = flags.join(" ");
                let _ = writeln!(out, "                '({excl})'{{{list}}}'[{help}]{vals}' \\");
            } else if let Some(l) = a.get_long() {
                let _ = writeln!(out, "                '--{l}[{help}]{vals}' \\");
            } else if let Some(ch) = a.get_short() {
                let _ = writeln!(out, "                '-{ch}[{help}]{vals}' \\");
            }
        }
        if s.get_name() == "completions" {
            let _ = writeln!(out, "                '1:shell:(bash zsh fish powershell)' && return 0 ;;");
        } else {
            let _ = writeln!(out, "                '*:path:_files' && return 0 ;;");
        }
    }
    let _ = writeln!(out, "        esac ;;");
    let _ = writeln!(out, "    esac");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "_foundling \"$@\"");
    out
}

fn fish(cmd: &Command) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# fish completion for foundling");
    let _ = writeln!(out, "complete -c foundling -f");
    for name in ["scan", "recover", "info", "health", "image", "repair-video"] {
        let _ = writeln!(out, "complete -c foundling -n '__fish_seen_subcommand_from {name}' -F");
    }
    for s in subcommands(cmd) {
        let name = s.get_name();
        let about = s.get_about().map(|a| a.to_string()).unwrap_or_default().replace('\'', "\\'");
        let _ = writeln!(out, "complete -c foundling -n '__fish_use_subcommand' -a {name} -d '{about}'");
        for a in s.get_arguments().filter(|a| !a.is_positional() && !a.is_hide_set()) {
            let mut line = format!("complete -c foundling -n '__fish_seen_subcommand_from {name}'");
            if let Some(ch) = a.get_short() {
                let _ = write!(line, " -s {ch}");
            }
            if let Some(l) = a.get_long() {
                let _ = write!(line, " -l {l}");
            }
            if arg_takes_value(a) {
                line.push_str(" -r");
            }
            if let Some(h) = a.get_help() {
                let desc = h.to_string().replace('\'', "\\'");
                let _ = write!(line, " -d '{desc}'");
            }
            let _ = writeln!(out, "{line}");
        }
    }
    let _ = writeln!(
        out,
        "complete -c foundling -n '__fish_seen_subcommand_from completions' -a 'bash zsh fish powershell'"
    );
    out
}

fn powershell(cmd: &Command) -> String {
    let subs: Vec<String> = subcommands(cmd).into_iter().map(|s| format!("'{}'", s.get_name())).collect();
    let mut out = String::new();
    let _ = writeln!(out, "# PowerShell completion for foundling");
    let _ = writeln!(out, "Register-ArgumentCompleter -Native -CommandName foundling -ScriptBlock {{");
    let _ = writeln!(out, "    param($wordToComplete, $commandAst, $cursorPosition)");
    let _ = writeln!(out, "    $tokens = $commandAst.CommandElements | ForEach-Object {{ $_.Extent.Text }}");
    let _ = writeln!(out, "    $subs = @({})", subs.join(", "));
    let _ = writeln!(out, "    $sub = $null");
    let _ = writeln!(out, "    $skipNext = $false");
    let _ = writeln!(out, "    for ($i = 1; $i -lt $tokens.Count; $i++) {{");
    let _ = writeln!(out, "        $tok = $tokens[$i]");
    let _ = writeln!(out, "        if ($skipNext) {{ $skipNext = $false; continue }}");
    let _ = writeln!(out, "        if ($tok -eq '--log-file') {{ $skipNext = $true; continue }}");
    let _ = writeln!(out, "        if ($tok.StartsWith('-')) {{ continue }}");
    let _ = writeln!(out, "        if ($subs -contains $tok) {{ $sub = $tok; break }}");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "    if (-not $sub -or ($sub -eq $wordToComplete -and $tokens[-1] -eq $wordToComplete)) {{");
    let _ = writeln!(
        out,
        "        $subs | Where-Object {{ $_ -like \"$wordToComplete*\" }} | ForEach-Object {{ [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }}"
    );
    let _ = writeln!(out, "        return");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "    switch ($sub) {{");
    for s in subcommands(cmd) {
        let opts: Vec<String> = s
            .get_arguments()
            .filter(|a| !a.is_positional() && !a.is_hide_set())
            .flat_map(opt_flags)
            .map(|o| format!("'{o}'"))
            .collect();
        let _ = writeln!(
            out,
            "        '{}' {{ @({}) | Where-Object {{ $_ -like \"$wordToComplete*\" }} | ForEach-Object {{ [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterName', $_) }} }}",
            s.get_name(),
            opts.join(", ")
        );
    }
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");
    out
}

fn roff_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('-', "\\-")
}

/// Render a Unix roff man page for `foundling(1)`.
pub fn render_man(cmd: &Command) -> String {
    let ver = cmd.get_version().unwrap_or("0.1.0");
    let mut out = String::new();
    let _ = writeln!(out, ".TH FOUNDLING 1 \"2026\" \"Foundling {ver}\" \"User Commands\"");
    let _ = writeln!(out, ".SH NAME");
    let _ = writeln!(out, "foundling \\- Find and recover lost files without ever writing to the source");
    let _ = writeln!(out, ".SH SYNOPSIS");
    let _ = writeln!(out, ".B foundling\n.RI [ GLOBAL\\ OPTIONS ]\n.I COMMAND\n.RI [ ARGS ]");
    let _ = writeln!(out, ".br");
    let _ = writeln!(out, ".B foundling\n.B \\-\\-gui\n.RI [ GUI\\ OPTIONS ]");
    let _ = writeln!(out, ".SH DESCRIPTION");
    let _ = writeln!(
        out,
        "Foundling is a read-only data recovery tool for memory cards, USB sticks, external/internal drives, \
         multi-disk NAS/RAID image folders, and virtual machine disks (VHD, VHDX, VMDK, QCOW2, VDI, E01, DMG). \
         Source drives are never written to, and recovery refuses to write onto the physical disk being recovered."
    );
    let _ = writeln!(out, ".SH GLOBAL OPTIONS");
    for a in cmd.get_arguments().filter(|a| !a.is_positional() && !a.is_hide_set()) {
        let flags = opt_flags(a).into_iter().map(|f| roff_escape(&f)).collect::<Vec<_>>().join(", ");
        let help = roff_escape(&a.get_help().map(|h| h.to_string()).unwrap_or_default());
        let _ = writeln!(out, ".TP\n.B {flags}\n{help}");
    }
    let _ = writeln!(out, ".SH COMMANDS");
    for s in subcommands(cmd) {
        let name = roff_escape(s.get_name());
        let about = roff_escape(&s.get_about().map(|a| a.to_string()).unwrap_or_default());
        let _ = writeln!(out, ".SS {name}");
        let _ = writeln!(out, "{about}");
        for a in s.get_arguments().filter(|a| !a.is_hide_set()) {
            let label = if a.is_positional() {
                a.get_id().as_str().to_ascii_uppercase()
            } else {
                opt_flags(a).into_iter().map(|f| roff_escape(&f)).collect::<Vec<_>>().join(", ")
            };
            let help = roff_escape(&a.get_help().map(|h| h.to_string()).unwrap_or_default());
            if !label.is_empty() {
                let _ = writeln!(out, ".TP\n.B {label}\n{help}");
            }
        }
    }
    let _ = writeln!(out, ".SH ENVIRONMENT");
    let _ = writeln!(
        out,
        ".TP\n.B FOUNDLING_KEY\nBitLocker, LUKS, VeraCrypt/TrueCrypt, or APFS FileVault passphrase for unattended unlocking."
    );
    let _ =
        writeln!(out, ".TP\n.B FOUNDLING_GUI_PATH\nOverride path to the desktop window binary for \\fB\\-\\-gui\\fR.");
    let _ = writeln!(out, ".SH EXAMPLES");
    let _ = writeln!(
        out,
        ".nf\nfoundling devices\nfoundling info /dev/sdb\nfoundling scan card.img --save-scan card.scan.json\nfoundling recover card.img --from-scan card.scan.json --only jpg,cr3 --only-intact -o /mnt/backup\n.fi"
    );
    let _ = writeln!(out, ".SH LICENSE\nGPL\\-3.0\\-or\\-later");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn generates_nonempty_completions_and_man() {
        let cmd = crate::Cli::command();
        assert!(bash(&cmd).contains("_foundling"));
        assert!(zsh(&cmd).contains("#compdef foundling"));
        assert!(fish(&cmd).contains("complete -c foundling"));
        assert!(powershell(&cmd).contains("Register-ArgumentCompleter"));
        let m = render_man(&cmd);
        assert!(m.contains(".TH FOUNDLING 1"));
        assert!(m.contains(".SS recover"));
    }
}
