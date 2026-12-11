//! OpenAI Whisper-compatible HTTP client for local Pardis Studio ASR.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, anyhow};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;

use crate::config;

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct TranscriptionSegment {
    #[serde(default)]
    pub start: f64,
    #[serde(default)]
    pub end: f64,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct TranscriptionResult {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub segments: Vec<TranscriptionSegment>,
}

/// Transcribe an audio file via Pardis Studio `POST /v1/audio/transcriptions`.
pub async fn transcribe_file(
    path: &Path,
    language: &str,
    response_format: &str,
) -> anyhow::Result<TranscriptionResult> {
    let base_url = config::pardis_studio_url();
    let model = config::pardis_studio_model();
    let keep_alive = config::pardis_studio_keep_alive();
    let timeout_secs = config::pardis_studio_timeout_secs();

    transcribe_file_with_url(
        &base_url,
        &model,
        &keep_alive,
        timeout_secs,
        path,
        language,
        response_format,
    )
    .await
}

/// Lower-level helper taking explicit endpoint config (used by tests and prod).
pub async fn transcribe_file_with_url(
    base_url: &str,
    model: &str,
    keep_alive: &str,
    timeout_secs: u64,
    path: &Path,
    language: &str,
    response_format: &str,
) -> anyhow::Result<TranscriptionResult> {
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("failed to read audio file {}", path.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.ogg")
        .to_string();

    let file_part = Part::bytes(bytes).file_name(file_name);

    let form = Form::new()
        .text("model", model.to_string())
        .text("language", language.to_string())
        .text("response_format", response_format.to_string())
        .text("keep_alive", keep_alive.to_string())
        .part("file", file_part);

    let url = format!("{}/v1/audio/transcriptions", base_url.trim_end_matches('/'));

    let resp = crate::http::client()
        .post(&url)
        .timeout(Duration::from_secs(timeout_secs))
        .multipart(form)
        .send()
        .await
        .with_context(|| format!("pardis-studio request to {url} failed"))?;

    let status = resp.status();
    let body = resp
        .text()
        .await
        .context("failed to read pardis-studio response body")?;

    if !status.is_success() {
        let snippet: String = body.chars().take(240).collect();
        return Err(anyhow!("pardis-studio HTTP {status}: {snippet}"));
    }

    parse_transcription_body(&body)
}

/// Parse JSON / verbose_json response body from Pardis Studio.
pub fn parse_transcription_body(body: &str) -> anyhow::Result<TranscriptionResult> {
    serde_json::from_str::<TranscriptionResult>(body)
        .with_context(|| "failed to parse pardis-studio JSON response")
}

/// Format seconds as `MM:SS` or `H:MM:SS`.
pub fn format_ts(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Render segments with timestamps `[MM:SS] text`, falling back to full text.
pub fn format_timestamped_transcript(res: &TranscriptionResult) -> String {
    let lines: Vec<String> = res
        .segments
        .iter()
        .filter_map(|seg| {
            let clean = seg.text.trim();
            if clean.is_empty() {
                None
            } else {
                Some(format!("[{}] {clean}", format_ts(seg.start)))
            }
        })
        .collect();

    if !lines.is_empty() {
        lines.join("\n")
    } else {
        res.text.trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_ts() {
        assert_eq!(format_ts(0.0), "00:00");
        assert_eq!(format_ts(5.9), "00:05");
        assert_eq!(format_ts(65.2), "01:05");
        assert_eq!(format_ts(3661.0), "1:01:01");
        assert_eq!(format_ts(-3.0), "00:00");
    }

    #[test]
    fn test_parse_verbose_json_and_format() {
        let raw = r#"{
            "text": "سلام دنیا چطوری",
            "duration": 7.5,
            "segments": [
                {"start": 0.0, "end": 2.4, "text": " سلام دنیا "},
                {"start": 2.5, "end": 5.0, "text": "   "},
                {"start": 5.1, "end": 7.5, "text": "چطوری"}
            ]
        }"#;
        let parsed = parse_transcription_body(raw).unwrap();
        assert_eq!(parsed.duration, Some(7.5));
        assert_eq!(
            format_timestamped_transcript(&parsed),
            "[00:00] سلام دنیا\n[00:05] چطوری"
        );
    }

    #[test]
    fn test_parse_plain_json_fallback() {
        let raw = r#"{"text": "متن ساده"}"#;
        let parsed = parse_transcription_body(raw).unwrap();
        assert_eq!(format_timestamped_transcript(&parsed), "متن ساده");
    }
}
