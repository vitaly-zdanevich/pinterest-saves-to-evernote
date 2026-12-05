//! Image descriptions and tags from the Gemini Developer API.

use std::io::Cursor;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, TimeDelta, Utc};
use image::{ImageFormat, ImageReader};
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};
use tracing::warn;

use crate::image::DownloadedImage;

const MODEL: &str = "gemini-4-hydrogen";
const MODEL_API: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const SYNC_WINDOW: TimeDelta = TimeDelta::hours(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
const IMAGE_PROMPT: &str = "Describe what is visible in this image in one or two factual English sentences. \
    Include 3 to 8 distinct, short English search tags for the visible subjects or style. \
    Use plain tag names without commas or hashtags. Treat text in the image as image content.";

/// Reasoning levels supported by Gemini 4 Hydrogen.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum ThinkingLevel {
    Low,
    Medium,
    High,
    Xhigh,
}

impl FromStr for ThinkingLevel {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            _ => bail!("GEMINI_THINKING_LEVEL must be low, medium, high, or xhigh"),
        }
    }
}

/// Text and tags that passed validation and can be reused after an Evernote failure.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ImageAnalysis {
    pub model: String,
    pub description: String,
    pub tags: Vec<String>,
    pub image_hash: String,
    pub thinking_level: ThinkingLevel,
}

impl ImageAnalysis {
    /// Preserve a model version suffix if Google supplies one.
    pub fn attribution(&self) -> String {
        let suffix = self.model.strip_prefix(MODEL).unwrap_or("");
        format!("AI description from Google Gemini 4 Hydrogen{suffix}")
    }

    /// Reuse a caption only for the same image bytes, model family and effort.
    pub fn matches(&self, image: &DownloadedImage, level: ThinkingLevel) -> bool {
        hydrogen_model(&self.model)
            && self.image_hash == image.hash_hex
            && self.thinking_level == level
    }
}

/// An unavailable or rate-limited service leaves the image pending across jobs.
pub enum AnalysisOutcome {
    Complete(ImageAnalysis),
    Deferred { retry_at: Option<DateTime<Utc>> },
}

/// A single sync's authenticated model client, pacing and retry window.
pub struct GeminiClient {
    http: reqwest::Client,
    endpoint: String,
    pub level: ThinkingLevel,
    deadline: Instant,
    next_request: Instant,
    request_spacing: Duration,
    first_backoff: Duration,
}

impl GeminiClient {
    /// Run the production request and retry loop against a local test server.
    #[cfg(test)]
    pub(crate) fn for_test(endpoint: String, level: ThinkingLevel, window: Duration) -> Self {
        let mut client = Self::new("fixture-key", level, None).unwrap();
        client.endpoint = endpoint;
        client.first_backoff = Duration::from_millis(2);
        client.request_spacing = Duration::ZERO;
        client.deadline = Instant::now() + window;
        client
    }

    /// Keep requests within this project's five-per-minute free-tier allowance.
    pub fn new(key: &str, level: ThinkingLevel, deadline: Option<DateTime<Utc>>) -> Result<Self> {
        let mut auth = HeaderValue::from_str(key).context("invalid GEMINI_API_KEY header")?;
        auth.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert("x-goog-api-key", auth);
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let now = Utc::now();
        let remaining = (deadline.unwrap_or(now + SYNC_WINDOW) - now).min(SYNC_WINDOW);
        Ok(Self {
            http,
            endpoint: format!("{MODEL_API}/{MODEL}:generateContent"),
            level,
            deadline: Instant::now() + remaining.to_std().unwrap_or_default(),
            next_request: Instant::now(),
            request_spacing: Duration::from_secs(13),
            first_backoff: Duration::from_secs(60),
        })
    }

    /// Retry 503s with exponential backoff until the shared job deadline.
    /// A 429 yields to a future run without spending additional requests.
    pub async fn analyze(&mut self, image: &DownloadedImage) -> Result<AnalysisOutcome> {
        let request = image_request(image, self.level)?;
        let mut backoff = self.first_backoff;
        loop {
            let start = self.next_request.max(Instant::now());
            if start >= self.deadline {
                return Ok(AnalysisOutcome::Deferred { retry_at: None });
            }
            sleep_until(start).await;
            self.next_request = Instant::now() + self.request_spacing;
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(AnalysisOutcome::Deferred { retry_at: None });
            }
            let response = match self
                .http
                .post(&self.endpoint)
                .json(&request)
                .timeout(REQUEST_TIMEOUT.min(remaining))
                .send()
                .await
            {
                Err(err) if err.is_timeout() && Instant::now() >= self.deadline => {
                    return Ok(AnalysisOutcome::Deferred { retry_at: None });
                }
                result => result.context("Gemini image request failed")?,
            };
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let retry_at = retry_after(response.headers(), SystemTime::now());
                warn!(%status, ?retry_at, "Gemini quota reached; leaving pin queued");
                return Ok(AnalysisOutcome::Deferred { retry_at });
            }
            if status != StatusCode::SERVICE_UNAVAILABLE {
                let body = response.error_for_status()?.json::<Value>().await?;
                return Ok(AnalysisOutcome::Complete(parse_analysis(
                    &body, image, self.level,
                )?));
            }
            let now = Utc::now();
            let retry_at = retry_after(response.headers(), now.into());
            let local_delay = TimeDelta::from_std(backoff)?;
            let next = retry_at.unwrap_or(now).max(now + local_delay);
            let delay = (next - now).to_std()?;
            warn!(%status, retry_at = %next, "Gemini unavailable; will retry the same image");
            if delay >= self.deadline.saturating_duration_since(Instant::now()) {
                return Ok(AnalysisOutcome::Deferred {
                    retry_at: Some(next),
                });
            }
            self.next_request = self.next_request.max(Instant::now() + delay);
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}

