// SPDX-FileCopyrightText: 2026 Thomas Vincent <thomasvincent@gmail.com>
// SPDX-License-Identifier: MIT

use awb_domain::profile::ThrottlePolicy;
use awb_domain::types::*;
use awb_mw_api::client::{EditRequest, EditResponse, MediaWikiClient, ReqwestMwClient};
use awb_mw_api::error::MwApiError;
use awb_mw_api::oauth::{OAuth2Config, oauth2_exchange_code, oauth2_refresh_token};
use std::time::Duration;
use wiremock::matchers::{
    body_string_contains, header_exists, method, query_param, query_param_is_missing,
};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Helper to create a test client pointing at a mock server
fn create_test_client(mock_url: &str) -> ReqwestMwClient {
    let api_url = url::Url::parse(mock_url).expect("Invalid mock URL");
    let policy = ThrottlePolicy {
        min_edit_interval: Duration::from_millis(10),
        maxlag: 5,
        max_retries: 3,
        backoff_base: Duration::from_millis(10),
    };
    ReqwestMwClient::new(api_url, policy).expect("Failed to create test client")
}

#[tokio::test]
async fn test_login_success() {
    let mock_server = MockServer::start().await;

    // Mock login token request
    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("meta", "tokens"))
        .and(query_param("type", "login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "tokens": {
                    "logintoken": "test_login_token+\\"
                }
            }
        })))
        .mount(&mock_server)
        .await;

    // Mock login request
    Mock::given(method("POST"))
        .and(body_string_contains("action=login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "login": {
                "result": "Success",
                "lguserid": 12345,
                "lgusername": "TestBot"
            }
        })))
        .mount(&mock_server)
        .await;

    let client = create_test_client(&mock_server.uri());
    let result = client.login_bot_password("TestBot", "testpass").await;

    assert!(
        result.is_ok(),
        "Login should succeed, got error: {:?}",
        result.err()
    );
}

#[tokio::test]
async fn test_login_failure() {
    let mock_server = MockServer::start().await;

    // Mock login token request
    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("meta", "tokens"))
        .and(query_param("type", "login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "tokens": {
                    "logintoken": "test_login_token+\\"
                }
            }
        })))
        .mount(&mock_server)
        .await;

    // Mock login failure
    Mock::given(method("POST"))
        .and(body_string_contains("action=login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "login": {
                "result": "Failed",
                "reason": "WrongPass"
            }
        })))
        .mount(&mock_server)
        .await;

    let client = create_test_client(&mock_server.uri());
    let result = client.login_bot_password("TestBot", "wrongpass").await;

    assert!(result.is_err(), "Login should fail");
    match result {
        Err(MwApiError::AuthError { reason }) => {
            assert_eq!(reason, "WrongPass");
        }
        _ => panic!("Expected AuthError"),
    }
}

#[tokio::test]
async fn test_fetch_csrf_token() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("meta", "tokens"))
        .and(query_param("type", "csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "tokens": {
                    "csrftoken": "test_csrf_token+\\"
                }
            }
        })))
        .mount(&mock_server)
        .await;

    let client = create_test_client(&mock_server.uri());
    let result = client.fetch_csrf_token().await;

    assert!(result.is_ok(), "CSRF token fetch should succeed");
    assert_eq!(result.unwrap(), "test_csrf_token+\\");
}

#[tokio::test]
async fn test_get_page() {
    let mock_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("prop", "revisions|info|pageprops"))
        .and(query_param("formatversion", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "pages": [
                    {
                        "pageid": 12345,
                        "ns": 0,
                        "title": "Test Page",
                        "revisions": [{
                            "revid": 98765,
                            "timestamp": "2024-01-15T10:30:00Z",
                            "slots": {
                                "main": {
                                    "contentmodel": "wikitext",
                                    "contentformat": "text/x-wiki",
                                    "content": "This is test content"
                                }
                            }
                        }],
                        "protection": [
                            {
                                "type": "edit",
                                "level": "autoconfirmed"
                            }
                        ],
                        "pageprops": {
                            "wikibase_item": "Q12345"
                        }
                    }
                ]
            }
        })))
        .mount(&mock_server)
        .await;

    let client = create_test_client(&mock_server.uri());
    let title = Title {
        namespace: Namespace(0),
        name: "Test Page".to_string(),
        display: "Test Page".to_string(),
    };
    let result = client.get_page(&title).await;

    assert!(result.is_ok(), "Page fetch should succeed");
    let page = result.unwrap();
    assert_eq!(page.page_id.0, 12345);
    assert_eq!(page.revision.0, 98765);
    assert_eq!(page.wikitext, "This is test content");
    assert_eq!(page.protection.edit, Some(ProtectionLevel::Autoconfirmed));
    assert_eq!(page.properties.wikibase_item, Some("Q12345".to_string()));
}

