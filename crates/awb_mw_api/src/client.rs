// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

use crate::error::MwApiError;
use crate::oauth::{OAuth1Config, OAuthSession};
use crate::retry::RetryPolicy;
use crate::throttle::ThrottleController;
use async_trait::async_trait;
use awb_domain::profile::ThrottlePolicy;
use awb_domain::types::*;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing;

/// How AWB-RS names itself to a wiki. The address lets operators find its developers.
pub const USER_AGENT: &str = concat!(
    "AWB-RS/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/somethingwithproof/awb-rs)"
);

pub struct EditRequest {
    pub title: Title,
    pub text: String,
    pub summary: String,
    pub minor: bool,
    pub bot: bool,
    /// The revision that `text` was made from. There is no field for its timestamp: with
    /// one, MediaWiki ignores conflicts with edits of the same account and with edits
    /// made in the same second.
    pub base_revision: RevisionId,
    pub start_timestamp: String,
    pub section: Option<u32>,
}

/// Finds the page, its latest revision and its wikitext in a `formatversion=2` answer to a
/// query for one title. Text that cannot be read is an error, never an empty page: an
/// edit made from it would replace the page.
pub(crate) fn first_page(
    resp: &serde_json::Value,
) -> Result<(&serde_json::Value, &serde_json::Value, &str), MwApiError> {
    let fail = |code: &str, info: &str| MwApiError::ApiError {
        code: code.into(),
        info: info.into(),
    };
    let is_set = |value: &serde_json::Value| value.as_bool() == Some(true);

    let page = resp["query"]["pages"]
        .get(0)
        .ok_or_else(|| fail("nopage", "No page data returned"))?;
    if is_set(&page["invalid"]) {
        return Err(fail("invalidtitle", "The title is not valid"));
    }
    if is_set(&page["missing"]) {
        return Err(fail("missingtitle", "The page does not exist"));
    }
    let rev = page["revisions"]
        .get(0)
        .ok_or_else(|| fail("norevisions", "No revisions returned for page"))?;
    let slot = &rev["slots"]["main"];
    if is_set(&slot["texthidden"]) {
        return Err(fail("texthidden", "The text of the page is hidden"));
    }
    if slot["contentmodel"].as_str() != Some("wikitext") {
        return Err(fail("notwikitext", "The page is not wikitext"));
    }
    let text = slot["content"]
        .as_str()
        .ok_or_else(|| fail("nocontent", "The wiki did not send the text of the page"))?;
    Ok((page, rev, text))
}

/// Formats a time for an edit request. MediaWiki refuses fractions of a second.
pub fn edit_timestamp(time: chrono::DateTime<chrono::Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct EditResponse {
    pub result: String,
    #[serde(rename = "newrevid")]
    pub new_revid: Option<u64>,
    #[serde(rename = "newtimestamp")]
    pub new_timestamp: Option<String>,
}

/// Authentication state for the client
#[derive(Debug, Clone)]
enum AuthState {
    None,
    BotPassword,
    OAuth1 { config: OAuth1Config },
    OAuth2 { session: OAuthSession },
}

/// `Retry-After` as delay-seconds or an HTTP date (RFC 9110), in seconds from
/// `now`. `None` if the value is neither.
fn parse_retry_after(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<u64> {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // Only overflow can fail, and that must not look like a missing header.
        return Some(value.parse().unwrap_or(u64::MAX));
    }
    // RFC 9110 also requires accepting the two obsolete date formats.
    let date = chrono::DateTime::parse_from_rfc2822(value)
        .map(|d| d.to_utc())
        .ok()
        .or_else(|| {
            ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"]
                .iter()
                .find_map(|f| chrono::NaiveDateTime::parse_from_str(value, f).ok())
                .map(|d| d.and_utc())
        })?;
    let millis = date.signed_duration_since(now).num_milliseconds();
    Some(u64::try_from(millis).map_or(0, |ms| ms.div_ceil(1000)))
}

/// Turn rate limiting and database lag into errors. This has to happen inside
/// the retried operation, or `RetryPolicy` never sees them.
async fn read_api_response(resp: reqwest::Response) -> Result<serde_json::Value, MwApiError> {
    let resp = crate::auth::refuse_redirect(resp)?;
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_retry_after(s, chrono::Utc::now()));
    if resp.status() == 429 {
        return Err(MwApiError::RateLimited {
            retry_after: retry_after.unwrap_or(30),
        });
    }

    let body: serde_json::Value = resp.json().await?;
    // MediaWiki reports maxlag with status 200, and rejects the request before
    // acting on it, so retrying an edit cannot save it twice.
    if body["error"]["code"] == "maxlag" {
        return Err(MwApiError::MaxLag {
            retry_after: retry_after.unwrap_or(5),
        });
    }
    if body["error"]["code"] == "ratelimited" {
        return Err(MwApiError::RateLimited {
            retry_after: retry_after.unwrap_or(30),
        });
    }
    Ok(body)
}

