use super::*;

#[test]
fn android_gestures_roundtrip_through_core_wire_format() {
    let events = [
        (0, 65535, 0),
        (1, 0, 1),
        (0, 4, 5),
        (1, 0, 0),
        (1, 1, 1),
        (1, 1, 0),
        (2, -3, 0),
        (2, 2, 1),
    ]
    .map(|(kind, a, b)| input(kind, a, b).unwrap());
    let mut wire = Vec::new();
    encode_events(&events, &mut wire);
    assert_eq!(rc_input::decode_events(&wire).unwrap(), events);
    assert!(input(0, -1, 0).is_none());
    assert!(input(1, 5, 1).is_none());
    assert!(input(1, 1, 2).is_none());
}

#[test]
fn core_info_json_exposes_real_core_build_info_and_abi_v2() {
    let expected = core_build_info();
    let info = core_info_json();
    assert_eq!(CORE_ABI_VERSION, 2);
    assert_eq!(info["abiVersion"].as_u64(), Some(2));
    assert_eq!(info["coreVersion"].as_str(), Some(expected.core_version));
    assert!(expected.core_version.split('.').count() >= 3);
    assert!(!info["gitCommit"].as_str().unwrap_or_default().is_empty());
    assert!(!info["buildTimestamp"]
        .as_str()
        .unwrap_or_default()
        .is_empty());
    assert!(info["sessionProtocolVersion"].as_u64().is_some());
    assert!(info["punchVersion"].as_u64().is_some());
    assert!(info["beaconVersion"].as_u64().is_some());
}

#[test]
fn resolve_ui_error_uses_android_platform_overrides() {
    let mp = resolve_ui_error(
        codes::PLATFORM_ANDROID_MEDIA_PROJECTION_DENIED,
        ErrorPlatform::Android,
        &[],
        None,
        Some("user cancelled".to_string()),
    );
    assert_eq!(mp.code, "platform.android.media_projection_denied");
    assert!(!mp.title.is_empty());
    assert!(!mp.suggestion.is_empty());
    assert_eq!(mp.detail.as_deref(), Some("user cancelled"));

    let acc = resolve_ui_error(
        codes::PLATFORM_ANDROID_ACCESSIBILITY_DENIED,
        ErrorPlatform::Android,
        &[],
        None,
        None,
    );
    assert_eq!(acc.code, "platform.android.accessibility_denied");
    assert!(!acc.message.is_empty());
}

#[test]
fn ffi_guard_catches_panics_for_primitive_and_void_jni_entries() {
    assert_eq!(
        ffi_guard::catch_unwind_jboolean(|| -> jboolean { panic!("simulated bool panic") }),
        jni::sys::JNI_FALSE
    );
    assert_eq!(
        ffi_guard::catch_unwind_jint(-1, || -> jint { panic!("simulated int panic") }),
        -1
    );
    assert_eq!(ffi_guard::catch_unwind_jint(-1, || 42), 42);
    ffi_guard::catch_unwind_void(|| panic!("simulated void panic"));

    struct PanickingDrop;
    impl Drop for PanickingDrop {
        fn drop(&mut self) {
            panic!("secondary panic during payload drop");
        }
    }
    ffi_guard::catch_unwind_void(|| std::panic::panic_any(PanickingDrop));

    assert_eq!(
        ffi_guard::sanitize_panic_message("line1\nline2\0\r\t"),
        "line1 line2"
    );
    let long_msg = "a".repeat(400);
    let sanitized_long = ffi_guard::sanitize_panic_message(&long_msg);
    assert!(sanitized_long.ends_with("..."));
    assert_eq!(sanitized_long.chars().count(), 259);
    assert_eq!(
        ffi_guard::sanitize_panic_message("failed with password=hunter2"),
        "[redacted sensitive panic payload]"
    );
    assert_eq!(
        ffi_guard::sanitize_panic_message("Bearer eyJabc123"),
        "[redacted sensitive panic payload]"
    );
}

#[test]
fn apply_jni_debug_log_dir_input_validates_null_blank_nul_and_valid_paths() {
    let _global = runtime::GLOBAL_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            runtime::set_explicit_debug_log_dir(None);
        }
    }
    let _reset = ResetGuard;

    runtime::set_explicit_debug_log_dir(None);
    let default_dir = rc_client_core::debug_log::debug_log_dir();

    assert!(apply_jni_debug_log_dir_input(Some("  /tmp/rc-jni-logs  ")));
    assert_eq!(
        rc_client_core::debug_log::debug_log_dir(),
        PathBuf::from("/tmp/rc-jni-logs")
    );

    // Embedded NUL must be rejected without modifying the active override.
    assert!(!apply_jni_debug_log_dir_input(Some("/tmp/bad\0path")));
    assert_eq!(
        rc_client_core::debug_log::debug_log_dir(),
        PathBuf::from("/tmp/rc-jni-logs")
    );

    // Blank string clears the explicit override back to default.
    assert!(apply_jni_debug_log_dir_input(Some("   \t\n")));
    assert_eq!(rc_client_core::debug_log::debug_log_dir(), default_dir);

    // Re-set then clear with None (Java null).
    assert!(apply_jni_debug_log_dir_input(Some("/tmp/rc-jni-logs-2")));
    assert_eq!(
        rc_client_core::debug_log::debug_log_dir(),
        PathBuf::from("/tmp/rc-jni-logs-2")
    );
    assert!(apply_jni_debug_log_dir_input(None));
    assert_eq!(rc_client_core::debug_log::debug_log_dir(), default_dir);
}
