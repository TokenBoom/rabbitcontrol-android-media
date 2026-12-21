use std::sync::Mutex;

use rc_client_core::display_ctrl::DesktopUnlockPrivacyConfig;
use rc_client_core::ui_error::{codes, resolve_ui_error, ErrorPlatform};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::active_session::{NO_ACTIVE_SESSION_MSG, SESSION_SWITCHED_MSG};
use super::unlock::{
    classify_session_command_error, dispatch_unlock_command, parse_unlock_credentials,
    zeroize_sensitive_json_fields, UnlockTarget, ZeroizingCommandJson,
};
use crate::{execute_session_command_json, map_session_command_jni_error};

type DesktopUnlockCall = (String, Option<String>, Option<DesktopUnlockPrivacyConfig>);

#[derive(Default)]
struct FakeUnlockTarget {
    desktop_unlock_calls: Mutex<Vec<DesktopUnlockCall>>,
    cancel_calls: Mutex<usize>,
    verify_calls: Mutex<Vec<(String, Option<String>)>>,
    next_desktop_result: Mutex<Option<Result<(), String>>>,
    next_verify_result: Mutex<Option<Result<(), String>>>,
}

impl UnlockTarget for FakeUnlockTarget {
    fn submit_desktop_unlock(
        &self,
        password: String,
        username: Option<String>,
        privacy: Option<DesktopUnlockPrivacyConfig>,
    ) -> Result<(), String> {
        self.desktop_unlock_calls
            .lock()
            .unwrap()
            .push((password, username, privacy));
        self.next_desktop_result
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Ok(()))
    }

    fn cancel_desktop_unlock(&self) {
        *self.cancel_calls.lock().unwrap() += 1;
    }

    fn submit_verify_system_password(
        &self,
        password: String,
        username: Option<String>,
    ) -> Result<(), String> {
        self.verify_calls.lock().unwrap().push((password, username));
        self.next_verify_result
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Ok(()))
    }
}

#[test]
fn zeroize_sensitive_json_fields_wipes_top_level_and_nested_secrets() {
    let mut val = json!({
        "type": "verify_system_password",
        "password": "hunter2-secret-password",
        "username": "alice",
        "nested": {
            "accessToken": "tok-12345",
            "clientSecret": "sec-67890",
            "items": [{ "passwd": "p-abc" }]
        }
    });
    zeroize_sensitive_json_fields(&mut val);
    assert_eq!(val["type"].as_str(), Some("verify_system_password"));
    assert_eq!(val["username"].as_str(), Some("alice"));
    assert_eq!(val["password"].as_str(), Some(""));
    assert_eq!(val["nested"]["accessToken"].as_str(), Some(""));
    assert_eq!(val["nested"]["clientSecret"].as_str(), Some(""));
    assert_eq!(val["nested"]["items"][0]["passwd"].as_str(), Some(""));
}

#[test]
fn parse_unlock_credentials_moves_password_and_validates_username_without_echoing() {
    let mut cmd = json!({
        "type": "verify_system_password",
        "password": "hunter2-secret-password",
        "username": "  alice  "
    });
    let (pw, user) = parse_unlock_credentials(&mut cmd).expect("valid credentials must parse");
    assert_eq!(&*pw, "hunter2-secret-password");
    assert_eq!(user.as_deref(), Some("alice"));
    // Password was moved out in place rather than cloned, leaving no plaintext copy in the Value.
    assert_eq!(cmd["password"].as_str(), Some(""));

    // Blank / null / omitted username all normalize to None.
    for raw_user in [None, Some(Value::Null), Some(json!("   \t\n"))] {
        let mut obj = json!({ "password": "pw" });
        if let Some(u) = raw_user {
            obj["username"] = u;
        }
        let (pw, user) = parse_unlock_credentials(&mut obj).expect("blank/null username allowed");
        assert_eq!(&*pw, "pw");
        assert_eq!(user, None);
    }

    // Missing or non-string password is rejected without echoing payloads.
    for bad in [
        json!({ "type": "verify_system_password" }),
        json!({ "type": "verify_system_password", "password": null }),
        json!({ "type": "verify_system_password", "password": 12345 }),
        json!({ "type": "verify_system_password", "password": ["hunter2"] }),
    ] {
        let mut bad = bad;
        let err = parse_unlock_credentials(&mut bad).unwrap_err();
        assert!(!err.contains("12345"));
        assert!(!err.contains("hunter2"));
    }

    // Explicit non-string username is rejected without echoing password or bad username.
    for bad_user in [json!(999), json!({"user": "alice"}), json!(true)] {
        let mut bad = json!({
            "password": "hunter2-secret-password",
            "username": bad_user,
        });
        let err = parse_unlock_credentials(&mut bad).unwrap_err();
        assert_eq!(err, "用户名格式无效");
        assert!(!err.contains("hunter2"));
        assert!(!err.contains("alice"));
        assert!(!err.contains("999"));
    }
}

