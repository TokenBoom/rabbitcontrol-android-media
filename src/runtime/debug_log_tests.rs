use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rc_client_core::config_paths::ENV_CONFIG_DIR;
use rc_client_core::debug_log::{
    debug_log_dir, is_debug_log_enabled, set_debug_log_enabled, ENV_DEBUG_LOG, HOST_DEBUG_LOG_FILE,
};

use super::{
    build_android_runtime, init_runtime, normalize_path_preserving_non_utf8,
    resolve_runtime_debug_log_dir, set_explicit_debug_log_dir, GLOBAL_TEST_LOCK,
};
use crate::ndk_media::{
    get_codec_candidates, media_test_lock, set_codec_candidates, CodecCandidate,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn outer_debug_log_env_is_truthy() -> bool {
    std::env::var(ENV_DEBUG_LOG).is_ok_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

struct RuntimeDebugLogTestGuard {
    prev_cfg_dir: Option<OsString>,
    prev_cands: Vec<CodecCandidate>,
    temp_dirs: Vec<PathBuf>,
}

impl RuntimeDebugLogTestGuard {
    fn new(temp_dirs: Vec<PathBuf>) -> Self {
        Self {
            prev_cfg_dir: std::env::var_os(ENV_CONFIG_DIR),
            prev_cands: get_codec_candidates(),
            temp_dirs,
        }
    }
}

impl Drop for RuntimeDebugLogTestGuard {
    fn drop(&mut self) {
        set_debug_log_enabled(false);
        set_explicit_debug_log_dir(None);
        match &self.prev_cfg_dir {
            Some(v) => std::env::set_var(ENV_CONFIG_DIR, v),
            None => std::env::remove_var(ENV_CONFIG_DIR),
        }
        set_codec_candidates(std::mem::take(&mut self.prev_cands));
        for dir in &self.temp_dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[test]
fn resolve_runtime_debug_log_dir_handles_empty_whitespace_nul_non_utf8_and_explicit() {
    assert_eq!(normalize_path_preserving_non_utf8(Path::new("")), None);
    assert_eq!(
        normalize_path_preserving_non_utf8(Path::new("  /data/user/0/app/files  ")),
        Some(PathBuf::from("/data/user/0/app/files"))
    );
    assert_eq!(resolve_runtime_debug_log_dir(Path::new(""), false), None);
    assert_eq!(
        resolve_runtime_debug_log_dir(Path::new("   \t\n  "), false),
        None
    );
    assert_eq!(
        resolve_runtime_debug_log_dir(Path::new("/data/app\0bad"), false),
        None
    );
    assert_eq!(
        resolve_runtime_debug_log_dir(Path::new("  /data/user/0/app/files  "), false),
        Some(PathBuf::from("/data/user/0/app/files/logs"))
    );
    assert_eq!(
        resolve_runtime_debug_log_dir(Path::new("/data/user/0/app/files"), true),
        None
    );

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let raw_non_utf8 = OsStr::from_bytes(b"/tmp/rc-\xff-sandbox");
        let preserved = normalize_path_preserving_non_utf8(Path::new(raw_non_utf8))
            .expect("valid non-utf8 path must be preserved");
        assert_eq!(preserved.as_os_str().as_bytes(), b"/tmp/rc-\xff-sandbox");
        assert_eq!(
            resolve_runtime_debug_log_dir(Path::new(raw_non_utf8), false),
            Some(PathBuf::from(raw_non_utf8).join("logs"))
        );

        let raw_non_utf8_nul = OsStr::from_bytes(b"/tmp/rc-\xff\0bad");
        assert_eq!(
            normalize_path_preserving_non_utf8(Path::new(raw_non_utf8_nul)),
            None
        );
    }
}

#[test]
fn build_android_runtime_failure_does_not_pollute_config_or_debug_log_dir() {
    let _global = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _media = media_test_lock();
    let bad_dir = unique_temp_dir("rc-android-bad-init");
    let _cleanup = RuntimeDebugLogTestGuard::new(vec![bad_dir.clone()]);

    set_explicit_debug_log_dir(None);
    std::env::remove_var(ENV_CONFIG_DIR);
    let baseline_dir = debug_log_dir();

    // Place a regular file at `bad_dir/certs` so `CertManager::load_or_init` fails deterministically.
    std::fs::write(bad_dir.join("certs"), b"not-a-directory").expect("write blocking certs file");

    let err = build_android_runtime(bad_dir.clone(), "bad-init".to_string(), None, Vec::new())
        .err()
        .expect("build_android_runtime must fail when certs path is a regular file");
    assert_eq!(err.code, rc_client_core::ui_error::codes::PKI_ERROR);
    assert!(
        std::env::var_os(ENV_CONFIG_DIR).is_none(),
        "failed cold-start must not mutate RC_CONFIG_DIR"
    );
    assert_eq!(
        debug_log_dir(),
        baseline_dir,
        "failed cold-start must not pollute debug_log_dir()"
    );
    assert_ne!(debug_log_dir(), bad_dir.join("logs"));

    let blank_err = build_android_runtime(PathBuf::from("   "), "blank".to_string(), None, vec![])
        .err()
        .expect("blank files_dir must fail validation");
    assert_eq!(
        blank_err.code,
        rc_client_core::ui_error::codes::VALIDATION_INVALID_INPUT
    );
    assert_eq!(debug_log_dir(), baseline_dir);
}

#[test]
fn init_runtime_sets_debug_log_dir_override_even_when_rc_config_dir_differs() {
    let _global = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _media = media_test_lock();
    let other_cfg_dir = unique_temp_dir("rc-android-other-cfg");
    let files_dir = unique_temp_dir("rc-android-files-dir");
    let custom_logs_dir = unique_temp_dir("rc-android-custom-logs");
    let _cleanup = RuntimeDebugLogTestGuard::new(vec![
        other_cfg_dir.clone(),
        files_dir.clone(),
        custom_logs_dir.clone(),
    ]);

    set_explicit_debug_log_dir(None);
    std::env::set_var(ENV_CONFIG_DIR, &other_cfg_dir);
    assert_eq!(debug_log_dir(), other_cfg_dir.join("logs"));

    let _rt = init_runtime(
        files_dir.clone(),
        "pixel-test".to_string(),
        None,
        Vec::new(),
    )
    .expect("init_runtime");
    assert_eq!(
        debug_log_dir(),
        files_dir.join("logs"),
        "init_runtime must bind debug_log_dir() to files_dir/logs even when RC_CONFIG_DIR differs"
    );

    // Explicit host override must not be clobbered by subsequent init_runtime calls.
    set_explicit_debug_log_dir(Some(custom_logs_dir.clone()));
    assert_eq!(debug_log_dir(), custom_logs_dir);
    let _rt2 = init_runtime(
        files_dir.clone(),
        "pixel-test-2".to_string(),
        None,
        Vec::new(),
    )
    .expect("re-entrant init_runtime");
    assert_eq!(debug_log_dir(), custom_logs_dir);

    // Invalid blank or NUL files_dir on re-entrant init_runtime must fail cleanly without mutation.
    let blank_err = init_runtime(PathBuf::from("  \t "), "bad".to_string(), None, Vec::new())
        .err()
        .expect("re-entrant blank files_dir must error");
    assert_eq!(
        blank_err.code,
        rc_client_core::ui_error::codes::VALIDATION_INVALID_INPUT
    );
    assert_eq!(debug_log_dir(), custom_logs_dir);

    // Clearing explicit override allows subsequent init_runtime to re-bind files_dir/logs.
    set_explicit_debug_log_dir(None);
    assert_eq!(debug_log_dir(), other_cfg_dir.join("logs"));
    let _rt3 = init_runtime(
        files_dir.clone(),
        "pixel-test-3".to_string(),
        None,
        Vec::new(),
    )
    .expect("re-entrant init_runtime after clear");
    assert_eq!(debug_log_dir(), files_dir.join("logs"));
}

#[test]
fn debug_log_runtime_toggle_writes_to_overridden_dir_and_drains_cleanly() {
    let _global = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _media = media_test_lock();
    let files_dir = unique_temp_dir("rc-android-debug-toggle");
    let _cleanup = RuntimeDebugLogTestGuard::new(vec![files_dir.clone()]);

    set_debug_log_enabled(false);
    set_explicit_debug_log_dir(None);

    let _rt = init_runtime(
        files_dir.clone(),
        "toggle-test".to_string(),
        None,
        Vec::new(),
    )
    .expect("init_runtime");
    let expected_logs_dir = files_dir.join("logs");
    assert_eq!(debug_log_dir(), expected_logs_dir);

    set_debug_log_enabled(true);
    assert!(is_debug_log_enabled());

    // Poll until core's async `rc-debug-log` writer creates and flushes `debug-host.log`
    // inside `files_dir/logs`, proving both end-to-end routing and clean drain before teardown.
    let host_log = expected_logs_dir.join(HOST_DEBUG_LOG_FILE);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut flushed = false;
    while Instant::now() < deadline {
        if let Ok(content) = std::fs::read_to_string(&host_log) {
            if content.contains("debug_log_enabled=true") {
                flushed = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        flushed,
        "expected debug_log_enabled=true event to be flushed to {}",
        host_log.display()
    );

    set_debug_log_enabled(false);
    if !outer_debug_log_env_is_truthy() {
        assert!(!is_debug_log_enabled());
    }
}
