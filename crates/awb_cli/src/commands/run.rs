// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

use anyhow::{Context, Result};
use awb_domain::i18n::{Catalog, Locale, fmt1, fmt2};
use awb_domain::types::{Namespace, PageContent, Title};
use awb_domain::warnings::Warning;
use awb_engine::bot_policy::{BotPolicyResult, check_bot_allowed};
use awb_engine::diff_engine::to_unified;
use awb_engine::transform::TransformEngine;
use awb_mw_api::client::{EditRequest, MediaWikiClient, edit_timestamp};
use awb_security::CredentialPort;
use chrono::Utc;
use console::style;
use dialoguer::Select;
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use url::Url;

/// Refusals in a row after which batch mode stops, as the reason is then hardly the page.
const MAX_REFUSALS: u32 = 3;

fn mode_label(batch: bool, dry_run: bool, cat: &Catalog) -> console::StyledObject<&'static str> {
    if dry_run {
        style(cat.mode_dry_run).yellow()
    } else if batch {
        style(cat.mode_batch).green()
    } else {
        style(cat.mode_interactive).cyan()
    }
}

/// Arguments for the run command
pub struct RunArgs {
    pub wiki: Url,
    pub profile_path: PathBuf,
    pub pages_path: PathBuf,
    pub rules_path: PathBuf,
    pub batch: bool,
    pub max_edits: u32,
    pub allow_large_changes: bool,
    pub ignore_talk_messages: bool,
    pub dry_run: bool,
    pub auth_profile: String,
    pub locale: Locale,
}

pub async fn run(args: RunArgs, cred_store: &dyn CredentialPort) -> Result<()> {
    let cat = args.locale.catalog();
    super::emit_stdout_line(&format!("{}", style(cat.run_title).bold().cyan()));
    super::emit_stdout_line(&format!("{}: {}", cat.label_wiki, args.wiki));
    super::emit_stdout_line(&format!(
        "{}: {}",
        cat.label_profile,
        args.profile_path.display()
    ));
    super::emit_stdout_line(&format!(
        "{}: {}",
        cat.label_mode,
        mode_label(args.batch, args.dry_run, cat)
    ));
    super::emit_stdout_line("");

    // Before signing in, so that a bad file stops the run early.
    let (engine, _) = super::load_rules(&args.rules_path).await?;
    let titles = super::list::read_page_list(&args.pages_path, cat).await?;

    let (client, _password, account) = super::connect_authenticated_client(
        &args.wiki,
        &args.profile_path,
        &args.auth_profile,
        cred_store,
        cat,
    )
    .await?;

    run_workflow(&client, &args, &engine, &account, &titles, cat).await
}

