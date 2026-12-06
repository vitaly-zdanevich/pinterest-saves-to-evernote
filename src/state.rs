use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::gemini::ImageAnalysis;
use crate::pinterest::SavedPin;

/// Snapshot of a discovered pin, retained until Evernote confirms note creation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPin {
    pub saved: SavedPin,
    /// Older checkpoints only queued pins when Gemini was enabled.
    #[serde(default = "previously_required_gemini")]
    pub requires_gemini: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis: Option<ImageAnalysis>,
}

fn previously_required_gemini() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    /// Pinterest pin ids that were already baseline-marked or exported to Evernote.
    #[serde(default)]
    pub processed_pin_ids: BTreeSet<String>,
    /// Keep discoveries across quota resets, runner timeouts and feed pagination.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_pins: BTreeMap<String, PendingPin>,
    /// Earliest next attempt after our backoff or Google's Retry-After deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_retry_at: Option<DateTime<Utc>>,
    /// A UserStore outage or rate limit can outlast the current runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_store_retry_at: Option<DateTime<Utc>>,
    /// Set on the first successful baseline/import run.
    pub initialized_at: Option<DateTime<Utc>>,
    /// Updated after a successful sync, including runs with no new pins.
    pub last_successful_sync_at: Option<DateTime<Utc>>,
}

impl State {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }

        let json = fs::read_to_string(path)
            .with_context(|| format!("failed to read state file {}", path.display()))?;
        serde_json::from_str(&json)
            .with_context(|| format!("failed to parse state file {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create state directory {}", parent.display())
            })?;
        }

        // Write through a temporary file in the target directory so GitHub Actions
        // cache restores never leave a partially written JSON state file.
        let mut temp = tempfile::NamedTempFile::new_in(
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new(".")),
        )
        .with_context(|| {
            format!(
                "failed to create temporary state file for {}",
                path.display()
            )
        })?;
        serde_json::to_writer_pretty(&mut temp, self).context("failed to serialize state")?;
        temp.persist(path)
            .with_context(|| format!("failed to write state file {}", path.display()))?;
        Ok(())
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized_at.is_some()
            || !self.processed_pin_ids.is_empty()
            || !self.pending_pins.is_empty()
    }

    pub fn contains(&self, pin_id: &str) -> bool {
        self.processed_pin_ids.contains(pin_id)
    }

    /// Preserve the first image snapshot across feed changes and fill missing images.
    pub fn enqueue(&mut self, saved: SavedPin, requires_gemini: bool) {
        let id = saved.pin.id.clone();
        if let Some(pending) = self.pending_pins.get_mut(&id) {
            pending.requires_gemini |= requires_gemini;
            if pending.saved.pin.best_image_url().is_none() {
                pending.saved = saved;
            }
        } else {
            self.pending_pins.insert(
                id,
                PendingPin {
                    saved,
                    requires_gemini,
                    analysis: None,
                },
            );
        }
    }

    pub fn mark_processed(&mut self, pin_id: impl Into<String>) {
        let pin_id = pin_id.into();
        self.pending_pins.remove(&pin_id);
        self.processed_pin_ids.insert(pin_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_state_accepts_a_pending_pin_and_keeps_its_original_image() {
        let mut state: State = serde_json::from_str(r#"{"processedPinIds":["old"]}"#).unwrap();
        assert!(state.contains("old"));
        assert!(state.pending_pins.is_empty());
        let saved = |media| {
            serde_json::from_value(serde_json::json!({
                "pin": {"id": "new", "media": media}, "board": null, "section": null
            }))
            .unwrap()
        };
        state.enqueue(saved(serde_json::Value::Null), false);
        state.enqueue(
            saved(serde_json::json!({"url":"https://example.com/original.jpg"})),
            true,
        );
        state.enqueue(saved(serde_json::Value::Null), false);
        assert!(state.pending_pins["new"].requires_gemini);
        let mut legacy = serde_json::to_value(&state).unwrap();
        legacy["pendingPins"]["new"]
            .as_object_mut()
            .unwrap()
            .remove("requiresGemini");
        assert!(
            serde_json::from_value::<State>(legacy)
                .unwrap()
                .pending_pins["new"]
                .requires_gemini
        );
        assert_eq!(
            state.pending_pins["new"].saved.pin.best_image_url(),
            Some("https://example.com/original.jpg")
        );
    }

    #[test]
    fn saves_and_loads_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json");
        let mut state = State::default();
        state.mark_processed("pin-1");

        state.save(&path).expect("save state");
        let loaded = State::load(&path).expect("load state");

        assert!(loaded.contains("pin-1"));
        assert!(!loaded.contains("pin-2"));
        assert!(loaded.is_initialized());
    }

    #[test]
    fn missing_state_file_loads_empty_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing/state.json");

        let loaded = State::load(&path).expect("load missing state");

        assert!(!loaded.is_initialized());
        assert!(loaded.processed_pin_ids.is_empty());
        assert!(loaded.initialized_at.is_none());
        assert!(loaded.last_successful_sync_at.is_none());
    }

    /// The workflow must detect a private checkpoint without opening it or changing its mode.
    #[cfg(unix)]
    #[test]
    fn actions_detects_missing_and_private_checkpoints() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync state/state.json");
        let probe = || {
            let output = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            let status = Command::new("sh")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/.github/scripts/check-sync-state.sh"
                ))
                .env("STATE_PATH", &path)
                .env("GITHUB_OUTPUT", output.path())
                .status()
                .unwrap();
            assert!(status.success());
            fs::read_to_string(output.path()).unwrap()
        };

        assert_eq!(probe(), "present=false\n");
        State::default().save(&path).unwrap();
        assert_eq!(probe(), "present=true\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(probe(), "present=true\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o000
        );
    }

    #[test]
    fn invalid_state_file_returns_parse_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json");
        fs::write(&path, "{not json").expect("write invalid state");

        let error = State::load(&path).expect_err("invalid state should fail");

        assert!(error.to_string().contains("failed to parse state file"));
    }

    #[test]
    fn save_creates_parent_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested/state/state.json");
        let mut state = State::default();
        state.mark_processed("pin-1");

        state.save(&path).expect("save nested state");

        assert!(path.exists());
        assert!(
            State::load(&path)
                .expect("load nested state")
                .contains("pin-1")
        );
    }
}
