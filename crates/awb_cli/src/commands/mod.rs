// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

pub mod bot;
pub mod export;
pub mod list;
pub mod login;
pub mod oauth;
pub mod run;

/// Reads the rules for `run` and `bot`. Also returns a name for them that changes
/// with their text.
async fn load_rules(
    path: &std::path::Path,
) -> anyhow::Result<(awb_engine::transform::TransformEngine, String)> {
    use anyhow::Context;
    let text = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("Cannot read the rules file {}", path.display()))?;
    let engine = awb_engine::rules_file::parse(&text)
        .with_context(|| format!("Cannot use the rules file {}", path.display()))?;
    // FNV-1a. The hashes in std may change between Rust versions.
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let name = path.file_name().unwrap_or_default().display();
    Ok((engine, format!("{name} {hash:016x}")))
}

use anyhow::{Context, Result};
use awb_domain::i18n::Catalog;
use awb_domain::profile::AuthMethod;
use awb_mw_api::client::{MediaWikiClient, ReqwestMwClient};
use awb_security::CredentialPort;
use awb_storage::TomlConfigStore;
use console::style;
use std::path::Path;
use url::Url;

pub(crate) fn emit_stdout_line(line: &str) {
    let _ = console::Term::stdout().write_line(line);
}

pub(crate) fn bot_password_username<'a>(
    auth_method: &'a AuthMethod,
    cat: &Catalog,
) -> Result<&'a str> {
    match auth_method {
        AuthMethod::BotPassword { username } => Ok(username.as_str()),
        AuthMethod::OAuth2 { .. } => anyhow::bail!("{}", cat.err_oauth2_unimplemented),
        AuthMethod::OAuth1 { .. } => anyhow::bail!("{}", cat.err_oauth1_unimplemented),
    }
}

pub(crate) async fn authenticate_client<C: MediaWikiClient>(
    client: &C,
    auth_method: &AuthMethod,
    password: &str,
    cat: &Catalog,
) -> Result<()> {
    print!("{}", cat.msg_logging_in);
    let username = bot_password_username(auth_method, cat)?;

    client
        .login_bot_password(username, password)
        .await
        .context(cat.err_login_failed)?;
    println!("{}", style("✓").green().bold());

    // Fetch CSRF token
    print!("{}", cat.msg_fetching_csrf);
    client
        .fetch_csrf_token()
        .await
        .context(cat.err_fetch_csrf)?;
    println!("{}", style("✓").green().bold());

    Ok(())
}

/// A bot password with the wiki and account it belongs to, kept in one keyring entry.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedLogin {
    wiki: Url,
    username: String,
    password: String,
}

fn login_entry(auth_profile: &str) -> String {
    format!("{auth_profile}_login")
}

pub(crate) fn save_login(
    cred_store: &dyn CredentialPort,
    auth_profile: &str,
    wiki: &Url,
    username: &str,
    password: &str,
) -> Result<()> {
    let saved = serde_json::to_string(&SavedLogin {
        wiki: wiki.clone(),
        username: username.to_string(),
        password: password.to_string(),
    })?;
    cred_store.set_password(&login_entry(auth_profile), &saved)?;
    // Earlier versions saved the password here, without its wiki. Leave the entry
    // alone if it is the login of another profile, such as "x" for "x_login".
    if let Ok(old) = cred_store.get_password(auth_profile)
        && serde_json::from_str::<SavedLogin>(&old).is_err()
    {
        let _ = cred_store.delete_password(auth_profile);
    }
    Ok(())
}

/// Returns the saved password, but only for the wiki and account it was saved for.
fn load_login(
    cred_store: &dyn CredentialPort,
    auth_profile: &str,
    wiki: &Url,
    username: &str,
    cat: &Catalog,
) -> Result<String> {
    let saved = cred_store
        .get_password(&login_entry(auth_profile))
        .context(cat.err_no_stored_creds)?;
    // The parse error is dropped, as it could repeat part of the entry.
    let saved: SavedLogin =
        serde_json::from_str(&saved).map_err(|_| anyhow::anyhow!(cat.err_no_stored_creds))?;
    if saved.wiki != *wiki || saved.username != username {
        anyhow::bail!(
            "The password saved for {auth_profile} belongs to {} on {}, not {username} on {wiki}. \
             Run login again.",
            saved.username,
            saved.wiki
        );
    }
    Ok(saved.password)
}