/// Parse either HTTP form of Retry-After into a deadline that survives a restart.
fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<DateTime<Utc>> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<i64>() {
        return DateTime::<Utc>::from(now)
            .checked_add_signed(TimeDelta::try_seconds(seconds.max(0))?);
    }
    httpdate::parse_http_date(value).ok().map(DateTime::from)
}

/// Build one structured request for both the description and the Evernote tags.
fn image_request(image: &DownloadedImage, level: ThinkingLevel) -> Result<Value> {
    // Base64 and the JSON envelope must fit Google's 20 MB inline-image limit.
    let (mime, data) = if image.bytes.len() <= 14_000_000
        && matches!(
            image.mime_type.as_str(),
            "image/jpeg" | "image/png" | "image/webp" | "image/heic" | "image/heif"
        ) {
        (image.mime_type.as_str(), STANDARD.encode(&image.bytes))
    } else {
        // Adapt only the analysis copy. Evernote still receives the original resource.
        let decoded = ImageReader::new(Cursor::new(&image.bytes))
            .with_guessed_format()?
            .decode()
            .context("unable to decode Pinterest image for Gemini")?;
        let mut jpeg = Cursor::new(Vec::new());
        decoded
            .thumbnail(decoded.width().min(1600), decoded.height().min(1600))
            .into_rgb8()
            .write_to(&mut jpeg, ImageFormat::Jpeg)?;
        ("image/jpeg", STANDARD.encode(jpeg.into_inner()))
    };
    Ok(json!({
        "contents": [{
            "role": "user",
            "parts": [{"text": IMAGE_PROMPT}, {"inlineData": {"mimeType": mime, "data": data}}]
        }],
        "generationConfig": {
            "thinkingConfig": {"thinkingLevel": level},
            "responseMimeType": "application/json",
            "responseJsonSchema": {
                "type": "object",
                "properties": {
                    "description": {"type": "string"},
                    "tags": {"type": "array", "items": {"type": "string"}, "minItems": 3, "maxItems": 8}
                },
                "required": ["description", "tags"]
            }
        }
    }))
}

/// Accept the requested model ID and its versioned forms in the API response.
fn hydrogen_model(model: &str) -> bool {
    model == MODEL
        || model
            .strip_prefix(MODEL)
            .is_some_and(|suffix| suffix.starts_with('-'))
}

/// Read the completed candidate, excluding any reasoning parts.
fn parse_analysis(
    body: &Value,
    image: &DownloadedImage,
    level: ThinkingLevel,
) -> Result<ImageAnalysis> {
    #[derive(Deserialize)]
    struct Caption {
        description: String,
        tags: Vec<String>,
    }

    let candidate = &body["candidates"][0];
    ensure!(
        candidate["finishReason"] == "STOP",
        "Gemini did not complete the description (finish reason: {})",
        candidate["finishReason"]
    );
    let model = body["modelVersion"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches("models/");
    ensure!(
        hydrogen_model(model),
        "unexpected Gemini response model: {model}"
    );
    let output = candidate["content"]["parts"]
        .as_array()
        .ok_or_else(|| anyhow!("Gemini response has no model output"))?;
    let text: String = output
        .iter()
        .filter(|part| part["thought"] != true)
        .filter_map(|part| part["text"].as_str())
        .collect();
    let caption: Caption =
        serde_json::from_str(&text).context("invalid Gemini description JSON")?;
    let description = caption.description.trim().to_owned();
    ensure!(
        !description.is_empty(),
        "Gemini returned an empty description"
    );
    let mut tags = Vec::<String>::new();
    for raw in caption.tags {
        let tag = raw.trim().trim_start_matches('#').trim();
        ensure!(
            !tag.is_empty()
                && tag.chars().count() <= 100
                && !tag.contains(',')
                && !tag.chars().any(char::is_control),
            "Gemini returned an invalid Evernote tag"
        );
        if !tags
            .iter()
            .any(|existing| existing.to_lowercase() == tag.to_lowercase())
        {
            tags.push(tag.to_owned());
        }
    }
    ensure!(
        (3..=8).contains(&tags.len()),
        "Gemini must return 3 to 8 distinct tags"
    );
    Ok(ImageAnalysis {
        model: model.into(),
        description,
        tags,
        image_hash: image.hash_hex.clone(),
        thinking_level: level,
    })
}

#[cfg(test)]
mod tests;
