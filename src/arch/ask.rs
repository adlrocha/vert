//! Questions about a repository's architecture (`a` on the Arch tab),
//! answered by the user's coding agent, read-only, in the repository.
//!
//! The agent gets the model as TOML and what the last check found, so it
//! starts from the components and rules instead of rediscovering them.
//! Answers are kept in the explanation cache, by agent, model, what the
//! check found and question, so asking the same thing again costs nothing
//! until one of them changes.

use std::fmt::Write as _;
use std::path::Path;

use super::check::CheckReport;
use super::model::ArchModel;
use crate::explain::{Explainer, agent, fingerprint};
use crate::highlight::sanitize;

/// Bumped whenever the prompt changes, so cached answers to the old one
/// are not reused.
const PROMPT_VERSION: &str = "vert-arch-ask-1";

const INSTRUCTIONS: &str = "You are helping a person understand the architecture of the repository in the current directory. Below is its architecture model (components with the paths they are made of, flows, boundaries, invariants and decisions) and what a mechanical check of the code against it found. You may read files to answer. Do not modify anything.\n\nAnswer the question in plain prose, in a few short paragraphs, naming files as repository-relative paths. Say so when the code and the model disagree.";

/// The prompt for `question` about `model`, given what `report` found,
/// with at most `max_model_bytes` of the model.
#[must_use]
pub fn prompt(
    model: &ArchModel,
    report: &CheckReport,
    question: &str,
    max_model_bytes: usize,
) -> String {
    let mut out = format!("{PROMPT_VERSION}\n\n{INSTRUCTIONS}\n\n# Architecture model\n\n");
    let toml = model.to_toml();
    out.push_str(super::cut_at(&toml, max_model_bytes));
    let _ = write!(
        out,
        "\n\n# What the check found\n\n{} boundary violations, {} drift items.\n",
        report.violations.len(),
        report.drift.len()
    );
    for e in &report.component_edges {
        let _ = writeln!(
            out,
            "- {} depends on {} ({} imports)",
            e.from, e.to, e.count
        );
    }
    let _ = write!(out, "\n# Question\n\n{}\n", question.trim());
    out
}

/// Asks `explainer`'s agent `question` about `model`, running it read-only
/// in `dir`. A cached answer is used when there is one.
///
/// # Errors
/// A message for the user when the agent fails or says nothing.
pub fn ask(
    explainer: &Explainer,
    dir: &Path,
    (model, report): (&ArchModel, &CheckReport),
    question: &str,
    groups: &agent::Groups,
) -> Result<String, String> {
    let prompt = prompt(model, report, question, explainer.max_diff_bytes);
    // The prompt leaves out the model past the budget, so all of it is part
    // of the key too.
    let key = fingerprint([
        &explainer.agent.key(),
        explainer.model.as_deref().unwrap_or_default(),
        &model.to_toml(),
        prompt.as_str(),
    ]);
    if let Some(saved) = explainer.cache.as_ref().and_then(|c| c.get(key)) {
        return Ok(saved);
    }
    let how = agent::Run {
        access: agent::Access::ReadOnly,
        model: explainer.model.as_deref(),
        dir,
        timeout: explainer.timeout,
        groups,
    };
    let out = agent::run(&explainer.agent, how, &prompt).map_err(|e| e.to_string())?;
    let answer = out
        .trim()
        .lines()
        .map(sanitize)
        .collect::<Vec<_>>()
        .join("\n");
    if answer.trim().is_empty() {
        return Err(format!("{} gave no answer", explainer.agent.name()));
    }
    if let Some(cache) = &explainer.cache {
        cache.put(key, &answer);
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::explain::cache::Cache;

    fn explainer(command: &str, cache: Option<Cache>) -> Explainer {
        Explainer {
            agent: agent::Agent::Custom(command.to_owned()),
            model: None,
            timeout: Duration::from_secs(10),
            max_diff_bytes: 1024,
            cache,
        }
    }

    #[test]
    fn the_prompt_carries_the_model_the_findings_and_the_question() {
        let report = CheckReport {
            component_edges: vec![super::super::check::EdgeFact {
                from: "app".to_owned(),
                to: "ui".to_owned(),
                count: 2,
                samples: Vec::new(),
                first: None,
            }],
            ..CheckReport::default()
        };
        let p = prompt(&ArchModel::default(), &report, "  Why? ", 64 * 1024);
        assert!(p.starts_with(PROMPT_VERSION));
        assert!(p.contains("version = 1"));
        assert!(p.contains("- app depends on ui (2 imports)"));
        assert!(p.ends_with("# Question\n\nWhy?\n"));
        // The budget is the agent's, not a constant of its own.
        let tight = prompt(&ArchModel::default(), &report, "Why?", 4);
        assert!(!tight.contains("version = 1"), "{tight}");
    }

    #[test]
    fn answers_are_sanitized_and_cached() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = Cache::new(dir.path().join("cache"));
        let groups = agent::Groups::default();
        let model = ArchModel::default();
        let report = CheckReport::default();
        let first = ask(
            &explainer("printf 'It is \\033[31mlayered\\n'", Some(cache.clone())),
            dir.path(),
            (&model, &report),
            "How?",
            &groups,
        )
        .expect("answer");
        assert!(first.contains("layered") && !first.contains('\u{1b}'));
        // The cache answers now, even though this agent would fail.
        let again = ask(
            &explainer("printf 'It is \\033[31mlayered\\n'", Some(cache)),
            dir.path(),
            (&model, &report),
            "How?",
            &groups,
        );
        assert_eq!(again, Ok(first));
        // A model that differs only past the prompt's budget is another one.
        let runs = dir.path().join("runs");
        let counting = explainer(
            &format!("echo x >> {0}; grep -c x {0}", runs.display()),
            Some(Cache::new(dir.path().join("cache"))),
        );
        let mut long = ArchModel {
            ignore_paths: vec!["x".repeat(2048), "a/**".to_owned()],
            ..ArchModel::default()
        };
        let sent = prompt(&long, &report, "How?", counting.max_diff_bytes);
        let asked = |m: &ArchModel| ask(&counting, dir.path(), (m, &report), "How?", &groups);
        assert_eq!(asked(&long).as_deref(), Ok("1"));
        assert_eq!(asked(&long).as_deref(), Ok("1"), "cached");
        long.ignore_paths[1] = "b/**".to_owned();
        assert_eq!(
            prompt(&long, &report, "How?", counting.max_diff_bytes),
            sent
        );
        assert_eq!(asked(&long).as_deref(), Ok("2"), "asked again");
        let silent = ask(
            &explainer("true", None),
            dir.path(),
            (&model, &report),
            "How?",
            &groups,
        );
        assert!(silent.is_err_and(|e| e.contains("no answer")));
    }
}
