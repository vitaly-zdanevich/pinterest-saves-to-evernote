use std::path::Path;
use std::time::Duration;

use chrono::TimeDelta;
use evernote::errors::{EDAMErrorCode, EDAMSystemException, EDAMUserException};
use evernote::user_store::UserUrls;
use serde_json::json;
use thrift::protocol::{
    TBinaryInputProtocol, TBinaryOutputProtocol, TFieldIdentifier, TInputProtocol,
    TMessageIdentifier, TMessageType, TOutputProtocol, TSerializable, TStructIdentifier, TType,
};
use wiremock::matchers::path;
use wiremock::{Mock, MockBuilder, MockServer, Request, Respond, ResponseTemplate};

use super::test_support::created_note;
use super::*;
use crate::config::{PinterestFetchMode, tests::settings_with_refresh_parts};
use crate::retry::RetryWindow;

/// Match the method in the real binary Thrift request.
fn user_rpc(name: &'static str) -> MockBuilder {
    Mock::given(path("/user")).and(move |request: &Request| {
        TBinaryInputProtocol::new(request.body.as_slice(), true)
            .read_message_begin()
            .is_ok_and(|message| message.name == name)
    })
}

/// Encode the result union because the UserStore crate keeps its RPC result types private.
fn user_reply(
    method: &str,
    sequence: i32,
    field: i16,
    kind: TType,
    write: impl FnOnce(&mut dyn TOutputProtocol) -> thrift::Result<()>,
) -> ResponseTemplate {
    let mut bytes = Vec::new();
    let mut protocol = TBinaryOutputProtocol::new(&mut bytes, true);
    protocol
        .write_message_begin(&TMessageIdentifier::new(
            method,
            TMessageType::Reply,
            sequence,
        ))
        .unwrap();
    protocol
        .write_struct_begin(&TStructIdentifier::new("result"))
        .unwrap();
    protocol
        .write_field_begin(&TFieldIdentifier::new("value", kind, field))
        .unwrap();
    write(&mut protocol).unwrap();
    protocol.write_field_end().unwrap();
    protocol.write_field_stop().unwrap();
    protocol.write_struct_end().unwrap();
    protocol.write_message_end().unwrap();
    ResponseTemplate::new(200).set_body_raw(bytes, "application/x-thrift")
}

fn urls_reply(field: i16, value: impl TSerializable + Send + Sync + 'static) -> impl Respond {
    move |request: &Request| {
        let header = TBinaryInputProtocol::new(request.body.as_slice(), true)
            .read_message_begin()
            .unwrap();
        user_reply(
            "getUserUrls",
            header.sequence_number,
            field,
            TType::Struct,
            |p| value.write_to_out_protocol(p),
        )
    }
}

/// Provide working discovery and note creation after higher-priority failures are exhausted.
async fn healthy_store(server: &MockServer, note_count: u64) {
    user_rpc("checkVersion")
        .respond_with(user_reply("checkVersion", 1, 0, TType::Bool, |p| {
            p.write_bool(true)
        }))
        .mount(server)
        .await;
    let urls = UserUrls {
        note_store_url: Some(format!("{}/notes", server.uri())),
        ..UserUrls::default()
    };
    user_rpc("getUserUrls")
        .respond_with(urls_reply(0, urls))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(path("/notes"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(created_note(), "application/x-thrift"),
        )
        .expect(note_count)
        .mount(server)
        .await;
}

fn settings_for(server: &MockServer, dir: &Path) -> Settings {
    let mut settings = settings_with_refresh_parts(None, None, None);
    settings.pinterest_access_token = Some("fixture".into());
    settings.pinterest_fetch_mode = PinterestFetchMode::Account;
    settings.pinterest_api_base_url = server.uri();
    settings.evernote_user_store_url = format!("{}/user", server.uri());
    settings.backfill_existing = true;
    settings.scrape_pin_comments = false;
    settings.attach_images = false;
    settings.state_path = dir.join("state.json");
    settings.retry_window = RetryWindow::for_test(Duration::from_secs(5));
    settings
}

/// The CI failure was an EDAMUserException returned before any createNote call.
#[tokio::test]
async fn repeats_user_store_lookup_until_success_then_creates_each_note_once() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let settings = settings_for(&server, dir.path());
    Mock::given(path("/pins"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"items":[{"id":"1"},{"id":"2"}]})),
        )
        .mount(&server)
        .await;
    user_rpc("checkVersion")
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    user_rpc("getUserUrls")
        .respond_with(urls_reply(
            1,
            EDAMUserException::new(EDAMErrorCode::UNKNOWN, None),
        ))
        .with_priority(1)
        .up_to_n_times(4)
        .expect(4)
        .mount(&server)
        .await;
    healthy_store(&server, 2).await;
    run(settings.clone()).await.unwrap();
    run(settings.clone()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let version_calls = requests
        .iter()
        .filter(|r| {
            TBinaryInputProtocol::new(r.body.as_slice(), true)
                .read_message_begin()
                .is_ok_and(|message| message.name == "checkVersion")
        })
        .count();
    assert_eq!(version_calls, 2); // The HTTP 503, then one accepted handshake for both pins.
    let state = State::load(&settings.state_path).unwrap();
    assert!(state.contains("1") && state.contains("2") && state.pending_pins.is_empty());
    assert!(state.user_store_retry_at.is_none());
}