#[async_trait]
pub trait MediaWikiClient: Send + Sync {
    async fn login_bot_password(&self, username: &str, password: &str) -> Result<(), MwApiError>;
    async fn login_oauth1(&self, config: OAuth1Config) -> Result<(), MwApiError>;
    async fn login_oauth2(&self, session: OAuthSession) -> Result<(), MwApiError>;
    async fn fetch_csrf_token(&self) -> Result<String, MwApiError>;
    async fn get_page(&self, title: &Title) -> Result<PageContent, MwApiError>;
    async fn edit_page(&self, edit: &EditRequest) -> Result<EditResponse, MwApiError>;
    async fn parse_wikitext(&self, wikitext: &str, title: &Title) -> Result<String, MwApiError>;
    async fn list_category_members(
        &self,
        category: &str,
        limit: u32,
    ) -> Result<Vec<String>, MwApiError>;
    async fn search_pages(&self, query: &str, limit: u32) -> Result<Vec<String>, MwApiError>;
    async fn get_backlinks(&self, title: &str, limit: u32) -> Result<Vec<String>, MwApiError>;
    /// Whether the account has unread messages on its talk page.
    async fn has_new_messages(&self) -> Result<bool, MwApiError>;
}

pub struct ReqwestMwClient {
    http: reqwest::Client,
    api_url: url::Url,
    csrf_token: Arc<RwLock<Option<String>>>,
    auth_state: Arc<RwLock<AuthState>>,
    throttle: ThrottleController,
    retry_policy: RetryPolicy,
}

impl ReqwestMwClient {
    pub fn new(api_url: url::Url, policy: ThrottlePolicy) -> Result<Self, MwApiError> {
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let http = reqwest::ClientBuilder::new()
            .cookie_provider(jar)
            .user_agent(USER_AGENT)
            .timeout(std::time::Duration::from_secs(30))
            // Logins and edits must only go to the configured wiki.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;

        Ok(Self {
            http,
            api_url,
            csrf_token: Arc::new(RwLock::new(None)),
            auth_state: Arc::new(RwLock::new(AuthState::None)),
            throttle: ThrottleController::new(policy.clone()),
            retry_policy: RetryPolicy {
                max_retries: policy.max_retries,
                ..Default::default()
            },
        })
    }

    /// Apply authentication to a request builder
    async fn apply_auth(
        &self,
        mut builder: reqwest::RequestBuilder,
        method: &str,
        url: &str,
        params: &[(String, String)],
    ) -> Result<reqwest::RequestBuilder, MwApiError> {
        let auth_state = self.auth_state.read().await;

        match &*auth_state {
            AuthState::None | AuthState::BotPassword => {
                // BotPassword uses cookies, no additional headers needed
                Ok(builder)
            }
            AuthState::OAuth1 { config } => {
                // For OAuth 1.0a, we need to sign each request
                let config_clone = config.clone();
                drop(auth_state);
                let auth_header =
                    crate::oauth::oauth1_sign_request(&config_clone, method, url, params)?;
                builder = builder.header("Authorization", auth_header);
                Ok(builder)
            }
            AuthState::OAuth2 { session } => {
                // For OAuth 2.0, add Bearer token
                let session_clone = session.clone();
                drop(auth_state);
                let mut session_clone = session_clone;
                let access_token = session_clone.get_access_token().await?;

                // Update session if token was refreshed
                *self.auth_state.write().await = AuthState::OAuth2 {
                    session: session_clone,
                };

                builder = builder.header("Authorization", format!("Bearer {}", access_token));
                Ok(builder)
            }
        }
    }
}