/// Answers a request for a page with `change` made to a complete `formatversion=2` page.
async fn read_page(change: impl Fn(&mut serde_json::Value)) -> Result<PageContent, MwApiError> {
    let mut page = serde_json::json!({
        "pageid": 1, "ns": 0, "title": "Test Page",
        "revisions": [{
            "revid": 2, "timestamp": "2024-01-15T10:30:00Z",
            "slots": {"main": {"contentmodel": "wikitext", "content": "text"}}
        }]
    });
    change(&mut page);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"query": {"pages": [page]}})),
        )
        .mount(&server)
        .await;
    create_test_client(&server.uri())
        .get_page(&Title::new(Namespace(0), "Test Page"))
        .await
}

#[tokio::test]
async fn test_get_page_refuses_text_it_cannot_read() {
    use serde_json::{Value, json};
    type Change = fn(&mut Value);
    let cases: [(&str, Change); 10] = [
        ("missingtitle", |p| {
            *p = json!({"ns": 0, "title": "Test Page", "missing": true});
        }),
        ("invalidtitle", |p| {
            *p = json!({"title": "<", "invalidreason": "x", "invalid": true});
        }),
        ("norevisions", |p| p["revisions"] = json!([])),
        ("texthidden", |p| {
            p["revisions"][0]["slots"]["main"] = json!({"texthidden": true});
        }),
        ("notwikitext", |p| {
            p["revisions"][0]["slots"]["main"]["contentmodel"] = json!("javascript");
        }),
        ("nocontent", |p| {
            p["revisions"][0]["slots"]["main"] =
                json!({"contentmodel": "wikitext", "textmissing": true});
        }),
        // The answer of the older format.
        ("nocontent", |p| {
            p["revisions"][0]["slots"]["main"] = json!({"contentmodel": "wikitext", "*": "text"});
        }),
        ("incompleterevision", |p| {
            p["revisions"][0]["timestamp"] = json!("yesterday");
        }),
        ("incompleterevision", |p| {
            p["revisions"][0]["timestamp"] = Value::Null;
        }),
        ("incompleterevision", |p| {
            p["revisions"][0]["revid"] = json!(0);
        }),
    ];
    for (expected, change) in cases {
        match read_page(change).await {
            Err(MwApiError::ApiError { code, .. }) => assert_eq!(code, expected),
            other => panic!("{expected}: {:?}", other.map(|p| p.wikitext)),
        }
    }
}

#[tokio::test]
async fn test_get_page_reads_empty_pages_and_redirects() {
    let page = read_page(|p| {
        p["revisions"][0]["slots"]["main"]["content"] = "".into();
        p["redirect"] = true.into();
    })
    .await
    .unwrap();

    assert_eq!(page.wikitext, "");
    assert!(page.is_redirect);
    assert!(!read_page(|_| ()).await.unwrap().is_redirect);
}

#[tokio::test]
async fn test_edit_page_without_a_new_token_may_be_saved() {
    let server = MockServer::start().await;
    let token = serde_json::json!({"query": {"tokens": {"csrftoken": "token+"}}});
    for (verb, answer) in [
        ("GET", ResponseTemplate::new(200).set_body_json(token)),
        ("POST", ResponseTemplate::new(503)),
    ] {
        Mock::given(method(verb))
            .respond_with(answer)
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"query": {}})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": {"code": "badtoken", "info": "x"}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let error = single_retry_client(&server.uri())
        .edit_page(&test_edit())
        .await
        .unwrap_err();

    assert!(error.is_edit_outcome_unknown(), "{error}");
}