/// Returns the signed-in client, the password to redact, and the name of the account.
pub(crate) async fn connect_authenticated_client(
    wiki: &Url,
    profile_path: &Path,
    auth_profile: &str,
    cred_store: &dyn CredentialPort,
    cat: &Catalog,
) -> Result<(ReqwestMwClient, String, String)> {
    // Load profile
    let config_store = TomlConfigStore::new(profile_path);
    let profile = config_store
        .load_profile(auth_profile)
        .context(cat.err_load_profile)?;

    if profile.api_url != *wiki {
        anyhow::bail!(
            "--wiki {wiki} does not match api_url {} in the profile",
            profile.api_url
        );
    }

    awb_mw_api::auth::require_https(wiki)?;

    // Get credentials
    let username = bot_password_username(&profile.auth_method, cat)?;
    let password = load_login(cred_store, auth_profile, wiki, username, cat)?;

    // Create client and login
    let client = ReqwestMwClient::new(wiki.clone(), profile.throttle_policy.clone())
        .context(cat.err_create_http_client)?;

    authenticate_client(&client, &profile.auth_method, &password, cat).await?;

    let account = account_name(username);
    Ok((client, password, account))
}

/// The account of a bot password name such as `Example_bot@awb`, as pages name it in
/// `{{bots}}`.
fn account_name(username: &str) -> String {
    let account = username.split('@').next().unwrap_or(username);
    account.replace('_', " ").trim().to_string()
}

#[cfg(test)]
pub(crate) mod test_support {
    use async_trait::async_trait;
    use awb_domain::profile::{AuthMethod, Profile, ThrottlePolicy};
    use awb_domain::types::{
        Namespace, PageContent, PageId, PageProperties, ProtectionInfo, RevisionId, Title,
    };
    use awb_mw_api::client::{EditRequest, EditResponse, MediaWikiClient};
    use awb_mw_api::error::MwApiError;
    use awb_mw_api::oauth::{OAuth1Config, OAuthSession};
    use awb_storage::TomlConfigStore;
    use chrono::Utc;
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use url::Url;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct TestTempDir(PathBuf);

    impl TestTempDir {
        pub(crate) fn new(prefix: &str) -> Self {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "awb-cli-test-{prefix}-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn dummy_credential() -> String {
        std::env::var("AWB_TEST_CRED").unwrap_or_default()
    }

    pub(crate) fn random_password() -> String {
        use std::hash::{BuildHasher, Hasher};
        std::hash::RandomState::new()
            .build_hasher()
            .finish()
            .to_string()
    }

    /// An engine that changes two spaces to one.
    pub(crate) fn double_space_rule() -> awb_engine::transform::TransformEngine {
        awb_engine::rules_file::parse(DOUBLE_SPACE_RULE).expect("valid rules")
    }

    pub(crate) fn write_test_rules(dir: &Path) -> PathBuf {
        let path = dir.join("rules.toml");
        std::fs::write(&path, DOUBLE_SPACE_RULE).expect("write rules file");
        path
    }

    const DOUBLE_SPACE_RULE: &str = "[[rules]]\nfind = \"  \"\nreplace = \" \"";

    pub(crate) fn write_test_profile(path: &Path, id: &str, wiki: &Url) {
        let store = TomlConfigStore::new(path);
        let profile = Profile {
            id: id.to_string(),
            name: "Test Bot".to_string(),
            api_url: wiki.clone(),
            auth_method: AuthMethod::BotPassword {
                username: "TestBot@bot".to_string(),
            },
            default_namespaces: HashSet::new(),
            throttle_policy: ThrottlePolicy::default(),
        };
        store.save_profile(&profile).expect("save test profile");
    }

    pub(crate) struct MockMwClient {
        pub(crate) pages: HashMap<String, PageContent>,
        pub(crate) fail_login: bool,
        pub(crate) fail_csrf: bool,
        pub(crate) fail_edit: bool,
        pub(crate) asks_for_long_delay: bool,
        pub(crate) has_messages: bool,
        pub(crate) edits: std::sync::atomic::AtomicUsize,
    }