async fn run_workflow<C: MediaWikiClient>(
    client: &C,
    args: &RunArgs,
    engine: &TransformEngine,
    account: &str,
    titles: &[Title],
    cat: &Catalog,
) -> Result<()> {
    println!();
    println!(
        "{}",
        fmt1(cat.msg_processing_pages, "count", &titles.len().to_string())
    );
    println!();

    let pb = ProgressBar::new(titles.len() as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} {msg}")
            .expect("valid progress template")
            .progress_chars("#>-"),
    );

    let mut saved_count = 0;
    let mut skipped_count = 0;
    let unattended = args.batch && !args.dry_run;
    let mut messages_checked: Option<Instant> = None;
    let mut unconfirmed_count = 0;
    let mut refusals_in_a_row = 0;
    let mut seen = HashSet::new();

    for title in titles {
        if unattended && saved_count + unconfirmed_count >= args.max_edits {
            print_above(
                &pb,
                format!("Stopping: maximum edits reached ({})", args.max_edits),
            );
            break;
        }
        if unattended && refusals_in_a_row >= MAX_REFUSALS {
            print_above(
                &pb,
                format!("Stopping: the wiki refused {MAX_REFUSALS} edits in a row"),
            );
            break;
        }
        // People report problems on the talk page of the account.
        if unattended
            && !args.ignore_talk_messages
            && messages_checked.is_none_or(|at| at.elapsed() >= Duration::from_secs(60))
        {
            if client.has_new_messages().await? {
                print_above(&pb, "Stopping: the account has new talk page messages");
                break;
            }
            messages_checked = Some(Instant::now());
        }

        pb.set_message(title.display.clone());

        // Fetch page
        let page = match client.get_page(title).await {
            Ok(p) => p,
            // Going on to the next page would ask again sooner than allowed.
            Err(e) if e.is_server_delay() => return Err(e.into()),
            Err(e) => {
                print_above(
                    &pb,
                    format!(
                        "  {} {}",
                        style("✗").red(),
                        fmt2(
                            cat.msg_failed_fetch_page,
                            "page",
                            &title.display,
                            "error",
                            &e.to_string()
                        )
                    ),
                );
                skipped_count += 1;
                pb.inc(1);
                continue;
            }
        };

        let excluded = match check_bot_allowed(&page.wikitext, account) {
            _ if page.title.namespace != Namespace::MAIN => Some("not an article".to_string()),
            BotPolicyResult::Denied { reason } => Some(reason),
            _ if page.wikitext.is_empty() => Some("the page has no text".to_string()),
            // A rule could change its target.
            _ if page.is_redirect => Some("the page is a redirect".to_string()),
            // The list can name one page in several ways.
            _ if !seen.insert(page.title.display.clone()) => Some("listed twice".to_string()),
            BotPolicyResult::Allowed => None,
        };
        if let Some(reason) = excluded {
            print_skipped(&pb, title, &reason, cat);
            skipped_count += 1;
            pb.inc(1);
            continue;
        }

        let plan = engine.apply(&page);

        if plan
            .warnings
            .iter()
            .any(|warning| matches!(warning, Warning::ProtectedText))
        {
            let reason = "a rule would change a template or other protected text";
            print_skipped(&pb, title, reason, cat);
            skipped_count += 1;
            pb.inc(1);
            continue;
        }

        if plan.new_wikitext == page.wikitext {
            print_above(
                &pb,
                format!(
                    "  {} {}",
                    style("→").dim(),
                    fmt1(cat.msg_no_changes, "page", &title.display)
                ),
            );
            skipped_count += 1;
            pb.inc(1);
            continue;
        }

        let unified_diff = to_unified(&plan.diff_ops, 3);

        // Show diff
        print_above(
            &pb,
            format!(
                "\n{}",
                style(fmt1(cat.msg_diff_for, "page", &title.display)).bold()
            ),
        );
        print_above(&pb, style("─".repeat(60)).dim().to_string());
        for line in unified_diff.lines().map(visible) {
            if line.starts_with('+') {
                print_above(&pb, style(line).green().to_string());
            } else if line.starts_with('-') {
                print_above(&pb, style(line).red().to_string());
            } else {
                print_above(&pb, line);
            }
        }
        print_above(&pb, style("─".repeat(60)).dim().to_string());

        let unwanted = plan.warnings.iter().find_map(|warning| match warning {
            Warning::LargeChange { added, removed, .. } if !args.allow_large_changes => Some(
                format!("large change: {added} bytes added, {removed} removed"),
            ),
            _ => None,
        });
        let unwanted = unwanted.or_else(|| {
            plan.is_cosmetic_only
                .then(|| "the change is cosmetic only".to_string())
        });
        if args.batch
            && let Some(reason) = unwanted
        {
            print_skipped(&pb, title, &reason, cat);
            skipped_count += 1;
            pb.inc(1);
            continue;
        }

        // Decide action
        let should_save = if args.dry_run {
            print_above(
                &pb,
                format!("  {} {}\n", style("ℹ").cyan(), cat.msg_dry_run_skip),
            );
            false
        } else if args.batch {
            print_above(
                &pb,
                format!("  {} {}\n", style("✓").green(), cat.msg_batch_autosave),
            );
            true
        } else {
            // Interactive mode
            let choices = vec![cat.action_save, cat.action_skip, cat.action_stop];
            let selection = Select::new()
                .with_prompt(cat.prompt_action)
                .items(&choices)
                .default(1)
                .interact()
                .context(cat.err_read_user_input)?;

            match selection {
                0 => true,  // Save
                1 => false, // Skip
                2 => {
                    // Stop
                    print_above(
                        &pb,
                        format!("\n{}", style(cat.msg_stopped_by_user).yellow()),
                    );
                    break;
                }
                _ => false,
            }
        };

        // The answer may have taken a while. The wiki would merge changes to other parts
        // of the page, but then the saved text is not the one that was shown.
        if should_save && !args.batch && !is_current(client, title, &page).await? {
            print_skipped(&pb, title, "the page has changed in the meantime", cat);
            skipped_count += 1;
            pb.inc(1);
            continue;
        }

        if should_save {
            let edit_request = EditRequest {
                title: title.clone(),
                text: plan.new_wikitext,
                summary: plan.summary,
                minor: true,
                bot: true,
                base_revision: page.revision,
                start_timestamp: edit_timestamp(Utc::now()),
                section: None,
            };

            match client.edit_page(&edit_request).await {
                Ok(response) => {
                    print_above(
                        &pb,
                        format!(
                            "  {} {}",
                            style("✓").green().bold(),
                            fmt2(
                                cat.msg_saved_page,
                                "page",
                                &title.display,
                                "rev",
                                &response.new_revid.unwrap_or(0).to_string()
                            )
                        ),
                    );
                    saved_count += 1;
                    refusals_in_a_row = 0;
                }
                Err(e) if e.is_server_delay() || e.is_account_failure() => return Err(e.into()),
                Err(e) => {
                    if e.is_edit_outcome_unknown() {
                        unconfirmed_count += 1;
                    } else if !e.is_page_failure() {
                        refusals_in_a_row += 1;
                    }
                    print_above(
                        &pb,
                        format!(
                            "  {} {}",
                            style("✗").red(),
                            fmt2(
                                cat.msg_failed_save_page,
                                "page",
                                &title.display,
                                "error",
                                &e.to_string()
                            )
                        ),
                    );
                    skipped_count += 1;
                }
            }
        } else {
            print_above(
                &pb,
                format!(
                    "  {} {}\n",
                    style("→").yellow(),
                    fmt1(cat.msg_skipped_page, "page", &title.display)
                ),
            );
            skipped_count += 1;
        }

        pb.inc(1);
    }

    pb.finish_with_message(cat.msg_complete);

    println!();
    println!("{}", style(cat.label_summary).bold().cyan());
    println!(
        "  {}: {}",
        cat.label_saved,
        style(saved_count).green().bold()
    );
    println!("  {}: {}", cat.label_skipped, style(skipped_count).yellow());
    println!();

    Ok(())
}

