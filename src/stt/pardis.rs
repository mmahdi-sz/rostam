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
#[allow(dead_code)]
pub async fn transcribe_file(
    path: &Path,
    language: &str,
    response_format: &str,
) -> anyhow::Result<TranscriptionResult> {
    transcribe_file_with_denoise(path, language, response_format, None).await
}

/// Single-upload transcription via `POST /v1/audio/transcriptions` with optional in-server denoise.
/// Retries raw at most once only when Pardis Studio returns a classified `denoise_failed` or
/// `denoise_unavailable` error code.
pub async fn transcribe_file_with_denoise(
    path: &Path,
    language: &str,
    response_format: &str,
    denoise_model: Option<&str>,
) -> anyhow::Result<TranscriptionResult> {
    let base_url = config::pardis_studio_url();
    let model = config::pardis_studio_model();
    let keep_alive = config::pardis_studio_keep_alive();
    let timeout_secs = config::pardis_studio_timeout_secs();

    let raw_bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("failed to read audio file {}", path.display()))?;
    let raw_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.ogg")
        .to_string();

    if let Some(dn_model) = denoise_model {
        match transcribe_bytes_inner(
            &base_url,
            &model,
            &keep_alive,
            timeout_secs,
            raw_bytes.clone(),
            &raw_name,
            language,
            response_format,
            Some(dn_model),
        )
        .await
        {
            Ok(res) => return Ok(res),
            Err(TranscribeCallErr::ClassifiedDenoise(code)) => {
                tracing::warn!(
                    domain = "pardis",
                    event = "denoise_fallback",
                    model = dn_model,
                    code = %code,
                    "classified denoise error; retrying once with raw audio"
                );
            }
            Err(TranscribeCallErr::Other(e)) => return Err(e),
        }
    }

    transcribe_bytes_with_url(
        &base_url,
        &model,
        &keep_alive,
        timeout_secs,
        raw_bytes,
        &raw_name,
        language,
        response_format,
    )
    .await
}

enum TranscribeCallErr {
    ClassifiedDenoise(String),
    Other(anyhow::Error),
}

/// Returns the classified error code when Pardis Studio reports `denoise_failed` or `denoise_unavailable`.
pub fn extract_classified_denoise_error(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = v.get("error")?.get("code")?.as_str()?;
    if matches!(code, "denoise_failed" | "denoise_unavailable") {
        Some(code.to_string())
    } else {
        None
    }
}

