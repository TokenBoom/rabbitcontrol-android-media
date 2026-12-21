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
    assert_eq!(info["codecChoiceV1"].as_bool(), Some(true));
    assert_eq!(info["autoUnlockV1"].as_bool(), Some(true));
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

#[test]
fn host_encoder_diagnostics_json_exposes_expected_camel_case_schema() {
    let _guard = host_android::host_queue_test_lock();
    host_android::reset_host_queues();

    let idle = host_encoder_diagnostics_json();
    assert_eq!(idle["nativeEnabled"].as_bool(), Some(false));
    assert_eq!(idle["mode"].as_str(), Some("idle"));
    assert_eq!(idle["surfaceGeneration"].as_u64(), Some(0));
    assert_eq!(idle["encodedFrames"].as_u64(), Some(0));
    assert_eq!(idle["keyframes"].as_u64(), Some(0));
    assert_eq!(idle["droppedFrames"].as_u64(), Some(0));
    assert_eq!(idle["idrRequests"].as_u64(), Some(0));
    assert_eq!(idle["codecErrors"].as_u64(), Some(0));

    host_encoder::surface::record_host_encoder_started(
        "ndk_surface",
        "hevc",
        "c2.qti.hevc.encoder",
        "vbr-full",
        1080,
        2400,
        60,
        7,
        8_000_000,
    );
    let active = host_encoder_diagnostics_json();
    assert_eq!(active["mode"].as_str(), Some("ndk_surface"));
    assert_eq!(active["codec"].as_str(), Some("hevc"));
    assert_eq!(active["encoderName"].as_str(), Some("c2.qti.hevc.encoder"));
    assert_eq!(active["profileTier"].as_str(), Some("vbr-full"));
    assert_eq!(active["width"].as_u64(), Some(1080));
    assert_eq!(active["height"].as_u64(), Some(2400));
    assert_eq!(active["fps"].as_u64(), Some(60));
    assert_eq!(active["surfaceGeneration"].as_u64(), Some(7));
    assert_eq!(active["appliedBitrateBps"].as_u64(), Some(8_000_000));
    assert_eq!(active["effectiveCeilingBps"].as_u64(), Some(8_000_000));

    host_android::reset_host_queues();
}

#[test]
fn decodes_window_input_kinds() {
    use super::decode_window_input;
    assert_eq!(
        decode_window_input(1, 100, 65535, 0),
        Some(InputEvent::MouseMove { x: 100, y: 65535 })
    );
    assert_eq!(decode_window_input(1, -1, 5, 0), None);
    assert_eq!(
        decode_window_input(2, 0, 1, 0),
        Some(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true
        })
    );
    assert_eq!(
        decode_window_input(3, -40000, 1, 0),
        Some(InputEvent::MouseWheel {
            delta: i16::MIN,
            horizontal: true
        })
    );
    assert_eq!(decode_window_input(3, 0, 0, 0), None);
    assert_eq!(
        decode_window_input(4, 0x1E, 0, 0x102),
        Some(InputEvent::Key {
            scancode: 0x1E,
            pressed: false,
            modifiers: 0x02
        })
    );
    assert_eq!(decode_window_input(9, 0, 0, 0), None);
}

#[test]
fn window_drop_jni_start_keeps_sensitive_values_out_of_ui_errors() {
    let mut invalid_calls = 0usize;
    for bad_id in [i32::MIN, -1, 0] {
        let err = runtime::window_drop::start_window_file_drop_json(
            bad_id,
            5,
            6,
            Some("/data/user/0/secret/hunter2.txt".to_string()),
            Some("secret-name.txt".to_string()),
            |_| {
                invalid_calls += 1;
                Ok(1)
            },
        )
        .expect_err("non-positive jint must be rejected before calling session");
        assert_eq!(err.code, codes::VALIDATION_INVALID_INPUT);
        let ui_err = resolve_ui_error(
            err.code,
            ErrorPlatform::Android,
            &[],
            None,
            Some(err.detail),
        );
        let serialized = serde_json::to_string(&ui_err).unwrap();
        assert_eq!(ui_err.code, codes::VALIDATION_INVALID_INPUT);
        assert!(!serialized.contains("/data/user/0"));
        assert!(!serialized.contains("hunter2"));
        assert!(!serialized.contains("secret-name"));
    }
    assert_eq!(invalid_calls, 0);
}