async fn is_current<C: MediaWikiClient>(
    client: &C,
    title: &Title,
    page: &PageContent,
) -> Result<bool> {
    match client.get_page(title).await {
        Ok(current) => Ok(current.revision == page.revision),
        Err(e) if e.is_server_delay() => Err(e.into()),
        // It was deleted, for example.
        Err(_) => Ok(false),
    }
}

/// Shows characters that could hide a part of a change in a terminal as `\u{..}`.
fn visible(line: &str) -> String {
    let mut shown = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\t' => shown.push(c),
            '\u{ad}'
            | '\u{61c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}' => shown.extend(c.escape_unicode()),
            c if c.is_control() => shown.extend(c.escape_unicode()),
            c => shown.push(c),
        }
    }
    shown
}

/// Prints a line above the progress bar. `ProgressBar::println` prints nothing if the
/// output is a file or a pipe. It panics if nobody reads the output, so that no
/// more edits are made.
fn print_above(pb: &ProgressBar, line: impl std::fmt::Display) {
    pb.suspend(|| {
        console::Term::stdout()
            .write_line(&line.to_string())
            .expect("the output can be written")
    });
}

fn print_skipped(pb: &ProgressBar, title: &Title, reason: &str, cat: &Catalog) {
    print_above(
        pb,
        format!(
            "  {} {} ({reason})",
            style("→").yellow(),
            fmt1(cat.msg_skipped_page, "page", &title.display)
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_support::{
        MockMwClient, TestTempDir, double_space_rule, write_test_profile, write_test_rules,
    };
    use awb_security::InMemoryCredentialStore;

    fn test_args(batch: bool, dry_run: bool) -> RunArgs {
        RunArgs {
            wiki: Url::parse("https://wiki.example/api.php").unwrap(),
            profile_path: PathBuf::new(),
            pages_path: PathBuf::new(),
            rules_path: PathBuf::new(),
            batch,
            max_edits: 25,
            allow_large_changes: false,
            ignore_talk_messages: false,
            dry_run,
            auth_profile: "default".to_string(),
            locale: Locale::En,
        }
    }

    /// Runs in batch mode and returns the number of saved edits.
    async fn batch_edits(client: MockMwClient, args: RunArgs, pages: &[&str]) -> usize {
        let titles: Vec<Title> = pages
            .iter()
            .map(|page| Title::new(Namespace::MAIN, *page))
            .collect();
        let engine = double_space_rule();
        run_workflow(
            &client,
            &args,
            &engine,
            "Example bot",
            &titles,
            Locale::En.catalog(),
        )
        .await
        .expect("batch workflow succeeds");
        client.edits.into_inner()
    }

    #[tokio::test]
    async fn test_batch_skips_pages_that_exclude_bots() {
        for (text, edits) in [
            ("a  b", 1),
            ("{{nobots}} a  b", 0),
            ("{{bots|deny=Example bot}} a  b", 0),
            ("{{bots|deny=Other bot}} a  b", 1),
        ] {
            let mut client = MockMwClient::new();
            client.add_page("Page", text);
            let saved = batch_edits(client, test_args(true, false), &["Page"]).await;
            assert_eq!(saved, edits, "{text}");
        }
    }

    #[tokio::test]
    async fn test_is_current() {
        let mut client = MockMwClient::new();
        client.add_page("Page", "text");
        let title = Title::new(Namespace::MAIN, "Page");
        let mut page = client.get_page(&title).await.unwrap();
        assert!(is_current(&client, &title, &page).await.unwrap());
        page.revision.0 -= 1;
        assert!(!is_current(&client, &title, &page).await.unwrap());
        client.pages.clear();
        assert!(!is_current(&client, &title, &page).await.unwrap());
    }

    #[tokio::test]
    async fn test_batch_stops_after_repeated_refusals() {
        let mut client = MockMwClient::new();
        client.fail_edit = true;
        let pages = ["A", "B", "C", "D", "E"];
        for page in pages {
            client.add_page(page, "a  b");
        }
        let titles = pages.map(|page| Title::new(Namespace::MAIN, page));

        let args = test_args(true, false);
        let engine = double_space_rule();
        run_workflow(
            &client,
            &args,
            &engine,
            "Bot",
            &titles,
            Locale::En.catalog(),
        )
        .await
        .expect("stops without an error");

        assert_eq!(client.edits.into_inner(), 3);
    }

    #[tokio::test]
    async fn test_batch_skips_redirects_and_repeated_pages() {
        let mut client = MockMwClient::new();
        client.add_page("Redirect", "#REDIRECT [[a  b]]");
        client.pages.get_mut("Redirect").unwrap().is_redirect = true;
        client.add_page("Page", "a  b");
        client.add_page("page", "a  b");
        client.pages.get_mut("page").unwrap().title.display = "Page".to_string();
        let pages = ["Redirect", "Page", "page", "Page"];
        let saved = batch_edits(client, test_args(true, false), &pages).await;
        assert_eq!(saved, 1);
    }

    #[test]
    fn test_visible() {
        assert_eq!(visible("-\tGröße 東京 😀"), "-\tGröße 東京 😀");
        assert_eq!(
            visible("a\u{9b}\u{1b}[2K\u{202e}\u{ad}\u{e0041}b"),
            "a\\u{9b}\\u{1b}[2K\\u{202e}\\u{ad}\\u{e0041}b"
        );
    }

    #[tokio::test]
    async fn test_batch_edits_articles_only() {
        let mut client = MockMwClient::new();
        client.add_page("Talk:Page", "a  b");
        client.pages.get_mut("Talk:Page").unwrap().title.namespace = Namespace(1);
        let saved = batch_edits(client, test_args(true, false), &["Talk:Page"]).await;
        assert_eq!(saved, 0);
    }

    #[tokio::test]
    async fn test_batch_limits() {
        let long = "a  ".repeat(600);
        for (max_edits, allow_large_changes, has_messages, ignore_talk_messages, edits) in [
            (25, false, false, false, 2),
            (1, false, false, false, 1),
            (25, true, false, false, 3),
            (25, false, true, false, 0),
            (25, false, true, true, 2),
        ] {
            let mut client = MockMwClient::new();
            client.has_messages = has_messages;
            client.add_page("A", "a  b");
            client.add_page("B", "a  b");
            client.add_page("Long", &long);
            let args = RunArgs {
                max_edits,
                allow_large_changes,
                ignore_talk_messages,
                ..test_args(true, false)
            };
            assert_eq!(batch_edits(client, args, &["A", "B", "Long"]).await, edits);
        }
    }

    #[test]
    fn test_mode_label_variants() {
        for locale in [Locale::En, Locale::De] {
            let cat = locale.catalog();
            assert!(
                mode_label(false, true, cat)
                    .to_string()
                    .contains(cat.mode_dry_run)
            );
            assert!(
                mode_label(true, false, cat)
                    .to_string()
                    .contains(cat.mode_batch)
            );
            assert!(
                mode_label(false, false, cat)
                    .to_string()
                    .contains(cat.mode_interactive)
            );
        }
    }

    #[tokio::test]
    async fn test_batch_skips_cosmetic_changes() {
        let engine = awb_engine::rules_file::parse("fixes = [\"trailing_whitespace\"]").unwrap();
        let mut client = MockMwClient::new();
        client.add_page("Page", "text   \nmore");
        let titles = [Title::new(Namespace::MAIN, "Page")];
        let args = test_args(true, false);
        run_workflow(
            &client,
            &args,
            &engine,
            "Bot",
            &titles,
            Locale::En.catalog(),
        )
        .await
        .expect("batch workflow succeeds");
        assert_eq!(client.edits.into_inner(), 0);
    }

    #[tokio::test]
    async fn test_run_missing_profile_and_missing_creds() {
        let tmp = TestTempDir::new("run");
        let wiki = Url::parse("https://en.wikipedia.org/w/api.php").unwrap();

        let store = InMemoryCredentialStore::new();
        let missing = tmp.path().join("nonexistent.toml");
        let pages = tmp.path().join("pages.txt");
        std::fs::write(&pages, "Page\n").expect("write pages file");
        let rules = write_test_rules(tmp.path());
        for (batch, dry_run, locale) in [
            (false, true, Locale::En),
            (true, false, Locale::De),
            (false, false, Locale::Ja),
        ] {
            let cat = locale.catalog();
            let err = run(
                RunArgs {
                    wiki: wiki.clone(),
                    profile_path: missing.clone(),
                    pages_path: pages.clone(),
                    rules_path: rules.clone(),
                    batch,
                    max_edits: 25,
                    allow_large_changes: false,
                    ignore_talk_messages: false,
                    dry_run,
                    auth_profile: "default".to_string(),
                    locale,
                },
                &store,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains(cat.err_load_profile));
        }

        // Bad rules are refused before the profile is read.
        let bad = tmp.path().join("bad.toml");
        std::fs::write(&bad, "").expect("write rules file");
        let args = RunArgs {
            profile_path: missing,
            pages_path: pages.clone(),
            rules_path: bad,
            ..test_args(true, false)
        };
        let err = run(args, &store).await.unwrap_err();
        assert!(
            err.to_string().contains("Cannot use the rules file"),
            "{err}"
        );

        let valid = tmp.path().join("profiles.toml");
        write_test_profile(&valid, "bot-main", &wiki);
        let cat = Locale::Es.catalog();
        let err = run(
            RunArgs {
                wiki: wiki.clone(),
                profile_path: valid.clone(),
                pages_path: pages.clone(),
                rules_path: rules.clone(),
                batch: false,
                max_edits: 25,
                allow_large_changes: false,
                ignore_talk_messages: false,
                dry_run: true,
                auth_profile: "bot-main".to_string(),
                locale: Locale::Es,
            },
            &store,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(cat.err_no_stored_creds));

        // A page list without titles is refused before the credentials are read.
        std::fs::write(&pages, "\n  \n").expect("empty pages file");
        let err = run(
            RunArgs {
                wiki,
                profile_path: valid,
                pages_path: pages,
                rules_path: rules.clone(),
                batch: true,
                max_edits: 25,
                allow_large_changes: false,
                ignore_talk_messages: false,
                dry_run: false,
                auth_profile: "bot-main".to_string(),
                locale: Locale::En,
            },
            &store,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("No page titles in"), "{err}");
    }

    #[tokio::test]
    async fn test_run_workflow_stops_on_excessive_server_delay() {
        let mut client = MockMwClient::new();
        client.asks_for_long_delay = true;
        let titles = vec![Title::new(Namespace::MAIN, "Page")];

        let err = run_workflow(
            &client,
            &test_args(true, false),
            &double_space_rule(),
            "Example bot",
            &titles,
            Locale::En.catalog(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not retrying"), "{err}");
    }

    #[tokio::test]
    async fn test_run_workflow_dry_run_and_batch_with_mock_client() {
        let mut client = MockMwClient::new();
        client.add_page("Changed", "Line 1\nHello  world\nLine 3");
        client.add_page("Unchanged", "Already clean");

        let titles = vec![
            Title::new(Namespace::MAIN, "Changed"),
            Title::new(Namespace::MAIN, "Unchanged"),
            Title::new(Namespace::MAIN, "Missing"),
        ];

        // Dry-run exercises diff rendering, no-change, fetch error, and dry-run skip
        run_workflow(
            &client,
            &test_args(false, true),
            &double_space_rule(),
            "Example bot",
            &titles,
            Locale::De.catalog(),
        )
        .await
        .expect("dry-run workflow succeeds");

        // Batch mode exercises auto-save success
        run_workflow(
            &client,
            &test_args(true, false),
            &double_space_rule(),
            "Example bot",
            &titles,
            Locale::Ja.catalog(),
        )
        .await
        .expect("batch workflow succeeds");

        // Batch mode with edit failure exercises failed save path
        client.fail_edit = true;
        run_workflow(
            &client,
            &test_args(true, false),
            &double_space_rule(),
            "Example bot",
            &titles,
            Locale::Fr.catalog(),
        )
        .await
        .expect("batch workflow handles edit error");
    }
}
