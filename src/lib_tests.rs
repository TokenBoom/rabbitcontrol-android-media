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
