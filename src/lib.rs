//! Android-facing controller primitives & full native session runtime JNI bridge.

use jni::objects::{JObject, JString};
use jni::sys::{jboolean, jbyteArray, jint, jlong, jobject, jstring};
use jni::JNIEnv;
use rc_client_core::input_bridge::normalize_pointer;
use rc_client_core::platform::DeviceHardwareInfo;
use rc_client_core::proxy::ProxyConfig;
use rc_client_core::ui_error::{codes, resolve_ui_error, ErrorPlatform, IntoUiError, UiError};
use rc_client_core::version::core_build_info;
use rc_input::{encode_events, InputEvent, MouseButton};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::ptr;

mod account;
mod annexb;
mod ffi_guard;
mod host_android;
mod host_encoder;
mod ndk_audio;
mod ndk_media;
mod platform_android;
mod runtime;
mod window_media;

use ffi_guard::{
    catch_unwind_jboolean, catch_unwind_jbytearray, catch_unwind_jint, catch_unwind_jobject,
    catch_unwind_jstring, catch_unwind_jstring_or_fallback, catch_unwind_void,
};

pub const CORE_ABI_VERSION: u32 = rc_client_core::version::CORE_ABI_VERSION;

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn JNI_OnLoad(vm: jni::JavaVM, _: *mut std::ffi::c_void) -> jni::sys::jint {
    catch_unwind_jint(jni::sys::JNI_ERR, || {
        platform_android::set_cached_java_vm(vm);
        jni::sys::JNI_VERSION_1_6
    })
}

pub fn core_info_json() -> Value {
    let info = core_build_info();
    json!({
        "coreVersion": info.core_version,
        "gitCommit": info.git_commit,
        "buildTimestamp": info.build_timestamp,
        "sessionProtocolVersion": info.session_protocol_version,
        "punchVersion": info.punch_version,
        "beaconVersion": info.beacon_version,
        "abiVersion": info.abi_version,
        "codecChoiceV1": true,
        "autoUnlockV1": true,
        // Backward-compatible aliases
        "coreGitSha": info.git_commit,
        "builtAt": info.build_timestamp,
    })
}

pub(crate) fn throw_ui_error(env: &mut JNIEnv, class: &str, err: &UiError) {
    let payload = serde_json::to_string(err).unwrap_or_else(|_| err.message.clone());
    let _ = env.throw_new(class, payload);
}

pub(crate) fn throw_resolved_ui_error(env: &mut JNIEnv, code: &str, detail: Option<String>) {
    let err = resolve_ui_error(code, ErrorPlatform::Android, &[], None, detail);
    throw_ui_error(env, "java/lang/IllegalStateException", &err);
}

fn jstr_to_string(env: &mut JNIEnv, s: &JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    match env.get_string(s) {
        Ok(js) => Some(js.into()),
        Err(_) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            None
        }
    }
}

