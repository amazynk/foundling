//! Ask what happened before scanning. The questions and the plan come from
//! `foundling_engine::triage`, so the GUI asks the same things.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::Result;
use clap::ValueEnum;
use foundling_engine::triage::{
    Answer, Carving, FormatKind, Happened, Media, MediaFacts, Outlook, Plan, Question, Situation, Symptom, UsedSince,
};

#[derive(clap::Args, Debug, Default)]
pub struct IntakeArgs {
    /// What happened. Answers that question in advance.
    #[arg(long, value_enum)]
    pub what: Option<WhatArg>,
    /// What kind of storage it is.
    #[arg(long, value_enum)]
    pub media: Option<MediaArg>,
    /// How long the format took (quick = seconds, full = minutes or more).
    #[arg(long = "format-took", value_enum)]
    pub format_took: Option<FormatArg>,
    /// Whether it was used after the loss.
    #[arg(long, value_enum)]
    pub used_since: Option<UsedArg>,
    /// For a drive that isn't working: what it does.
    #[arg(long, value_enum)]
    pub symptom: Option<SymptomArg>,
    /// Don't ask questions. Plan from the flags given and from what the device reports.
    #[arg(long)]
    pub no_questions: bool,
    /// Scan even when the plan says to stop (e.g. a drive making noises).
    #[arg(long)]
    pub anyway: bool,
    /// Always search by content (carving), even if the plan says it isn't needed.
    #[arg(long, conflicts_with = "no_carve")]
    pub carve: bool,
    /// Never search by content.
    #[arg(long)]
    pub no_carve: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum WhatArg {
    Deleted,
    Formatted,
    AsksToFormat,
    NotWorking,
    Unknown,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MediaArg {
    Card,
    UsbStick,
    ExternalHdd,
    ExternalSsd,
    InternalHdd,
    InternalSsd,
    Phone,
    Unknown,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FormatArg {
    Quick,
    Full,
    Unknown,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum UsedArg {
    No,
    Little,
    Lot,
    Unknown,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SymptomArg {
    Noises,
    NotDetected,
    Slow,
    Unknown,
}

impl IntakeArgs {
    fn apply(&self, s: &mut Situation) {
        if let Some(w) = self.what {
            s.answer(Answer::Happened(match w {
                WhatArg::Deleted => Happened::Deleted,
                WhatArg::Formatted => Happened::Formatted,
                WhatArg::AsksToFormat => Happened::AsksToFormat,
                WhatArg::NotWorking => Happened::NotWorking,
                WhatArg::Unknown => Happened::Unknown,
            }));
        }
        if let Some(m) = self.media {
            s.answer(Answer::Media(match m {
                MediaArg::Card => Media::MemoryCard,
                MediaArg::UsbStick => Media::UsbStick,
                MediaArg::ExternalHdd => Media::ExternalHdd,
                MediaArg::ExternalSsd => Media::ExternalSsd,
                MediaArg::InternalHdd => Media::InternalHdd,
                MediaArg::InternalSsd => Media::InternalSsd,
                MediaArg::Phone => Media::PhoneInternal,
                MediaArg::Unknown => Media::Unknown,
            }));
        }
        if let Some(f) = self.format_took {
            s.answer(Answer::FormatKind(match f {
                FormatArg::Quick => FormatKind::Quick,
                FormatArg::Full => FormatKind::Full,
                FormatArg::Unknown => FormatKind::Unknown,
            }));
        }
        if let Some(u) = self.used_since {
            s.answer(Answer::UsedSince(match u {
                UsedArg::No => UsedSince::No,
                UsedArg::Little => UsedSince::ALittle,
                UsedArg::Lot => UsedSince::ALot,
                UsedArg::Unknown => UsedSince::Unknown,
            }));
        }
        if let Some(y) = self.symptom {
            s.answer(Answer::Symptom(match y {
                SymptomArg::Noises => Symptom::Noises,
                SymptomArg::NotDetected => Symptom::NotDetected,
                SymptomArg::Slow => Symptom::SlowOrErrors,
                SymptomArg::Unknown => Symptom::Unknown,
            }));
        }
    }

    /// Whether to carve, given the plan and the override flags.
    pub fn carving(&self, plan: &Plan) -> bool {
        if self.carve {
            true
        } else if self.no_carve {
            false
        } else {
            plan.carving >= Carving::Recommended
        }
    }
}

/// Whether we can talk to a person.
pub fn interactive(args: &IntakeArgs) -> bool {
    !args.no_questions
        && !crate::logging::is_quiet()
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
}

/// Build the situation from flags, device facts and (if possible) questions.
pub fn gather(args: &IntakeArgs, facts: &MediaFacts, detected: Option<&str>) -> Result<Situation> {
    let mut s = Situation::default();
    args.apply(&mut s);
    if s.media.is_none()
        && let Some(m) = facts.guess_media()
    {
        s.answer(Answer::Media(m));
        if let Some(d) = detected
            && !crate::logging::is_quiet()
        {
            eprintln!("Detected: {d}");
        }
    }
    if !interactive(args) {
        return Ok(s);
    }
    eprintln!("A few quick questions, so Foundling searches the right way.\n");
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(q) = s.next_question() {
        let a = ask(&q, &mut || lines.next().and_then(Result::ok));
        s.answer(a);
        eprintln!();
    }
    Ok(s)
}

/// Show one question and read the choice. Empty input or EOF picks the last
/// ("not sure") option.
fn ask(q: &Question, read: &mut dyn FnMut() -> Option<String>) -> Answer {
    let fallback = q.options.last().map(|o| o.0).unwrap_or(Answer::Happened(Happened::Unknown));
    eprintln!("{}", q.prompt);
    if let Some(h) = q.help {
        eprintln!("  ({h})");
    }
    for (i, (_, label)) in q.options.iter().enumerate() {
        eprintln!("  {}) {label}", i + 1);
    }
    for _ in 0..5 {
        eprint!("Choose 1-{} [{}]: ", q.options.len(), q.options.len());
        let _ = std::io::stderr().flush();
        let Some(line) = read() else { return fallback };
        let line = line.trim();
        if line.is_empty() {
            return fallback;
        }
        match line.parse::<usize>() {
            Ok(n) if (1..=q.options.len()).contains(&n) => return q.options[n - 1].0,
            _ => eprintln!("Please type a number from the list."),
        }
    }
    fallback
}

pub fn print_plan(plan: &Plan, carving: bool) {
    if crate::logging::is_quiet() {
        return;
    }
    let headline = match plan.outlook {
        Outlook::Good => "Good chances.",
        Outlook::Fair => "Fair chances.",
        Outlook::Poor => "Low chances, but worth a try.",
        Outlook::StopAndGetHelp => "Stop here.",
    };
    eprintln!("{headline} {}", plan.summary);
    for a in &plan.advice {
        eprintln!("  • {a}");
    }
    if plan.proceed {
        let mut steps = vec!["read the filesystem, including deleted entries"];
        if plan.scan.orphan_scan {
            steps.push("look for folders lost in a format");
        }
        if carving {
            steps.push("search the free space for files by their content");
        }
        eprintln!("Foundling will {}.", join_and(&steps));
        if plan.carving == Carving::Required && !carving {
            eprintln!(
                "  note: searching by content was turned off, but it's the main way to find files in this situation."
            );
        }
    }
    eprintln!();
}

fn join_and(v: &[&str]) -> String {
    match v {
        [] => String::new(),
        [a] => (*a).to_string(),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_handles_bad_and_empty_input() {
        let q = Situation::default().next_question().expect("first question");
        let mut inputs = vec!["banana".to_string(), "99".to_string(), "2".to_string()].into_iter();
        assert_eq!(ask(&q, &mut || inputs.next()), Answer::Media(Media::UsbStick));
        let mut empty = vec![String::new()].into_iter();
        assert_eq!(ask(&q, &mut || empty.next()), Answer::Media(Media::Unknown));
        assert_eq!(ask(&q, &mut || None), Answer::Media(Media::Unknown));

        let mut s = Situation::default();
        s.answer(Answer::Media(Media::ExternalHdd));
        s.answer(Answer::Happened(Happened::NotWorking));
        let sym = s.next_question().expect("symptom question");
        let mut empty_sym = vec![String::new()].into_iter();
        assert_eq!(ask(&sym, &mut || empty_sym.next()), Answer::Symptom(Symptom::Unknown));
    }

    #[test]
    fn joins() {
        assert_eq!(join_and(&["a", "b", "c"]), "a, b, and c");
    }
}
