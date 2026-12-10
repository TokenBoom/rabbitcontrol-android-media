//! Android JNI FFI 边界 panic 防护辅助函数（对称 `rabbitcontrol-apple-media/crates/rc-mobile-ffi/src/ffi_guard.rs`）。
//!
//! 杜绝任何 Rust unwind 跨越 `extern "system"` JNI 边界触发 `SIGABRT` 闪退进程。

use std::any::Any;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

use jni::objects::JString;
use jni::sys::{jboolean, jbyteArray, jint, jobject, jstring, JNI_FALSE};
use jni::JNIEnv;
use rc_client_core::ui_error::codes;

const MAX_PANIC_MSG_CHARS: usize = 256;
const SENSITIVE_KEYWORDS: &[&str] = &[
    "password",
    "passwd",
    "token",
    "secret",
    "bearer",
    "refresh",
    "authorization",
    "private key",
    "begin ",
];

pub(crate) fn sanitize_panic_message(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if SENSITIVE_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        return "[redacted sensitive panic payload]".to_string();
    }
    let mut out = String::new();
    let mut truncated = false;
    for (idx, ch) in raw.chars().enumerate() {
        if idx >= MAX_PANIC_MSG_CHARS {
            truncated = true;
            break;
        }
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "empty panic payload".to_string()
    } else if truncated {
        format!("{trimmed}...")
    } else {
        trimmed.to_string()
    }
}

fn extract_sanitized_message(payload: &dyn Any) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        sanitize_panic_message(s)
    } else if let Some(s) = payload.downcast_ref::<String>() {
        sanitize_panic_message(s)
    } else {
        "unknown panic payload".to_string()
    }
}

/// 将 payload 提取、日志写入与 payload Drop 全部纳入内层 `catch_unwind`，
/// 避免 `eprintln!` 或自定义 panic payload 的 `Drop` 二次 panic 跨越 FFI 边界。
fn log_panic_payload_safe(kind: &str, payload: Box<dyn Any + Send>) {
    let _ = catch_unwind(AssertUnwindSafe(move || {
        let msg = extract_sanitized_message(payload.as_ref());
        let _ = writeln!(
            std::io::stderr(),
            "rabbitcontrol-android JNI panic ({kind}): {msg}"
        );
        drop(payload);
    }));
}

fn throw_panic_ui_error_safe(env: &mut JNIEnv) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !env.exception_check().unwrap_or(true) {
            crate::throw_resolved_ui_error(
                env,
                codes::COMMON_UNKNOWN,
                Some("JNI internal panic".to_string()),
            );
        }
    }));
}

fn allocate_fallback_jstring_safe(env: &mut JNIEnv, fallback: &str) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        if env.exception_check().unwrap_or(true) {
            return ptr::null_mut();
        }
        env.new_string(fallback)
            .map_or(ptr::null_mut(), JString::into_raw)
    }))
    .unwrap_or(ptr::null_mut())
}

/// 保护返回 `jstring` 的 JNI 入口；`throw_on_panic == true` 时在无在途 Java 异常时抛出结构化 `UiError`，
/// 全程双层 `catch_unwind` 防护并安全返回 `null`。
pub(crate) fn catch_unwind_jstring(
    env: &mut JNIEnv,
    throw_on_panic: bool,
    f: impl FnOnce(&mut JNIEnv) -> jstring,
) -> jstring {
    match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(res) => res,
        Err(payload) => {
            log_panic_payload_safe("jstring", payload);
            if throw_on_panic {
                throw_panic_ui_error_safe(env);
            }
            ptr::null_mut()
        }
    }
}

/// 保护返回非空 JSON `jstring` 的纯查询/错误解析 JNI 入口（避免递归调用 `resolve_ui_error` 或向 Kotlin 非空签名返回 `null`）。
pub(crate) fn catch_unwind_jstring_or_fallback(
    env: &mut JNIEnv,
    fallback: &str,
    f: impl FnOnce(&mut JNIEnv) -> jstring,
) -> jstring {
    match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(res) => res,
        Err(payload) => {
            log_panic_payload_safe("jstring-fallback", payload);
            allocate_fallback_jstring_safe(env, fallback)
        }
    }
}

/// 保护返回 `jbyteArray` 的 JNI 入口；捕获任何 panic 并按需抛出结构化 `UiError`，返回 `null`。
pub(crate) fn catch_unwind_jbytearray(
    env: &mut JNIEnv,
    throw_on_panic: bool,
    f: impl FnOnce(&mut JNIEnv) -> jbyteArray,
) -> jbyteArray {
    match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(res) => res,
        Err(payload) => {
            log_panic_payload_safe("jbyteArray", payload);
            if throw_on_panic {
                throw_panic_ui_error_safe(env);
            }
            ptr::null_mut()
        }
    }
}

/// 保护返回 `jobject`（如 `android.view.Surface`）的 JNI 入口；捕获任何 panic 并按需抛出结构化 `UiError`，返回 `null`。
pub(crate) fn catch_unwind_jobject(
    env: &mut JNIEnv,
    throw_on_panic: bool,
    f: impl FnOnce(&mut JNIEnv) -> jobject,
) -> jobject {
    match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(res) => res,
        Err(payload) => {
            log_panic_payload_safe("jobject", payload);
            if throw_on_panic {
                throw_panic_ui_error_safe(env);
            }
            ptr::null_mut()
        }
    }
}

/// 保护返回 `jboolean` 的 JNI 入口；捕获任何 panic 并返回 `JNI_FALSE`。
pub(crate) fn catch_unwind_jboolean(f: impl FnOnce() -> jboolean) -> jboolean {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            log_panic_payload_safe("jboolean", payload);
            JNI_FALSE
        }
    }
}

/// 保护返回 `jint` 的 JNI 入口；捕获任何 panic 并返回调用方指定的降级值（如 `0` 或 `JNI_ERR`）。
pub(crate) fn catch_unwind_jint(fallback: jint, f: impl FnOnce() -> jint) -> jint {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            log_panic_payload_safe("jint", payload);
            fallback
        }
    }
}

/// 保护无返回值 `extern "system"` JNI 入口；捕获任何 panic 并记录错误，杜绝跨 ABI 展开。
pub(crate) fn catch_unwind_void(f: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
        log_panic_payload_safe("void", payload);
    }
}
