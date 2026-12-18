use std::io::{self, BufRead, IsTerminal, Write};
use twillom::engine::WorkflowSetupRequired;

pub fn offer(setup: &WorkflowSetupRequired) -> io::Result<bool> {
    let input = io::stdin();
    let output = io::stderr();
    if !input.is_terminal() || !output.is_terminal() {
        return Ok(false);
    }
    confirm(setup, input.lock(), output.lock())
}

fn confirm(
    setup: &WorkflowSetupRequired,
    mut input: impl BufRead,
    mut output: impl Write,
) -> io::Result<bool> {
    writeln!(output, "Linear workflow statuses to create")?;
    for (team, missing) in &setup.0 {
        writeln!(output, "  Team {team}")?;
        for status in &missing.0 {
            writeln!(output, "    {:?} ({})", status.name, status.category)?;
        }
    }
    write!(output, "Create these statuses in Linear? [y/N] ")?;
    output.flush()?;

    let mut answer = String::new();
    input.read_line(&mut answer)?;
    let answer = answer.trim();
    Ok(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use twillom::config::{MissingStatus, MissingStatuses, StatusCategory};

    #[test]
    fn writes_require_an_explicit_yes_to_the_displayed_statuses() {
        let setup = WorkflowSetupRequired(
            [(
                "test-team".to_owned(),
                MissingStatuses(vec![MissingStatus {
                    name: "AI Review".to_owned(),
                    category: StatusCategory::Started,
                }]),
            )]
            .into(),
        );
        for (input, expected) in [
            ("yes\n", true),
            (" Y \n", true),
            ("no\n", false),
            ("\n", false),
            ("", false),
            ("sure\n", false),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                confirm(&setup, input.as_bytes(), &mut output).unwrap(),
                expected
            );
            let prompt = String::from_utf8(output).unwrap();
            assert!(prompt.contains("test-team") && prompt.contains("\"AI Review\" (Started)"));
            assert!(prompt.ends_with("[y/N] "));
        }
    }
}
