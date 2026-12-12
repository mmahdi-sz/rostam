use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::session::CompressSession;
use crate::i18n::{t, tf};

pub const VMAF_TIMEOUT: Duration = Duration::from_secs(300);

/// Calculates exact target output dimensions (width, height) preserving aspect ratio
/// and ensuring dimensions are even numbers for video encoder compatibility.
pub fn calculate_target_dimensions(orig_w: u32, orig_h: u32, target_scale: u32) -> (u32, u32) {
    let orig_w = orig_w.max(1);
    let orig_h = orig_h.max(1);
    let base_dim = orig_w.min(orig_h);
    if target_scale >= base_dim {
        return (orig_w, orig_h);
    }
    if orig_w >= orig_h {
        // Landscape or square: target_scale is height
        let target_h = target_scale;
        let mut target_w = ((orig_w as f64 * target_h as f64) / orig_h as f64).round() as u32;
        if !target_w.is_multiple_of(2) {
            target_w += 1;
        }
        (target_w.max(2), target_h.max(2))
    } else {
        // Portrait: target_scale is width
        let target_w = target_scale;
        let mut target_h = ((orig_h as f64 * target_w as f64) / orig_w as f64).round() as u32;
        if !target_h.is_multiple_of(2) {
            target_h += 1;
        }
        (target_w.max(2), target_h.max(2))
    }
}

/// Computes bitrate in kbps for the given resolution scale and ratio percentage.
pub fn calculate_target_bitrate_kbps(
    session: &CompressSession,
    target_scale: u32,
    ratio_percent: u32,
) -> u64 {
    let orig_w = session.orig_w.max(1) as f64;
    let orig_h = session.orig_h.max(1) as f64;
    let (target_w, target_h) =
        calculate_target_dimensions(session.orig_w, session.orig_h, target_scale);

    let orig_pixels = orig_w * orig_h;
    let target_pixels = (target_w as f64) * (target_h as f64);
    let pixel_ratio = (target_pixels / orig_pixels).min(1.0);

    let orig_kbps = (session.orig_bitrate as f64 / 1000.0).max(100.0);
    let base_target_kbps = orig_kbps * pixel_ratio;

    let final_kbps = base_target_kbps * (ratio_percent as f64 / 100.0);
    (final_kbps.round() as u64).max(50)
}

/// Computes estimated output file size in MB.
#[allow(dead_code)]
pub fn calculate_estimated_size_mb(
    session: &CompressSession,
    target_scale: u32,
    ratio_percent: u32,
) -> f64 {
    let bitrate_kbps = calculate_target_bitrate_kbps(session, target_scale, ratio_percent);
    let total_bits = (bitrate_kbps * 1000) as f64 * session.duration_secs as f64;
    (total_bits / 8.0) / (1024.0 * 1024.0)
}

pub fn format_eta_hms(secs: u64) -> String {
    let hours = secs / 3600;
    let rem = secs % 3600;
    let mins = rem / 60;
    let seconds = rem % 60;

    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(tf(
            "studio.compress.eta_unit_hours",
            &[("n", &hours.to_string())],
        ));
    }
    if mins > 0 {
        parts.push(tf(
            "studio.compress.eta_unit_minutes",
            &[("n", &mins.to_string())],
        ));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(tf(
            "studio.compress.eta_unit_seconds",
            &[("n", &seconds.to_string())],
        ));
    }
    parts.join(&t("studio.compress.eta_join_and"))
}

pub fn parse_vmaf_score_line(line: &str) -> Option<String> {
    let pos = line.find("VMAF score:")?;
    let rest = &line[pos + "VMAF score:".len()..];
    let score = rest.trim().parse::<f64>().ok()?;
    Some(format!("{score:.2}"))
}