fn test_edit() -> EditRequest {
    EditRequest {
        title: Title::new(Namespace(0), "Test Page"),
        text: "text".to_string(),
        summary: "summary".to_string(),
        minor: true,
        bot: true,
        base_revision: RevisionId(1),
        start_timestamp: "2024-01-15T10:31:00Z".to_string(),
        section: None,
    }
}

/// Sends an edit whose first answer is lost, and answers the second try with `body`.
async fn edit_after_a_lost_answer(body: serde_json::Value) -> Result<EditResponse, MwApiError> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"tokens": {"csrftoken": "token+"}}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&server)
        .await;
    single_retry_client(&server.uri())
        .edit_page(&test_edit())
        .await
}

#[tokio::test]
async fn test_edit_page_refused_after_a_lost_answer_may_be_saved() {
    use serde_json::json;
    for body in [
        json!({"error": {"code": "editconflict", "info": "x"}}),
        json!({"error": {"code": "protectedpage", "info": "x"}}),
        json!({"edit": {"result": "Failure"}}),
    ] {
        let error = edit_after_a_lost_answer(body).await.unwrap_err();
        assert!(error.is_edit_outcome_unknown(), "{error}");
    }

    let error = edit_after_a_lost_answer(json!({"error": {"code": "blocked", "info": "x"}}))
        .await
        .unwrap_err();
    assert!(error.is_account_failure(), "{error}");
    assert!(error.is_edit_outcome_unknown(), "{error}");

    let error = edit_after_a_lost_answer(json!({"error": {"code": "ratelimited", "info": "x"}}))
        .await
        .unwrap_err();
    assert!(error.is_server_delay(), "{error}");
    assert!(error.is_edit_outcome_unknown(), "{error}");

    let saved = edit_after_a_lost_answer(json!({"edit": {"result": "Success", "nochange": true}}));
    assert!(saved.await.is_ok());
}

#[tokio::test]
async fn test_edit_page_success() {
    let mock_server = MockServer::start().await;

    // Mock CSRF token fetch
    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("meta", "tokens"))
        .and(query_param("type", "csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "tokens": {
                    "csrftoken": "test_csrf_token+\\"
                }
            }
        })))
        .mount(&mock_server)
        .await;

    // Mock edit request
    Mock::given(method("POST"))
        .and(body_string_contains("action=edit"))
        .and(body_string_contains("assert=user"))
        .and(body_string_contains("nocreate=1"))
        .and(body_string_contains("baserevid=98765"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "edit": {
                "result": "Success",
                "pageid": 12345,
                "title": "Test Page",
                "newrevid": 98766,
                "newtimestamp": "2024-01-15T10:35:00Z"
            }
        })))
        .mount(&mock_server)
        .await;

    let client = create_test_client(&mock_server.uri());
    let edit_request = EditRequest {
        title: Title {
            namespace: Namespace(0),
            name: "Test Page".to_string(),
            display: "Test Page".to_string(),
        },
        text: "Updated content".to_string(),
        summary: "Test edit".to_string(),
        minor: false,
        bot: true,
        base_revision: RevisionId(98765),
        start_timestamp: "2024-01-15T10:31:00Z".to_string(),
        section: None,
    };

    let result = client.edit_page(&edit_request).await;

    assert!(result.is_ok(), "Edit should succeed");
    let response = result.unwrap();
    assert_eq!(response.result, "Success");
    assert_eq!(response.new_revid, Some(98766));
}

#[tokio::test]
async fn test_edit_page_conflict() {
    let mock_server = MockServer::start().await;

    // Mock CSRF token fetch
    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("meta", "tokens"))
        .and(query_param("type", "csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "tokens": {
                    "csrftoken": "test_csrf_token+\\"
                }
            }
        })))
        .mount(&mock_server)
        .await;

    // Mock edit conflict
    Mock::given(method("POST"))
        .and(body_string_contains("action=edit"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "error": {
                "code": "editconflict",
                "info": "Edit conflict detected"
            }
        })))
        .mount(&mock_server)
        .await;

    let client = create_test_client(&mock_server.uri());
    let edit_request = EditRequest {
        title: Title {
            namespace: Namespace(0),
            name: "Test Page".to_string(),
            display: "Test Page".to_string(),
        },
        text: "Updated content".to_string(),
        summary: "Test edit".to_string(),
        minor: false,
        bot: true,
        base_revision: RevisionId(98765),
        start_timestamp: "2024-01-15T10:31:00Z".to_string(),
        section: None,
    };

    let result = client.edit_page(&edit_request).await;

    assert!(result.is_err(), "Edit should fail with conflict");
    match result {
        Err(MwApiError::EditConflict { .. }) => {}
        _ => panic!("Expected EditConflict error"),
    }
}

