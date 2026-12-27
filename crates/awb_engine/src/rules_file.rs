// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

//! Reads find-and-replace rules from a TOML file.

use crate::general_fixes::FixRegistry;
use crate::transform::TransformEngine;
use awb_domain::rules::{Rule, RuleKind, RuleSet};
use serde::Deserialize;
use std::collections::HashSet;

/// The other fixes can damage pages, or do nothing because the engine hides templates
/// from them.
const FIXES: [&str; 3] = [
    "whitespace_cleanup",
    "trailing_whitespace",
    "heading_spacing",
];

/// The engine hides these from rules.
const HIDDEN: [&str; 7] = [
    "{{",
    "<!--",
    "[[file:",
    "[[image:",
    "<ref name",
    "<nowiki>",
    "<gallery>",
];

#[derive(Debug, thiserror::Error)]
pub enum RulesFileError {
    #[error("{0}")]
    Syntax(#[from] toml::de::Error),
    #[error("there are no rules or fixes in it")]
    Empty,
    #[error("\"{0}\" is not a fix that can be used here. Use one of: {list}", list = FIXES.join(", "))]
    UnknownFix(String),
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
    // Pages have no carriage returns, but files from Windows do.
    let file: RulesFile = toml::from_str(&text.replace("\r\n", "\n"))?;
    if file.rules.is_empty() && file.fixes.is_empty() {
        return Err(RulesFileError::Empty);
    }
    if let Some(id) = file.fixes.iter().find(|id| !FIXES.contains(&id.as_str())) {
        return Err(RulesFileError::UnknownFix(id.clone()));
    }

    let mut rules = RuleSet::new();
    for (index, rule) in file.rules.into_iter().enumerate() {
        let mut new = if rule.regex {
            Rule::new_regex(rule.find, rule.replace, rule.ignore_case)
        } else {
            Rule::new_plain(rule.find, rule.replace, !rule.ignore_case)
        };
        check(&new.kind).map_err(|problem| RulesFileError::Rule {
            number: index + 1,
            problem,
        })?;
        new.comment_fragment = rule.comment;
        rules.add(new);
    }
    TransformEngine::new(&rules, FixRegistry::with_defaults(), file.fixes).map_err(|e| {
        let crate::transform::TransformError::InvalidRegex { rule_id, source } = e;
        let index = rules.rules.iter().position(|rule| rule.id == rule_id);
        RulesFileError::Rule {
            number: index.map_or(0, |index| index + 1),
            problem: source.to_string(),
        }
    })
}

/// Refuses rules that are valid but would damage pages or never match.
pub fn check(kind: &RuleKind) -> Result<(), String> {
    let (find, replace, is_regex) = match kind {
        RuleKind::Plain { find, replace, .. } => (find, replace, false),
        RuleKind::Regex {
            pattern,
            replacement,
            ..
        } => (pattern, replacement, true),
    };
    if find.is_empty() {
        return Err("\"find\" is empty".to_string());
    }
    let is_control = |c: char| c.is_control() && c != '\n' && c != '\t';
    if find.contains(is_control) || replace.contains(is_control) {
        // TOML reads "\b" as a backspace.
        return Err("it has a control character. Put patterns in single quotes".to_string());
    }
    let visible = find.replace('\\', "").to_lowercase();
    if let Some(hidden) = HIDDEN.iter().find(|hidden| visible.contains(**hidden)) {
        return Err(format!(
            "\"find\" has \"{hidden}\", but rules do not see such text"
        ));
    }
    if !is_regex {
        return Ok(());
    }
    let regex = regex::Regex::new(find).map_err(|e| e.to_string())?;
    let parsed = regex_syntax::parse(find).map_err(|e| e.to_string())?;
    if parsed.properties().minimum_len().unwrap_or(0) == 0 {
        return Err("\"find\" also matches empty text, so it would match everywhere".to_string());
    }
    let backslash = regex::Regex::new(r"\\[0-9]").expect("valid regex");
    if backslash.is_match(replace) {
        return Err(
            "\"replace\" has a backslash before a number. Write $1 for a group".to_string(),
        );
    }
    // An unknown group is replaced with nothing: "$1st" is the group "1st".
    let group = regex::Regex::new(r"\$(?:\$|\{([^}]*)\}|([0-9A-Za-z_]+))").expect("valid regex");
    for found in group.captures_iter(replace) {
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
    fn test_rules_do_not_change_templates() {
        let citations: String = (0..70).map(|n| format!("{{{{cite {n}}}}} ")).collect();
        for (find, replace) in [("0", "1"), ("50", "60"), ("_", " "), ("N", "n")] {
            let rules = format!("[[rules]]\nfind = '{find}'\nreplace = '{replace}'");
            let plan = apply(&rules, &format!("{find}: {citations}"));
            assert_eq!(plan.new_wikitext, format!("{replace}: {citations}"));
        }
    }

    #[test]
    fn test_windows_line_endings() {
        let rules = "[[rules]]\r\nfind = '''a\r\nb'''\r\nreplace = 'c'\r\n";
        assert_eq!(apply(rules, "a\nb").new_wikitext, "c");
    }

    #[test]
    fn test_rule_that_removes_a_template_is_not_applied() {
        let rules = "[[rules]]\nfind = '<ref>[^<]*</ref>'\nreplace = ''\nregex = true";
        let text = "a<ref>{{cite}}</ref>";
        let plan = apply(rules, text);
        assert_eq!(plan.new_wikitext, text);
        assert!(plan.rules_applied.is_empty());
        assert!(
            plan.warnings
                .iter()
                .any(|w| matches!(w, awb_domain::warnings::Warning::ProtectedText))
        );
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
            ("fixes = [\"other\"]".to_string(), "\"other\" is not a fix"),
            ("fixes = [\"defaultsort_fix\"]".to_string(), "is not a fix"),
            (format!("{good}\nignorecase = true"), "unknown field"),
            ("[[rules]]\nfind = 'a'".to_string(), "missing field"),
            (rule("", "b"), "rule 1: \"find\" is empty"),
            (format!("{good}\n{}", rule("(", "b")), "rule 2: regex parse"),
            (rule("x*", "b"), "matches empty text"),
            (rule(r"\b", "b"), "matches empty text"),
            (rule(r"x*\b", "b"), "matches empty text"),
            (rule(r"\{\{teh", "b"), "do not see such text"),
            (rule(r"\[\[File:a", "b"), "do not see such text"),
            (rule("(a)", r"\1"), "backslash"),
            (
                "[[rules]]\nfind = \"\\bteh\"\nreplace = 'the'".to_string(),
                "control character",
            ),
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
