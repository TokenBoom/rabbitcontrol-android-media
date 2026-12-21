use crate::runtime::tests::build_isolated_test_runtime;
use rc_client_core::ui_error::codes;
use serde_json::{json, Value};
use std::path::PathBuf;

use super::{
    cancel_window_file_drop, start_window_file_drop_json, StartWindowFileDropArgs,
    CANCEL_UNCONFIRMED_MSG,
};
use crate::runtime::session::parse_window_id;

const HIGH_BIT_BLOB_ID: u64 = (1u64 << 63) + 1;

struct TempDirCleanup(PathBuf);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn start_window_file_drop_rejects_zero_and_negative_jint_without_calling_session() {
    let mut calls = 0usize;
    let secret_path = "secret-dir/password=hunter2.txt";
    for bad_id in [i32::MIN, -42, -1, 0] {
        let err = start_window_file_drop_json(
            bad_id,
            10,
            20,
            Some(secret_path.to_string()),
            Some("report.pdf".to_string()),
            |_| {
                calls += 1;
                Ok(1)
            },
        )
        .expect_err("zero and negative jint must be rejected before calling session");
        assert_eq!(err.code, codes::VALIDATION_INVALID_INPUT);
        assert!(!err.detail.is_empty());
        assert!(!err.detail.contains("secret"));
        assert!(!err.detail.contains("hunter2"));
        assert!(!err.detail.contains("report.pdf"));
    }
    assert_eq!(calls, 0);
}

#[test]
fn start_window_file_drop_rejects_missing_or_blank_path_without_calling_session() {
    let mut calls = 0usize;
    for bad_path in [None, Some(String::new()), Some("  \t\n ".to_string())] {
        let err = start_window_file_drop_json(1, 0, 0, bad_path, None, |_| {
            calls += 1;
            Ok(1)
        })
        .expect_err("missing or blank path must be rejected");
        assert_eq!(err.code, codes::VALIDATION_INVALID_INPUT);
        assert_eq!(err.detail, "缺少待拖放的文件路径");
    }
    assert_eq!(calls, 0);
}

#[test]
fn start_window_file_drop_forwards_boundary_ids_and_preserves_path_and_filename() {
    let mut min_calls = 0usize;
    let mut min_seen = None;
    let min_payload = start_window_file_drop_json(
        1,
        -12,
        34,
        Some("a.txt".to_string()),
        Some("  \t ".to_string()),
        |args| {
            min_calls += 1;
            min_seen = Some(args);
            Ok(HIGH_BIT_BLOB_ID)
        },
    )
    .expect("window_id=1 must succeed");
    assert_eq!(min_calls, 1);
    assert_eq!(
        min_seen,
        Some(StartWindowFileDropArgs {
            window_id: 1,
            x: -12,
            y: 34,
            source_path: PathBuf::from("a.txt"),
            override_filename: None,
        })
    );
    let min_json: Value = serde_json::from_str(&min_payload).unwrap();
    assert_eq!(min_json["blobId"].as_u64(), Some(HIGH_BIT_BLOB_ID));

    let mut max_calls = 0usize;
    let mut max_seen = None;
    let max_payload = start_window_file_drop_json(
        i32::MAX,
        0,
        640,
        Some("b.bin".to_string()),
        Some("custom.bin".to_string()),
        |args| {
            max_calls += 1;
            max_seen = Some(args);
            Ok(u64::MAX)
        },
    )
    .expect("window_id=i32::MAX must succeed");
    assert_eq!(max_calls, 1);
    assert_eq!(
        max_seen,
        Some(StartWindowFileDropArgs {
            window_id: i32::MAX as u32,
            x: 0,
            y: 640,
            source_path: PathBuf::from("b.bin"),
            override_filename: Some("custom.bin".to_string()),
        })
    );
    let max_json: Value = serde_json::from_str(&max_payload).unwrap();
    assert_eq!(max_json["blobId"].as_u64(), Some(u64::MAX));
}

#[test]
fn start_window_file_drop_maps_session_error_to_transfer_failed() {
    let mut calls = 0usize;
    let path = Some("doc.txt".to_string());
    let err = start_window_file_drop_json(42, 1, 2, path, None, |_| {
        calls += 1;
        Err("当前无活动会话".to_string())
    })
    .expect_err("session failure must be surfaced");
    assert_eq!(calls, 1);
    assert_eq!(err.code, codes::TOOL_FILE_TRANSFER_FAILED);
    assert_eq!(err.detail, "当前无活动会话");
}