/// Returns `(denoise_atten_lim_db, denoise_pf_beta)` defaults for DFN3 models (`12`, `0`),
/// or `None` for legacy DPDFNet/Inworld models.
pub fn dfn3_default_denoise_params(denoise_model: &str) -> Option<(&'static str, &'static str)> {
    if matches!(denoise_model, "dfn3" | "dfn3-ll") {
        Some(("12", "0"))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
async fn transcribe_bytes_inner(
    base_url: &str,
    model: &str,
    keep_alive: &str,
    timeout_secs: u64,
    bytes: Vec<u8>,
    file_name: &str,
    language: &str,
    response_format: &str,
    denoise_model: Option<&str>,
) -> Result<TranscriptionResult, TranscribeCallErr> {
    let file_part = Part::bytes(bytes).file_name(file_name.to_string());

    let mut form = Form::new()
        .text("model", model.to_string())
        .text("language", language.to_string())
        .text("response_format", response_format.to_string())
        .text("vad", "true")
        .text("keep_alive", keep_alive.to_string());

    if let Some(dn_model) = denoise_model {
        form = form.text("denoise_model", dn_model.to_string());
        if let Some((atten, beta)) = dfn3_default_denoise_params(dn_model) {
            form = form
                .text("denoise_atten_lim_db", atten)
                .text("denoise_pf_beta", beta);
        }
    }

    let form = form.part("file", file_part);
    let url = format!("{}/v1/audio/transcriptions", base_url.trim_end_matches('/'));

    let resp = crate::http::client()
        .post(&url)
        .timeout(Duration::from_secs(timeout_secs))
        .multipart(form)
        .send()
        .await
        .with_context(|| format!("pardis-studio request to {url} failed"))
        .map_err(TranscribeCallErr::Other)?;

    let status = resp.status();
    let body = resp
        .text()
        .await
        .context("failed to read pardis-studio response body")
        .map_err(TranscribeCallErr::Other)?;

    if !status.is_success() {
        if let Some(code) = extract_classified_denoise_error(&body) {
            return Err(TranscribeCallErr::ClassifiedDenoise(code));
        }
        let snippet: String = body.chars().take(240).collect();
        return Err(TranscribeCallErr::Other(anyhow!(
            "pardis-studio HTTP {status}: {snippet}"
        )));
    }

    parse_transcription_body(&body).map_err(TranscribeCallErr::Other)
}

/// Denoise audio bytes via Pardis Studio `POST /v1/audio/denoise` (returns WAV bytes).
#[allow(dead_code)]
pub async fn denoise_bytes(
    base_url: &str,
    denoise_model: &str,
    keep_alive: &str,
    timeout_secs: u64,
    bytes: Vec<u8>,
    file_name: &str,
) -> anyhow::Result<Vec<u8>> {
    let file_part = Part::bytes(bytes).file_name(file_name.to_string());
    let form = Form::new()
        .text("model", denoise_model.to_string())
        .text("output_format", "wav")
        .text("keep_alive", keep_alive.to_string())
        .part("file", file_part);

    let url = format!("{}/v1/audio/denoise", base_url.trim_end_matches('/'));
    let resp = crate::http::client()
        .post(&url)
        .timeout(Duration::from_secs(timeout_secs))
        .multipart(form)
        .send()
        .await
        .with_context(|| format!("pardis-studio denoise request to {url} failed"))?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(240).collect();
        return Err(anyhow!("pardis-studio denoise HTTP {status}: {snippet}"));
    }

    let out = resp
        .bytes()
        .await
        .context("failed to read pardis-studio denoise response bytes")?;
    if out.is_empty() {
        return Err(anyhow!("pardis-studio denoise returned empty body"));
    }
    Ok(out.to_vec())
}

/// Lower-level helper taking explicit endpoint config and audio bytes.
#[allow(clippy::too_many_arguments)]
pub async fn transcribe_bytes_with_url(
    base_url: &str,
    model: &str,
    keep_alive: &str,
    timeout_secs: u64,
    bytes: Vec<u8>,
    file_name: &str,
    language: &str,
    response_format: &str,
) -> anyhow::Result<TranscriptionResult> {
    let file_part = Part::bytes(bytes).file_name(file_name.to_string());

    let form = Form::new()
        .text("model", model.to_string())
        .text("language", language.to_string())
        .text("response_format", response_format.to_string())
        .text("vad", "true")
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

/// Strip tokenizer artifacts such as `<unk>` and normalize whitespace.
fn clean_transcript_text(raw: &str) -> String {
    raw.replace("<unk>", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Render segments with their exact timestamps `[MM:SS - MM:SS] text`, falling back to full text.
pub fn format_timestamped_transcript(res: &TranscriptionResult) -> String {
    let lines: Vec<String> = res
        .segments
        .iter()
        .filter_map(|seg| {
            let clean = clean_transcript_text(&seg.text);
            if clean.is_empty() {
                None
            } else if seg.end > seg.start {
                Some(format!(
                    "[{} - {}] {clean}",
                    format_ts(seg.start),
                    format_ts(seg.end)
                ))
            } else {
                Some(format!("[{}] {clean}", format_ts(seg.start)))
            }
        })
        .collect();

    if !lines.is_empty() {
        lines.join("\n")
    } else {
        clean_transcript_text(&res.text)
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
            "[00:00 - 00:02] سلام دنیا\n[00:05 - 00:07] چطوری"
        );
    }

    #[test]
    fn test_parse_plain_json_fallback() {
        let raw = r#"{"text": "متن  <unk>  ساده<unk>"}"#;
        let parsed = parse_transcription_body(raw).unwrap();
        assert_eq!(format_timestamped_transcript(&parsed), "متن ساده");
    }

    #[test]
    fn test_classified_denoise_error_and_dfn3_params() {
        assert_eq!(
            extract_classified_denoise_error(
                r#"{"error":{"code":"denoise_failed","message":"boom"}}"#
            ),
            Some("denoise_failed".to_string())
        );
        assert_eq!(
            extract_classified_denoise_error(
                r#"{"error":{"code":"denoise_unavailable","message":"missing"}}"#
            ),
            Some("denoise_unavailable".to_string())
        );
        assert_eq!(
            extract_classified_denoise_error(
                r#"{"error":{"code":"transcription_failed","message":"asr"}}"#
            ),
            None
        );
        assert_eq!(dfn3_default_denoise_params("dfn3"), Some(("12", "0")));
        assert_eq!(dfn3_default_denoise_params("dfn3-ll"), Some(("12", "0")));
        assert_eq!(dfn3_default_denoise_params("dpdfnet4"), None);
    }
}