#[tokio::test]
async fn test_list_category_members() {
    let mock_server = MockServer::start().await;

    // First request with continuation
    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("list", "categorymembers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "categorymembers": [
                    {
                        "ns": 0,
                        "title": "Page 1"
                    },
                    {
                        "ns": 0,
                        "title": "Page 2"
                    }
                ]
            },
            "continue": {
                "cmcontinue": "page|0000000000002|Page_2",
                "continue": "-||"
            }
        })))
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;

    // Second request (final)
    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("list", "categorymembers"))
        .and(query_param("cmcontinue", "page|0000000000002|Page_2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "categorymembers": [
                    {
                        "ns": 0,
                        "title": "Page 3"
                    }
                ]
            }
        })))
        .mount(&mock_server)
        .await;

    let client = reqwest::Client::new();
    let api_url = url::Url::parse(&mock_server.uri()).unwrap();

    let result = awb_mw_api::list_endpoints::fetch_all_pages(
        &client,
        &api_url,
        &[
            ("action", "query"),
            ("list", "categorymembers"),
            ("cmtitle", "Category:Test"),
        ],
        "categorymembers",
        "cmcontinue",
        0,
    )
    .await;

    assert!(result.is_ok(), "Category members fetch should succeed");
    let pages = result.unwrap();
    assert_eq!(pages.len(), 3, "Should have collected all 3 pages");
    assert_eq!(pages[0].display, "Page 1");
    assert_eq!(pages[1].display, "Page 2");
    assert_eq!(pages[2].display, "Page 3");
}

/// A search with three batches of two titles.
async fn mount_search(server: &MockServer) {
    for offset in [0, 2, 4] {
        let mut body = serde_json::json!({"query": {"search": [
            {"ns": 0, "title": format!("Page {}", offset + 1)},
            {"ns": 0, "title": format!("Page {}", offset + 2)},
        ]}});
        if offset < 4 {
            // MediaWiki sends this one as a number.
            body["continue"] = serde_json::json!({"sroffset": offset + 2, "continue": "-||"});
        }
        let mock = Mock::given(method("GET")).and(query_param("list", "search"));
        let mock = if offset == 0 {
            mock.and(query_param_is_missing("sroffset"))
        } else {
            mock.and(query_param("sroffset", offset.to_string()))
        };
        mock.respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }
}

#[tokio::test]
async fn test_search_list_continues_and_stops_at_the_limit() {
    for (limit, titles, requests) in [(0, 6, 3), (1, 1, 1), (2, 2, 1), (3, 3, 2), (9, 6, 3)] {
        let server = MockServer::start().await;
        mount_search(&server).await;

        let pages = awb_mw_api::list_endpoints::fetch_all_pages(
            &reqwest::Client::new(),
            &url::Url::parse(&server.uri()).unwrap(),
            &[("action", "query"), ("list", "search")],
            "search",
            "sroffset",
            limit,
        )
        .await
        .unwrap();

        assert_eq!(pages.len(), titles, "limit {limit}");
        let sent = server.received_requests().await.unwrap().len();
        assert_eq!(sent, requests, "requests for limit {limit}");
    }
}

#[tokio::test]
async fn test_list_stops_when_the_wiki_repeats_a_position() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"search": [{"ns": 0, "title": "Page"}]},
            "continue": {"sroffset": 1, "continue": "-||"}
        })))
        .expect(2)
        .mount(&server)
        .await;

    let error = awb_mw_api::list_endpoints::fetch_all_pages(
        &reqwest::Client::new(),
        &url::Url::parse(&server.uri()).unwrap(),
        &[("action", "query"), ("list", "search")],
        "search",
        "sroffset",
        0,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("twice"), "{error}");
}

