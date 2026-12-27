// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

use anyhow::{Context, Result};
use awb_bot::{BotConfig, BotRunner, Checkpoint};
use awb_domain::i18n::{Catalog, Locale, fmt1};
use awb_engine::transform::TransformEngine;
use awb_mw_api::client::MediaWikiClient;
use awb_security::CredentialPort;
use console::style;
use std::path::{Path, PathBuf};
use url::Url;

/// Arguments for the bot run command
pub struct BotRunArgs {
    pub wiki: Url,
    pub profile_path: PathBuf,
    pub pages_path: PathBuf,
    pub rules_path: PathBuf,
    pub max_edits: u32,
    pub allow_large_changes: bool,
    pub ignore_talk_messages: bool,
    pub dry_run: bool,
    pub checkpoint_path: Option<PathBuf>,
    pub auth_profile: String,
    pub skip_no_change: bool,
    pub skip_on_warning: bool,
    pub log_every_n: u32,
    pub locale: Locale,
}

fn mode_label(dry_run: bool, cat: &Catalog) -> console::StyledObject<&'static str> {
    if dry_run {
        style(cat.mode_dry_run).yellow()
    } else {
        style(cat.mode_autonomous).green().bold()
    }
}

/// Loads the saved progress of `job`. Progress of another job is refused, as its
/// pages would be skipped here without having been processed.
fn load_or_create_checkpoint(
    checkpoint_path: Option<&Path>,
    job: &str,
    cat: &Catalog,
) -> Result<Checkpoint> {
    if let Some(path) = checkpoint_path
        && path.exists()
    {
        println!(
            "{}",
            fmt1(
                cat.msg_loading_checkpoint,
                "path",
                &path.display().to_string()
            )
        );
        let checkpoint = Checkpoint::load(path).context(cat.err_load_checkpoint)?;
        if checkpoint.job.as_deref() != Some(job) {
            anyhow::bail!(
                "{} holds the progress of another job ({}), not of {job}. Use a new file.",
                path.display(),
                checkpoint.job.as_deref().unwrap_or("not recorded")
            );
        }
        return Ok(checkpoint);
    }
    let mut checkpoint = Checkpoint::new();
    checkpoint.job = Some(job.to_string());
    Ok(checkpoint)
}

pub async fn run(args: BotRunArgs, cred_store: &dyn CredentialPort) -> Result<()> {
    let cat = args.locale.catalog();
    super::emit_stdout_line(&format!("{}", style(cat.bot_title).bold().cyan()));
    super::emit_stdout_line(&format!("{}: {}", cat.label_wiki, args.wiki));
    super::emit_stdout_line(&format!(
        "{}: {}",
        cat.label_profile,
        args.profile_path.display()
    ));
    super::emit_stdout_line(&format!(
        "{}: {}",
        cat.label_mode,
        mode_label(args.dry_run, cat)
    ));
    super::emit_stdout_line(&format!("{}: {}", cat.label_max_edits, args.max_edits));
    super::emit_stdout_line("");

    // Before signing in, so that a bad file stops the run early.
    let rules = super::load_rules(&args.rules_path).await?;
    let pages: Vec<String> = super::list::read_page_list(&args.pages_path, cat)
        .await?
        .into_iter()
        .map(|title| title.name)
        .collect();

    let (client, password, account) = super::connect_authenticated_client(
        &args.wiki,
        &args.profile_path,
        &args.auth_profile,
        cred_store,
        cat,
    )
    .await?;

    let report_path = PathBuf::from(format!(
        "bot-report-{}.json",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    ));

    execute_bot_run(client, password, account, &args, rules, pages, &report_path).await
}