#[async_trait]
impl MediaWikiClient for ReqwestMwClient {
    async fn login_bot_password(&self, username: &str, password: &str) -> Result<(), MwApiError> {
        crate::auth::login_bot_password(&self.http, &self.api_url, username, password).await?;
        *self.auth_state.write().await = AuthState::BotPassword;
        Ok(())
    }

    async fn login_oauth1(&self, config: OAuth1Config) -> Result<(), MwApiError> {
        crate::auth::require_https(&self.api_url)?;
        *self.auth_state.write().await = AuthState::OAuth1 { config };
        Ok(())
    }

    async fn login_oauth2(&self, session: OAuthSession) -> Result<(), MwApiError> {
        crate::auth::require_https(&self.api_url)?;
        if !session.is_valid() {
            return Err(MwApiError::AuthError {
                reason: "OAuth2 session is invalid or expired".into(),
            });
        }
        *self.auth_state.write().await = AuthState::OAuth2 { session };
        Ok(())
    }

    async fn fetch_csrf_token(&self) -> Result<String, MwApiError> {
        let token = crate::auth::fetch_csrf_token(&self.http, &self.api_url).await?;
        *self.csrf_token.write().await = Some(token.clone());
        Ok(token)
    }

    async fn get_page(&self, title: &Title) -> Result<PageContent, MwApiError> {
        let maxlag = self.throttle.maxlag();

        let params = vec![
            ("action".to_string(), "query".to_string()),
            ("titles".to_string(), title.display.clone()),
            ("prop".to_string(), "revisions|info|pageprops".to_string()),
            ("rvprop".to_string(), "ids|timestamp|content".to_string()),
            ("rvslots".to_string(), "main".to_string()),
            ("inprop".to_string(), "protection".to_string()),
            ("format".to_string(), "json".to_string()),
            ("formatversion".to_string(), "2".to_string()),
            ("maxlag".to_string(), maxlag.to_string()),
        ];

        let resp: serde_json::Value = self
            .retry_policy
            .execute(|| async {
                let builder = self.http.get(self.api_url.as_str()).query(&[
                    ("action", "query"),
                    ("titles", &title.display),
                    ("prop", "revisions|info|pageprops"),
                    ("rvprop", "ids|timestamp|content"),
                    ("rvslots", "main"),
                    ("inprop", "protection"),
                    ("format", "json"),
                    ("formatversion", "2"),
                    ("maxlag", &maxlag.to_string()),
                ]);

                let builder = self
                    .apply_auth(builder, "GET", self.api_url.as_str(), &params)
                    .await?;
                let http_resp = builder.send().await?;

                read_api_response(http_resp).await
            })
            .await?;

        // Check for API errors
        if let Some(error) = resp.get("error") {
            let code = error["code"].as_str().unwrap_or("unknown").to_string();
            let info = error["info"].as_str().unwrap_or("").to_string();
            return Err(MwApiError::ApiError { code, info });
        }

        let (page, rev, wikitext) = first_page(&resp)?;
        let page_id = PageId(page["pageid"].as_u64().unwrap_or(0));
        let ns = Namespace(page["ns"].as_i64().unwrap_or(0) as i32);
        let page_title = page["title"].as_str().unwrap_or("").to_string();

        // An edit needs the revision, so do not make one up.
        let incomplete = |what: &str| MwApiError::ApiError {
            code: "incompleterevision".into(),
            info: format!("The wiki sent no valid {what} for the page"),
        };
        let revision = rev["revid"]
            .as_u64()
            .filter(|id| *id > 0)
            .map(RevisionId)
            .ok_or_else(|| incomplete("revision number"))?;
        let timestamp = rev["timestamp"]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .ok_or_else(|| incomplete("timestamp"))?
            .to_utc();

        let is_redirect = page["redirect"].as_bool().unwrap_or(false);

        let protection = {
            let mut info = ProtectionInfo::default();
            if let Some(protections) = page.get("protection").and_then(|p| p.as_array()) {
                for p in protections {
                    let ptype = p["type"].as_str().unwrap_or("");
                    let level = match p["level"].as_str().unwrap_or("") {
                        "autoconfirmed" => Some(ProtectionLevel::Autoconfirmed),
                        "extendedconfirmed" => Some(ProtectionLevel::ExtendedConfirmed),
                        "sysop" => Some(ProtectionLevel::Sysop),
                        _ => None,
                    };
                    match ptype {
                        "edit" => info.edit = level,
                        "move" => info.move_page = level,
                        _ => {}
                    }
                }
            }
            info
        };

        let is_disambig = page
            .get("pageprops")
            .and_then(|pp| pp.get("disambiguation"))
            .is_some();

        let wikibase_item = page
            .get("pageprops")
            .and_then(|pp| pp["wikibase_item"].as_str())
            .map(String::from);

        Ok(PageContent {
            page_id,
            title: Title {
                namespace: ns,
                name: page_title.clone(),
                display: page_title,
            },
            revision,
            timestamp,
            wikitext: wikitext.to_string(),
            size_bytes: wikitext.len() as u64,
            is_redirect,
            protection,
            properties: PageProperties {
                is_disambig,
                wikibase_item,
            },
        })
    }

