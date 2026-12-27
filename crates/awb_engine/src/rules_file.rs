// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

//! Reads find-and-replace rules from a TOML file.

use crate::general_fixes::FixRegistry;
use crate::transform::TransformEngine;
use awb_domain::rules::{Rule, RuleSet};
use serde::Deserialize;
use std::collections::HashSet;

/// The engine hides templates from fixes, so the first would add a second
/// `{{DEFAULTSORT}}` and the other has no effect.
const UNUSABLE_FIXES: [&str; 2] = ["defaultsort_fix", "citation_formatting"];

#[derive(Debug, thiserror::Error)]
pub enum RulesFileError {
    #[error("{0}")]
    Syntax(#[from] toml::de::Error),
    #[error("there are no rules or fixes in it")]
    Empty,
    #[error("unknown fix \"{0}\"")]
    UnknownFix(String),
    #[error("the fix \"{0}\" cannot be used, as it does not see the templates on a page")]
    UnusableFix(String),
    #[error("rule {number}: {problem}")]
    Rule { number: usize, problem: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default)]
    fixes: HashSet<String>,
    #[serde(default)]
    rules: Vec<FileRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRule {
    find: String,
    replace: String,
    #[serde(default)]
    regex: bool,
    #[serde(default)]
    ignore_case: bool,
    /// Goes into the edit summary.
    comment: Option<String>,
}

/// Builds an engine that applies the rules in the file, in their order, and then the
/// general fixes that it names.
pub fn parse(text: &str) -> Result<TransformEngine, RulesFileError> {
    let file: RulesFile = toml::from_str(text)?;
    if file.rules.is_empty() && file.fixes.is_empty() {
        return Err(RulesFileError::Empty);
    }
    let registry = FixRegistry::with_defaults();
    let known = registry.known_ids();
    if let Some(id) = file.fixes.iter().find(|id| !known.contains(id.as_str())) {
        return Err(RulesFileError::UnknownFix(id.clone()));
    }

    if let Some(id) = UNUSABLE_FIXES.iter().find(|id| file.fixes.contains(**id)) {
        return Err(RulesFileError::UnusableFix(id.to_string()));
    }

    let mut rules = RuleSet::new();
    for (index, rule) in file.rules.into_iter().enumerate() {
        check(&rule).map_err(|problem| RulesFileError::Rule {
            number: index + 1,
            problem,
        })?;
        let mut new = if rule.regex {
            Rule::new_regex(rule.find, rule.replace, rule.ignore_case)
        } else {
            Rule::new_plain(rule.find, rule.replace, !rule.ignore_case)
        };
        new.comment_fragment = rule.comment;
        rules.add(new);
    }
    TransformEngine::new(&rules, registry, file.fixes).map_err(|e| {
        let crate::transform::TransformError::InvalidRegex { rule_id, source } = e;
        let index = rules.rules.iter().position(|rule| rule.id == rule_id);
        RulesFileError::Rule {
            number: index.map_or(0, |index| index + 1),
            problem: source.to_string(),
        }
    })
}

/// Refuses rules that are valid but would damage pages.
fn check(rule: &FileRule) -> Result<(), String> {
    if rule.find.is_empty() {
        return Err("\"find\" is empty".to_string());
    }
    if !rule.regex {
        return Ok(());
    }
    let regex = regex::Regex::new(&rule.find).map_err(|e| e.to_string())?;
    if regex.is_match("") {
        return Err("\"find\" also matches empty text, so it would match everywhere".to_string());
    }
    // An unknown group is replaced with nothing: "$1st" is the group "1st".
    let group = regex::Regex::new(r"\$(?:\$|\{([^}]*)\}|([0-9A-Za-z_]+))").expect("valid regex");
    for found in group.captures_iter(&rule.replace) {
        let Some(name) = found.get(1).or_else(|| found.get(2)) else {
            continue; // "$$" is a dollar sign.
        };
        let name = name.as_str();
        let exists = match name.parse::<usize>() {
            Ok(number) => number < regex.captures_len(),
            Err(_) => regex.capture_names().flatten().any(|n| n == name),
        };
        if !exists {
            return Err(format!(
                "\"replace\" uses the group \"{name}\", which \"find\" does not have. \
                 Write ${{1}} if text follows the number, and $$ for a dollar sign."
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use awb_domain::types::*;

    fn apply(rules: &str, wikitext: &str) -> awb_domain::session::EditPlan {
        parse(rules).expect("valid rules").apply(&PageContent {
            page_id: PageId(1),
            title: Title::new(Namespace::MAIN, "Test"),
            revision: RevisionId(1),
            timestamp: chrono::Utc::now(),
            wikitext: wikitext.to_string(),
            size_bytes: wikitext.len() as u64,
            is_redirect: false,
            protection: ProtectionInfo::default(),
            properties: PageProperties::default(),
        })
    }

    #[test]
    fn test_rules_apply_in_order() {
        let plan = apply(
            r#"
            [[rules]]
            find = "teh"
            replace = "the"
            comment = "typo"

            [[rules]]
            find = "THE CAT"
            replace = "a $1 cat"
            ignore_case = true

            [[rules]]
            find = '(\d+)km'
            replace = "${1} km for $$5"
            regex = true
            "#,
            "teh cat ran 5km. Teh end. {{teh}}",
        );
        assert_eq!(
            plan.new_wikitext,
            "a $1 cat ran 5 km for $5. Teh end. {{teh}}"
        );
        assert_eq!(plan.summary, "AWB-RS ([[WP:AWB]]): typo");
    }

    #[test]
    fn test_fixes_run_only_if_named() {
        let text = "teh   \nend";
        let rule = "[[rules]]\nfind = \"teh\"\nreplace = \"the\"";
        assert_eq!(apply(rule, text).new_wikitext, "the   \nend");
        let plan = apply("fixes = [\"trailing_whitespace\"]", text);
        assert_eq!(plan.new_wikitext, "teh\nend");
        assert!(plan.is_cosmetic_only);
    }

    #[test]
    fn test_bad_files_are_refused() {
        let rule = |find: &str, replace: &str| {
            format!("[[rules]]\nfind = '{find}'\nreplace = '{replace}'\nregex = true")
        };
        let good = rule("a", "b");
        for (text, message) in [
            (String::new(), "no rules"),
            ("rules = 1".to_string(), "invalid type"),
            ("fixes = [\"other\"]".to_string(), "unknown fix \"other\""),
            (
                "fixes = [\"defaultsort_fix\"]".to_string(),
                "cannot be used",
            ),
            (format!("{good}\nignorecase = true"), "unknown field"),
            ("[[rules]]\nfind = 'a'".to_string(), "missing field"),
            (rule("", "b"), "rule 1: \"find\" is empty"),
            (format!("{good}\n{}", rule("(", "b")), "rule 2: regex parse"),
            (rule("x*", "b"), "matches empty text"),
            (rule("(a)", "$2"), "group \"2\""),
            (rule("(a)", "$1st"), "group \"1st\""),
            (rule("(a)", "${name}"), "group \"name\""),
        ] {
            let error = parse(&text).err().expect(&text).to_string();
            assert!(error.contains(message), "{text}: {error}");
        }
        for replace in ["$0", "$1", "${1}st", "$$2", "$name", "5 $"] {
            assert!(parse(&rule("(a)(?P<name>b)", replace)).is_ok(), "{replace}");
        }
    }
}