#[tokio::test]
async fn test_retry_on_server_error() {
    let mock_server = MockServer::start().await;

    // First request fails with 500
    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("meta", "tokens"))
        .and(query_param("type", "csrf"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;

    // Second request succeeds
    Mock::given(method("GET"))
        .and(query_param("action", "query"))
        .and(query_param("meta", "tokens"))
        .and(query_param("type", "csrf"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {
                "tokens": {
                    "csrftoken": "test_csrf_token+\\"
                }
            }
        })))
        .mount(&mock_server)
        .await;

    let client = create_test_client(&mock_server.uri());

    // Use retry policy directly
    use awb_mw_api::retry::RetryPolicy;
    let retry_policy = RetryPolicy {
        max_retries: 3,
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_secs(1),
    };

    let result = retry_policy
        .execute(|| async { client.fetch_csrf_token().await })
        .await;

    assert!(result.is_ok(), "Should succeed after retry");
    assert_eq!(result.unwrap(), "test_csrf_token+\\");
}

/// One retry keeps the backoff these tests sit through to a couple of seconds.
fn single_retry_client(mock_url: &str) -> ReqwestMwClient {
    let api_url = url::Url::parse(mock_url).expect("Invalid mock URL");
    let policy = ThrottlePolicy {
        min_edit_interval: Duration::from_millis(10),
        maxlag: 5,
        max_retries: 1,
        backoff_base: Duration::from_millis(10),
    };
    ReqwestMwClient::new(api_url, policy).expect("Failed to create test client")
}

/// A maxlag error as MediaWiki sends it: status 200 with a Retry-After header.
fn maxlag_response(retry_after: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("Retry-After", retry_after)
        .set_body_json(serde_json::json!({
            "error": {
                "code": "maxlag",
                "info": "Waiting for 10.64.48.35: 6.1 seconds lagged"
            }
        }))
}

/// Answer the first request with maxlag and the next one with `body`.
async fn mount_lagged_once(server: &MockServer, verb: &str, body: serde_json::Value) {
    Mock::given(method(verb))
        .respond_with(maxlag_response("0"))
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method(verb))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn test_get_page_retries_maxlag() {
    let server = MockServer::start().await;
    let body = serde_json::json!({"query": {"pages": [{
        "pageid": 1, "ns": 0, "title": "Test Page",
        "revisions": [{
            "revid": 2, "timestamp": "2024-01-15T10:30:00Z",
            "slots": {"main": {"contentmodel": "wikitext", "content": "text"}}
        }]
    }]}});
    mount_lagged_once(&server, "GET", body).await;

    let title = Title::new(Namespace(0), "Test Page");
    let page = single_retry_client(&server.uri())
        .get_page(&title)
        .await
        .expect("retried after maxlag");
    assert_eq!(page.revision.0, 2);
}

#[tokio::test]
async fn test_edit_page_retries_maxlag() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(query_param("meta", "tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": {"tokens": {"csrftoken": "token+\\"}}
        })))
        .mount(&server)
        .await;
    let body = serde_json::json!({"edit": {"result": "Success", "newrevid": 3}});
    mount_lagged_once(&server, "POST", body).await;

    let edit = EditRequest {
        title: Title::new(Namespace(0), "Test Page"),
        text: "text".to_string(),
        summary: "summary".to_string(),
        minor: true,
        bot: true,
        base_revision: RevisionId(98765),
        start_timestamp: "2024-01-15T10:31:00Z".to_string(),
        section: None,
    };
    let response = single_retry_client(&server.uri())
        .edit_page(&edit)
        .await
        .expect("retried after maxlag");
    assert_eq!(response.new_revid, Some(3));
}

#[tokio::test]
async fn test_list_category_members_retries_maxlag() {
    let server = MockServer::start().await;
    let body = serde_json::json!({"query": {"categorymembers": [{"title": "A"}]}});
    mount_lagged_once(&server, "GET", body).await;

    let titles = single_retry_client(&server.uri())
        .list_category_members("Stubs", 10)
        .await
        .expect("retried after maxlag");
    assert_eq!(titles, ["A"]);
}