#[test]
fn window_drop_jni_cancel_maps_error_channel_and_preserves_legacy_commands() {
    const HIGH_BIT_BLOB_ID: u64 = (1u64 << 63) + 1;

    let valid_cmd = json!({
        "type": "window_cancel_file_drop",
        "blobId": HIGH_BIT_BLOB_ID,
    });

    let mut ok_calls = 0usize;
    let ok_res = runtime::window_drop::cancel_window_file_drop(&valid_cmd, |id| {
        ok_calls += 1;
        assert_eq!(id, HIGH_BIT_BLOB_ID);
        true
    });
    assert_eq!(ok_calls, 1);
    assert_eq!(
        map_session_command_jni_error("window_cancel_file_drop", ok_res),
        None
    );

    let mut false_calls = 0usize;
    let false_res = runtime::window_drop::cancel_window_file_drop(&valid_cmd, |id| {
        false_calls += 1;
        assert_eq!(id, HIGH_BIT_BLOB_ID);
        false
    });
    assert_eq!(false_calls, 1);
    let (code, detail) = map_session_command_jni_error("window_cancel_file_drop", false_res)
        .expect("unconfirmed cancel must be surfaced through JNI error channel");
    assert_eq!(code, codes::VALIDATION_INVALID_INPUT);
    assert_eq!(detail, runtime::window_drop::CANCEL_UNCONFIRMED_MSG);
    let ui_err = resolve_ui_error(code, ErrorPlatform::Android, &[], None, Some(detail));
    assert_eq!(ui_err.code, codes::VALIDATION_INVALID_INPUT);
    assert_eq!(
        ui_err.detail.as_deref(),
        Some(runtime::window_drop::CANCEL_UNCONFIRMED_MSG)
    );

    let mut bad_calls = 0usize;
    let bad_cmd = json!({
        "type": "window_cancel_file_drop",
        "blobId": "not-an-int",
        "password": "hunter2",
    });
    let bad_res = runtime::window_drop::cancel_window_file_drop(&bad_cmd, |_| {
        bad_calls += 1;
        true
    });
    assert_eq!(bad_calls, 0);
    let (bad_code, bad_detail) = map_session_command_jni_error("window_cancel_file_drop", bad_res)
        .expect("invalid blobId must surface through JNI error channel");
    assert_eq!(bad_code, codes::VALIDATION_INVALID_INPUT);
    let bad_ui = resolve_ui_error(
        bad_code,
        ErrorPlatform::Android,
        &[],
        None,
        Some(bad_detail),
    );
    let bad_json = serde_json::to_string(&bad_ui).unwrap();
    assert!(!bad_json.contains("not-an-int"));
    assert!(!bad_json.contains("hunter2"));

    let no_session = Err("当前无活动会话".to_string());
    assert_eq!(
        map_session_command_jni_error("window_cancel_file_drop", no_session),
        Some((
            codes::VALIDATION_INVALID_INPUT,
            "当前无活动会话".to_string()
        ))
    );

    // Non-window legacy commands keep their fire-and-forget JNI contract.
    for legacy in ["set_watch_only", "request_idr", "terminal_unlock"] {
        assert_eq!(
            map_session_command_jni_error(legacy, Err("当前无活动会话".to_string())),
            None,
            "{legacy}"
        );
    }
}

#[test]
fn android_media_provider_opts_into_clock_wrap() {
    crate::platform_android::register_android_hooks();
    assert!(rc_pipeline::platform_supports_host_clock_wrap(true));
    assert!(rc_pipeline::platform_supports_client_clock_wrap(true));
    assert!(rc_pipeline::platform_supports_host_clock_wrap(false));
    assert!(rc_pipeline::platform_supports_client_clock_wrap(false));
}
