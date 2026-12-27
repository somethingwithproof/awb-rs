// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

use crate::error::MwApiError;
use reqwest::Client;
use serde::Deserialize;
use tracing::info;

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct LoginResponse {
    login: LoginResult,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct LoginResult {
    result: String,
    #[serde(default)]
    reason: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct TokenResponse {
    query: TokenQuery,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct TokenQuery {
    tokens: Tokens,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct Tokens {
    #[serde(rename = "logintoken")]
    login_token: Option<String>,
    #[serde(rename = "csrftoken")]
    csrf_token: Option<String>,
}

/// Refuses to send secrets in clear text, except to this computer.
pub fn require_https(wiki: &url::Url) -> Result<(), MwApiError> {
    let local = match wiki.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if wiki.scheme() != "https" && !local {
        return Err(MwApiError::AuthError {
            reason: format!("{wiki} does not use https, so secrets would be readable in transit"),
        });
    }
    Ok(())
}

/// Turns a redirect into an error. Clients that send credentials do not follow
/// redirects, because the request could end up at another host.
pub(crate) fn refuse_redirect(resp: reqwest::Response) -> Result<reqwest::Response, MwApiError> {
    if resp.status().is_redirection() {
        return Err(MwApiError::Http {
            status: resp.status().as_u16(),
            url: resp.url().to_string(),
            body: "Redirects are not followed".into(),
        });
    }
    Ok(resp)
}

pub async fn fetch_login_token(client: &Client, api_url: &url::Url) -> Result<String, MwApiError> {
    let resp = client
        .get(api_url.as_str())
        .query(&[
            ("action", "query"),
            ("meta", "tokens"),
            ("type", "login"),
            ("format", "json"),
        ])
        .send()
        .await?;
    let resp: serde_json::Value = refuse_redirect(resp)?.json().await?;

    resp["query"]["tokens"]["logintoken"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| MwApiError::AuthError {
            reason: "No login token returned".into(),
        })
}

pub async fn login_bot_password(
    client: &Client,
    api_url: &url::Url,
    username: &str,
    password: &str,
) -> Result<(), MwApiError> {
    require_https(api_url)?;
    let token = fetch_login_token(client, api_url).await?;

    let resp = client
        .post(api_url.as_str())
        .form(&[
            ("action", "login"),
            ("lgname", username),
            ("lgpassword", password),
            ("lgtoken", &token),
            ("format", "json"),
        ])
        .send()
        .await?;
    let resp: serde_json::Value = refuse_redirect(resp)?.json().await?;

    let result = resp["login"]["result"].as_str().unwrap_or("");
    if result == "Success" {
        info!(username, "Login successful");
        Ok(())
    } else {
        let reason = resp["login"]["reason"]
            .as_str()
            .unwrap_or("Unknown")
            .to_string();
        Err(MwApiError::AuthError { reason })
    }
}

pub async fn fetch_csrf_token(client: &Client, api_url: &url::Url) -> Result<String, MwApiError> {
    let resp = client
        .get(api_url.as_str())
        .query(&[
            ("action", "query"),
            ("meta", "tokens"),
            ("type", "csrf"),
            ("format", "json"),
        ])
        .send()
        .await?;
    let resp: serde_json::Value = refuse_redirect(resp)?.json().await?;

    resp["query"]["tokens"]["csrftoken"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| MwApiError::AuthError {
            reason: "No CSRF token returned".into(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn random_password() -> String {
        use std::hash::{BuildHasher, Hasher};
        std::hash::RandomState::new()
            .build_hasher()
            .finish()
            .to_string()
    }

    #[test]
    fn test_require_https_except_for_this_computer() {
        for ok in [
            "https://wiki.example/w/api.php",
            "http://localhost:8080/api.php",
            "http://127.0.0.1/api.php",
            "http://[::1]/api.php",
        ] {
            require_https(&Url::parse(ok).unwrap()).expect(ok);
        }
        for bad in [
            "http://wiki.example/w/api.php",
            "http://localhost.example/api.php",
            "http://192.168.1.2/api.php",
        ] {
            assert!(require_https(&Url::parse(bad).unwrap()).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn test_login_refuses_clear_text() {
        let wiki = Url::parse("http://wiki.invalid/w/api.php").unwrap();
        let err = login_bot_password(&Client::new(), &wiki, "TestBot", &random_password())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not use https"), "{err}");
    }
}