    impl MockMwClient {
        pub(crate) fn new() -> Self {
            Self {
                pages: HashMap::new(),
                fail_login: false,
                fail_csrf: false,
                fail_edit: false,
                asks_for_long_delay: false,
                has_messages: false,
                edits: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        pub(crate) fn add_page(&mut self, title: &str, wikitext: &str) {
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
    impl MediaWikiClient for MockMwClient {
        async fn login_bot_password(
            &self,
            _username: &str,
            _password: &str,
        ) -> Result<(), MwApiError> {
            if self.fail_login {
                return Err(MwApiError::ApiError {
                    code: "loginfailed".to_string(),
                    info: "bad credentials".to_string(),
                });
            }
            Ok(())
        }

        async fn login_oauth1(&self, _config: OAuth1Config) -> Result<(), MwApiError> {
            Ok(())
        }

        async fn login_oauth2(&self, _session: OAuthSession) -> Result<(), MwApiError> {
            Ok(())
        }

        async fn has_new_messages(&self) -> Result<bool, MwApiError> {
            Ok(self.has_messages)
        }

        async fn fetch_csrf_token(&self) -> Result<String, MwApiError> {
            if self.fail_csrf {
                return Err(MwApiError::ApiError {
                    code: "csrffailed".to_string(),
                    info: "token unavailable".to_string(),
                });
            }
            Ok("mock+\\".to_string())
        }

        async fn get_page(&self, title: &Title) -> Result<PageContent, MwApiError> {
            if self.asks_for_long_delay {
                return Err(MwApiError::RetryAfterTooLong {
                    cause: Box::new(MwApiError::RateLimited { retry_after: 3600 }),
                    limit: 300,
                });
            }
            self.pages
                .get(&title.display)
                .cloned()
                .ok_or_else(|| MwApiError::ApiError {
                    code: "missingtitle".to_string(),
                    info: "page not found".to_string(),
                })
        }

        async fn edit_page(&self, _edit: &EditRequest) -> Result<EditResponse, MwApiError> {
            self.edits.fetch_add(1, Ordering::Relaxed);
            if self.fail_edit {
                return Err(MwApiError::ApiError {
                    code: "hookaborted".to_string(),
                    info: "cannot edit".to_string(),
                });
            }
            Ok(EditResponse {
                result: "Success".to_string(),
                new_revid: Some(4242),
                new_timestamp: Some(Utc::now().to_rfc3339()),
            })
        }

        async fn parse_wikitext(
            &self,
            _wikitext: &str,
            _title: &Title,
        ) -> Result<String, MwApiError> {
            Ok("<p>ok</p>".to_string())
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use awb_domain::i18n::Locale;
    use awb_security::InMemoryCredentialStore;
    use secrecy::SecretString;

    #[test]
    fn test_bot_password_username_variants() {
        let cat = Locale::De.catalog();
        let bot_auth = AuthMethod::BotPassword {
            username: "WikiBot@main".to_string(),
        };
        assert_eq!(
            bot_password_username(&bot_auth, cat).unwrap(),
            "WikiBot@main"
        );

        let oauth1 = AuthMethod::OAuth1 {
            consumer_key: "ck".to_string(),
            consumer_secret: SecretString::new("cs".to_string().into()),
            access_token: "at".to_string(),
            access_secret: SecretString::new("as".to_string().into()),
        };
        let err1 = bot_password_username(&oauth1, cat).unwrap_err();
        assert!(err1.to_string().contains(cat.err_oauth1_unimplemented));

        let oauth2 = AuthMethod::OAuth2 {
            client_id: "cid".to_string(),
            client_secret: SecretString::new("csec".to_string().into()),
        };
        let err2 = bot_password_username(&oauth2, cat).unwrap_err();
        assert!(err2.to_string().contains(cat.err_oauth2_unimplemented));
    }

    #[tokio::test]
    async fn test_authenticate_client_success_and_failures() {
        let cat = Locale::De.catalog();
        let auth = AuthMethod::BotPassword {
            username: "Bot@main".to_string(),
        };

        let cred = test_support::dummy_credential();
        let ok_client = test_support::MockMwClient::new();
        authenticate_client(&ok_client, &auth, &cred, cat)
            .await
            .expect("auth succeeds");

        let mut fail_login = test_support::MockMwClient::new();
        fail_login.fail_login = true;
        let err = authenticate_client(&fail_login, &auth, &cred, cat)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(cat.err_login_failed));

        let mut fail_csrf = test_support::MockMwClient::new();
        fail_csrf.fail_csrf = true;
        let err = authenticate_client(&fail_csrf, &auth, &cred, cat)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(cat.err_fetch_csrf));
    }

    #[tokio::test]
    async fn test_connect_authenticated_client_uses_saved_password() {
        assert_eq!(account_name("Example_bot@awb"), "Example bot");
        assert_eq!(account_name("Example"), "Example");

        let tmp = test_support::TestTempDir::new("connect-saved");
        // Nothing listens here: reaching the login step is what proves the
        // saved password was found.
        let wiki = Url::parse("http://127.0.0.1:9/w/api.php").unwrap();
        let cat = Locale::En.catalog();
        let profile_path = tmp.path().join("config.toml");
        test_support::write_test_profile(&profile_path, "default", &wiki);
        let store = InMemoryCredentialStore::new();
        save_login(
            &store,
            "default",
            &wiki,
            "TestBot@bot",
            &test_support::dummy_credential(),
        )
        .expect("save login");

        let err = connect_authenticated_client(&wiki, &profile_path, "default", &store, cat)
            .await
            .err()
            .expect("login cannot succeed without a server");
        assert!(err.to_string().contains(cat.err_login_failed), "{err:#}");
    }

    #[tokio::test]
    async fn test_connect_authenticated_client_refuses_another_wiki() {
        let tmp = test_support::TestTempDir::new("connect-mismatch");
        let cat = Locale::En.catalog();
        let profile_path = tmp.path().join("config.toml");
        let profile_wiki = Url::parse("http://127.0.0.1:9/w/api.php").unwrap();
        test_support::write_test_profile(&profile_path, "default", &profile_wiki);
        let store = InMemoryCredentialStore::new();
        save_login(
            &store,
            "default",
            &profile_wiki,
            "TestBot@bot",
            &test_support::dummy_credential(),
        )
        .expect("save login");

        let other = Url::parse("http://127.0.0.2:9/w/api.php").unwrap();
        let err = connect_authenticated_client(&other, &profile_path, "default", &store, cat)
            .await
            .err()
            .expect("must refuse to send the password");
        assert!(err.to_string().contains("does not match"), "{err:#}");
    }

    #[tokio::test]
    async fn test_saved_password_is_only_used_for_its_own_wiki() {
        let tmp = test_support::TestTempDir::new("connect-other-file");
        let cat = Locale::En.catalog();
        let saved_for = Url::parse("http://127.0.0.1:9/w/api.php").unwrap();
        let other = Url::parse("http://127.0.0.2:9/w/api.php").unwrap();
        let store = InMemoryCredentialStore::new();
        // Not empty, so that the checks below can find it in a message.
        let password = test_support::random_password();
        store.set_password("default", &password).unwrap();
        save_login(&store, "default", &saved_for, "TestBot@bot", &password).expect("save login");
        assert!(store.get_password("default").is_err(), "old entry removed");

        save_login(&store, "default_login", &other, "Other@bot", &password).expect("save login");
        load_login(&store, "default", &saved_for, "TestBot@bot", cat).expect("still saved");

        // Another profile file can use the same profile name for another wiki.
        let profile_path = tmp.path().join("other.toml");
        test_support::write_test_profile(&profile_path, "default", &other);
        let err = connect_authenticated_client(&other, &profile_path, "default", &store, cat)
            .await
            .err()
            .expect("must refuse to send the password");
        assert!(err.to_string().contains("belongs to"), "{err:#}");
        assert!(!format!("{err:#}").contains(&password));

        let err = load_login(&store, "default", &saved_for, "Other@bot", cat).unwrap_err();
        assert!(err.to_string().contains("belongs to"), "{err:#}");

        // An entry that cannot be read is reported without its content.
        store.set_password("default_login", &password).unwrap();
        let err = load_login(&store, "default", &saved_for, "TestBot@bot", cat).unwrap_err();
        assert!(err.to_string().contains(cat.err_no_stored_creds));
        assert!(!format!("{err:#}").contains(&password));
    }

    #[tokio::test]
    async fn test_connect_authenticated_client_missing_profile_and_creds() {
        let tmp = test_support::TestTempDir::new("connect");
        let wiki = Url::parse("https://en.wikipedia.org/w/api.php").unwrap();
        let cat = Locale::Fr.catalog();

        let store = InMemoryCredentialStore::new();
        let missing_path = tmp.path().join("missing.toml");
        let err = connect_authenticated_client(&wiki, &missing_path, "default", &store, cat)
            .await
            .err()
            .expect("expected missing profile error");
        assert!(err.to_string().contains(cat.err_load_profile));

        let valid_path = tmp.path().join("config.toml");
        test_support::write_test_profile(&valid_path, "default", &wiki);
        let err = connect_authenticated_client(&wiki, &valid_path, "default", &store, cat)
            .await
            .err()
            .expect("expected missing credentials error");
        assert!(err.to_string().contains(cat.err_no_stored_creds));
    }
}