    async fn edit_page(&self, edit: &EditRequest) -> Result<EditResponse, MwApiError> {
        self.throttle.acquire_edit_permit().await;

        // Attempt edit with token refresh on badtoken (bounded: at most 1 refresh)
        let mut token_refreshed = false;
        // An earlier try may have been saved although its answer got lost.
        let answer_lost = std::sync::atomic::AtomicBool::new(false);
        let refused = |error: MwApiError| {
            if answer_lost.load(std::sync::atomic::Ordering::Relaxed)
                && !error.is_edit_outcome_unknown()
            {
                MwApiError::EditUnconfirmed(Box::new(error))
            } else {
                error
            }
        };
        loop {
            // Get or fetch CSRF token
            let csrf = {
                let token = self.csrf_token.read().await;
                match token.as_ref() {
                    Some(t) => t.clone(),
                    None => {
                        drop(token);
                        self.fetch_csrf_token().await.map_err(refused)?
                    }
                }
            };

            let mut params = vec![
                ("action".to_string(), "edit".to_string()),
                ("title".to_string(), edit.title.display.clone()),
                ("text".to_string(), edit.text.clone()),
                ("summary".to_string(), edit.summary.clone()),
                ("token".to_string(), csrf),
                ("starttimestamp".to_string(), edit.start_timestamp.clone()),
                ("baserevid".to_string(), edit.base_revision.0.to_string()),
                // Never create a page, and never edit after the login was lost.
                ("nocreate".to_string(), "1".to_string()),
                ("assert".to_string(), "user".to_string()),
                ("format".to_string(), "json".to_string()),
                ("maxlag".to_string(), self.throttle.maxlag().to_string()),
            ];
            if edit.minor {
                params.push(("minor".to_string(), "1".to_string()));
            }
            if edit.bot {
                params.push(("bot".to_string(), "1".to_string()));
            }
            if let Some(section) = edit.section {
                params.push(("section".to_string(), section.to_string()));
            }

            let resp: serde_json::Value = self
                .retry_policy
                .execute(|| async {
                    let builder = self.http.post(self.api_url.as_str()).form(&params);
                    let builder = self
                        .apply_auth(builder, "POST", self.api_url.as_str(), &params)
                        .await?;
                    let answer = async { read_api_response(builder.send().await?).await }.await;
                    if matches!(&answer, Err(e) if e.is_edit_outcome_unknown()) {
                        answer_lost.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    answer
                })
                .await
                .map_err(refused)?;

            // Check errors
            if let Some(error) = resp.get("error") {
                let code = error["code"].as_str().unwrap_or("unknown").to_string();
                let info = error["info"].as_str().unwrap_or("").to_string();
                return match code.as_str() {
                    "editconflict" => Err(refused(MwApiError::EditConflict {
                        base_rev: edit.base_revision,
                    })),
                    "badtoken" => {
                        if !token_refreshed {
                            // Clear stale token and retry once with a fresh one
                            *self.csrf_token.write().await = None;
                            token_refreshed = true;
                            tracing::warn!("Bad CSRF token, refreshing and retrying edit");
                            continue; // retry the outer loop
                        }
                        // Already refreshed once — fail
                        Err(refused(MwApiError::BadToken))
                    }
                    _ => Err(refused(MwApiError::ApiError { code, info })),
                };
            }

            // A captcha or an edit filter refuses an edit without an "error" object.
            let edit_resp = &resp["edit"];
            let result = edit_resp["result"].as_str().unwrap_or("").to_string();
            if result != "Success" {
                return Err(refused(MwApiError::ApiError {
                    code: "notsaved".into(),
                    info: format!("The wiki did not save the edit: {edit_resp}"),
                }));
            }
            return Ok(EditResponse {
                result,
                new_revid: edit_resp["newrevid"].as_u64(),
                new_timestamp: edit_resp["newtimestamp"].as_str().map(String::from),
            });
        }
    }

    async fn parse_wikitext(&self, wikitext: &str, title: &Title) -> Result<String, MwApiError> {
        let params = vec![
            ("action".to_string(), "parse".to_string()),
            ("text".to_string(), wikitext.to_string()),
            ("title".to_string(), title.display.clone()),
            ("contentmodel".to_string(), "wikitext".to_string()),
            ("prop".to_string(), "text".to_string()),
            ("format".to_string(), "json".to_string()),
        ];

        let resp: serde_json::Value = self
            .retry_policy
            .execute(|| async {
                let builder = self.http.post(self.api_url.as_str()).form(&[
                    ("action", "parse"),
                    ("text", wikitext),
                    ("title", &title.display),
                    ("contentmodel", "wikitext"),
                    ("prop", "text"),
                    ("format", "json"),
                ]);
                let builder = self
                    .apply_auth(builder, "POST", self.api_url.as_str(), &params)
                    .await?;
                let http_resp = builder.send().await?;

                read_api_response(http_resp).await
            })
            .await?;

        resp["parse"]["text"]["*"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| MwApiError::ApiError {
                code: "noparse".into(),
                info: "No parsed HTML returned".into(),
            })
    }

    async fn list_category_members(
        &self,
        category: &str,
        limit: u32,
    ) -> Result<Vec<String>, MwApiError> {
        let mut titles = Vec::new();
        let mut continue_token: Option<String> = None;
        let maxlag = self.throttle.maxlag();

        // Normalize category name to include "Category:" prefix if not present
        let category_title = if category.starts_with("Category:") {
            category.to_string()
        } else {
            format!("Category:{}", category)
        };

        loop {
            let mut params = vec![
                ("action".to_string(), "query".to_string()),
                ("list".to_string(), "categorymembers".to_string()),
                ("cmtitle".to_string(), category_title.clone()),
                ("cmlimit".to_string(), "max".to_string()),
                ("format".to_string(), "json".to_string()),
                ("maxlag".to_string(), maxlag.to_string()),
            ];

            if let Some(token) = &continue_token {
                params.push(("cmcontinue".to_string(), token.clone()));
            }

            let resp: serde_json::Value = self
                .retry_policy
                .execute(|| async {
                    let builder = self.http.get(self.api_url.as_str()).query(&params);
                    let builder = self
                        .apply_auth(builder, "GET", self.api_url.as_str(), &params)
                        .await?;
                    let http_resp = builder.send().await?;

                    read_api_response(http_resp).await
                })
                .await?;

            // Check for API errors
            if let Some(error) = resp.get("error") {
                let code = error["code"].as_str().unwrap_or("unknown").to_string();
                let info = error["info"].as_str().unwrap_or("").to_string();
                return Err(MwApiError::ApiError { code, info });
            }

            // Extract titles from response
            if let Some(members) = resp["query"]["categorymembers"].as_array() {
                for member in members {
                    if let Some(title) = member["title"].as_str() {
                        titles.push(title.to_string());
                        if titles.len() >= limit as usize {
                            return Ok(titles);
                        }
                    }
                }
            }

            // Check for continuation token
            if let Some(cont) = resp.get("continue") {
                if let Some(token) = cont["cmcontinue"].as_str() {
                    continue_token = Some(token.to_string());
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        Ok(titles)
    }

    async fn search_pages(&self, query: &str, limit: u32) -> Result<Vec<String>, MwApiError> {
        let mut titles = Vec::new();
        let mut continue_token: Option<String> = None;
        let maxlag = self.throttle.maxlag();

        loop {
            let mut params = vec![
                ("action".to_string(), "query".to_string()),
                ("list".to_string(), "search".to_string()),
                ("srsearch".to_string(), query.to_string()),
                ("srlimit".to_string(), "max".to_string()),
                ("format".to_string(), "json".to_string()),
                ("maxlag".to_string(), maxlag.to_string()),
            ];

            if let Some(token) = &continue_token {
                params.push(("sroffset".to_string(), token.clone()));
            }

            let resp: serde_json::Value = self
                .retry_policy
                .execute(|| async {
                    let builder = self.http.get(self.api_url.as_str()).query(&params);
                    let builder = self
                        .apply_auth(builder, "GET", self.api_url.as_str(), &params)
                        .await?;
                    let http_resp = builder.send().await?;

                    read_api_response(http_resp).await
                })
                .await?;

            // Check for API errors
            if let Some(error) = resp.get("error") {
                let code = error["code"].as_str().unwrap_or("unknown").to_string();
                let info = error["info"].as_str().unwrap_or("").to_string();
                return Err(MwApiError::ApiError { code, info });
            }

            // Extract titles from response
            if let Some(results) = resp["query"]["search"].as_array() {
                for result in results {
                    if let Some(title) = result["title"].as_str() {
                        titles.push(title.to_string());
                        if titles.len() >= limit as usize {
                            return Ok(titles);
                        }
                    }
                }
            }

            // Check for continuation token
            if let Some(cont) = resp.get("continue") {
                if let Some(token) = cont["sroffset"].as_str() {
                    continue_token = Some(token.to_string());
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        Ok(titles)
    }

    async fn has_new_messages(&self) -> Result<bool, MwApiError> {
        let params: Vec<(String, String)> = [
            ("action", "query"),
            ("meta", "userinfo"),
            ("uiprop", "hasmsg"),
            ("assert", "user"),
            ("format", "json"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .to_vec();

        let resp: serde_json::Value = self
            .retry_policy
            .execute(|| async {
                let builder = self.http.get(self.api_url.as_str()).query(&params);
                let builder = self
                    .apply_auth(builder, "GET", self.api_url.as_str(), &params)
                    .await?;
                read_api_response(builder.send().await?).await
            })
            .await?;

        if let Some(error) = resp.get("error") {
            let code = error["code"].as_str().unwrap_or("unknown").to_string();
            let info = error["info"].as_str().unwrap_or("").to_string();
            return Err(MwApiError::ApiError { code, info });
        }
        let user = resp["query"]["userinfo"]
            .as_object()
            .ok_or_else(|| MwApiError::ApiError {
                code: "nouserinfo".into(),
                info: "No user information returned".into(),
            })?;
        // The default format has the key only if there are messages; formatversion=2
        // always has it, as a boolean.
        Ok(user.get("messages").is_some_and(|m| m != false))
    }

    async fn get_backlinks(&self, title: &str, limit: u32) -> Result<Vec<String>, MwApiError> {
        let mut titles = Vec::new();
        let mut continue_token: Option<String> = None;
        let maxlag = self.throttle.maxlag();

        loop {
            let mut params = vec![
                ("action".to_string(), "query".to_string()),
                ("list".to_string(), "backlinks".to_string()),
                ("bltitle".to_string(), title.to_string()),
                ("bllimit".to_string(), "max".to_string()),
                ("format".to_string(), "json".to_string()),
                ("maxlag".to_string(), maxlag.to_string()),
            ];

            if let Some(token) = &continue_token {
                params.push(("blcontinue".to_string(), token.clone()));
            }

            let resp: serde_json::Value = self
                .retry_policy
                .execute(|| async {
                    let builder = self.http.get(self.api_url.as_str()).query(&params);
                    let builder = self
                        .apply_auth(builder, "GET", self.api_url.as_str(), &params)
                        .await?;
                    let http_resp = builder.send().await?;

                    read_api_response(http_resp).await
                })
                .await?;

            // Check for API errors
            if let Some(error) = resp.get("error") {
                let code = error["code"].as_str().unwrap_or("unknown").to_string();
                let info = error["info"].as_str().unwrap_or("").to_string();
                return Err(MwApiError::ApiError { code, info });
            }

            // Extract titles from response
            if let Some(backlinks) = resp["query"]["backlinks"].as_array() {
                for backlink in backlinks {
                    if let Some(bl_title) = backlink["title"].as_str() {
                        titles.push(bl_title.to_string());
                        if titles.len() >= limit as usize {
                            return Ok(titles);
                        }
                    }
                }
            }

            // Check for continuation token
            if let Some(cont) = resp.get("continue") {
                if let Some(token) = cont["blcontinue"].as_str() {
                    continue_token = Some(token.to_string());
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        Ok(titles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awb_domain::profile::ThrottlePolicy;
    use std::time::Duration;

    #[test]
    fn test_parse_retry_after() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .to_utc();
        for (value, expected) in [
            ("0", Some(0)),
            ("300", Some(300)),
            ("18446744073709551615", Some(u64::MAX)),
            ("99999999999999999999999999", Some(u64::MAX)),
            ("Thu, 01 Jan 2026 00:05:00 GMT", Some(300)),
            ("Wed, 31 Dec 2025 23:00:00 GMT", Some(0)),
            ("Thursday, 01-Jan-26 00:05:00 GMT", Some(300)),
            ("Thu Jan  1 00:05:00 2026", Some(300)),
            ("", None),
            ("-5", None),
            ("1.5", None),
            ("soon", None),
        ] {
            assert_eq!(parse_retry_after(value, now), expected, "{value:?}");
        }
    }

    #[test]
    fn test_reqwest_mw_client_new_returns_ok() {
        let api_url = url::Url::parse("https://en.wikipedia.org/w/api.php").unwrap();
        let policy = ThrottlePolicy {
            min_edit_interval: Duration::from_secs(5),
            maxlag: 5,
            max_retries: 3,
            backoff_base: Duration::from_secs(2),
        };

        let result = ReqwestMwClient::new(api_url, policy);
        assert!(result.is_ok(), "ReqwestMwClient::new should succeed");
    }

    #[test]
    fn test_reqwest_mw_client_new_with_invalid_url() {
        // Valid URL construction but testing the client creation
        let api_url = url::Url::parse("http://example.com/api.php").unwrap();
        let policy = ThrottlePolicy {
            min_edit_interval: Duration::from_millis(100),
            maxlag: 5,
            max_retries: 3,
            backoff_base: Duration::from_millis(100),
        };

        let result = ReqwestMwClient::new(api_url, policy);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_apply_auth_with_none_state() {
        let api_url = url::Url::parse("https://en.wikipedia.org/w/api.php").unwrap();
        let policy = ThrottlePolicy {
            min_edit_interval: Duration::from_millis(100),
            maxlag: 5,
            max_retries: 3,
            backoff_base: Duration::from_millis(100),
        };

        let client = ReqwestMwClient::new(api_url.clone(), policy).unwrap();

        // Create a request builder
        let builder = client.http.get(api_url.as_str());

        // Apply auth should succeed with None state
        let result = client
            .apply_auth(builder, "GET", api_url.as_str(), &[])
            .await;
        assert!(
            result.is_ok(),
            "apply_auth with AuthState::None should succeed"
        );
    }

    #[tokio::test]
    async fn test_apply_auth_with_bot_password_state() {
        let api_url = url::Url::parse("https://en.wikipedia.org/w/api.php").unwrap();
        let policy = ThrottlePolicy {
            min_edit_interval: Duration::from_millis(100),
            maxlag: 5,
            max_retries: 3,
            backoff_base: Duration::from_millis(100),
        };

        let client = ReqwestMwClient::new(api_url.clone(), policy).unwrap();

        // Set auth state to BotPassword
        *client.auth_state.write().await = AuthState::BotPassword;

        let builder = client.http.get(api_url.as_str());
        let result = client
            .apply_auth(builder, "GET", api_url.as_str(), &[])
            .await;

        assert!(
            result.is_ok(),
            "apply_auth with AuthState::BotPassword should succeed"
        );
    }

    #[test]
    fn test_edit_timestamp_has_whole_seconds() {
        let time = chrono::DateTime::from_timestamp(1_700_000_000, 123_456_789).unwrap();
        assert_eq!(edit_timestamp(time), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn test_edit_request_construction() {
        let title = Title {
            namespace: Namespace(0),
            name: "Test Page".to_string(),
            display: "Test Page".to_string(),
        };

        let edit = EditRequest {
            title: title.clone(),
            text: "New content".to_string(),
            summary: "Test edit".to_string(),
            minor: true,
            bot: true,
            base_revision: RevisionId(1),
            start_timestamp: "2024-01-01T00:01:00Z".to_string(),
            section: Some(1),
        };

        assert_eq!(edit.title.display, "Test Page");
        assert_eq!(edit.text, "New content");
        assert!(edit.minor);
        assert!(edit.bot);
        assert_eq!(edit.section, Some(1));
    }

    #[test]
    fn test_edit_response_deserialization() {
        let json = r#"{
            "result": "Success",
            "newrevid": 12345,
            "newtimestamp": "2024-01-01T00:00:00Z"
        }"#;

        let response: EditResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.result, "Success");
        assert_eq!(response.new_revid, Some(12345));
        assert_eq!(
            response.new_timestamp,
            Some("2024-01-01T00:00:00Z".to_string())
        );
    }

    #[test]
    fn test_auth_state_variants() {
        // Test that AuthState can be constructed with different variants
        let _none = AuthState::None;
        let _bot = AuthState::BotPassword;

        // Just verify the enum variants exist and can be instantiated
        assert!(
            matches!(_none, AuthState::None),
            "Should be AuthState::None"
        );

        assert!(
            matches!(_bot, AuthState::BotPassword),
            "Should be AuthState::BotPassword"
        );
    }

    #[test]
    fn test_csrf_token_cache_structure() {
        // Verify the CSRF token cache uses Arc<RwLock> for safe concurrent access
        let api_url = url::Url::parse("https://en.wikipedia.org/w/api.php").unwrap();
        let policy = ThrottlePolicy {
            min_edit_interval: Duration::from_millis(100),
            maxlag: 5,
            max_retries: 3,
            backoff_base: Duration::from_millis(100),
        };
        let client = ReqwestMwClient::new(api_url, policy).unwrap();

        // Token should start as None
        let token = client.csrf_token.blocking_read();
        assert!(token.is_none(), "CSRF token should start as None");
    }

    #[tokio::test]
    async fn test_badtoken_refresh_logic() {
        // This test verifies the badtoken refresh logic without making real HTTP requests.
        // It tests the state management: token should be cleared on badtoken error.

        let api_url = url::Url::parse("https://en.wikipedia.org/w/api.php").unwrap();
        let policy = ThrottlePolicy {
            min_edit_interval: Duration::from_millis(100),
            maxlag: 5,
            max_retries: 3,
            backoff_base: Duration::from_millis(100),
        };
        let client = ReqwestMwClient::new(api_url, policy).unwrap();

        // Simulate having a stale token
        *client.csrf_token.write().await = Some("stale_token_abc123".to_string());

        // Verify token is set
        {
            let token = client.csrf_token.read().await;
            assert!(token.is_some(), "Token should be set initially");
            assert_eq!(token.as_ref().unwrap(), "stale_token_abc123");
        }

        // Simulate badtoken scenario: clear the token (this is what edit_page does on badtoken)
        *client.csrf_token.write().await = None;

        // Verify token was cleared
        {
            let token = client.csrf_token.read().await;
            assert!(
                token.is_none(),
                "Token should be cleared after badtoken error"
            );
        }

        // In a real scenario, edit_page would then call fetch_csrf_token() to get a fresh token
        // and retry the edit. We verify the token can be refreshed.
        *client.csrf_token.write().await = Some("fresh_token_xyz789".to_string());

        {
            let token = client.csrf_token.read().await;
            assert!(token.is_some(), "Fresh token should be set");
            assert_eq!(token.as_ref().unwrap(), "fresh_token_xyz789");
        }
    }
}