#[tokio::test]
async fn test_search_pages_retries_maxlag() {
    let server = MockServer::start().await;
    let body = serde_json::json!({"query": {"search": [{"title": "A"}]}});
    mount_lagged_once(&server, "GET", body).await;

    let titles = single_retry_client(&server.uri())
        .search_pages("query", 10)
        .await
        .expect("retried after maxlag");
    assert_eq!(titles, ["A"]);
}

#[tokio::test]
async fn test_get_backlinks_retries_maxlag() {
    let server = MockServer::start().await;
    let body = serde_json::json!({"query": {"backlinks": [{"title": "A"}]}});
    mount_lagged_once(&server, "GET", body).await;

    let titles = single_retry_client(&server.uri())
        .get_backlinks("Target", 10)
        .await
        .expect("retried after maxlag");
    assert_eq!(titles, ["A"]);
}

#[tokio::test]
async fn test_maxlag_reports_retry_after_header_when_retries_run_out() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(maxlag_response("7"))
        .expect(1)
        .mount(&server)
        .await;

    let policy = ThrottlePolicy {
        max_retries: 0,
        ..ThrottlePolicy::default()
    };
    let api_url = url::Url::parse(&server.uri()).expect("Invalid mock URL");
    let err = ReqwestMwClient::new(api_url, policy)
        .expect("Failed to create test client")
        .search_pages("query", 10)
        .await
        .unwrap_err();
    assert!(
        matches!(err, MwApiError::MaxLag { retry_after: 7 }),
        "{err}"
    );
}

#[tokio::test]
async fn test_oauth2_token_requests_send_a_user_agent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header_exists("user-agent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "mock", "token_type": "Bearer"
        })))
        .expect(2)
        .mount(&server)
        .await;

    let config = OAuth2Config {
        client_id: "client".to_string(),
        client_secret: String::new().into(),
        redirect_uri: "http://localhost:8080/callback".to_string(),
        token_endpoint: format!("{}/token", server.uri()),
        auth_endpoint: format!("{}/authorize", server.uri()),
    };
    oauth2_exchange_code(&config, "code", "state", "state", &"v".repeat(43))
        .await
        .expect("code exchange");
    oauth2_refresh_token(&config, "refresh")
        .await
        .expect("token refresh");
}

/// Send `template` for every request and return the error from one search,
/// which must give up without sleeping or asking again.
async fn search_error_without_retry(template: ResponseTemplate) -> MwApiError {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(template)
        .expect(1)
        .mount(&server)
        .await;
    let client = create_test_client(&server.uri());
    tokio::time::timeout(Duration::from_secs(1), client.search_pages("query", 10))
        .await
        .expect("must not sleep on an excessive delay")
        .expect_err("must not succeed")
}

#[tokio::test]
async fn test_excessive_maxlag_retry_after_is_an_error() {
    // 301 is just over the limit, then u64::MAX, one past it, and a date.
    for value in [
        "301",
        "18446744073709551615",
        "18446744073709551616",
        "Fri, 31 Dec 9999 23:59:59 GMT",
    ] {
        let err = search_error_without_retry(maxlag_response(value)).await;
        assert!(err.to_string().contains("not retrying"), "{value}: {err}");
    }
}

#[tokio::test]
async fn test_excessive_rate_limit_retry_after_is_an_error() {
    for value in ["301", "18446744073709551615"] {
        let template = ResponseTemplate::new(429).insert_header("Retry-After", value);
        let err = search_error_without_retry(template).await;
        assert!(err.to_string().contains("not retrying"), "{value}: {err}");
    }
}

#[tokio::test]
async fn test_malformed_retry_after_uses_the_default() {
    let server = MockServer::start().await;
    for (verb, template) in [
        ("GET", maxlag_response("-5")),
        (
            "POST",
            ResponseTemplate::new(429).insert_header("Retry-After", "soon"),
        ),
    ] {
        Mock::given(method(verb))
            .respond_with(template)
            .mount(&server)
            .await;
    }
    let policy = ThrottlePolicy {
        max_retries: 0,
        ..ThrottlePolicy::default()
    };
    let api_url = url::Url::parse(&server.uri()).expect("Invalid mock URL");
    let client = ReqwestMwClient::new(api_url, policy).expect("Failed to create test client");

    let err = client.search_pages("query", 10).await.unwrap_err();
    assert!(
        matches!(err, MwApiError::MaxLag { retry_after: 5 }),
        "{err}"
    );
    let title = Title::new(Namespace(0), "Test Page");
    let err = client.parse_wikitext("text", &title).await.unwrap_err();
    assert!(
        matches!(err, MwApiError::RateLimited { retry_after: 30 }),
        "{err}"
    );
}