#[test]
fn dispatch_unlock_command_handles_verify_cancel_and_desktop_unlock() {
    let target = FakeUnlockTarget::default();

    // verify_system_password forwards moved password and trimmed username.
    let mut verify_cmd = ZeroizingCommandJson::new(json!({
        "type": "verify_system_password",
        "password": "hunter2-verify",
        "username": "  bob  "
    }));
    let res = dispatch_unlock_command(&target, "verify_system_password", &mut verify_cmd)
        .expect("verify_system_password must be handled");
    assert_eq!(res, Ok(()));
    assert_eq!(verify_cmd["password"].as_str(), Some(""));
    assert_eq!(
        *target.verify_calls.lock().unwrap(),
        vec![("hunter2-verify".to_string(), Some("bob".to_string()))]
    );

    // Invalid username fails before invoking target.
    let mut bad_verify = ZeroizingCommandJson::new(json!({
        "type": "verify_system_password",
        "password": "hunter2-verify",
        "username": 42
    }));
    let err = dispatch_unlock_command(&target, "verify_system_password", &mut bad_verify)
        .expect("handled")
        .unwrap_err();
    assert_eq!(err, "用户名格式无效");
    assert_eq!(target.verify_calls.lock().unwrap().len(), 1);

    // cancel_desktop_unlock invokes target once.
    let mut cancel_cmd = ZeroizingCommandJson::new(json!({ "type": "cancel_desktop_unlock" }));
    let res = dispatch_unlock_command(&target, "cancel_desktop_unlock", &mut cancel_cmd)
        .expect("cancel_desktop_unlock must be handled");
    assert_eq!(res, Ok(()));
    assert_eq!(*target.cancel_calls.lock().unwrap(), 1);

    // desktop_unlock forwards credentials and validated privacy config.
    let mut unlock_cmd = ZeroizingCommandJson::new(json!({
        "type": "desktop_unlock",
        "password": "hunter2-unlock",
        "username": "  ",
        "privacyAfterUnlock": { "mode": "black" }
    }));
    let res = dispatch_unlock_command(&target, "desktop_unlock", &mut unlock_cmd)
        .expect("desktop_unlock must be handled");
    assert_eq!(res, Ok(()));
    let calls = target.desktop_unlock_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "hunter2-unlock");
    assert_eq!(calls[0].1, None);
    assert_eq!(calls[0].2.as_ref().map(|p| p.mode.as_str()), Some("black"));
    drop(calls);

    // Unknown commands return None so session dispatcher falls through.
    let mut other = ZeroizingCommandJson::new(json!({ "type": "probe_now" }));
    assert!(dispatch_unlock_command(&target, "probe_now", &mut other).is_none());
}

