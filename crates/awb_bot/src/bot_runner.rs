// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

use crate::checkpoint::Checkpoint;
use crate::config::BotConfig;
use crate::report::{BotReport, PageAction, PageResult};
use awb_domain::session::EditPlan;
use awb_domain::types::{Namespace, PageContent, Title};
use awb_domain::warnings::Warning;
use awb_engine::transform::TransformEngine;
use awb_mw_api::client::{EditRequest, MediaWikiClient, edit_timestamp};
use awb_mw_api::error::MwApiError;
use awb_security::redact_secrets;
use awb_telemetry::TelemetryEvent;
use chrono::Utc;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::signal;

#[derive(Debug, Error)]
pub enum BotError {
    #[error("API error: {0}")]
    ApiError(String),

    /// The server asked for a pause that was not waited out, so no further
    /// requests may be made.
    #[error("Stopping: {0}")]
    ServerDelay(String),

    /// The account cannot edit now, for example because it is blocked.
    #[error("Stopping: {0}")]
    AccountFailure(String),

    #[error("The wiki refused the edit: {0}")]
    EditRefused(String),

    #[error("The edit may have been saved: {0}")]
    EditUnconfirmed(String),

    #[error("Engine error: {0}")]
    EngineError(String),

    #[error("Checkpoint error: {0}")]
    CheckpointError(#[from] crate::checkpoint::CheckpointError),

    #[error("Emergency stop triggered")]
    EmergencyStop,

    #[error("Maximum edits reached: {0}")]
    MaxEditsReached(u32),

    #[error("Maximum runtime exceeded")]
    MaxRuntimeExceeded,

    #[error("Interrupted by signal")]
    Interrupted,
}

const MESSAGE_CHECK_INTERVAL: Duration = Duration::from_secs(60);

fn has_protected_text_warning(plan: &EditPlan) -> bool {
    plan.warnings
        .iter()
        .any(|warning| matches!(warning, Warning::ProtectedText))
}

/// Refusals in a row after which the run stops, as the reason is then hardly the page.
const MAX_REFUSALS: usize = 3;

/// Bot runner for fully autonomous editing
pub struct BotRunner<C: MediaWikiClient> {
    config: BotConfig,
    client: Arc<C>,
    engine: TransformEngine,
    pages: Vec<String>,
    checkpoint: Checkpoint,
    report: BotReport,
    start_instant: Instant,
    /// Titles from the wiki, as the list can name one page in several ways.
    seen: Mutex<HashSet<String>>,
    /// Pages whose edits were refused since the last saved edit.
    refused: Vec<String>,
    unconfirmed_edits: usize,
    secrets: Vec<String>,
}

impl<C: MediaWikiClient> BotRunner<C> {
    /// Create a new bot runner
    pub fn new(config: BotConfig, client: C, engine: TransformEngine, pages: Vec<String>) -> Self {
        let start_time = Utc::now();
        Self {
            config,
            client: Arc::new(client),
            engine,
            pages,
            checkpoint: Checkpoint::new(),
            report: BotReport::new(start_time),
            start_instant: Instant::now(),
            seen: Mutex::default(),
            refused: Vec::new(),
            unconfirmed_edits: 0,
            secrets: Vec::new(),
        }
    }

    /// Add a secret to be redacted from error messages
    pub fn add_secret(&mut self, secret: String) {
        self.secrets.push(secret);
    }

    /// Redact known secrets from an error message
    fn redact_error_message(&self, message: &str) -> String {
        let secret_refs: Vec<&str> = self.secrets.iter().map(|s| s.as_str()).collect();
        redact_secrets(message, &secret_refs)
    }

    fn api_error(&self, error: MwApiError) -> BotError {
        let message = self.redact_error_message(&error.to_string());
        if error.is_server_delay() {
            BotError::ServerDelay(message)
        } else if error.is_account_failure() {
            BotError::AccountFailure(message)
        } else {
            BotError::ApiError(message)
        }
    }

    /// Create a bot runner with existing checkpoint
    pub fn with_checkpoint(
        config: BotConfig,
        client: C,
        engine: TransformEngine,
        pages: Vec<String>,
        checkpoint: Checkpoint,
    ) -> Self {
        let start_time = Utc::now();
        Self {
            config,
            client: Arc::new(client),
            engine,
            pages,
            checkpoint,
            report: BotReport::new(start_time),
            start_instant: Instant::now(),
            seen: Mutex::default(),
            refused: Vec::new(),
            unconfirmed_edits: 0,
            secrets: Vec::new(),
        }
    }

