//! Desktop unlock & online system password verification command parsing, zeroization, and JNI error
//! classification.

use std::ops::{Deref, DerefMut};

use rc_client_core::display_ctrl::DesktopUnlockPrivacyConfig;
use rc_client_core::session_bridge::SessionHandle;
use rc_client_core::ui_error::codes;
use serde_json::Value;
use zeroize::{Zeroize, Zeroizing};

use super::active_session::{NO_ACTIVE_SESSION_MSG, SESSION_SWITCHED_MSG};
use super::session::parse_privacy_after_unlock;

const SENSITIVE_JSON_KEYS: &[&str] = &["password", "passwd", "secret", "token"];

/// RAII wrapper around a parsed command [`Value`] that zeroizes sensitive string fields on drop,
/// even across early returns or panic unwinds.
pub(crate) struct ZeroizingCommandJson(Value);

impl ZeroizingCommandJson {
    pub(crate) fn new(value: Value) -> Self {
        Self(value)
    }
}

impl Deref for ZeroizingCommandJson {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ZeroizingCommandJson {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ZeroizingCommandJson {
    fn drop(&mut self) {
        zeroize_sensitive_json_fields(&mut self.0);
    }
}

pub(crate) fn zeroize_sensitive_json_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if SENSITIVE_JSON_KEYS
                    .iter()
                    .any(|needle| lower.contains(needle))
                {
                    if let Value::String(s) = v {
                        s.zeroize();
                        continue;
                    }
                }
                zeroize_sensitive_json_fields(v);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                zeroize_sensitive_json_fields(item);
            }
        }
        _ => {}
    }
}

/// Moves the `"password"` string out of `cmd_json` into a [`Zeroizing<String>`] without allocating
/// an extra plaintext copy. Returns `None` if `"password"` is absent or not a JSON string.
pub(crate) fn take_password_field(cmd_json: &mut Value) -> Option<Zeroizing<String>> {
    match cmd_json.get_mut("password") {
        Some(Value::String(s)) => Some(Zeroizing::new(std::mem::take(s))),
        _ => None,
    }
}

/// Parses and validates `(password, username)` for unlock / password-verification commands.
/// Error messages are fixed static strings and never echo passwords or usernames.
pub(crate) fn parse_unlock_credentials(
    cmd_json: &mut Value,
) -> Result<(Zeroizing<String>, Option<String>), String> {
    let password =
        take_password_field(cmd_json).ok_or_else(|| "请输入有效的系统登录密码".to_string())?;
    let username = match cmd_json.get("username") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => return Err("用户名格式无效".to_string()),
    };
    Ok((password, username))
}

/// Narrow session abstraction for desktop unlock & online password verification commands.
pub(crate) trait UnlockTarget {
    fn submit_desktop_unlock(
        &self,
        password: String,
        username: Option<String>,
        privacy: Option<DesktopUnlockPrivacyConfig>,
    ) -> Result<(), String>;

    fn cancel_desktop_unlock(&self);

    fn submit_verify_system_password(
        &self,
        password: String,
        username: Option<String>,
    ) -> Result<(), String>;
}

impl UnlockTarget for SessionHandle {
    fn submit_desktop_unlock(
        &self,
        password: String,
        username: Option<String>,
        privacy: Option<DesktopUnlockPrivacyConfig>,
    ) -> Result<(), String> {
        SessionHandle::submit_desktop_unlock(self, password, username, privacy)
    }

    fn cancel_desktop_unlock(&self) {
        SessionHandle::cancel_desktop_unlock(self);
    }

    fn submit_verify_system_password(
        &self,
        password: String,
        username: Option<String>,
    ) -> Result<(), String> {
        SessionHandle::submit_verify_system_password(self, password, username)
    }
}

/// Dispatches unlock-family session commands against `target`, returning `None` for other kinds.
pub(crate) fn dispatch_unlock_command<T: UnlockTarget>(
    target: &T,
    kind: &str,
    cmd_json: &mut Value,
) -> Option<Result<(), String>> {
    match kind {
        "desktop_unlock" => Some((|| {
            let (mut password, username) = parse_unlock_credentials(cmd_json)?;
            let privacy = parse_privacy_after_unlock(cmd_json.get("privacyAfterUnlock"))?;
            target.submit_desktop_unlock(std::mem::take(&mut *password), username, privacy)
        })()),
        "cancel_desktop_unlock" => {
            target.cancel_desktop_unlock();
            Some(Ok(()))
        }
        "verify_system_password" => Some((|| {
            let (mut password, username) = parse_unlock_credentials(cmd_json)?;
            target.submit_verify_system_password(std::mem::take(&mut *password), username)
        })()),
        _ => None,
    }
}

/// Maps a session command failure string to the semantically appropriate `UiError` code so Kotlin
/// callers that read `UiError.message` display accurate status/permission/capability errors rather
/// than a generic input-validation message.
pub(crate) fn classify_session_command_error(msg: &str) -> &'static str {
    if msg == NO_ACTIVE_SESSION_MSG {
        codes::SESSION_NOT_FOUND
    } else if msg == SESSION_SWITCHED_MSG || msg.contains("会话已断开") {
        codes::SESSION_DISCONNECTED
    } else if msg.contains("观看模式为只读") {
        codes::AUTH_FORBIDDEN
    } else if msg.contains("暂不支持在线系统密码预校验") {
        codes::SESSION_PROTOCOL_MISMATCH
    } else {
        codes::VALIDATION_INVALID_INPUT
    }
}