#[tokio::test]
async fn test_oauth2_token_request_does_not_follow_redirects() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", "/elsewhere"))
        .expect(1)
        .mount(&server)
        .await;
    let config = OAuth2Config {
        client_id: "client".to_string(),
        client_secret: String::new().into(),
        redirect_uri: "http://localhost:8080/callback".to_string(),
        token_endpoint: format!("{}/token", server.uri()),
        auth_endpoint: format!("{}/authorize", server.uri()),
    };
    oauth2_refresh_token(&config, "refresh")
        .await
        .expect_err("a redirect is not a token");
}

fn random_password() -> String {
    use std::hash::{BuildHasher, Hasher};
    std::hash::RandomState::new()
        .build_hasher()
        .finish()
        .to_string()
}

#[tokio::test]
async fn test_redirects_are_not_followed() {
    for status in [301, 302, 307, 308] {
        let wiki = MockServer::start().await;
        let other = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("type", "login"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "query": { "tokens": { "logintoken": "token" } }
            })))
            .mount(&wiki)
            .await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(status).insert_header("Location", other.uri()))
            .mount(&wiki)
            .await;
        let client = create_test_client(&wiki.uri());

        let login = client
            .login_bot_password("TestBot", &random_password())
            .await;
        let page = client.get_page(&Title::new(Namespace::MAIN, "Page")).await;

        for err in [login.unwrap_err(), page.unwrap_err()] {
            assert!(
                matches!(err, MwApiError::Http { status: s, .. } if s == status),
                "{err}"
            );
        }
        assert!(other.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn test_edit_page_reports_refused_edits() {
    for body in [
        serde_json::json!({"edit": {"result": "Failure", "captcha": {"type": "image"}}}),
        serde_json::json!({"edit": {}}),
        serde_json::json!({"error": {"code": "assertuserfailed", "info": "Not logged in"}}),
        serde_json::json!({"error": {"code": "missingtitle", "info": "Page was deleted"}}),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("meta", "tokens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "query": {"tokens": {"csrftoken": "token+\\"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .expect(1)
            .mount(&server)
            .await;
        let edit = EditRequest {
            title: Title::new(Namespace(0), "Test Page"),
            text: "text".to_string(),
            summary: "summary".to_string(),
            minor: true,
            bot: true,
            base_revision: RevisionId(1),
            start_timestamp: "2024-01-15T10:31:00Z".to_string(),
            section: None,
        };

        let result = create_test_client(&server.uri()).edit_page(&edit).await;

        assert!(result.is_err(), "{body}");
    }
}

#[tokio::test]
async fn test_has_new_messages() {
    for (info, expected) in [
        (serde_json::json!({"id": 1, "messages": ""}), Some(true)),
        (serde_json::json!({"id": 1, "messages": true}), Some(true)),
        (serde_json::json!({"id": 1, "messages": false}), Some(false)),
        (serde_json::json!({"id": 1}), Some(false)),
        (serde_json::Value::Null, None),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("meta", "userinfo"))
            .and(query_param("uiprop", "hasmsg"))
            .and(query_param("assert", "user"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"query": {"userinfo": info}})),
            )
            .mount(&server)
            .await;

        let result = create_test_client(&server.uri()).has_new_messages().await;

        assert_eq!(result.ok(), expected);
    }
}

#[tokio::test]
async fn test_rate_limit_in_the_body_is_a_server_delay() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("retry-after", "3600")
                .set_body_json(serde_json::json!({"error": {"code": "ratelimited"}})),
        )
        .mount(&server)
        .await;

    let error = create_test_client(&server.uri())
        .has_new_messages()
        .await
        .unwrap_err();

    assert!(error.is_server_delay(), "{error}");
}
