//! CPU broker client + thread pinning for the in-process Moebius pipeline.
//! Same broker endpoints `upscale::handle` uses (hosted by `separation-service`
//! on :6589) — the broker just reserves core indices via Redis, it doesn't
//! care whether the caller runs a subprocess or, as here, pins its own
//! blocking-task thread before running ONNX inference on it.

use std::time::Duration;

const SEP_BASE: &str = "http://127.0.0.1:6589";

pub async fn acquire_cpu(user_id: i64, trace_id: u64) -> Vec<i32> {
    let client = crate::http::client();
    for attempt in 0..3u8 {
        let res = client
            .post(format!("{SEP_BASE}/cpu/acquire"))
            .form(&[
                ("user_id", user_id.to_string()),
                ("is_vip", "false".to_string()),
            ])
            .timeout(Duration::from_secs(120))
            .send()
            .await;
        match res {
            Ok(r) => {
                let json: serde_json::Value = r.json().await.unwrap_or_default();
                let cores: Vec<i32> = json
                    .get("cores")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                log_ev!("gwm", trace_id, "cpu_acquired", "cores" => format!("{cores:?}"));
                return cores;
            }
            Err(e) => {
                if attempt < 2 {
                    log_ev!("gwm", trace_id, "cpu_acquire_retry", "attempt" => (attempt + 1), "err" => format!("{e}"));
                    tokio::time::sleep(Duration::from_secs(3)).await;
                } else {
                    log_ev!("gwm", trace_id, "cpu_acquire_failed", "=>" => format!("fail err={e}"));
                    return vec![];
                }
            }
        }
    }
    vec![]
}

pub async fn is_user_cpu_busy(user_id: i64) -> bool {
    let client = crate::http::client();
    let res = client
        .get(format!("{SEP_BASE}/cpu/user_cores"))
        .query(&[("user_id", user_id)])
        .timeout(Duration::from_secs(2))
        .send()
        .await;
    match res {
        Ok(r) => {
            let json: serde_json::Value = r.json().await.unwrap_or_default();
            json.get("is_busy")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        }
        Err(e) => {
            eprintln!("[gwm] is_user_cpu_busy err={e}");
            false
        }
    }
}

unsafe extern "C" {
    #[link_name = "_rjem_mallctl"]
    fn je_mallctl(
        name: *const libc::c_char,
        oldp: *mut libc::c_void,
        oldlenp: *mut libc::size_t,
        newp: *mut libc::c_void,
        newlen: libc::size_t,
    ) -> libc::c_int;
}

/// Hands freed heap pages back to the kernel.
/// Walks both glibc free lists (via malloc_trim) and flushes/purges jemalloc arenas
/// (via _rjem_mallctl arena.4096.purge and thread.tcache.flush).
pub fn trim_memory() {
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }

    unsafe {
        let tcache_cmd = c"thread.tcache.flush".as_ptr();
        je_mallctl(
            tcache_cmd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        );

        let purge_cmd = c"arena.4096.purge".as_ptr();
        je_mallctl(
            purge_cmd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        );
    }
}

pub async fn release_cpu(cores: Vec<i32>, trace_id: u64) {
    // Job finished — return the pages before going idle.
    trim_memory();
    if cores.is_empty() {
        return;
    }
    let client = crate::http::client();
    let body = serde_json::json!({ "cores": cores });
    let r = client
        .post(format!("{SEP_BASE}/cpu/release"))
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await;
    log_ev!("gwm", trace_id, "cpu_released", "cores" => format!("{cores:?}"), "=>" => if r.is_ok() { "ok" } else { "fail" });
}

#[cfg(target_os = "linux")]
fn set_affinity_for_pid(pid: libc::pid_t, cores: &[i32], trace_id: u64) {
    if cores.is_empty() {
        return;
    }
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for &c in cores {
            if c >= 0 && (c as usize) < libc::CPU_SETSIZE as usize {
                libc::CPU_SET(c as usize, &mut set);
            }
        }
        let ret = libc::sched_setaffinity(pid, std::mem::size_of::<libc::cpu_set_t>(), &set);
        log_ev!("gwm", trace_id, "pin_affinity", "pid" => pid, "cores" => format!("{cores:?}"), "ret" => ret);
    }
}

/// Pin the *calling* OS thread to `cores`. Must be called from inside the
/// `spawn_blocking` task that will actually run inference — pinning any
/// other thread (e.g. the async task that awaited it) has no effect here.
pub fn pin_current_thread(cores: &[i32], trace_id: u64) {
    #[cfg(target_os = "linux")]
    // pid=0 => calling thread (Linux-specific semantics of sched_setaffinity).
    set_affinity_for_pid(0, cores, trace_id);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cores, trace_id);
    }
}

/// Pin an external child process to `cores` without modifying the caller thread's affinity.
pub fn pin_pid(pid: u32, cores: &[i32], trace_id: u64) {
    if pid == 0 || cores.is_empty() {
        return;
    }
    #[cfg(target_os = "linux")]
    if let Ok(pid_t) = libc::pid_t::try_from(pid) {
        set_affinity_for_pid(pid_t, cores, trace_id);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, cores, trace_id);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_trim_memory_is_callable() {
        // Smoke test: the FFI call must not abort under the real allocator.
        let big: Vec<u8> = vec![7u8; 8 << 20];
        drop(big);
        super::trim_memory();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_pin_pid_does_not_mutate_caller_affinity() {
        let mut before: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut before)
        };
        assert_eq!(rc, 0);

        let mut child = std::process::Command::new("sleep")
            .arg("0.5")
            .spawn()
            .expect("spawn sleep");
        super::pin_pid(child.id(), &[0], 0);

        let mut child_mask: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let rc_child = unsafe {
            libc::sched_getaffinity(
                child.id() as libc::pid_t,
                std::mem::size_of::<libc::cpu_set_t>(),
                &mut child_mask,
            )
        };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(rc_child, 0);
        assert!(unsafe { libc::CPU_ISSET(0, &child_mask) });

        let mut after: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let rc_after = unsafe {
            libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut after)
        };
        assert_eq!(rc_after, 0);
        let before_bytes = unsafe {
            std::slice::from_raw_parts(
                (&before as *const libc::cpu_set_t).cast::<u8>(),
                std::mem::size_of::<libc::cpu_set_t>(),
            )
        };
        let after_bytes = unsafe {
            std::slice::from_raw_parts(
                (&after as *const libc::cpu_set_t).cast::<u8>(),
                std::mem::size_of::<libc::cpu_set_t>(),
            )
        };
        assert_eq!(before_bytes, after_bytes);
    }
}