#[test]
fn high_bit_blob_id_roundtrips_through_decimal_json_into_cancel() {
    let payload =
        start_window_file_drop_json(7, 10, 20, Some("file.bin".to_string()), None, |_| {
            Ok(HIGH_BIT_BLOB_ID)
        })
        .unwrap();
    assert_eq!(payload, format!(r#"{{"blobId":{HIGH_BIT_BLOB_ID}}}"#));

    let decoded_start: Value = serde_json::from_str(&payload).unwrap();
    let cancel_raw = json!({
        "type": "window_cancel_file_drop",
        "blobId": decoded_start["blobId"],
    })
    .to_string();
    let cancel_cmd: Value = serde_json::from_str(&cancel_raw).unwrap();

    let mut seen = Vec::new();
    let res = cancel_window_file_drop(&cancel_cmd, |blob_id| {
        seen.push(blob_id);
        true
    });
    assert_eq!(res, Ok(()));
    assert_eq!(seen, vec![HIGH_BIT_BLOB_ID]);
}

#[test]
fn cancel_window_file_drop_rejects_missing_and_non_integer_blob_id_without_calling_session() {
    let mut calls = 0usize;
    let invalid_cmds = [
        json!({ "type": "window_cancel_file_drop" }),
        json!({ "type": "window_cancel_file_drop", "blobId": null }),
        json!({
            "type": "window_cancel_file_drop",
            "blobId": "9223372036854775809",
            "password": "hunter2"
        }),
        json!({ "type": "window_cancel_file_drop", "blobId": -1 }),
        json!({ "type": "window_cancel_file_drop", "blobId": 1.5 }),
        json!({ "type": "window_cancel_file_drop", "blobId": true }),
        json!({ "type": "window_cancel_file_drop", "blobId": [] }),
    ];
    for cmd in &invalid_cmds {
        let err = cancel_window_file_drop(cmd, |_| {
            calls += 1;
            true
        })
        .expect_err("invalid blobId must be rejected");
        assert!(!err.is_empty());
        assert!(!err.contains("9223372036854775809"));
        assert!(!err.contains("hunter2"));
        assert!(!err.contains("password"));
        assert!(!err.contains('{'));
    }
    assert_eq!(calls, 0);
}

#[test]
fn cancel_window_file_drop_checks_bool_once_for_true_and_false() {
    let cmd = json!({
        "type": "window_cancel_file_drop",
        "blobId": HIGH_BIT_BLOB_ID,
    });

    let mut ok_calls = 0usize;
    let mut ok_seen = None;
    let ok_res = cancel_window_file_drop(&cmd, |blob_id| {
        ok_calls += 1;
        ok_seen = Some(blob_id);
        true
    });
    assert_eq!(ok_res, Ok(()));
    assert_eq!(ok_calls, 1);
    assert_eq!(ok_seen, Some(HIGH_BIT_BLOB_ID));

    let mut unconfirmed_calls = 0usize;
    let mut unconfirmed_seen = None;
    let unconfirmed_res = cancel_window_file_drop(&cmd, |blob_id| {
        unconfirmed_calls += 1;
        unconfirmed_seen = Some(blob_id);
        false
    });
    assert_eq!(unconfirmed_res, Err(CANCEL_UNCONFIRMED_MSG.to_string()));
    assert_eq!(unconfirmed_calls, 1);
    assert_eq!(unconfirmed_seen, Some(HIGH_BIT_BLOB_ID));
}

#[test]
fn window_drop_reports_no_active_session_and_keeps_json_window_id_range() {
    let (rt, temp_dir) = build_isolated_test_runtime("window-drop-no-session");
    let _cleanup = TempDirCleanup(temp_dir);

    let cancel_err = rt
        .send_command(&mut json!({
            "type": "window_cancel_file_drop",
            "blobId": HIGH_BIT_BLOB_ID,
        }))
        .expect_err("cancel without active session must fail");
    assert_eq!(cancel_err, "当前无活动会话");

    let invalid_start =
        start_window_file_drop_json(0, 1, 2, Some("secret.txt".to_string()), None, |args| {
            rt.start_window_file_drop(
                args.window_id,
                args.x,
                args.y,
                args.source_path,
                args.override_filename,
            )
        })
        .expect_err("invalid window_id must fail before hitting session");
    assert_eq!(invalid_start.code, codes::VALIDATION_INVALID_INPUT);
    assert!(!invalid_start.detail.contains("secret"));

    let no_session_start =
        start_window_file_drop_json(1, 1, 2, Some("secret.txt".to_string()), None, |args| {
            rt.start_window_file_drop(
                args.window_id,
                args.x,
                args.y,
                args.source_path,
                args.override_filename,
            )
        })
        .expect_err("valid window_id without active session must surface transfer error");
    assert_eq!(no_session_start.code, codes::TOOL_FILE_TRANSFER_FAILED);
    assert_eq!(no_session_start.detail, "当前无活动会话");
    assert!(!no_session_start.detail.contains("secret"));

    // JSON `window_text` still accepts the full `1..=u32::MAX` range (not narrowed to `i32::MAX`).
    assert_eq!(parse_window_id(&json!(u32::MAX)), Ok(u32::MAX));
}