fn build_vmaf_command(
    output_file: &Path,
    input_file: &Path,
    orig_w: u32,
    orig_h: u32,
    threads_arg: &str,
) -> std::process::Command {
    let vmaf_filter =
        format!("[0:v]scale={orig_w}:{orig_h}[dist];[1:v][dist]libvmaf=n_threads={threads_arg}");
    let mut cmd = std::process::Command::new(crate::config::ffmpeg_path());
    cmd.args([
        "-i",
        output_file.to_str().unwrap_or_default(),
        "-i",
        input_file.to_str().unwrap_or_default(),
        "-filter_complex",
        &vmaf_filter,
        "-f",
        "null",
        "-",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    cmd
}

/// Runs ffmpeg `libvmaf` with concurrent stderr draining, cancel polling, and a timeout.
/// Intended to execute inside `tokio::task::spawn_blocking` so worker threads never block.
pub fn compute_vmaf_score_cancellable(
    output_file: &Path,
    input_file: &Path,
    orig_w: u32,
    orig_h: u32,
    threads_arg: &str,
    cores: &[i32],
    trace_id: u64,
    cancel_flag: &AtomicBool,
    timeout: Duration,
) -> String {
    if cancel_flag.load(Ordering::SeqCst) {
        return "N/A".to_string();
    }
    if !cores.is_empty() {
        crate::moebius::cpu::pin_current_thread(cores, trace_id);
    }

    let mut cmd = build_vmaf_command(output_file, input_file, orig_w, orig_h, threads_arg);
    let Ok(mut child) = cmd.spawn() else {
        return "N/A".to_string();
    };

    // Drain stderr concurrently so ffmpeg never blocks on a full 64 KiB pipe.
    let stderr_handle = child.stderr.take().map(|stderr| {
        std::thread::spawn(move || {
            let mut found = None;
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(score) = parse_vmaf_score_line(&line) {
                    found = Some(score);
                }
            }
            found
        })
    });

    let started = Instant::now();
    let mut aborted = false;
    loop {
        if cancel_flag.load(Ordering::SeqCst) || started.elapsed() >= timeout {
            aborted = true;
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => {
                aborted = true;
                break;
            }
        }
    }

    if aborted {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(handle) = stderr_handle {
            let _ = handle.join();
        }
        return "N/A".to_string();
    }

    let parsed = stderr_handle
        .and_then(|handle| handle.join().ok().flatten())
        .unwrap_or_else(|| "N/A".to_string());
    parsed
}

#[allow(dead_code)]
pub fn compute_vmaf_score(
    output_file: &Path,
    input_file: &Path,
    orig_w: u32,
    orig_h: u32,
    threads_arg: &str,
) -> String {
    let never_cancel = AtomicBool::new(false);
    compute_vmaf_score_cancellable(
        output_file,
        input_file,
        orig_w,
        orig_h,
        threads_arg,
        &[],
        0,
        &never_cancel,
        VMAF_TIMEOUT,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vmaf_score_extracts_formatted_value() {
        assert_eq!(
            parse_vmaf_score_line("[libvmaf @ 0x1] VMAF score: 94.23456"),
            Some("94.23".to_string())
        );
        assert_eq!(parse_vmaf_score_line("frame=  120 fps=30"), None);
        assert_eq!(
            parse_vmaf_score_line("VMAF score: 88.5"),
            Some("88.50".to_string())
        );
    }

    #[test]
    fn compute_vmaf_score_cancellable_honors_pre_cancel() {
        let cancel = AtomicBool::new(true);
        let score = compute_vmaf_score_cancellable(
            Path::new("/nonexistent_out.mp4"),
            Path::new("/nonexistent_in.mp4"),
            1920,
            1080,
            "1",
            &[],
            0,
            &cancel,
            Duration::from_secs(5),
        );
        assert_eq!(score, "N/A");
    }

    #[test]
    fn compute_vmaf_score_cancellable_timeout_and_midrun_cancel() {
        let ffmpeg = crate::config::ffmpeg_path();
        let has_libvmaf = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-filters"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("libvmaf"))
            .unwrap_or(false);
        if !has_libvmaf {
            return;
        }

        let dir = std::env::temp_dir().join(format!("vmaf_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let a = dir.join("a.mp4");
        let b = dir.join("b.mp4");
        for (path, crf) in [(&a, "18"), (&b, "30")] {
            let st = std::process::Command::new(&ffmpeg)
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=5:size=128x128:rate=30",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-crf",
                    crf,
                    path.to_str().unwrap(),
                ])
                .status()
                .expect("run ffmpeg fixture");
            assert!(st.success());
        }

        // 1. Timeout aborts promptly and returns "N/A".
        let never_cancel = AtomicBool::new(false);
        let t0 = Instant::now();
        let timed_out = compute_vmaf_score_cancellable(
            &b,
            &a,
            128,
            128,
            "1",
            &[],
            0,
            &never_cancel,
            Duration::from_millis(50),
        );
        assert_eq!(timed_out, "N/A");
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "timeout took too long: {:?}",
            t0.elapsed()
        );

        // 2. Mid-run cancel aborts promptly and returns "N/A".
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel_bg.store(true, Ordering::SeqCst);
        });
        let t1 = Instant::now();
        let cancelled = compute_vmaf_score_cancellable(
            &b,
            &a,
            128,
            128,
            "1",
            &[],
            0,
            &cancel,
            Duration::from_secs(30),
        );
        let _ = killer.join();
        assert_eq!(cancelled, "N/A");
        assert!(
            t1.elapsed() < Duration::from_secs(3),
            "mid-run cancel took too long: {:?}",
            t1.elapsed()
        );

        // 3. Tiny 1-second video produces a numeric VMAF score.
        let a_short = dir.join("a_short.mp4");
        let b_short = dir.join("b_short.mp4");
        for (path, crf) in [(&a_short, "18"), (&b_short, "28")] {
            let st = std::process::Command::new(&ffmpeg)
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=1:size=64x64:rate=10",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-crf",
                    crf,
                    path.to_str().unwrap(),
                ])
                .status()
                .expect("run short ffmpeg fixture");
            assert!(st.success());
        }
        let score_str = compute_vmaf_score_cancellable(
            &b_short,
            &a_short,
            64,
            64,
            "1",
            &[],
            0,
            &AtomicBool::new(false),
            Duration::from_secs(30),
        );
        let parsed: f64 = score_str
            .parse()
            .unwrap_or_else(|e| panic!("expected numeric VMAF score, got {score_str:?}: {e}"));
        assert!((0.0..=100.0).contains(&parsed), "out of range: {parsed}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
