use std::time::Duration;

use chrono::TimeDelta;
use evernote::note_store::{NoteStoreCreateNoteArgs, NoteStoreCreateNoteResult};
use evernote::types::Note;
use serde_json::{Value, json};
use thrift::protocol::{
    TBinaryInputProtocol, TBinaryOutputProtocol, TInputProtocol, TMessageIdentifier, TMessageType,
    TOutputProtocol,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::config::{PinterestFetchMode, tests::settings_with_refresh_parts};
use crate::gemini::ThinkingLevel;

/// Return the same Thrift reply that Evernote sends for a successful createNote.
fn created_note() -> Vec<u8> {
    let mut body = Vec::new();
    let mut protocol = TBinaryOutputProtocol::new(&mut body, true);
    protocol
        .write_message_begin(&TMessageIdentifier::new(
            "createNote",
            TMessageType::Reply,
            1,
        ))
        .unwrap();
    NoteStoreCreateNoteResult {
        result_value: Some(Note {
            guid: Some("fixture-note".into()),
            ..Note::default()
        }),
        user_exception: None,
        system_exception: None,
        not_found_exception: None,
    }
    .write_to_out_protocol(&mut protocol)
    .unwrap();
    protocol.write_message_end().unwrap();
    body
}

/// A baseline skips model calls, while a dry-run analyzes without creating notes or changing state.
#[tokio::test]
async fn baseline_and_dry_run_preserve_their_existing_semantics() {
    let upstream = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings_with_refresh_parts(None, None, None);
    settings.pinterest_access_token = Some("fixture".into());
    settings.pinterest_api_base_url = upstream.uri();
    settings.pinterest_fetch_mode = PinterestFetchMode::Account;
    settings.state_path = dir.path().join("state.json");
    settings.scrape_pin_comments = false;
    settings.attach_images = false;
    let feed =
        |id| json!({"items":[{"id": id, "media": {"url": format!("{}/photo",upstream.uri())}}]});
    Mock::given(path("/pins"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed("old")))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/pins"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed("new")))
        .mount(&upstream)
        .await;
    Mock::given(path("/photo"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1, 2, 3], "image/png"))
        .expect(1)
        .mount(&upstream)
        .await;
    let response: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/gemini/completed.json")).unwrap();
    Mock::given(path("/model"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .expect(1)
        .mount(&upstream)
        .await;
    let client = || {
        Some(GeminiClient::for_test(
            format!("{}/model", upstream.uri()),
            ThinkingLevel::Xhigh,
            Duration::from_secs(3),
        ))
    };
    sync(settings.clone(), client()).await.unwrap();
    let baseline = std::fs::read(&settings.state_path).unwrap();
    assert!(State::load(&settings.state_path).unwrap().contains("old"));
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    settings.dry_run = true;
    sync(settings.clone(), client()).await.unwrap();
    assert_eq!(std::fs::read(&settings.state_path).unwrap(), baseline);
}

/// Exercise discovery, disk checkpoints, the Gemini HTTP client and Evernote's Thrift transport.
#[tokio::test]
async fn resumes_after_feed_removal_and_reuses_analysis_after_evernote_failure() {
    let upstream = MockServer::start().await;
    let model = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings_with_refresh_parts(None, None, None);
    settings.pinterest_access_token = Some("fixture".into());
    settings.pinterest_api_base_url = upstream.uri();
    settings.pinterest_fetch_mode = PinterestFetchMode::Account;
    settings.evernote_note_store_url = Some(format!("{}/evernote", upstream.uri()));
    settings.state_path = dir.path().join("state.json");
    settings.backfill_existing = true;
    settings.attach_images = false;
    settings.scrape_pin_comments = false;
    settings.max_pins_per_run = 1;
    let client = || {
        Some(GeminiClient::for_test(
            model.uri(),
            ThinkingLevel::Xhigh,
            Duration::from_secs(5),
        ))
    };
    let feed = json!({"items": [
        {"id": "1", "title": "Shapes #Circle", "description": "Original description",
         "media": {"url": format!("{}/image", upstream.uri())}},
        {"id": "2", "title": "Text pin"}
    ]});
    Mock::given(path("/pins"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/pins"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": []})))
        .mount(&upstream)
        .await;
    Mock::given(path("/image"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1, 2, 3], "image/png"))
        .mount(&upstream)
        .await;
    Mock::given(path("/evernote"))
        .respond_with(ResponseTemplate::new(502))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(path("/evernote"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(created_note(), "application/x-thrift"),
        )
        .expect(2)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "3600"))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&model)
        .await;
    let response: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/gemini/completed.json")).unwrap();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .expect(1)
        .mount(&model)
        .await;

    sync(settings.clone(), client()).await.unwrap();
    let state = State::load(&settings.state_path).unwrap();
    assert_eq!(state.pending_pins.len(), 2);
    assert!(state.processed_pin_ids.is_empty());
    assert!(state.gemini_retry_at.unwrap() > Utc::now());

    // The feed is now empty and the new job starts before Google's retry time.
    sync(settings.clone(), client()).await.unwrap();
    assert_eq!(model.received_requests().await.unwrap().len(), 1);
    let mut state = State::load(&settings.state_path).unwrap();
    state.gemini_retry_at = Some(Utc::now() - TimeDelta::seconds(1));
    state.save(&settings.state_path).unwrap();

    let error = sync(settings.clone(), client()).await.unwrap_err();
    assert!(format!("{error:#}").contains("Evernote"));
    let state = State::load(&settings.state_path).unwrap();
    let result = state.pending_pins["1"].analysis.as_ref().unwrap();
    assert_eq!(result.description, "A red circle & a blue square.");
    assert!(state.gemini_retry_at.is_none());
    assert!(!state.contains("1"));

    sync(settings.clone(), client()).await.unwrap();
    sync(settings.clone(), client()).await.unwrap();
    sync(settings.clone(), client()).await.unwrap();
    let state = State::load(&settings.state_path).unwrap();
    assert!(state.contains("1") && state.contains("2") && state.pending_pins.is_empty());
    assert_eq!(model.received_requests().await.unwrap().len(), 2);

    let requests = upstream.received_requests().await.unwrap();
    let notes: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == "/evernote")
        .map(|r| {
            let mut protocol = TBinaryInputProtocol::new(r.body.as_slice(), true);
            assert_eq!(protocol.read_message_begin().unwrap().name, "createNote");
            NoteStoreCreateNoteArgs::read_from_in_protocol(&mut protocol)
                .unwrap()
                .note
        })
        .collect();
    assert_eq!(notes.len(), 3);
    assert_eq!(notes[0], notes[1]);
    let content = notes[1].content.as_deref().unwrap();
    assert!(content.contains(
        "<b>AI description from Google Gemini 4 Hydrogen:</b> A red circle &amp; a blue square."
    ));
    assert!(content.contains("Original description"));
    assert!(!content.contains("must not appear") && !content.contains("<en-media"));
    assert!(notes[1].resources.is_none());
    assert_eq!(
        notes[1].tag_names.as_ref().unwrap(),
        &["pinterest", "circle", "square", "geometry"]
    );
    assert!(
        !notes[2]
            .content
            .as_deref()
            .unwrap()
            .contains("AI description")
    );
}
