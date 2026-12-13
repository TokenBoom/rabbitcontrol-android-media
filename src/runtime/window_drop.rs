use std::path::PathBuf;

use rc_client_core::ui_error::codes;
use serde_json::{json, Value};

pub(crate) const CANCEL_UNCONFIRMED_MSG: &str = "未能确认取消，传输可能已结束";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartWindowFileDropArgs {
    pub(crate) window_id: u32,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) source_path: PathBuf,
    pub(crate) override_filename: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowDropError {
    pub(crate) code: &'static str,
    pub(crate) detail: String,
}

/// Validates a JNI `jint` window identifier (`1..=i32::MAX`).
fn parse_jni_window_id(window_id: i32) -> Result<u32, &'static str> {
    u32::try_from(window_id)
        .ok()
        .filter(|&id| id != 0)
        .ok_or("无效窗口 ID，需为正整数")
}

/// Validates JNI `startWindowFileDrop` arguments while preserving path and non-blank filename.
fn validate_start_args(
    window_id: i32,
    x: i32,
    y: i32,
    path: Option<String>,
    file_name: Option<String>,
) -> Result<StartWindowFileDropArgs, WindowDropError> {
    let window_id = parse_jni_window_id(window_id).map_err(|detail| WindowDropError {
        code: codes::VALIDATION_INVALID_INPUT,
        detail: detail.to_string(),
    })?;
    let source = path
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| WindowDropError {
            code: codes::VALIDATION_INVALID_INPUT,
            detail: "缺少待拖放的文件路径".to_string(),
        })?;
    let override_filename = file_name.filter(|n| !n.trim().is_empty());
    Ok(StartWindowFileDropArgs {
        window_id,
        x,
        y,
        source_path: PathBuf::from(source),
        override_filename,
    })
}

/// Validates JNI `startWindowFileDrop` arguments, invokes `start` at most once on valid input,
/// and formats the JSON payload or maps transport failures.
pub(crate) fn start_window_file_drop_json<F>(
    window_id: i32,
    x: i32,
    y: i32,
    path: Option<String>,
    file_name: Option<String>,
    start: F,
) -> Result<String, WindowDropError>
where
    F: FnOnce(StartWindowFileDropArgs) -> Result<u64, String>,
{
    let args = validate_start_args(window_id, x, y, path, file_name)?;
    let blob_id = start(args).map_err(|detail| WindowDropError {
        code: codes::TOOL_FILE_TRANSFER_FAILED,
        detail,
    })?;
    // Controller-initiated transfers use the high bit, so keep the full u64.
    Ok(json!({ "blobId": blob_id }).to_string())
}

/// Parses a full unsigned 64-bit `blobId` from a `window_cancel_file_drop` command payload.
fn parse_cancel_blob_id(cmd_json: &Value) -> Result<u64, &'static str> {
    cmd_json
        .get("blobId")
        .and_then(Value::as_u64)
        .ok_or("取消窗口拖放缺少有效 blobId")
}

/// Maps the boolean return value of `SessionHandle::cancel_window_file_drop`.
fn map_cancel_result(confirmed: bool) -> Result<(), &'static str> {
    if confirmed {
        Ok(())
    } else {
        Err(CANCEL_UNCONFIRMED_MSG)
    }
}

/// Validates `blobId`, invokes `cancel` at most once, and reports an unconfirmed `false` result.
pub(crate) fn cancel_window_file_drop<F>(cmd_json: &Value, cancel: F) -> Result<(), String>
where
    F: FnOnce(u64) -> bool,
{
    let blob_id = parse_cancel_blob_id(cmd_json).map_err(str::to_string)?;
    map_cancel_result(cancel(blob_id)).map_err(str::to_string)
}

#[cfg(test)]
mod tests;