async fn execute_bot_run<C: MediaWikiClient>(
    client: C,
    password: String,
    account: String,
    args: &BotRunArgs,
    (engine, rules): (TransformEngine, String),
    pages: Vec<String>,
    report_path: &Path,
) -> Result<()> {
    let cat = args.locale.catalog();
    println!(
        "{}",
        fmt1(cat.msg_processing_pages, "count", &pages.len().to_string())
    );
    println!();

    // Configure bot
    let bot_config = BotConfig::new()
        .with_bot_name(account)
        .with_max_edits(args.max_edits)
        .with_skip_large_changes(!args.allow_large_changes)
        .with_stop_on_new_messages(!args.ignore_talk_messages)
        .with_skip_no_change(args.skip_no_change)
        .with_skip_on_warning(args.skip_on_warning)
        .with_log_every_n(args.log_every_n)
        .with_dry_run(args.dry_run);

    // Load or create checkpoint
    let mode = if args.dry_run { "dry run" } else { "edits" };
    let job = format!("{} ({mode}, {rules})", args.wiki);
    let checkpoint = load_or_create_checkpoint(args.checkpoint_path.as_deref(), &job, cat)?;

    // Create and run bot
    if checkpoint.next_index() > 0 {
        println!(
            "{}",
            fmt1(
                cat.msg_resuming_checkpoint,
                "page",
                &(checkpoint.next_index() + 1).to_string()
            )
        );
    }
    let mut bot_runner = BotRunner::with_checkpoint(bot_config, client, engine, pages, checkpoint);

    // Register secrets for redaction in error messages
    bot_runner.add_secret(password);

    let report = match bot_runner.run().await {
        Ok(report) => report,
        Err(e) => {
            eprintln!(
                "{} {}",
                style("✗").red(),
                fmt1(cat.msg_bot_error, "error", &e.to_string())
            );

            // Save checkpoint on error
            if let Some(ref path) = args.checkpoint_path {
                if let Err(e) = bot_runner.save_checkpoint(path) {
                    eprintln!(
                        "{} {}",
                        style("✗").red(),
                        fmt1(cat.msg_failed_save_checkpoint, "error", &e.to_string())
                    );
                } else {
                    println!("{} {}", style("ℹ").cyan(), cat.msg_checkpoint_saved);
                }
            }

            return Err(e.into());
        }
    };

    // Save final checkpoint
    if let Some(ref path) = args.checkpoint_path {
        bot_runner
            .save_checkpoint(path)
            .context(cat.err_save_final_checkpoint)?;
    }

    // Save the JSON report before printing, which fails if the output is closed
    tokio::fs::write(report_path, report.to_json()?)
        .await
        .context(cat.err_save_report)?;

    // Display report
    println!();
    println!("{}", style("═".repeat(60)).dim());
    println!("{}", report.to_summary_localized(args.locale));
    println!("{}", style("═".repeat(60)).dim());

    println!(
        "{}",
        fmt1(
            cat.msg_report_saved,
            "path",
            &report_path.display().to_string()
        )
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_support::{
        TestTempDir, double_space_rule, write_test_profile, write_test_rules,
    };
    use awb_security::InMemoryCredentialStore;

    #[tokio::test]
    async fn test_name_of_rules_changes_with_their_text() {
        let tmp = TestTempDir::new("rules-name");
        let path = write_test_rules(tmp.path());
        let (_, first) = crate::commands::load_rules(&path).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text + "\ncomment = \"x\"").unwrap();
        let (_, second) = crate::commands::load_rules(&path).await.unwrap();
        assert!(first.starts_with("rules.toml "), "{first}");
        assert_ne!(first, second);
    }

    #[test]
    fn test_bot_mode_label() {
        for locale in [Locale::En, Locale::De, Locale::Ja] {
            let cat = locale.catalog();
            assert!(mode_label(true, cat).to_string().contains(cat.mode_dry_run));
            assert!(
                mode_label(false, cat)
                    .to_string()
                    .contains(cat.mode_autonomous)
            );
        }
    }

    #[test]
    fn test_load_or_create_checkpoint() {
        let tmp = TestTempDir::new("bot-ckpt");
        let cat = Locale::De.catalog();

        let fresh =
            load_or_create_checkpoint(None, "job", cat).expect("none yields new checkpoint");
        assert_eq!(fresh.next_index(), 0);

        let missing = tmp.path().join("missing.json");
        let fresh_missing = load_or_create_checkpoint(Some(&missing), "job", cat)
            .expect("nonexistent path yields new checkpoint");
        assert_eq!(fresh_missing.next_index(), 0);

        let saved_path = tmp.path().join("saved.json");
        let mut ckpt = Checkpoint::new();
        ckpt.job = Some("job".to_string());
        ckpt.record_page("Page A".to_string(), true, false, false);
        let serialized = serde_json::to_string_pretty(&ckpt).expect("serialize checkpoint");
        std::fs::write(&saved_path, serialized).expect("write checkpoint");
        let loaded = load_or_create_checkpoint(Some(&saved_path), "job", cat)
            .expect("load saved checkpoint");
        assert_eq!(loaded.next_index(), 1);
        assert!(loaded.is_completed("Page A"));
        let err = load_or_create_checkpoint(Some(&saved_path), "other", cat).unwrap_err();
        assert!(err.to_string().contains("another job (job)"), "{err}");

        let corrupt_path = tmp.path().join("corrupt.json");
        std::fs::write(&corrupt_path, b"{not valid json").expect("write corrupt checkpoint");
        let err = load_or_create_checkpoint(Some(&corrupt_path), "job", cat).unwrap_err();
        assert!(err.to_string().contains(cat.err_load_checkpoint));
    }

    #[tokio::test]
    async fn test_bot_run_missing_profile_and_missing_creds() {
        let tmp = TestTempDir::new("bot-run");
        let wiki = Url::parse("https://en.wikipedia.org/w/api.php").unwrap();

        let store = InMemoryCredentialStore::new();
        let missing = tmp.path().join("missing.toml");
        let pages = tmp.path().join("pages.txt");
        std::fs::write(&pages, "Page\n").expect("write pages file");
        let rules = write_test_rules(tmp.path());
        let args = BotRunArgs {
            wiki: wiki.clone(),
            profile_path: missing,
            pages_path: pages.clone(),
            rules_path: rules.clone(),
            max_edits: 5,
            allow_large_changes: false,
            ignore_talk_messages: false,
            dry_run: true,
            checkpoint_path: None,
            auth_profile: "default".to_string(),
            skip_no_change: true,
            skip_on_warning: false,
            log_every_n: 10,
            locale: Locale::De,
        };
        let err = run(args, &store).await.unwrap_err();
        assert!(
            err.to_string()
                .contains(Locale::De.catalog().err_load_profile)
        );

        let valid = tmp.path().join("profiles.toml");
        write_test_profile(&valid, "bot-main", &wiki);
        let args = BotRunArgs {
            wiki: wiki.clone(),
            profile_path: valid.clone(),
            pages_path: pages.clone(),
            rules_path: rules.clone(),
            max_edits: 25,
            allow_large_changes: false,
            ignore_talk_messages: false,
            dry_run: false,
            checkpoint_path: None,
            auth_profile: "bot-main".to_string(),
            skip_no_change: true,
            skip_on_warning: true,
            log_every_n: 5,
            locale: Locale::Fr,
        };
        let err = run(args, &store).await.unwrap_err();
        assert!(
            err.to_string()
                .contains(Locale::Fr.catalog().err_no_stored_creds)
        );

        // A page list without titles is refused before the credentials are read.
        std::fs::write(&pages, "\n  \n").expect("empty pages file");
        let args = BotRunArgs {
            wiki,
            profile_path: valid,
            pages_path: pages,
            rules_path: rules.clone(),
            max_edits: 25,
            allow_large_changes: false,
            ignore_talk_messages: false,
            dry_run: false,
            checkpoint_path: None,
            auth_profile: "bot-main".to_string(),
            skip_no_change: true,
            skip_on_warning: true,
            log_every_n: 5,
            locale: Locale::En,
        };
        let err = run(args, &store).await.unwrap_err();
        assert!(err.to_string().contains("No page titles in"), "{err}");
    }

    #[tokio::test]
    #[cfg_attr(
        windows,
        ignore = "Checkpoint::save opens parent directory which fails on Windows"
    )]
    async fn test_execute_bot_run_fresh_and_resumed() {
        use crate::commands::test_support::MockMwClient;

        let tmp = TestTempDir::new("bot-exec");
        let wiki = Url::parse("https://en.wikipedia.org/w/api.php").unwrap();
        let ckpt_path = tmp.path().join("checkpoint.json");
        let report_path = tmp.path().join("report.json");

        let mut client = MockMwClient::new();
        client.add_page("Page 1", "Clean text");
        client.add_page("Page 2", "More text");

        let args = BotRunArgs {
            wiki: wiki.clone(),
            profile_path: tmp.path().join("profiles.toml"),
            pages_path: tmp.path().join("pages.txt"),
            rules_path: tmp.path().join("rules.toml"),
            max_edits: 5,
            allow_large_changes: false,
            ignore_talk_messages: false,
            dry_run: true,
            checkpoint_path: Some(ckpt_path.clone()),
            auth_profile: "default".to_string(),
            skip_no_change: true,
            skip_on_warning: false,
            log_every_n: 1,
            locale: Locale::De,
        };

        execute_bot_run(
            client,
            crate::commands::test_support::dummy_credential(),
            "Example bot".to_string(),
            &args,
            (double_space_rule(), "rules".to_string()),
            vec!["Page 1".to_string(), "Page 2".to_string()],
            &report_path,
        )
        .await
        .expect("fresh bot run succeeds");
        assert!(ckpt_path.is_file());
        assert!(report_path.is_file());

        // Second run resumes from the saved checkpoint (next_index > 0)
        let mut client2 = MockMwClient::new();
        client2.add_page("Page 1", "Clean text");
        client2.add_page("Page 2", "More text");
        let report_path2 = tmp.path().join("report2.json");
        execute_bot_run(
            client2,
            crate::commands::test_support::dummy_credential(),
            "Example bot".to_string(),
            &args,
            (double_space_rule(), "rules".to_string()),
            vec!["Page 1".to_string(), "Page 2".to_string()],
            &report_path2,
        )
        .await
        .expect("resumed bot run succeeds");
        assert!(report_path2.is_file());

        // The dry run changed nothing, so its progress must not skip real edits.
        let args = BotRunArgs {
            dry_run: false,
            ..args
        };
        let err = execute_bot_run(
            MockMwClient::new(),
            crate::commands::test_support::dummy_credential(),
            "Example bot".to_string(),
            &args,
            (double_space_rule(), "rules".to_string()),
            vec!["Page 1".to_string()],
            &report_path2,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("another job"), "{err}");

        // Nor must the progress with other rules.
        let args = BotRunArgs {
            dry_run: true,
            ..args
        };
        let err = execute_bot_run(
            MockMwClient::new(),
            crate::commands::test_support::dummy_credential(),
            "Example bot".to_string(),
            &args,
            (double_space_rule(), "other".to_string()),
            vec!["Page 1".to_string()],
            &report_path2,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("another job"), "{err}");
    }
}