/// The server's two-hour cooldown survives a runner change and the pin leaving Pinterest's feed.
#[tokio::test]
async fn resumes_queued_pin_after_server_rate_limit_without_gemini() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let settings = settings_for(&server, dir.path());
    Mock::given(path("/pins"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items":[{"id":"7"}]})))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/pins"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items":[]})))
        .mount(&server)
        .await;
    let rate_limit = EDAMSystemException::new(EDAMErrorCode::RATE_LIMIT_REACHED, None, Some(7200));
    user_rpc("getUserUrls")
        .respond_with(urls_reply(2, rate_limit))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    healthy_store(&server, 1).await;

    run(settings.clone()).await.unwrap();
    let mut state = State::load(&settings.state_path).unwrap();
    assert!(state.pending_pins.contains_key("7") && !state.contains("7"));
    assert!(!state.pending_pins["7"].requires_gemini);
    assert!(
        (7190..=7200).contains(&(state.user_store_retry_at.unwrap() - Utc::now()).num_seconds())
    );
    let already_called = server.received_requests().await.unwrap().len();
    run(settings.clone()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), already_called + 1);
    assert_eq!(requests.last().unwrap().url.path(), "/pins");
    assert!(requests.iter().all(|r| r.url.path() != "/notes"));

    state.user_store_retry_at = Some(Utc::now() - TimeDelta::seconds(1));
    state.save(&settings.state_path).unwrap();
    run(settings.clone()).await.unwrap();
    let state = State::load(&settings.state_path).unwrap();
    assert!(
        state.contains("7") && state.pending_pins.is_empty() && state.user_store_retry_at.is_none()
    );
}

#[tokio::test]
async fn preserves_http_retry_after_on_user_store_transport_errors() {
    let server = MockServer::start().await;
    user_rpc("checkVersion")
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "3600"))
        .expect(1)
        .mount(&server)
        .await;
    let endpoint = format!("{}/user", server.uri());
    let result = task::spawn_blocking(move || {
        lookup_note_store_url(endpoint, "fixture".into(), UserStoreMethod::CheckVersion)
    })
    .await
    .unwrap()
    .unwrap();
    let UserStoreLookup::Retry {
        reason,
        retry_at: Some(at),
        ..
    } = result
    else {
        panic!("expected cooldown")
    };
    assert!(reason.contains("checkVersion"));
    assert!((3590..=3600).contains(&(at - Utc::now()).num_seconds()));
}

/// An explicit compatibility rejection needs a client upgrade and must precede all writes.
#[tokio::test]
async fn incompatible_version_keeps_pin_pending_and_stops_after_check_version() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let settings = settings_for(&server, dir.path());
    Mock::given(path("/pins"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items":[{"id":"8"}]})))
        .mount(&server)
        .await;
    user_rpc("checkVersion")
        .respond_with(user_reply("checkVersion", 1, 0, TType::Bool, |p| {
            p.write_bool(false)
        }))
        .expect(1)
        .mount(&server)
        .await;
    let error = run(settings.clone()).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("protocol version is not supported")
    );
    assert!(
        State::load(&settings.state_path)
            .unwrap()
            .pending_pins
            .contains_key("8")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}