fn string_to_jstr(env: &mut JNIEnv, s: &str) -> jstring {
    env.new_string(s).map_or(ptr::null_mut(), JString::into_raw)
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_coreInfo(
    mut env: JNIEnv,
    _: JObject,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        string_to_jstr(env, &core_info_json().to_string())
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_resolveUiError(
    mut env: JNIEnv,
    _: JObject,
    code: JString,
    detail: JString,
) -> jstring {
    catch_unwind_jstring_or_fallback(&mut env, "{}", |env| {
        let raw_code =
            jstr_to_string(env, &code).unwrap_or_else(|| codes::COMMON_UNKNOWN.to_string());
        let raw_detail = jstr_to_string(env, &detail).filter(|s| !s.trim().is_empty());
        let ui_err = resolve_ui_error(&raw_code, ErrorPlatform::Android, &[], None, raw_detail);
        let json_str = serde_json::to_string(&ui_err).unwrap_or_else(|_| "{}".to_string());
        string_to_jstr(env, &json_str)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setDeviceHardwareInfo(
    mut env: JNIEnv,
    _: JObject,
    cpu_model: JString,
    memory_mb: jlong,
    os_version: JString,
    gpu_model: JString,
) {
    catch_unwind_void(|| {
        platform_android::set_device_hardware_info(DeviceHardwareInfo {
            cpu_model: jstr_to_string(&mut env, &cpu_model).unwrap_or_default(),
            total_memory_mb: u64::try_from(memory_mb).unwrap_or_default(),
            os_version: jstr_to_string(&mut env, &os_version).unwrap_or_default(),
            gpu_model: jstr_to_string(&mut env, &gpu_model).unwrap_or_default(),
            mac_address: String::new(),
        });
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_initRuntime(
    mut env: JNIEnv,
    _: JObject,
    files_dir: JString,
    device_name: JString,
    device_key: JString,
    codecs_json: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        platform_android::cache_java_vm(env);
        let Some(dir) = jstr_to_string(env, &files_dir) else {
            throw_resolved_ui_error(
                env,
                codes::VALIDATION_INVALID_INPUT,
                Some("无效的 filesDir".to_string()),
            );
            return ptr::null_mut();
        };
        let name = jstr_to_string(env, &device_name).unwrap_or_else(|| "Android".to_string());
        let stable_device_key = jstr_to_string(env, &device_key);
        let codecs_raw = jstr_to_string(env, &codecs_json).unwrap_or_else(|| "[]".to_string());
        let codecs: Vec<ndk_media::CodecCandidate> =
            serde_json::from_str(&codecs_raw).unwrap_or_default();

        match runtime::init_runtime(PathBuf::from(dir), name, stable_device_key, codecs) {
            Ok(rt) => string_to_jstr(
                env,
                &json!({
                    "deviceKey": rt.device_key(),
                    "devicePubkey": rt.cert_manager().device_pubkey_hex(),
                })
                .to_string(),
            ),
            Err(err) => {
                throw_ui_error(env, "java/lang/IllegalStateException", &err);
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_deviceId(
    mut env: JNIEnv,
    _: JObject,
    raw: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, false, |env| {
        let Some(input) = jstr_to_string(env, &raw) else {
            return ptr::null_mut();
        };
        rc_client_core::server_config::parse_device_id_input(&input)
            .and_then(|id| env.new_string(id).ok())
            .map_or(ptr::null_mut(), JString::into_raw)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_pointer(
    _: JNIEnv,
    _: JObject,
    x: f32,
    y: f32,
    width: jint,
    height: jint,
) -> jint {
    catch_unwind_jint(0, || {
        let (x, y) = normalize_pointer(x.into(), y.into(), width.into(), height.into());
        (u32::from(x) << 16 | u32::from(y)) as jint
    })
}

fn input(kind: jint, a: jint, b: jint) -> Option<InputEvent> {
    match kind {
        0 => Some(InputEvent::MouseMove {
            x: a.try_into().ok()?,
            y: b.try_into().ok()?,
        }),
        1 => Some(InputEvent::MouseButton {
            button: match a {
                0 => MouseButton::Left,
                1 => MouseButton::Right,
                2 => MouseButton::Middle,
                3 => MouseButton::X1,
                4 => MouseButton::X2,
                _ => return None,
            },
            pressed: match b {
                0 => false,
                1 => true,
                _ => return None,
            },
        }),
        2 => Some(InputEvent::MouseWheel {
            delta: a.try_into().ok()?,
            horizontal: b != 0,
        }),
        _ => None,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_encodeInput(
    mut env: JNIEnv,
    _: JObject,
    kind: jint,
    a: jint,
    b: jint,
) -> jbyteArray {
    catch_unwind_jbytearray(&mut env, true, |env| {
        let Some(event) = input(kind, a, b) else {
            let _ = env.throw_new("java/lang/IllegalArgumentException", "无效的输入事件");
            return ptr::null_mut();
        };
        let mut bytes = Vec::with_capacity(8);
        encode_events(&[event], &mut bytes);
        match env.byte_array_from_slice(&bytes) {
            Ok(result) => result.into_raw(),
            Err(_) => ptr::null_mut(),
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_attachSurface(
    mut env: JNIEnv,
    _: JObject,
    surface: JObject,
) {
    catch_unwind_void(|| {
        platform_android::cache_java_vm(&env);
        #[cfg(target_os = "android")]
        {
            if surface.is_null() {
                ndk_media::detach_surface();
            } else {
                ndk_media::attach_surface(&mut env, surface);
                if let Some(rt) = runtime::global_runtime() {
                    rt.request_idr();
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        let _ = (&mut env, surface);
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_detachSurface(
    _: JNIEnv,
    _: JObject,
) {
    catch_unwind_void(ndk_media::detach_surface);
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_pollSignalEvents(
    mut env: JNIEnv,
    _: JObject,
) -> jstring {
    catch_unwind_jstring(&mut env, false, |env| {
        let Some(rt) = runtime::global_runtime() else {
            return ptr::null_mut();
        };
        match rt.poll_signal_events() {
            Some(val) => string_to_jstr(env, &val.to_string()),
            None => ptr::null_mut(),
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_onNetworkChanged(
    _: JNIEnv,
    _: JObject,
) {
    catch_unwind_void(|| {
        if let Some(rt) = runtime::global_runtime() {
            rt.on_network_changed();
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_getUpnpStatus(
    mut env: JNIEnv,
    _: JObject,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        let Some(rt) = runtime::global_runtime() else {
            return string_to_jstr(env, r#"{"enabled":false,"status":{"state":"disabled"}}"#);
        };
        string_to_jstr(env, &rt.upnp_status_payload().to_string())
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setUpnpEnabled(
    mut env: JNIEnv,
    _: JObject,
    enabled: jboolean,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        let Some(rt) = runtime::global_runtime() else {
            return string_to_jstr(env, r#"{"enabled":false,"status":{"state":"disabled"}}"#);
        };
        string_to_jstr(env, &rt.set_upnp_enabled(enabled != 0).to_string())
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_openSession(
    mut env: JNIEnv,
    _: JObject,
    request_json: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        let Some(rt) = runtime::global_runtime() else {
            throw_resolved_ui_error(env, codes::SERVICE_RUNTIME_NOT_INITIALIZED, None);
            return ptr::null_mut();
        };
        let Some(raw) = jstr_to_string(env, &request_json) else {
            throw_resolved_ui_error(
                env,
                codes::VALIDATION_INVALID_INPUT,
                Some("无效的会话请求".to_string()),
            );
            return ptr::null_mut();
        };
        let req: runtime::OpenSessionRequest = match serde_json::from_str(&raw) {
            Ok(r) => r,
            Err(e) => {
                throw_resolved_ui_error(
                    env,
                    codes::VALIDATION_INVALID_JSON,
                    Some(format!("解析会话请求失败: {e}")),
                );
                return ptr::null_mut();
            }
        };
        match rt.open_session(req) {
            Ok(val) => string_to_jstr(env, &val.to_string()),
            Err(err) => {
                throw_ui_error(env, "java/lang/IllegalStateException", &err);
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_disconnectSession(
    _: JNIEnv,
    _: JObject,
    lock_remote: jboolean,
) {
    catch_unwind_void(|| {
        if let Some(rt) = runtime::global_runtime() {
            rt.disconnect_session(lock_remote != 0);
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setPreferHardwareDecode(
    _: JNIEnv,
    _: JObject,
    prefer_hardware: jboolean,
) {
    catch_unwind_void(|| {
        let prefer_hw = prefer_hardware != 0;
        if let Some(rt) = runtime::global_runtime() {
            rt.set_decode_mode(prefer_hw);
        } else {
            crate::ndk_media::set_prefer_hardware_decode(prefer_hw);
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_sendSessionCommand(
    mut env: JNIEnv,
    _: JObject,
    command_json: JString,
) {
    catch_unwind_void(|| {
        let raw = jstr_to_string(&mut env, &command_json).map(zeroize::Zeroizing::new);
        let dispatch =
            runtime::global_runtime().map(|rt| move |val: &mut Value| rt.send_command(val));
        if let Some((code, detail)) = execute_session_command_json(raw, dispatch) {
            // Legacy commands keep their fire-and-forget contract; window-mode and unlock commands
            // surface failures as a structured UiError (messages never echo passwords or payloads).
            throw_resolved_ui_error(&mut env, code, detail);
        }
    });
}

/// Session commands that surface failures to Kotlin as a structured `UiError` instead of dropping
/// them: window-mode controls/drops and interactive unlock/password-verify requests.
/// `cancel_desktop_unlock` is intentionally excluded (best-effort fire-and-forget, like
/// `cancel_remote_update`), so canceling after a session has already ended never throws.
pub(crate) fn reports_command_errors(kind: &str) -> bool {
    matches!(
        kind,
        "window_ctrl"
            | "window_text"
            | "window_cancel_file_drop"
            | "desktop_unlock"
            | "verify_system_password"
    )
}

/// Maps a `sendSessionCommand` result to the JNI `UiError` code and detail thrown to Kotlin.
pub(crate) fn map_session_command_jni_error(
    kind: &str,
    result: Result<(), String>,
) -> Option<(&'static str, String)> {
    let msg = result.err()?;
    reports_command_errors(kind)
        .then_some((runtime::unlock::classify_session_command_error(&msg), msg))
}

/// Executes a raw `Core.sendSessionCommand` JSON payload with sensitive-field zeroization.
///
/// - Null or malformed JSON payloads fail fast with fixed non-echoing `UiError` codes so
///   error-reporting commands (e.g. `verify_system_password`) never hang waiting for a reply.
/// - When the runtime is not initialized (`dispatch.is_none()`), error-reporting commands throw
///   `service.runtime_not_initialized`, while legacy fire-and-forget commands remain silent.
pub(crate) fn execute_session_command_json<F>(
    raw: Option<zeroize::Zeroizing<String>>,
    dispatch: Option<F>,
) -> Option<(&'static str, Option<String>)>
where
    F: FnOnce(&mut Value) -> Result<(), String>,
{
    let Some(raw) = raw else {
        return Some((
            codes::VALIDATION_INVALID_INPUT,
            Some("无效的会话指令".to_string()),
        ));
    };
    let parsed = serde_json::from_str::<Value>(&raw);
    // Wipe the raw JSON string (which may contain plaintext passwords) immediately after parsing.
    drop(raw);
    let Ok(val) = parsed else {
        // Never include `serde_json::Error` text in detail, as it may reference secret input.
        return Some((codes::VALIDATION_INVALID_JSON, None));
    };
    let mut cmd = runtime::unlock::ZeroizingCommandJson::new(val);
    let kind = cmd["type"].as_str().unwrap_or("").to_string();
    let Some(dispatch) = dispatch else {
        return reports_command_errors(&kind)
            .then_some((codes::SERVICE_RUNTIME_NOT_INITIALIZED, None));
    };
    let result = dispatch(&mut cmd);
    map_session_command_jni_error(&kind, result).map(|(code, detail)| (code, Some(detail)))
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_pollSessionUpdates(
    mut env: JNIEnv,
    _: JObject,
    include_media: jboolean,
) -> jstring {
    catch_unwind_jstring(&mut env, false, |env| {
        let Some(rt) = runtime::global_runtime() else {
            return ptr::null_mut();
        };
        match rt.poll_session_updates(include_media != 0) {
            Some(val) => string_to_jstr(env, &val.to_string()),
            None => ptr::null_mut(),
        }
    })
}

/// Additive ABI v2 JNI entry returning the active session's latest `codec_choice_v1` snapshot JSON:
/// `{"snapshot": CodecChoiceSnapshot | null}`.
#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_codecChoiceSnapshotJson(
    mut env: JNIEnv,
    _: JObject,
) -> jstring {
    catch_unwind_jstring_or_fallback(&mut env, r#"{"snapshot":null}"#, |env| {
        let snapshot = runtime::global_runtime().and_then(|rt| rt.codec_choice_snapshot());
        let payload = json!({ "snapshot": snapshot }).to_string();
        string_to_jstr(env, &payload)
    })
}

/// Additive ABI v2 JNI entry: whether the active session's host accepts `verify_system_password`.
/// `false` without a session, and against hosts that predate the online password check.
#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_peerSupportsPasswordVerify(
    _: JNIEnv,
    _: JObject,
) -> jboolean {
    catch_unwind_jboolean(|| {
        let supported =
            runtime::global_runtime().is_some_and(|rt| rt.peer_supports_password_verify());
        if supported {
            jni::sys::JNI_TRUE
        } else {
            jni::sys::JNI_FALSE
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_sendMouseMove(
    _: JNIEnv,
    _: JObject,
    x: jint,
    y: jint,
) {
    catch_unwind_void(|| {
        if let (Some(rt), Ok(nx), Ok(ny)) = (
            runtime::global_runtime(),
            u16::try_from(x),
            u16::try_from(y),
        ) {
            rt.send_input_event(InputEvent::MouseMove { x: nx, y: ny });
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_sendMouseButton(
    _: JNIEnv,
    _: JObject,
    button: jint,
    pressed: jboolean,
) {
    catch_unwind_void(|| {
        if let (Some(rt), Some(btn)) = (
            runtime::global_runtime(),
            runtime::decode_mouse_button(button),
        ) {
            rt.send_input_event(InputEvent::MouseButton {
                button: btn,
                pressed: pressed != 0,
            });
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_sendMouseWheel(
    _: JNIEnv,
    _: JObject,
    delta: jint,
    horizontal: jboolean,
) {
    catch_unwind_void(|| {
        if let Some(rt) = runtime::global_runtime() {
            let clamped = delta.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            if clamped != 0 {
                rt.send_input_event(InputEvent::MouseWheel {
                    delta: clamped,
                    horizontal: horizontal != 0,
                });
            }
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_sendKey(
    _: JNIEnv,
    _: JObject,
    scancode: jint,
    pressed: jboolean,
    modifiers: jint,
) {
    catch_unwind_void(|| {
        if let (Some(rt), Ok(code), Ok(mods)) = (
            runtime::global_runtime(),
            u16::try_from(scancode),
            u8::try_from(modifiers & 0xFF),
        ) {
            rt.send_input_event(InputEvent::Key {
                scancode: code,
                pressed: pressed != 0,
                modifiers: mods,
            });
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_pushClipboardLocal(
    mut env: JNIEnv,
    _: JObject,
    text: JString,
) {
    catch_unwind_void(|| {
        if let (Some(rt), Some(s)) = (runtime::global_runtime(), jstr_to_string(&mut env, &text)) {
            rt.push_clipboard_local(s);
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_pushImeSilent(
    mut env: JNIEnv,
    _: JObject,
    text: JString,
) {
    catch_unwind_void(|| {
        if let (Some(rt), Some(s)) = (runtime::global_runtime(), jstr_to_string(&mut env, &text)) {
            rt.push_ime_silent(s);
        }
    });
}

/// Window-mode input kinds for `Core.sendWindowInput` (`a`/`b`/`c` meaning per kind).
const WINDOW_INPUT_MOVE: jint = 1;
const WINDOW_INPUT_BUTTON: jint = 2;
const WINDOW_INPUT_WHEEL: jint = 3;
const WINDOW_INPUT_KEY: jint = 4;

pub(crate) fn decode_window_input(kind: jint, a: jint, b: jint, c: jint) -> Option<InputEvent> {
    match kind {
        WINDOW_INPUT_MOVE => Some(InputEvent::MouseMove {
            x: u16::try_from(a).ok()?,
            y: u16::try_from(b).ok()?,
        }),
        WINDOW_INPUT_BUTTON => Some(InputEvent::MouseButton {
            button: runtime::decode_mouse_button(a)?,
            pressed: b != 0,
        }),
        WINDOW_INPUT_WHEEL => {
            let delta = a.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            (delta != 0).then_some(InputEvent::MouseWheel {
                delta,
                horizontal: b != 0,
            })
        }
        WINDOW_INPUT_KEY => Some(InputEvent::Key {
            scancode: u16::try_from(a).ok()?,
            pressed: b != 0,
            modifiers: u8::try_from(c & 0xFF).ok()?,
        }),
        _ => None,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_sendWindowInput(
    _: JNIEnv,
    _: JObject,
    window_id: jint,
    kind: jint,
    a: jint,
    b: jint,
    c: jint,
) {
    catch_unwind_void(|| {
        let (Some(rt), Ok(wid)) = (runtime::global_runtime(), u32::try_from(window_id)) else {
            return;
        };
        if wid == 0 {
            return;
        }
        if let Some(ev) = decode_window_input(kind, a, b, c) {
            rt.send_window_input_event(wid, ev);
        }
    });
}

/// Binds the Kotlin `Surface` that renders window stream `stream_id` (null unbinds and stops its decoder).
#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_attachWindowSurface(
    mut env: JNIEnv,
    _: JObject,
    stream_id: jint,
    surface: JObject,
) {
    catch_unwind_void(|| {
        let is_null = surface.is_null();
        #[cfg(target_os = "android")]
        {
            window_media::attach_window_surface(stream_id, is_null, || {
                ndk_media::window_from_surface(&mut env, &surface)
                    .map(window_media::WindowSurface::Native)
            });
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = &mut env;
            window_media::attach_window_surface(stream_id, is_null, || None);
        }
    });
}

/// Starts dragging a local file into remote window `window_id` at window point `(x, y)`;
/// returns `{"blobId": n}` or throws a structured `UiError`.
#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_startWindowFileDrop(
    mut env: JNIEnv,
    _: JObject,
    window_id: jint,
    x: jint,
    y: jint,
    path: JString,
    file_name: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        let Some(rt) = runtime::global_runtime() else {
            throw_resolved_ui_error(env, codes::SERVICE_RUNTIME_NOT_INITIALIZED, None);
            return ptr::null_mut();
        };
        let raw_path = jstr_to_string(env, &path);
        let raw_name = if file_name.is_null() {
            None
        } else {
            jstr_to_string(env, &file_name)
        };
        match runtime::window_drop::start_window_file_drop_json(
            window_id,
            x,
            y,
            raw_path,
            raw_name,
            |args| {
                rt.start_window_file_drop(
                    args.window_id,
                    args.x,
                    args.y,
                    args.source_path,
                    args.override_filename,
                )
            },
        ) {
            Ok(payload) => string_to_jstr(env, &payload),
            Err(err) => {
                throw_resolved_ui_error(env, err.code, Some(err.detail));
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_toolCall(
    mut env: JNIEnv,
    _: JObject,
    request_json: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        let Some(rt) = runtime::global_runtime() else {
            throw_resolved_ui_error(env, codes::SERVICE_RUNTIME_NOT_INITIALIZED, None);
            return ptr::null_mut();
        };
        let Some(raw) = jstr_to_string(env, &request_json) else {
            throw_resolved_ui_error(
                env,
                codes::VALIDATION_INVALID_INPUT,
                Some("无效的工具请求".to_string()),
            );
            return ptr::null_mut();
        };
        let req: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                throw_resolved_ui_error(
                    env,
                    codes::VALIDATION_INVALID_JSON,
                    Some(format!("解析工具请求失败: {e}")),
                );
                return ptr::null_mut();
            }
        };
        match rt.tool_call(&req) {
            Ok(val) => string_to_jstr(env, &val.to_string()),
            Err(err) => {
                throw_ui_error(env, "java/lang/IllegalStateException", &err);
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_terminalGetCachedFont(
    mut env: JNIEnv,
    _: JObject,
    font_id: JString,
) -> jbyteArray {
    catch_unwind_jbytearray(&mut env, true, |env| {
        let Some(runtime) = runtime::global_runtime() else {
            throw_resolved_ui_error(env, codes::SERVICE_RUNTIME_NOT_INITIALIZED, None);
            return ptr::null_mut();
        };
        let Some(font_id) = jstr_to_string(env, &font_id) else {
            throw_resolved_ui_error(env, codes::VALIDATION_INVALID_INPUT, None);
            return ptr::null_mut();
        };
        match runtime.terminal_cached_font(&font_id) {
            Ok(bytes) => env
                .byte_array_from_slice(&bytes)
                .map_or(ptr::null_mut(), |array| array.into_raw()),
            Err(error) => {
                throw_ui_error(env, "java/lang/IllegalStateException", &error);
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setHostScreenMetrics(
    _: JNIEnv,
    _: JObject,
    width: jint,
    height: jint,
) {
    catch_unwind_void(|| {
        if width > 0 && height > 0 {
            host_android::set_host_screen_metrics(width as u32, height as u32);
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_startHost(
    mut env: JNIEnv,
    _: JObject,
    config_json: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        let Some(rt) = runtime::global_runtime() else {
            throw_resolved_ui_error(env, codes::SERVICE_RUNTIME_NOT_INITIALIZED, None);
            return ptr::null_mut();
        };
        let raw = jstr_to_string(env, &config_json).unwrap_or_else(|| "{}".to_string());
        let req: runtime::StartHostRequest = serde_json::from_str(&raw).unwrap_or_default();
        match rt.start_host(req) {
            Ok(val) => string_to_jstr(env, &val.to_string()),
            Err(err) => {
                throw_ui_error(env, "java/lang/IllegalStateException", &err);
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_stopHost(_: JNIEnv, _: JObject) {
    catch_unwind_void(|| {
        if let Some(rt) = runtime::global_runtime() {
            rt.stop_host();
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_hostCommand(
    mut env: JNIEnv,
    _: JObject,
    command_json: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        let Some(rt) = runtime::global_runtime() else {
            throw_resolved_ui_error(env, codes::SERVICE_RUNTIME_NOT_INITIALIZED, None);
            return ptr::null_mut();
        };
        let Some(raw) = jstr_to_string(env, &command_json) else {
            throw_resolved_ui_error(
                env,
                codes::VALIDATION_INVALID_INPUT,
                Some("无效被控端指令".to_string()),
            );
            return ptr::null_mut();
        };
        let cmd: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                throw_resolved_ui_error(
                    env,
                    codes::VALIDATION_INVALID_JSON,
                    Some(format!("解析被控端指令失败: {e}")),
                );
                return ptr::null_mut();
            }
        };
        match rt.host_command(&cmd) {
            Ok(val) => string_to_jstr(env, &val.to_string()),
            Err(err) => {
                throw_ui_error(env, "java/lang/IllegalStateException", &err);
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_pollHostEvents(
    mut env: JNIEnv,
    _: JObject,
) -> jstring {
    catch_unwind_jstring(&mut env, false, |env| {
        let Some(rt) = runtime::global_runtime() else {
            return ptr::null_mut();
        };
        match rt.poll_host_events() {
            Some(val) => string_to_jstr(env, &val.to_string()),
            None => ptr::null_mut(),
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_pushHostEncodedFrame(
    env: JNIEnv,
    _: JObject,
    data: jni::objects::JByteArray,
    is_keyframe: jboolean,
) {
    catch_unwind_void(|| {
        if data.is_null() {
            return;
        }
        match env.convert_byte_array(&data) {
            Ok(bytes) => host_android::push_host_encoded_frame(bytes, is_keyframe != 0),
            Err(_) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
            }
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_pushHostEncodedFrameWithTimestamp(
    env: JNIEnv,
    _: JObject,
    data: jni::objects::JByteArray,
    is_keyframe: jboolean,
    timestamp_delta_us: jlong,
) {
    catch_unwind_void(|| {
        if data.is_null() {
            return;
        }
        match env.convert_byte_array(&data) {
            Ok(bytes) => host_android::push_host_encoded_frame_with_timestamp(
                bytes,
                is_keyframe != 0,
                timestamp_delta_us,
            ),
            Err(_) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
            }
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setHostWallpaperJpeg(
    env: JNIEnv,
    _: JObject,
    data: jni::objects::JByteArray,
) -> jboolean {
    catch_unwind_jboolean(|| {
        if data.is_null() {
            return if platform_android::set_host_wallpaper_jpeg(None) {
                jni::sys::JNI_TRUE
            } else {
                jni::sys::JNI_FALSE
            };
        }
        let len = match env.get_array_length(&data) {
            Ok(n) => n,
            Err(_) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                return jni::sys::JNI_FALSE;
            }
        };
        if !(4..=platform_android::MAX_WIRE_WALLPAPER_BYTES as i32).contains(&len) {
            return jni::sys::JNI_FALSE;
        }
        match env.convert_byte_array(&data) {
            Ok(bytes) => {
                if platform_android::set_host_wallpaper_jpeg(Some(bytes)) {
                    jni::sys::JNI_TRUE
                } else {
                    jni::sys::JNI_FALSE
                }
            }
            Err(_) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                jni::sys::JNI_FALSE
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setProxyConfig(
    mut env: JNIEnv,
    _: JObject,
    config_json: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        platform_android::cache_java_vm(env);
        let Some(raw) = jstr_to_string(env, &config_json) else {
            throw_resolved_ui_error(
                env,
                codes::VALIDATION_INVALID_INPUT,
                Some("无效代理配置".to_string()),
            );
            return ptr::null_mut();
        };
        let cfg: ProxyConfig = match serde_json::from_str(&raw) {
            Ok(c) => c,
            Err(e) => {
                throw_resolved_ui_error(
                    env,
                    codes::VALIDATION_INVALID_JSON,
                    Some(format!("解析代理配置失败: {e}")),
                );
                return ptr::null_mut();
            }
        };
        if let Err(err) = cfg.validate() {
            let ui_err = err.to_ui_error(ErrorPlatform::Android);
            throw_ui_error(env, "java/lang/IllegalStateException", &ui_err);
            return ptr::null_mut();
        }
        let result = if let Some(rt) = runtime::global_runtime() {
            rt.set_proxy_config(cfg)
        } else {
            rc_client_core::proxy::set_global_proxy_config(cfg);
            Ok(json!({ "ok": true }))
        };
        match result {
            Ok(val) => string_to_jstr(env, &val.to_string()),
            Err(err) => {
                throw_ui_error(env, "java/lang/IllegalStateException", &err);
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_requestWol(
    mut env: JNIEnv,
    _: JObject,
    device_id: JString,
) -> jstring {
    catch_unwind_jstring(&mut env, true, |env| {
        let Some(rt) = runtime::global_runtime() else {
            throw_resolved_ui_error(env, codes::SERVICE_RUNTIME_NOT_INITIALIZED, None);
            return ptr::null_mut();
        };
        let Some(did) = jstr_to_string(env, &device_id) else {
            throw_resolved_ui_error(
                env,
                codes::VALIDATION_INVALID_INPUT,
                Some("无效目标设备码".to_string()),
            );
            return ptr::null_mut();
        };
        match rt.request_wol(&did) {
            Ok(val) => string_to_jstr(env, &val.to_string()),
            Err(err) => {
                throw_ui_error(env, "java/lang/IllegalStateException", &err);
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setNetworkInterfacesJson(
    mut env: JNIEnv,
    _: JObject,
    interfaces_json: JString,
) -> jboolean {
    catch_unwind_jboolean(|| {
        let Some(raw) = jstr_to_string(&mut env, &interfaces_json) else {
            return jni::sys::JNI_FALSE;
        };
        match platform_android::set_network_interfaces_snapshot_json(&raw) {
            Ok(_) => jni::sys::JNI_TRUE,
            Err(_) => jni::sys::JNI_FALSE,
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_clearNetworkInterfaces(
    _env: JNIEnv,
    _: JObject,
) {
    catch_unwind_void(platform_android::clear_network_interfaces_snapshot);
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_upsertExternalLanPeer(
    mut env: JNIEnv,
    _: JObject,
    peer_json: JString,
) -> jboolean {
    catch_unwind_jboolean(|| {
        let Some(raw) = jstr_to_string(&mut env, &peer_json) else {
            return jni::sys::JNI_FALSE;
        };
        let Some(rt) = runtime::global_runtime() else {
            return jni::sys::JNI_FALSE;
        };
        if rt.upsert_external_lan_peer_json(&raw) {
            jni::sys::JNI_TRUE
        } else {
            jni::sys::JNI_FALSE
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_removeExternalLanPeer(
    _env: JNIEnv,
    _: JObject,
    instance_id: jlong,
) {
    catch_unwind_void(|| {
        if let Some(rt) = runtime::global_runtime() {
            rt.remove_external_lan_peer(instance_id as u64);
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_lanPeersJson(
    mut env: JNIEnv,
    _: JObject,
) -> jstring {
    catch_unwind_jstring_or_fallback(&mut env, "[]", |env| {
        let payload = runtime::global_runtime()
            .map(|rt| rt.lan_peers_json())
            .unwrap_or_else(|| "[]".to_string());
        string_to_jstr(env, &payload)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_lookupLanAddrsJson(
    mut env: JNIEnv,
    _: JObject,
    device_id: JString,
) -> jstring {
    catch_unwind_jstring_or_fallback(&mut env, "[]", |env| {
        let payload = jstr_to_string(env, &device_id)
            .and_then(|did| runtime::global_runtime().map(|rt| rt.lookup_lan_addrs_json(&did)))
            .unwrap_or_else(|| "[]".to_string());
        string_to_jstr(env, &payload)
    })
}

pub(crate) fn apply_jni_debug_log_dir_input(raw: Option<&str>) -> bool {
    match raw {
        None => {
            runtime::set_explicit_debug_log_dir(None);
            true
        }
        Some(s) => {
            if s.contains('\0') {
                return false;
            }
            let trimmed = s.trim();
            if trimmed.is_empty() {
                runtime::set_explicit_debug_log_dir(None);
            } else {
                runtime::set_explicit_debug_log_dir(Some(PathBuf::from(trimmed)));
            }
            true
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setDebugLogEnabled(
    _: JNIEnv,
    _: JObject,
    enabled: jboolean,
) {
    catch_unwind_void(|| {
        rc_client_core::debug_log::set_debug_log_enabled(enabled != 0);
    });
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_isDebugLogEnabled(
    _: JNIEnv,
    _: JObject,
) -> jboolean {
    catch_unwind_jboolean(|| {
        if rc_client_core::debug_log::is_debug_log_enabled() {
            jni::sys::JNI_TRUE
        } else {
            jni::sys::JNI_FALSE
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_debugLogDir(
    mut env: JNIEnv,
    _: JObject,
) -> jstring {
    catch_unwind_jstring_or_fallback(&mut env, "", |env| {
        let dir = rc_client_core::debug_log::debug_log_dir();
        string_to_jstr(env, &dir.to_string_lossy())
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setDebugLogDir(
    mut env: JNIEnv,
    _: JObject,
    dir: JString,
) -> jboolean {
    catch_unwind_jboolean(|| {
        if dir.is_null() {
            return if apply_jni_debug_log_dir_input(None) {
                jni::sys::JNI_TRUE
            } else {
                jni::sys::JNI_FALSE
            };
        }
        let Some(raw) = jstr_to_string(&mut env, &dir) else {
            return jni::sys::JNI_FALSE;
        };
        if apply_jni_debug_log_dir_input(Some(&raw)) {
            jni::sys::JNI_TRUE
        } else {
            jni::sys::JNI_FALSE
        }
    })
}

pub fn host_encoder_diagnostics_json() -> Value {
    serde_json::to_value(host_encoder::surface::host_encoder_diagnostics_snapshot())
        .unwrap_or_else(|_| json!({}))
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_setNativeHostEncoderEnabled(
    _: JNIEnv,
    _: JObject,
    enabled: jboolean,
) -> jboolean {
    catch_unwind_jboolean(|| {
        if host_encoder::surface::set_native_host_encoder_enabled(enabled != 0) {
            jni::sys::JNI_TRUE
        } else {
            jni::sys::JNI_FALSE
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_acquireHostInputSurface(
    mut env: JNIEnv,
    _: JObject,
    expected_generation: jlong,
) -> jobject {
    catch_unwind_jobject(&mut env, false, |env| {
        host_encoder::surface::acquire_host_input_surface(env, expected_generation)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_rabbitcontrol_android_session_Core_hostEncoderDiagnostics(
    mut env: JNIEnv,
    _: JObject,
) -> jstring {
    catch_unwind_jstring_or_fallback(&mut env, "{}", |env| {
        string_to_jstr(env, &host_encoder_diagnostics_json().to_string())
    })
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