    /// Run the bot
    #[tracing::instrument(skip(self), fields(
        total_pages = self.pages.len(),
        bot_name = %self.config.bot_name
    ))]
    pub async fn run(&mut self) -> Result<BotReport, BotError> {
        tracing::info!("Starting bot run with {} pages", self.pages.len());
        self.emit_telemetry(TelemetryEvent::session_started("bot"));

        // Setup signal handler for graceful shutdown
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let shutdown_flag_clone = shutdown_flag.clone();
        tokio::spawn(async move {
            if let Ok(()) = signal::ctrl_c().await {
                tracing::info!("Received interrupt signal");
                shutdown_flag_clone.store(true, Ordering::SeqCst);
            }
        });

        let mut pages_since_save: u32 = 0;
        let mut messages_checked: Option<Instant> = None;

        for (index, page_title) in self.pages.iter().enumerate() {
            // Identity-based resume: skip pages already completed in a previous run.
            // This is safe even if the page list is reordered between runs.
            if self.checkpoint.is_completed(page_title) {
                continue;
            }
            // Check stop conditions
            if let Some(reason) = self.should_stop()? {
                tracing::info!("Stopping bot: {}", reason);
                self.persist_checkpoint().await;
                self.report.finalize(false, Some(reason));
                return Ok(self.report.clone());
            }

            // Check for interrupt
            if shutdown_flag.load(Ordering::SeqCst) {
                tracing::info!("Graceful shutdown initiated");
                self.persist_checkpoint().await;
                self.report
                    .finalize(false, Some("Interrupted by user".to_string()));
                return Err(BotError::Interrupted);
            }

            // People report problems on the talk page of the account.
            if self.config.stop_on_new_messages
                && !self.config.dry_run
                && messages_checked.is_none_or(|at| at.elapsed() >= MESSAGE_CHECK_INTERVAL)
            {
                match self.client.has_new_messages().await {
                    Ok(false) => messages_checked = Some(Instant::now()),
                    Ok(true) => {
                        let reason = "The account has new talk page messages".to_string();
                        tracing::info!("Stopping bot: {}", reason);
                        self.persist_checkpoint().await;
                        self.report.finalize(false, Some(reason));
                        return Ok(self.report.clone());
                    }
                    Err(e) => {
                        let e = self.api_error(e);
                        self.persist_checkpoint().await;
                        self.report.finalize(false, Some(e.to_string()));
                        return Err(e);
                    }
                }
            }

            // Process page
            let page_span = tracing::info_span!(
                "process_page",
                page_title = %page_title,
                namespace = tracing::field::Empty
            );
            match self.process_page_instrumented(page_title, page_span).await {
                Ok(result) => {
                    if result.action == PageAction::Edited {
                        // Edits work, so the refused pages were the reason.
                        for page in self.refused.drain(..) {
                            self.checkpoint.record_page(page, false, false, true);
                        }
                    }
                    self.report.record_page(result.clone());
                    let (edited, skipped, errored) = match result.action {
                        PageAction::Edited => (true, false, false),
                        PageAction::Skipped => (false, true, false),
                        PageAction::Errored => (false, false, true),
                    };
                    self.checkpoint
                        .record_page(page_title.clone(), edited, skipped, errored);
                }
                Err(e @ (BotError::ServerDelay(_) | BotError::AccountFailure(_))) => {
                    // The page stays unrecorded so a resumed run picks it up.
                    self.persist_checkpoint().await;
                    self.report.finalize(false, Some(e.to_string()));
                    return Err(e);
                }
                Err(e) => {
                    let error_msg = e.to_string();
                    let redacted_msg = self.redact_error_message(&error_msg);
                    tracing::error!("Error processing page {}: {}", page_title, redacted_msg);
                    let result = PageResult {
                        title: page_title.clone(),
                        action: PageAction::Errored,
                        diff_summary: None,
                        warnings: vec![],
                        error: Some(redacted_msg),
                        timestamp: Utc::now(),
                    };
                    self.report.record_page(result);
                    match e {
                        // A resumed run tries these pages again.
                        BotError::EditRefused(_) => self.refused.push(page_title.clone()),
                        BotError::EditUnconfirmed(_) => self.unconfirmed_edits += 1,
                        _ => self
                            .checkpoint
                            .record_page(page_title.clone(), false, false, true),
                    }
                }
            }

            // Periodic checkpoint persistence (every save_every_n pages)
            pages_since_save += 1;
            if pages_since_save >= self.config.save_every_n {
                self.persist_checkpoint().await;
                pages_since_save = 0;
            }

            // Log progress
            if self.config.log_every_n > 0 && (index + 1) % self.config.log_every_n as usize == 0 {
                tracing::info!(
                    "Progress: {}/{} pages ({} edited, {} skipped, {} errors)",
                    index + 1,
                    self.pages.len(),
                    self.report.pages_edited,
                    self.report.pages_skipped,
                    self.report.pages_errored
                );
            }
        }

        tracing::info!("Bot run completed successfully");
        self.persist_checkpoint().await;
        self.report
            .finalize(true, Some("All pages processed".to_string()));
        self.emit_telemetry(TelemetryEvent::session_completed(
            self.report.pages_processed,
            self.report.pages_edited,
            self.report.pages_skipped,
            self.report.pages_errored,
            self.report.elapsed_secs,
        ));

        Ok(self.report.clone())
    }

    fn skipped(page_title: &str, reason: String, warnings: Vec<String>) -> PageResult {
        PageResult {
            title: page_title.to_string(),
            action: PageAction::Skipped,
            diff_summary: Some(reason),
            warnings,
            error: None,
            timestamp: Utc::now(),
        }
    }

    fn namespace_skipped(page_title: &str, namespace: Namespace) -> PageResult {
        let reason = format!("Namespace {namespace:?} not in allowed list");
        Self::skipped(page_title, reason, vec![])
    }

    /// Returns why this version of the page must not be edited, if so.
    fn skip_reason(&self, page: &PageContent, plan: &EditPlan) -> Option<String> {
        use awb_engine::bot_policy::{BotPolicyResult, check_bot_allowed};

        // The wiki knows its own namespaces; parse_title only knows English prefixes.
        let namespace = page.title.namespace;
        if !self.config.is_namespace_allowed(namespace) {
            return Some(format!("Namespace {namespace:?} not in allowed list"));
        }
        if let BotPolicyResult::Denied { reason } =
            check_bot_allowed(&page.wikitext, &self.config.bot_name)
        {
            return Some(format!("Bot policy denied: {reason}"));
        }
        // The text could not be read: a rule would replace the page.
        if page.wikitext.is_empty() {
            return Some("The page has no text".to_string());
        }
        // A rule could change its target.
        if page.is_redirect {
            return Some("The page is a redirect".to_string());
        }
        if has_protected_text_warning(plan) {
            return Some("A rule would change a template or other protected text".to_string());
        }
        if self.config.skip_no_change && plan.new_wikitext == page.wikitext {
            return Some("No changes needed".to_string());
        }
        // WP:COSMETIC: no cosmetic-only edits in unattended mode
        if self.config.skip_cosmetic_only && plan.is_cosmetic_only {
            return Some("Cosmetic-only edit skipped (WP:COSMETIC)".to_string());
        }
        if self.config.skip_large_changes
            && let Some(Warning::LargeChange { added, removed, .. }) = plan
                .warnings
                .iter()
                .find(|w| matches!(w, Warning::LargeChange { .. }))
        {
            return Some(format!(
                "Large change skipped ({added} bytes added, {removed} removed)"
            ));
        }
        if self.config.skip_on_warning && !plan.warnings.is_empty() {
            return Some("Skipped due to warnings".to_string());
        }
        None
    }

    fn is_first_visit(&self, page: &PageContent) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.insert(page.title.display.clone())
    }

    /// Process a single page with instrumentation
    async fn process_page_instrumented(
        &self,
        page_title: &str,
        span: tracing::Span,
    ) -> Result<PageResult, BotError> {
        let _guard = span.enter();
        self.process_page(page_title).await
    }

    /// Process a single page
    async fn process_page(&self, page_title: &str) -> Result<PageResult, BotError> {
        let page_start = Instant::now();
        tracing::debug!("Processing page: {}", page_title);

        // Parse title using namespace_util for proper namespace detection
        let parsed = awb_engine::namespace_util::parse_title(page_title);

        // Record namespace in current span
        tracing::Span::current().record("namespace", format!("{:?}", parsed.namespace));

        // Enforce namespace policy
        if !self.config.is_namespace_allowed(parsed.namespace) {
            tracing::debug!(
                "Skipping page {} (namespace {:?} not allowed)",
                page_title,
                parsed.namespace
            );
            return Ok(Self::namespace_skipped(page_title, parsed.namespace));
        }

        // Ask for the title as listed: on a wiki with case-sensitive titles the
        // normalized form is another page.
        let title = Title {
            namespace: parsed.namespace,
            name: parsed.name,
            display: page_title.to_string(),
        };

        // One more attempt after an edit conflict, from the new version of the page.
        let mut conflict_warnings = vec![];
        for attempt in 1..=2 {
            let page = self
                .client
                .get_page(&title)
                .await
                .map_err(|e| self.api_error(e))?;
            if attempt == 1 && !self.is_first_visit(&page) {
                return Ok(Self::skipped(
                    page_title,
                    "Listed twice".to_string(),
                    vec![],
                ));
            }
            let plan = self.engine.apply(&page);

            if let Some(reason) = self.skip_reason(&page, &plan) {
                tracing::info!("Skipping page {} ({})", page_title, reason);
                let warnings = if plan.new_wikitext == page.wikitext {
                    vec![]
                } else {
                    plan.warnings.iter().map(|w| format!("{w:?}")).collect()
                };
                return Ok(Self::skipped(page_title, reason, warnings));
            }

            for warning in &plan.warnings {
                self.emit_telemetry(TelemetryEvent::Warning {
                    message: format!("Page {}: {:?}", page_title, warning),
                    timestamp: Utc::now(),
                });
            }
            let warnings: Vec<String> = plan.warnings.iter().map(|w| format!("{w:?}")).collect();

            let edit_span = tracing::info_span!(
                "edit_operation",
                action = tracing::field::Empty,
                rules_applied = plan.rules_applied.len()
            );
            let _edit_guard = edit_span.enter();

            if self.config.dry_run {
                edit_span.record("action", "skip");
                tracing::info!("Dry-run: would edit page {}", page_title);
                let reason = format!("Dry-run: {} rules would apply", plan.rules_applied.len());
                return Ok(Self::skipped(page_title, reason, warnings));
            }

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

            match self.client.edit_page(&edit_request).await {
                Ok(resp) => {
                    if resp.result != "Success" {
                        edit_span.record("action", "failed");
                        return Err(BotError::ApiError(format!(
                            "Edit failed for {}: {}",
                            page_title, resp.result
                        )));
                    }
                    edit_span.record("action", "edit");

                    // Warn if MediaWiki returned "Success" without creating a new revision
                    if resp.new_revid.is_none() {
                        tracing::warn!(
                            "Page {} returned Success but no new_revid - edit may not have been saved",
                            page_title
                        );
                    }

                    self.emit_telemetry(TelemetryEvent::PageProcessed {
                        title: page_title.to_string(),
                        outcome: "edited".to_string(),
                        duration_ms: page_start.elapsed().as_millis() as u64,
                        timestamp: Utc::now(),
                    });
                    tracing::info!("Saved page {} (rev: {:?})", page_title, resp.new_revid);

                    // Sleep after successful edit to respect rate limits
                    tokio::time::sleep(self.config.edit_delay).await;

                    return Ok(PageResult {
                        title: page_title.to_string(),
                        action: PageAction::Edited,
                        diff_summary: Some(format!("{} rules applied", plan.rules_applied.len())),
                        warnings,
                        error: None,
                        timestamp: Utc::now(),
                    });
                }
                Err(e @ MwApiError::EditConflict { .. }) => {
                    edit_span.record("action", "conflict");
                    tracing::warn!("Attempt {} for {}: {}", attempt, page_title, e);
                    conflict_warnings = warnings;
                }
                Err(e) => {
                    let unknown = e.is_edit_outcome_unknown();
                    let page_failure = e.is_page_failure();
                    return Err(match self.api_error(e) {
                        BotError::ApiError(m) if page_failure => BotError::ApiError(m),
                        BotError::ApiError(m) if unknown => BotError::EditUnconfirmed(m),
                        BotError::ApiError(m) => BotError::EditRefused(m),
                        stop => stop,
                    });
                }
            }
        }

        let reason = "Edit conflict persisted after retry".to_string();
        Ok(Self::skipped(page_title, reason, conflict_warnings))
    }

    /// Persist checkpoint to disk using spawn_blocking to avoid blocking the async runtime.
    /// Logs errors but does not fail the run — checkpoint loss is bounded by save_every_n.
    async fn persist_checkpoint(&self) {
        if let Some(ref cp_path) = self.config.checkpoint_path {
            let checkpoint_data = self.checkpoint.clone();
            let path = cp_path.clone();
            let result = tokio::task::spawn_blocking(move || checkpoint_data.save(&path)).await;
            match result {
                Ok(Ok(())) => tracing::debug!("Checkpoint saved"),
                Ok(Err(e)) => tracing::error!("Failed to save checkpoint: {}", e),
                Err(e) => tracing::error!("Checkpoint save task panicked: {}", e),
            }
        }
    }

    /// Check if bot should stop
    fn should_stop(&self) -> Result<Option<String>, BotError> {
        // Check emergency stop file
        if self.config.emergency_stop_file.exists() {
            return Err(BotError::EmergencyStop);
        }

        // Check max edits
        if let Some(max) = self.config.max_edits
            && self.report.pages_edited + self.unconfirmed_edits >= max as usize
        {
            return Ok(Some(format!("Maximum edits reached: {}", max)));
        }

        if self.refused.len() >= MAX_REFUSALS {
            return Ok(Some(format!(
                "The wiki refused {MAX_REFUSALS} edits in a row"
            )));
        }

        // Check max runtime
        if let Some(max_duration) = self.config.max_runtime {
            let elapsed = self.start_instant.elapsed();
            if elapsed >= max_duration {
                return Ok(Some("Maximum runtime exceeded".to_string()));
            }
        }

        Ok(None)
    }

    /// Emit telemetry event
    fn emit_telemetry(&self, event: TelemetryEvent) {
        // In production, this would use the telemetry system
        tracing::trace!("Telemetry: {:?}", event);
    }

    /// Save checkpoint to file
    pub fn save_checkpoint(&self, path: &Path) -> Result<(), BotError> {
        self.checkpoint.save(path)?;
        tracing::info!("Checkpoint saved to {}", path.display());
        Ok(())
    }

    /// Get current report
    pub fn report(&self) -> &BotReport {
        &self.report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use awb_domain::rules::RuleSet;
    use awb_domain::types::{PageId, PageProperties, ProtectionInfo, RevisionId};
    use awb_engine::general_fixes::FixRegistry;
    use awb_mw_api::client::EditResponse;
    use awb_mw_api::error::MwApiError;
    use awb_mw_api::oauth::{OAuth1Config, OAuthSession};

    // Mock MediaWiki client for testing
    struct MockClient {
        pages: std::collections::HashMap<String, PageContent>,
        /// Fail every fetch with a server delay too long to wait out.
        asks_for_long_delay: bool,
        has_messages: bool,
        edit_error: Option<&'static str>,
        /// Only these pages have the error, if any are given.
        error_pages: Vec<&'static str>,
        /// The first edit conflicts, and the page has this text afterwards.
        conflict_text: Option<&'static str>,
        requested: std::sync::Mutex<Vec<String>>,
    }

    impl MockClient {
        fn new() -> Self {
            Self {
                pages: std::collections::HashMap::new(),
                asks_for_long_delay: false,
                has_messages: false,
                edit_error: None,
                error_pages: Vec::new(),
                conflict_text: None,
                requested: std::sync::Mutex::default(),
            }
        }

        fn add_page(&mut self, title: &str, wikitext: &str) {
            let page = PageContent {
                page_id: PageId(1),
                title: Title::new(Namespace::MAIN, title),
                revision: RevisionId(100),
                timestamp: Utc::now(),
                wikitext: wikitext.to_string(),
                size_bytes: wikitext.len() as u64,
                is_redirect: false,
                protection: ProtectionInfo::default(),
                properties: PageProperties::default(),
            };
            self.pages.insert(title.to_string(), page);
        }
    }

    #[async_trait]
    impl MediaWikiClient for MockClient {
        async fn login_bot_password(
            &self,
            _username: &str,
            _password: &str,
        ) -> Result<(), MwApiError> {
            Ok(())
        }

        async fn login_oauth1(&self, _config: OAuth1Config) -> Result<(), MwApiError> {
            Ok(())
        }

        async fn login_oauth2(&self, _session: OAuthSession) -> Result<(), MwApiError> {
            Ok(())
        }

        async fn has_new_messages(&self) -> Result<bool, MwApiError> {
            self.requested.lock().unwrap().push("messages".to_string());
            Ok(self.has_messages)
        }

        async fn fetch_csrf_token(&self) -> Result<String, MwApiError> {
            Ok("mocktoken".to_string())
        }

        async fn get_page(&self, title: &Title) -> Result<PageContent, MwApiError> {
            self.requested
                .lock()
                .unwrap()
                .push(format!("get {}", title.display));
            if self.asks_for_long_delay {
                return Err(MwApiError::RetryAfterTooLong {
                    cause: Box::new(MwApiError::RateLimited { retry_after: 3600 }),
                    limit: 300,
                });
            }
            let conflicted = self
                .requested
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("edit"));
            self.pages
                .get(&title.display)
                .cloned()
                .map(|mut page| {
                    if let Some(text) = self.conflict_text.filter(|_| conflicted) {
                        page.wikitext = text.to_string();
                    }
                    page
                })
                .ok_or_else(|| MwApiError::ApiError {
                    code: "notfound".to_string(),
                    info: "Page not found".to_string(),
                })
        }

        async fn edit_page(&self, edit: &EditRequest) -> Result<EditResponse, MwApiError> {
            self.requested
                .lock()
                .unwrap()
                .push(format!("edit {}", edit.title.display));
            assert_eq!(edit.base_revision, RevisionId(100));
            assert_eq!(edit.start_timestamp.len(), "2026-01-01T00:00:00Z".len());
            let edit_error = self.edit_error.filter(|_| {
                self.error_pages.is_empty()
                    || self.error_pages.contains(&edit.title.display.as_str())
            });
            if edit_error == Some("timeout") {
                return Err(MwApiError::Timeout(Duration::from_secs(30)));
            }
            if let Some(code) = edit_error {
                return Err(MwApiError::ApiError {
                    code: code.to_string(),
                    info: String::new(),
                });
            }
            if self.conflict_text.is_some() {
                return Err(MwApiError::EditConflict {
                    base_rev: RevisionId(100),
                });
            }
            Ok(EditResponse {
                result: "Success".to_string(),
                new_revid: Some(101),
                new_timestamp: Some(Utc::now().to_rfc3339()),
            })
        }

        async fn parse_wikitext(
            &self,
            _wikitext: &str,
            _title: &Title,
        ) -> Result<String, MwApiError> {
            Ok("<html>parsed</html>".to_string())
        }

        async fn list_category_members(
            &self,
            _category: &str,
            _limit: u32,
        ) -> Result<Vec<String>, MwApiError> {
            Ok(vec![])
        }

        async fn search_pages(&self, _query: &str, _limit: u32) -> Result<Vec<String>, MwApiError> {
            Ok(vec![])
        }

        async fn get_backlinks(
            &self,
            _title: &str,
            _limit: u32,
        ) -> Result<Vec<String>, MwApiError> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn test_bot_runner_requests_titles_as_listed() {
        let mut client = MockClient::new();
        client.add_page("apple", "Text");
        client.add_page("Apple", "Another page");
        let engine = TransformEngine::new(&RuleSet::new(), FixRegistry::new(), HashSet::new())
            .expect("engine");
        let client = Arc::new(client);
        let mut runner = BotRunner::new(
            BotConfig::default().with_skip_no_change(false),
            MockClient::new(),
            engine,
            vec!["apple".to_string()],
        );
        runner.client = client.clone();

        runner.run().await.expect("bot run succeeds");

        assert_eq!(
            *client.requested.lock().unwrap(),
            ["messages", "get apple", "edit apple"]
        );
    }

    #[tokio::test]
    async fn test_bot_runner_uses_the_namespace_of_the_wiki() {
        let mut client = MockClient::new();
        client.add_page("Draft:Bar", "Text");
        client.pages.get_mut("Draft:Bar").unwrap().title.namespace = Namespace(118);
        let engine = TransformEngine::new(&RuleSet::new(), FixRegistry::new(), HashSet::new())
            .expect("engine");
        let client = Arc::new(client);
        let mut runner = BotRunner::new(
            BotConfig::default().with_skip_no_change(false),
            MockClient::new(),
            engine,
            vec!["Draft:Bar".to_string()],
        );
        runner.client = client.clone();

        let report = runner.run().await.expect("bot run succeeds");

        assert_eq!(report.pages_skipped, 1);
        assert_eq!(
            *client.requested.lock().unwrap(),
            ["messages", "get Draft:Bar"]
        );
    }

    /// Runs the bot with a rule that replaces "old" and returns what it asked the wiki.
    async fn run_replacing_old(
        client: MockClient,
        config: BotConfig,
        replacement: &str,
        pages: &[&str],
    ) -> (Result<BotReport, BotError>, Vec<String>) {
        let mut rules = RuleSet::new();
        rules.add(awb_domain::rules::Rule::new_plain("old", replacement, true));
        let engine =
            TransformEngine::new(&rules, FixRegistry::new(), HashSet::new()).expect("engine");
        let pages = pages.iter().map(|p| p.to_string()).collect();
        let client = Arc::new(client);
        let config = config.with_edit_delay(Duration::ZERO);
        let mut runner = BotRunner::new(config, MockClient::new(), engine, pages);
        runner.client = client.clone();
        let result = runner.run().await;
        let requested = client.requested.lock().unwrap().clone();
        (result, requested)
    }

    #[tokio::test]
    async fn test_bot_runner_stops_on_new_messages() {
        for (has_messages, dry_run, stop, expected) in [
            (true, false, true, vec!["messages"]),
            (
                true,
                false,
                false,
                vec!["get A", "edit A", "get B", "edit B"],
            ),
            (true, true, true, vec!["get A", "get B"]),
            // Asked once, as both pages are done within a minute.
            (
                false,
                false,
                true,
                vec!["messages", "get A", "edit A", "get B", "edit B"],
            ),
        ] {
            let mut client = MockClient::new();
            client.has_messages = has_messages;
            client.add_page("A", "old");
            client.add_page("B", "old");
            let config = BotConfig::default()
                .with_dry_run(dry_run)
                .with_stop_on_new_messages(stop);

            let (report, requested) = run_replacing_old(client, config, "new", &["A", "B"]).await;

            assert_eq!(requested, expected);
            let reason = report.unwrap().stop_reason.unwrap();
            assert_eq!(reason.contains("talk page"), expected == ["messages"]);
        }
    }

    #[tokio::test]
    async fn test_bot_runner_checks_the_page_again_after_a_conflict() {
        for text in ["{{nobots}} old", "nothing to do"] {
            let mut client = MockClient::new();
            client.conflict_text = Some(text);
            client.add_page("A", "old");

            let (report, requested) =
                run_replacing_old(client, BotConfig::default(), "new", &["A"]).await;

            assert_eq!(requested, ["messages", "get A", "edit A", "get A"]);
            assert_eq!(report.unwrap().pages_skipped, 1);
        }
    }

    #[tokio::test]
    async fn test_bot_runner_skips_large_changes() {
        for (skip, edited) in [(true, 0), (false, 1)] {
            let mut client = MockClient::new();
            client.add_page("A", "old");
            let config = BotConfig::default().with_skip_large_changes(skip);

            let (report, _) = run_replacing_old(client, config, &"x".repeat(600), &["A"]).await;

            assert_eq!(report.unwrap().pages_edited, edited);
        }
    }

    #[tokio::test]
    async fn test_bot_runner_does_not_fill_pages_without_text() {
        let mut client = MockClient::new();
        client.add_page("A", "");
        let config = BotConfig::default().with_skip_no_change(false);

        let (report, requested) = run_replacing_old(client, config, "new", &["A"]).await;

        assert_eq!(report.unwrap().pages_skipped, 1);
        assert_eq!(requested, ["messages", "get A"]);
    }

    #[tokio::test]
    async fn test_bot_runner_skips_redirects_and_repeated_pages() {
        let mut client = MockClient::new();
        client.add_page("Redirect", "#REDIRECT [[old text]]");
        client.pages.get_mut("Redirect").unwrap().is_redirect = true;
        client.add_page("Page", "old text");
        client.add_page("page", "old text");
        client.pages.get_mut("page").unwrap().title.display = "Page".to_string();
        let mut rules = RuleSet::new();
        rules.add(awb_domain::rules::Rule::new_plain("old", "new", true));
        let engine = TransformEngine::new(&rules, FixRegistry::new(), HashSet::new()).unwrap();
        let config = BotConfig::default().with_edit_delay(Duration::ZERO);
        let pages = ["Redirect", "Page", "page"].map(String::from).to_vec();

        let mut runner = BotRunner::new(config, client, engine, pages);
        let report = runner.run().await.unwrap();

        assert_eq!((report.pages_edited, report.pages_skipped), (1, 2));
    }

    #[tokio::test]
    async fn test_bot_runner_limits_failed_edits() {
        for (error, max_edits, tried) in [("hookaborted", 25, 3), ("timeout", 2, 2)] {
            let mut client = MockClient::new();
            client.edit_error = Some(error);
            let pages = ["A", "B", "C", "D", "E"];
            for page in pages {
                client.add_page(page, "old");
            }
            let config = BotConfig::default().with_max_edits(max_edits);

            let (report, requested) = run_replacing_old(client, config, "new", &pages).await;

            let edits = requested.iter().filter(|r| r.starts_with("edit")).count();
            assert_eq!(edits, tried, "{error}");
            assert!(!report.unwrap().completed);
        }
    }

    #[tokio::test]
    async fn test_bot_runner_resumes_past_refused_pages() {
        let pages: Vec<String> = (0..10).map(|n| format!("Q{n}")).collect();
        for (error, error_pages) in [
            ("protectedpage", vec!["Q1", "Q3", "Q5"]),
            ("protectedpage", vec!["Q0", "Q1", "Q2", "Q3"]),
            ("hookaborted", vec!["Q1", "Q3", "Q5"]),
        ] {
            let mut checkpoint = Checkpoint::new();
            let mut edited = 0;
            for _ in 0..4 {
                let mut client = MockClient::new();
                client.edit_error = Some(error);
                client.error_pages = error_pages.clone();
                for page in pages.iter().filter(|p| !checkpoint.is_completed(p)) {
                    client.add_page(page, "old");
                }
                let mut rules = RuleSet::new();
                rules.add(awb_domain::rules::Rule::new_plain("old", "new", true));
                let engine = TransformEngine::new(&rules, FixRegistry::new(), HashSet::new())
                    .expect("engine");
                let config = BotConfig::default()
                    .with_edit_delay(Duration::ZERO)
                    .with_max_edits(3);
                let mut runner =
                    BotRunner::with_checkpoint(config, client, engine, pages.clone(), checkpoint);
                edited += runner.run().await.unwrap().pages_edited;
                checkpoint = runner.checkpoint;
            }
            assert_eq!(edited, 10 - error_pages.len(), "{error} {error_pages:?}");
            assert!(pages.iter().all(|page| checkpoint.is_completed(page)));
        }
    }

    #[tokio::test]
    async fn test_bot_runner_keeps_warnings_after_two_conflicts() {
        let mut client = MockClient::new();
        client.conflict_text = Some("old text");
        client.add_page("A", "old");
        let config = BotConfig::default().with_skip_large_changes(false);

        let (report, _) = run_replacing_old(client, config, &"x".repeat(600), &["A"]).await;

        let page = &report.unwrap().page_results[0];
        assert_eq!(page.action, PageAction::Skipped);
        assert_eq!(page.warnings.len(), 1);
    }

    #[tokio::test]
    async fn test_bot_runner_stops_when_the_account_cannot_edit() {
        for (code, stops) in [
            ("assertuserfailed", true),
            ("blocked", true),
            ("protectedpage", false),
        ] {
            let mut client = MockClient::new();
            client.edit_error = Some(code);
            client.add_page("A", "old");
            client.add_page("B", "old");

            let (result, requested) =
                run_replacing_old(client, BotConfig::default(), "new", &["A", "B"]).await;

            assert_eq!(result.is_err(), stops, "{code}");
            assert_eq!(requested.contains(&"get B".to_string()), !stops, "{code}");
        }
    }

    #[tokio::test]
    async fn test_bot_runner_stops_on_excessive_server_delay() {
        let mut client = MockClient::new();
        client.asks_for_long_delay = true;
        let engine = TransformEngine::new(&RuleSet::new(), FixRegistry::new(), HashSet::new())
            .expect("engine");
        let pages = vec!["Page1".to_string(), "Page2".to_string()];
        let mut runner = BotRunner::new(BotConfig::default(), client, engine, pages);

        let err = runner.run().await.unwrap_err();

        assert!(err.to_string().contains("not retrying"), "{err}");
        assert_eq!(runner.report.pages_processed, 0);
        assert!(!runner.checkpoint.is_completed("Page1"));
    }

    #[tokio::test]
    async fn test_bot_runner_new() {
        let config = BotConfig::default();
        let client = MockClient::new();
        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();
        let pages = vec!["Page1".to_string()];

        let runner = BotRunner::new(config, client, engine, pages);
        assert_eq!(runner.pages.len(), 1);
    }

    #[tokio::test]
    async fn test_bot_runner_skip_no_change() {
        let config = BotConfig::default().with_skip_no_change(true);
        let mut client = MockClient::new();
        client.add_page("TestPage", "unchanged content");

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();
        let pages = vec!["TestPage".to_string()];

        let runner = BotRunner::new(config, client, engine, pages);
        let result = runner.process_page("TestPage").await.unwrap();

        assert_eq!(result.action, PageAction::Skipped);
    }

    #[tokio::test]
    async fn test_bot_runner_nobots_skips_page() {
        let config = BotConfig::default().with_bot_name("TestBot");
        let mut client = MockClient::new();
        client.add_page("NobotPage", "Some text\n{{nobots}}\nMore text");

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let runner = BotRunner::new(config, client, engine, vec!["NobotPage".to_string()]);
        let result = runner.process_page("NobotPage").await.unwrap();

        assert_eq!(result.action, PageAction::Skipped);
        assert!(result.diff_summary.unwrap().contains("Bot policy denied"));
    }

    #[tokio::test]
    async fn test_bot_runner_bots_deny_specific() {
        let config = BotConfig::default().with_bot_name("AWB-RS");
        let mut client = MockClient::new();
        client.add_page("DenyPage", "Text {{bots|deny=AWB-RS}} more");

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let runner = BotRunner::new(config, client, engine, vec!["DenyPage".to_string()]);
        let result = runner.process_page("DenyPage").await.unwrap();

        assert_eq!(result.action, PageAction::Skipped);
    }

    #[tokio::test]
    async fn test_bot_runner_namespace_enforcement() {
        // Default config only allows MAIN namespace
        let config = BotConfig::default();
        let client = MockClient::new();

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let runner = BotRunner::new(config, client, engine, vec!["Talk:SomePage".to_string()]);
        let result = runner.process_page("Talk:SomePage").await.unwrap();

        assert_eq!(result.action, PageAction::Skipped);
        assert!(result.diff_summary.unwrap().contains("Namespace"));
    }

    #[tokio::test]
    async fn test_bot_runner_namespace_main_allowed() {
        let config = BotConfig::default();
        let mut client = MockClient::new();
        client.add_page("MainPage", "unchanged content");

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let runner = BotRunner::new(config, client, engine, vec!["MainPage".to_string()]);
        let result = runner.process_page("MainPage").await.unwrap();

        // Should proceed (not skipped for namespace), but skipped for no-change
        assert_eq!(result.action, PageAction::Skipped);
        assert!(result.diff_summary.unwrap().contains("No changes"));
    }

    #[tokio::test]
    async fn test_bot_runner_dry_run() {
        let config = BotConfig::default().with_dry_run(true);
        let mut client = MockClient::new();
        client.add_page("TestPage", "test content");

        let mut ruleset = RuleSet::new();
        ruleset.add(awb_domain::rules::Rule::new_plain("test", "modified", true));

        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();
        let pages = vec!["TestPage".to_string()];

        let runner = BotRunner::new(config, client, engine, pages);
        let result = runner.process_page("TestPage").await.unwrap();

        // In dry-run mode, pages with changes are still "skipped" (not actually saved)
        assert_eq!(result.action, PageAction::Skipped);
        assert!(result.diff_summary.unwrap().contains("Dry-run"));
    }

    #[tokio::test]
    async fn test_identity_based_resume_skips_completed() {
        // Simulate a checkpoint where "PageA" was already completed
        let mut checkpoint = Checkpoint::new();
        checkpoint.record_page("PageA".to_string(), true, false, false);

        let config = BotConfig::default().with_skip_no_change(true);
        let mut client = MockClient::new();
        client.add_page("PageA", "content A");
        client.add_page("PageB", "content B");

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        // Pages list is reordered: PageB first, PageA second
        let pages = vec!["PageB".to_string(), "PageA".to_string()];
        let mut runner = BotRunner::with_checkpoint(config, client, engine, pages, checkpoint);
        let report = runner.run().await.unwrap();

        // PageA should be skipped (already completed), PageB processed (skipped for no-change)
        assert_eq!(report.pages_processed, 1); // only PageB
        assert!(!runner.checkpoint.is_completed("PageC")); // sanity
        assert!(runner.checkpoint.is_completed("PageA")); // from previous run
        assert!(runner.checkpoint.is_completed("PageB")); // newly processed
    }

    #[tokio::test]
    async fn test_namespace_image_alias_skipped() {
        // "Image:" is an alias for File namespace, which is not in the default allowlist
        let config = BotConfig::default();
        let client = MockClient::new();

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let runner = BotRunner::new(config, client, engine, vec!["Image:Foo.jpg".to_string()]);
        let result = runner.process_page("Image:Foo.jpg").await.unwrap();

        assert_eq!(result.action, PageAction::Skipped);
        assert!(result.diff_summary.unwrap().contains("Namespace"));
    }

    #[tokio::test]
    async fn test_namespace_user_skipped() {
        let config = BotConfig::default();
        let client = MockClient::new();

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let runner = BotRunner::new(config, client, engine, vec!["User:Example".to_string()]);
        let result = runner.process_page("User:Example").await.unwrap();

        assert_eq!(result.action, PageAction::Skipped);
        assert!(result.diff_summary.unwrap().contains("Namespace"));
    }

    #[tokio::test]
    async fn test_secret_redaction_in_error_messages() {
        let config = BotConfig::default();
        let client = MockClient::new();

        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let mut runner =
            BotRunner::new(config, client, engine, vec!["NonexistentPage".to_string()]);

        // Add a secret that might appear in API errors
        runner.add_secret("mysecret123456".to_string());

        // Process a page that doesn't exist to trigger an error
        let result = runner.process_page("NonexistentPage").await;

        // The error should occur but not contain the raw secret
        assert!(result.is_err());
        let error_msg = result.unwrap_err().to_string();

        // Verify the error message doesn't contain the secret
        assert!(
            !error_msg.contains("mysecret123456"),
            "Secret should be redacted from error message"
        );
    }

    #[tokio::test]
    async fn test_secret_redaction_in_page_result() {
        // Mock client that returns API errors containing secrets
        struct SecretLeakingClient;

        #[async_trait]
        impl MediaWikiClient for SecretLeakingClient {
            async fn login_bot_password(
                &self,
                _username: &str,
                _password: &str,
            ) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth1(&self, _config: OAuth1Config) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth2(&self, _session: OAuthSession) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn has_new_messages(&self) -> Result<bool, MwApiError> {
                Ok(false)
            }

            async fn fetch_csrf_token(&self) -> Result<String, MwApiError> {
                Ok("token".to_string())
            }

            async fn get_page(&self, _title: &Title) -> Result<PageContent, MwApiError> {
                // Return error containing a secret
                Err(MwApiError::ApiError {
                    code: "auth_error".to_string(),
                    info: "Authentication failed with token=secret987654321".to_string(), // gitleaks:allow (fake fixture for the redaction test)
                })
            }

            async fn edit_page(&self, _edit: &EditRequest) -> Result<EditResponse, MwApiError> {
                Ok(EditResponse {
                    result: "Success".to_string(),
                    new_revid: Some(1),
                    new_timestamp: Some(Utc::now().to_rfc3339()),
                })
            }

            async fn parse_wikitext(
                &self,
                _wikitext: &str,
                _title: &Title,
            ) -> Result<String, MwApiError> {
                Ok("<html></html>".to_string())
            }

            async fn list_category_members(
                &self,
                _category: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn search_pages(
                &self,
                _query: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn get_backlinks(
                &self,
                _title: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }
        }

        let config = BotConfig::default();
        let client = SecretLeakingClient;
        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let mut runner = BotRunner::new(config, client, engine, vec!["TestPage".to_string()]);
        runner.add_secret("secret987654321".to_string());

        let result = runner.process_page("TestPage").await;

        // Should fail due to API error
        assert!(result.is_err());
        let err = result.unwrap_err();
        let error_msg = err.to_string();

        // Verify secret is redacted
        assert!(
            !error_msg.contains("secret987654321"),
            "Secret should be redacted from error message"
        );
        assert!(
            error_msg.contains("[REDACTED]"),
            "Redacted placeholder should be present"
        );
    }

    #[tokio::test]
    async fn test_secret_redaction_end_to_end_in_report() {
        // Mock client that leaks secrets in errors
        struct SecretLeakingClient;

        #[async_trait]
        impl MediaWikiClient for SecretLeakingClient {
            async fn login_bot_password(
                &self,
                _username: &str,
                _password: &str,
            ) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth1(&self, _config: OAuth1Config) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth2(&self, _session: OAuthSession) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn has_new_messages(&self) -> Result<bool, MwApiError> {
                Ok(false)
            }

            async fn fetch_csrf_token(&self) -> Result<String, MwApiError> {
                Ok("token".to_string())
            }

            async fn get_page(&self, _title: &Title) -> Result<PageContent, MwApiError> {
                Err(MwApiError::ApiError {
                    code: "forbidden".to_string(),
                    info: "Access denied for user with password=mypassword12345678".to_string(),
                })
            }

            async fn edit_page(&self, _edit: &EditRequest) -> Result<EditResponse, MwApiError> {
                Ok(EditResponse {
                    result: "Success".to_string(),
                    new_revid: Some(1),
                    new_timestamp: Some(Utc::now().to_rfc3339()),
                })
            }

            async fn parse_wikitext(
                &self,
                _wikitext: &str,
                _title: &Title,
            ) -> Result<String, MwApiError> {
                Ok("<html></html>".to_string())
            }

            async fn list_category_members(
                &self,
                _category: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn search_pages(
                &self,
                _query: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn get_backlinks(
                &self,
                _title: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }
        }

        let config = BotConfig::default();
        let client = SecretLeakingClient;
        let ruleset = RuleSet::new();
        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let mut runner = BotRunner::new(
            config,
            client,
            engine,
            vec!["Page1".to_string(), "Page2".to_string()],
        );
        runner.add_secret("mypassword12345678".to_string());

        // Run the bot - it will fail to fetch pages but record errors
        let report = runner.run().await.unwrap();

        // Verify that both pages errored
        assert_eq!(report.pages_errored, 2);

        // Check that the report contains redacted errors, not raw secrets
        let report_json = serde_json::to_string(&report).unwrap();
        assert!(
            !report_json.contains("mypassword12345678"),
            "Report should not contain raw secret"
        );
        assert!(
            report_json.contains("[REDACTED]"),
            "Report should contain redaction placeholder"
        );
    }

    #[tokio::test]
    async fn test_edit_delay_is_respected() {
        // Mock client that tracks edit timestamps
        use std::sync::Mutex;

        struct TimingClient {
            pages: std::collections::HashMap<String, PageContent>,
            edit_times: Arc<Mutex<Vec<Instant>>>,
        }

        impl TimingClient {
            fn new() -> Self {
                Self {
                    pages: std::collections::HashMap::new(),
                    edit_times: Arc::new(Mutex::new(Vec::new())),
                }
            }

            fn add_page(&mut self, title: &str, wikitext: &str) {
                let page = PageContent {
                    page_id: PageId(1),
                    title: Title::new(Namespace::MAIN, title),
                    revision: RevisionId(100),
                    timestamp: Utc::now(),
                    wikitext: wikitext.to_string(),
                    size_bytes: wikitext.len() as u64,
                    is_redirect: false,
                    protection: ProtectionInfo::default(),
                    properties: PageProperties::default(),
                };
                self.pages.insert(title.to_string(), page);
            }
        }

        #[async_trait]
        impl MediaWikiClient for TimingClient {
            async fn login_bot_password(
                &self,
                _username: &str,
                _password: &str,
            ) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth1(&self, _config: OAuth1Config) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth2(&self, _session: OAuthSession) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn has_new_messages(&self) -> Result<bool, MwApiError> {
                Ok(false)
            }

            async fn fetch_csrf_token(&self) -> Result<String, MwApiError> {
                Ok("token".to_string())
            }

            async fn get_page(&self, title: &Title) -> Result<PageContent, MwApiError> {
                self.pages
                    .get(&title.display)
                    .cloned()
                    .ok_or_else(|| MwApiError::ApiError {
                        code: "notfound".to_string(),
                        info: "Page not found".to_string(),
                    })
            }

            async fn edit_page(&self, _edit: &EditRequest) -> Result<EditResponse, MwApiError> {
                // Record the time of this edit
                self.edit_times.lock().unwrap().push(Instant::now());

                Ok(EditResponse {
                    result: "Success".to_string(),
                    new_revid: Some(101),
                    new_timestamp: Some(Utc::now().to_rfc3339()),
                })
            }

            async fn parse_wikitext(
                &self,
                _wikitext: &str,
                _title: &Title,
            ) -> Result<String, MwApiError> {
                Ok("<html>parsed</html>".to_string())
            }

            async fn list_category_members(
                &self,
                _category: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn search_pages(
                &self,
                _query: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn get_backlinks(
                &self,
                _title: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }
        }

        // Create config with 1 second delay for faster testing
        let config = BotConfig::default()
            .with_edit_delay(Duration::from_secs(1))
            .with_skip_no_change(false);

        let mut client = TimingClient::new();
        let edit_times = client.edit_times.clone();

        // Add pages with content that will trigger edits
        client.add_page("Page1", "test  content"); // double space will be fixed
        client.add_page("Page2", "test  content"); // double space will be fixed

        let mut ruleset = RuleSet::new();
        ruleset.add(awb_domain::rules::Rule::new_plain("  ", " ", true));

        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let mut runner = BotRunner::new(
            config,
            client,
            engine,
            vec!["Page1".to_string(), "Page2".to_string()],
        );

        // Run the bot
        let _report = runner.run().await.unwrap();

        // Verify that we had 2 edits with delay between them
        let times = edit_times.lock().unwrap();
        assert_eq!(times.len(), 2, "Should have made 2 edits");

        // Check that the delay between edits is at least 900ms (allowing for timing variance)
        let delay = times[1].duration_since(times[0]);
        assert!(
            delay >= Duration::from_millis(900),
            "Delay between edits should be at least 900ms, but was {:?}",
            delay
        );
    }

    #[tokio::test]
    async fn test_edit_conflict_retry_and_resolve() {
        use std::sync::Arc;
        use tokio::sync::RwLock;

        // Mock client that returns EditConflict on first edit, Success on second
        struct ConflictThenSuccessClient {
            attempt_count: Arc<RwLock<u32>>,
        }

        impl ConflictThenSuccessClient {
            fn new() -> Self {
                Self {
                    attempt_count: Arc::new(RwLock::new(0)),
                }
            }
        }

        #[async_trait]
        impl MediaWikiClient for ConflictThenSuccessClient {
            async fn login_bot_password(
                &self,
                _username: &str,
                _password: &str,
            ) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth1(&self, _config: OAuth1Config) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth2(&self, _session: OAuthSession) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn has_new_messages(&self) -> Result<bool, MwApiError> {
                Ok(false)
            }

            async fn fetch_csrf_token(&self) -> Result<String, MwApiError> {
                Ok("token".to_string())
            }

            async fn get_page(&self, title: &Title) -> Result<PageContent, MwApiError> {
                // Return different content on refetch to simulate another edit
                let attempt = *self.attempt_count.read().await;
                let wikitext = if attempt == 0 {
                    "original content"
                } else {
                    "content modified by someone else"
                };

                Ok(PageContent {
                    page_id: PageId(1),
                    title: title.clone(),
                    revision: RevisionId(100 + attempt as u64),
                    timestamp: Utc::now(),
                    wikitext: wikitext.to_string(),
                    size_bytes: wikitext.len() as u64,
                    is_redirect: false,
                    protection: ProtectionInfo::default(),
                    properties: PageProperties::default(),
                })
            }

            async fn edit_page(&self, _edit: &EditRequest) -> Result<EditResponse, MwApiError> {
                let mut count = self.attempt_count.write().await;
                *count += 1;

                if *count == 1 {
                    // First attempt: return conflict
                    Err(MwApiError::EditConflict {
                        base_rev: RevisionId(100),
                    })
                } else {
                    // Second attempt: succeed
                    Ok(EditResponse {
                        result: "Success".to_string(),
                        new_revid: Some(102),
                        new_timestamp: Some(Utc::now().to_rfc3339()),
                    })
                }
            }

            async fn parse_wikitext(
                &self,
                _wikitext: &str,
                _title: &Title,
            ) -> Result<String, MwApiError> {
                Ok("<html></html>".to_string())
            }

            async fn list_category_members(
                &self,
                _category: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn search_pages(
                &self,
                _query: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn get_backlinks(
                &self,
                _title: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }
        }

        let config = BotConfig::default().with_skip_no_change(false);
        let client = ConflictThenSuccessClient::new();

        let mut ruleset = RuleSet::new();
        // Add a rule that will modify the text
        ruleset.add(awb_domain::rules::Rule::new_plain("content", "FIXED", true));

        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let runner = BotRunner::new(config, client, engine, vec!["TestPage".to_string()]);
        let result = runner.process_page("TestPage").await.unwrap();

        // Should succeed after retry
        assert_eq!(result.action, PageAction::Edited);
        assert!(result.diff_summary.unwrap().contains("rules applied"));
    }

    #[tokio::test]
    async fn test_edit_conflict_retry_twice_then_skip() {
        // Mock client that always returns EditConflict
        struct AlwaysConflictClient;

        #[async_trait]
        impl MediaWikiClient for AlwaysConflictClient {
            async fn login_bot_password(
                &self,
                _username: &str,
                _password: &str,
            ) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth1(&self, _config: OAuth1Config) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn login_oauth2(&self, _session: OAuthSession) -> Result<(), MwApiError> {
                Ok(())
            }

            async fn has_new_messages(&self) -> Result<bool, MwApiError> {
                Ok(false)
            }

            async fn fetch_csrf_token(&self) -> Result<String, MwApiError> {
                Ok("token".to_string())
            }

            async fn get_page(&self, title: &Title) -> Result<PageContent, MwApiError> {
                Ok(PageContent {
                    page_id: PageId(1),
                    title: title.clone(),
                    revision: RevisionId(100),
                    timestamp: Utc::now(),
                    wikitext: "some content".to_string(),
                    size_bytes: 12,
                    is_redirect: false,
                    protection: ProtectionInfo::default(),
                    properties: PageProperties::default(),
                })
            }

            async fn edit_page(&self, _edit: &EditRequest) -> Result<EditResponse, MwApiError> {
                // Always return conflict
                Err(MwApiError::EditConflict {
                    base_rev: RevisionId(100),
                })
            }

            async fn parse_wikitext(
                &self,
                _wikitext: &str,
                _title: &Title,
            ) -> Result<String, MwApiError> {
                Ok("<html></html>".to_string())
            }

            async fn list_category_members(
                &self,
                _category: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn search_pages(
                &self,
                _query: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }

            async fn get_backlinks(
                &self,
                _title: &str,
                _limit: u32,
            ) -> Result<Vec<String>, MwApiError> {
                Ok(vec![])
            }
        }

        let config = BotConfig::default().with_skip_no_change(false);
        let client = AlwaysConflictClient;

        let mut ruleset = RuleSet::new();
        ruleset.add(awb_domain::rules::Rule::new_plain("content", "FIXED", true));

        let registry = FixRegistry::new();
        let engine = TransformEngine::new(&ruleset, registry, HashSet::new()).unwrap();

        let runner = BotRunner::new(config, client, engine, vec!["TestPage".to_string()]);
        let result = runner.process_page("TestPage").await.unwrap();

        // Should be skipped after two conflicts
        assert_eq!(result.action, PageAction::Skipped);
        assert!(
            result
                .diff_summary
                .unwrap()
                .contains("Edit conflict persisted after retry")
        );
    }
}