#[test]
fn session_command_error_classification_maps_distinct_semantics_without_leaking_secrets() {
    let cases = [
        (NO_ACTIVE_SESSION_MSG, codes::SESSION_NOT_FOUND),
        (SESSION_SWITCHED_MSG, codes::SESSION_DISCONNECTED),
        (
            "当前远控会话已断开，无法校验系统密码",
            codes::SESSION_DISCONNECTED,
        ),
        (
            "当前远控会话已断开，无法解锁桌面",
            codes::SESSION_DISCONNECTED,
        ),
        (
            "观看模式为只读，无法校验被控端系统密码",
            codes::AUTH_FORBIDDEN,
        ),
        (
            "观看模式为只读，无法执行远程桌面解锁",
            codes::AUTH_FORBIDDEN,
        ),
        (
            "当前被控端暂不支持在线系统密码预校验",
            codes::SESSION_PROTOCOL_MISMATCH,
        ),
        ("请输入有效的系统登录密码", codes::VALIDATION_INVALID_INPUT),
        ("用户名格式无效", codes::VALIDATION_INVALID_INPUT),
    ];

    for (msg, expected_code) in cases {
        assert_eq!(classify_session_command_error(msg), expected_code, "{msg}");
        for kind in ["verify_system_password", "desktop_unlock"] {
            let (code, detail) =
                map_session_command_jni_error(kind, Err(msg.to_string())).expect("must report");
            assert_eq!(code, expected_code, "{kind}: {msg}");
            let ui_err = resolve_ui_error(code, ErrorPlatform::Android, &[], None, Some(detail));
            let serialized = serde_json::to_string(&ui_err).unwrap();
            assert_eq!(ui_err.code, expected_code);
            assert!(!serialized.contains("hunter2"));
            assert!(!serialized.contains("alice"));
        }
        // cancel_desktop_unlock stays best-effort fire-and-forget.
        assert_eq!(
            map_session_command_jni_error("cancel_desktop_unlock", Err(msg.to_string())),
            None
        );
    }
}

#[test]
fn execute_session_command_json_reports_uninitialized_runtime_and_bad_payloads_safely() {
    type DispatchFn = fn(&mut Value) -> Result<(), String>;

    // Runtime uninitialized: error-reporting commands fail fast with SERVICE_RUNTIME_NOT_INITIALIZED.
    for kind in [
        "verify_system_password",
        "desktop_unlock",
        "window_ctrl",
        "window_text",
        "window_cancel_file_drop",
    ] {
        let payload =
            Zeroizing::new(json!({ "type": kind, "password": "hunter2-secret" }).to_string());
        let err = execute_session_command_json::<DispatchFn>(Some(payload), None)
            .expect("error-reporting command must fail when runtime is uninitialized");
        assert_eq!(err, (codes::SERVICE_RUNTIME_NOT_INITIALIZED, None));
    }

    // Runtime uninitialized: legacy commands & cancel_desktop_unlock remain silent fire-and-forget.
    for kind in ["set_watch_only", "request_idr", "cancel_desktop_unlock"] {
        let payload = Zeroizing::new(json!({ "type": kind }).to_string());
        assert_eq!(
            execute_session_command_json::<DispatchFn>(Some(payload), None),
            None,
            "{kind}"
        );
    }

    // Null input fails fast with VALIDATION_INVALID_INPUT.
    let null_err = execute_session_command_json::<DispatchFn>(None, None)
        .expect("null command_json must report error");
    assert_eq!(null_err.0, codes::VALIDATION_INVALID_INPUT);

    // Malformed JSON containing a password fails fast with VALIDATION_INVALID_JSON and no detail echo.
    let malformed =
        Zeroizing::new(r#"{"type":"verify_system_password","password":"hunter2"#.to_string());
    let json_err = execute_session_command_json::<DispatchFn>(Some(malformed), None)
        .expect("malformed JSON must report error");
    assert_eq!(json_err, (codes::VALIDATION_INVALID_JSON, None));

    // Active dispatch propagating an error maps semantically.
    let payload = Zeroizing::new(
        json!({ "type": "verify_system_password", "password": "hunter2-secret" }).to_string(),
    );
    let err = execute_session_command_json(
        Some(payload),
        Some(|_: &mut Value| Err("当前被控端暂不支持在线系统密码预校验".to_string())),
    )
    .expect("verify_system_password error must propagate");
    assert_eq!(err.0, codes::SESSION_PROTOCOL_MISMATCH);
    assert_eq!(
        err.1.as_deref(),
        Some("当前被控端暂不支持在线系统密码预校验")
    );
}
