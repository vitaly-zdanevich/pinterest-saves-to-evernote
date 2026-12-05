use super::*;
use reqwest::header::RETRY_AFTER;
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sample() -> DownloadedImage {
    DownloadedImage {
        source_url: "https://example.com/test.png".into(),
        bytes: vec![1, 2, 3],
        mime_type: "image/png".into(),
        hash: vec![],
        hash_hex: "fixture-digest".into(),
        file_name: "test.png".into(),
    }
}

fn completed() -> Value {
    serde_json::from_str(include_str!("../../tests/fixtures/gemini/completed.json")).unwrap()
}

/// Four consecutive 503s must not exhaust the lifetime of a pin.
#[tokio::test]
async fn retries_four_failures_then_sends_the_same_xhigh_request_successfully() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(4)
        .expect(4)
        .mount(&server)
        .await;
    Mock::given(header("x-goog-api-key", "fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completed()))
        .expect(1)
        .mount(&server)
        .await;
    let mut client =
        GeminiClient::for_test(server.uri(), ThinkingLevel::Xhigh, Duration::from_secs(10));
    let AnalysisOutcome::Complete(analysis) = client.analyze(&sample()).await.unwrap() else {
        panic!("expected a completed description");
    };
    assert_eq!(analysis.description, "A red circle & a blue square.");
    assert_eq!(analysis.tags, ["circle", "square", "geometry"]);
    assert!(analysis.matches(&sample(), ThinkingLevel::Xhigh));
    assert!(!analysis.matches(&sample(), ThinkingLevel::High));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 5);
    let body = requests[0].body_json::<Value>().unwrap();
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "XHIGH"
    );
    assert_eq!(
        body["generationConfig"]["responseMimeType"],
        "application/json"
    );
    assert_eq!(
        body["contents"][0]["parts"][1]["inlineData"]["data"],
        "AQID"
    );
    assert!(
        requests
            .iter()
            .all(|request| request.body == requests[0].body)
    );
}

/// Exhausted quota and a server cooldown extending beyond the job both preserve the deadline.
#[tokio::test]
async fn defers_long_retry_after_and_quota_but_reports_auth_errors() {
    for status in [503, 429, 403] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).insert_header("retry-after", "3600"))
            .expect(1)
            .mount(&server)
            .await;
        let mut client =
            GeminiClient::for_test(server.uri(), ThinkingLevel::Xhigh, Duration::from_secs(2));
        let result = client.analyze(&sample()).await;
        if status == 403 {
            assert!(result.is_err());
        } else if let AnalysisOutcome::Deferred { retry_at: Some(at) } = result.unwrap() {
            assert!((3590..=3600).contains(&(at - Utc::now()).num_seconds()));
        } else {
            panic!("expected a durable retry time for HTTP {status}");
        }
    }
}

#[test]
fn parses_http_date_and_hydrogen_levels() {
    let mut headers = HeaderMap::new();
    headers.insert(
        RETRY_AFTER,
        HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
    );
    assert_eq!(
        retry_after(&headers, SystemTime::UNIX_EPOCH)
            .unwrap()
            .timestamp(),
        1445412480
    );
    headers.insert(RETRY_AFTER, HeaderValue::from_static("soon"));
    assert!(retry_after(&headers, SystemTime::UNIX_EPOCH).is_none());
    for name in ["low", "medium", "high", "xhigh"] {
        assert_eq!(
            json!(name.parse::<ThinkingLevel>().unwrap()),
            name.to_ascii_uppercase()
        );
    }
    assert!("minimal".parse::<ThinkingLevel>().is_err());
}

#[test]
fn rejects_incomplete_unknown_or_unusable_outputs() {
    let mut body = completed();
    body["candidates"][0]["finishReason"] = json!("MAX_TOKENS");
    assert!(parse_analysis(&body, &sample(), ThinkingLevel::Xhigh).is_err());
    body["candidates"][0]["finishReason"] = json!("STOP");
    body["modelVersion"] = json!("other-model");
    assert!(parse_analysis(&body, &sample(), ThinkingLevel::Xhigh).is_err());
    body["modelVersion"] = json!(MODEL);
    body["candidates"][0]["content"]["parts"][1]["text"] =
        json!(r#"{"description":"foo","tags":["a","A","a,b"]}"#);
    assert!(parse_analysis(&body, &sample(), ThinkingLevel::Xhigh).is_err());
}

#[test]
fn converts_a_gif_for_analysis_and_preserves_the_original() {
    let mut gif = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut gif, ImageFormat::Gif)
        .unwrap();
    let mut image = sample();
    image.bytes = gif.into_inner();
    image.mime_type = "image/gif".into();
    let request = image_request(&image, ThinkingLevel::High).unwrap();
    let inline = &request["contents"][0]["parts"][1]["inlineData"];
    assert_eq!(inline["mimeType"], "image/jpeg");
    assert!(image.bytes.starts_with(b"GIF"));
    let jpeg = STANDARD.decode(inline["data"].as_str().unwrap()).unwrap();
    assert_eq!(image::guess_format(&jpeg).unwrap(), ImageFormat::Jpeg);
}
