use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLockReadGuard};
use std::time::Duration;

use rc_client_core::app_prefs::ConnectionMode;
use rc_client_core::display_ctrl::{CodecChoiceMode, DisplayControlMsg, StreamCodec};
use rc_client_core::server_config::{parse_device_id_input, ServerConnectionState};
use rc_client_core::session_bridge::{
    CodecChoiceSnapshot, SessionCommand, SessionHandle, SessionMtlsBundle, SessionUpdate,
    UiSessionConfig,
};
use rc_client_core::signal_client::{ConnectGrant, SignalClientHandle};
use rc_client_core::ui_error::{
    classify_signal_error, codes, resolve_ui_error, ErrorPlatform, IntoUiError, UiError,
};
use rc_client_core::window_drop_worker::WINDOW_DROP_SHUTDOWN_TIMEOUT;
use rc_input::{InputEvent, MouseButton};
use rc_session::auth::OwnerTicketSigner;
use serde_json::{json, Value};

use crate::ndk_media::{
    check_unreported_first_frame, media_diagnostics, prefer_hardware_decode, request_keyframe,
    reset_media_diagnostics, set_prefer_hardware_decode,
};
use crate::platform_android::{
    drain_inbound_clipboard_texts, push_local_clipboard_text, push_silent_ime_text,
};

use super::active_session::{
    self, InstallOutcome, OpenPrepOutcome, SessionSlot, NO_ACTIVE_SESSION_MSG,
};
use super::{
    resolve_connection_mode_and_relay, resolve_initial_stream_params, AndroidRuntime,
    OpenSessionRequest,
};

fn session_cleanup_incomplete_error() -> UiError {
    resolve_ui_error(
        codes::COMMON_UNKNOWN,
        ErrorPlatform::Android,
        &[],
        None,
        Some("上一会话仍在清理中，请稍后重试".to_string()),
    )
}

/// `IdrReason::DecoderNeedKeyframe` wire code.
const WINDOW_IDR_REASON_DECODER_NEED_KEYFRAME: u8 = 0;

/// Parses a remote window ID: must be a JSON integer in `1..=u32::MAX` (no silent truncation).
pub(super) fn parse_window_id(raw: &Value) -> Result<u32, String> {
    raw.as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v != 0)
        .ok_or_else(|| "无效窗口 ID，需为 1..=4294967295 的整数".to_string())
}

/// `privacyAfterUnlock`: absent or `null` means none; otherwise it must be an object whose `mode`
/// is `privacy` or `black`, else the command fails before anything is sent.
pub(super) fn parse_privacy_after_unlock(
    raw: Option<&Value>,
) -> Result<Option<rc_client_core::display_ctrl::DesktopUnlockPrivacyConfig>, String> {
    let cfg: rc_client_core::display_ctrl::DesktopUnlockPrivacyConfig = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(v) if !v.is_object() => return Err("privacyAfterUnlock 必须是对象".to_string()),
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|_| "privacyAfterUnlock 缺少有效的 mode 字段".to_string())?,
    };
    // The host silently drops unknown modes and would still unlock without privacy.
    if !matches!(cfg.mode.as_str(), "privacy" | "black") {
        return Err("privacyAfterUnlock.mode 仅支持 privacy 或 black".to_string());
    }
    Ok(Some(cfg))
}

/// Window-mode control messages a controller may send (host → controller replies are rejected).
pub(super) fn is_controller_window_msg(msg: &DisplayControlMsg) -> bool {
    matches!(
        msg,
        DisplayControlMsg::WindowListAppsReq
            | DisplayControlMsg::WindowGetAppIconsReq { .. }
            | DisplayControlMsg::WindowOpenAppReq { .. }
            | DisplayControlMsg::WindowCloseReq { .. }
            | DisplayControlMsg::WindowCloseAppReq { .. }
            | DisplayControlMsg::WindowResizeReq { .. }
            | DisplayControlMsg::WindowFocusReq { .. }
            | DisplayControlMsg::WindowAudioControl { .. }
            | DisplayControlMsg::WindowDisplayScheme { .. }
            | DisplayControlMsg::WindowRequestIdr { .. }
    )
}

#[allow(clippy::too_many_arguments, clippy::field_reassign_with_default)]
pub(super) fn build_ui_session_config(
    req: &OpenSessionRequest,
    connect_addr: SocketAddr,
    init_w: u32,
    init_h: u32,
    init_fps: u32,
    init_bps: u32,
    connection_mode: ConnectionMode,
    force_relay: bool,
    _encrypt_connection: bool,
    relay_grant: Option<ConnectGrant>,
    mtls_config: Option<SessionMtlsBundle>,
    owner_grant: Option<rc_client_core::cert_manager::OwnerGrantPayload>,
    owner_signer: Option<Arc<dyn OwnerTicketSigner>>,
    lan_direct_addrs: Vec<SocketAddr>,
    signal_client: Option<Arc<SignalClientHandle>>,
    target_device_id: Option<String>,
    self_device_id: Option<String>,
    self_device_name: Option<String>,
) -> UiSessionConfig {
    let mut cfg = UiSessionConfig::default();
    cfg.connect_addr = connect_addr;
    cfg.password = req.password.as_ref().filter(|p| !p.is_empty()).cloned();
    cfg.watch_only = req.watch_only;
    cfg.width = init_w;
    cfg.height = init_h;
    cfg.fps = init_fps;
    cfg.bitrate_bps = init_bps;
    // Always keep platform backends active (`AndroidMediaProvider` / `AAudioPlayer` / clipboard);
    // `prefer_hardware_decode` independently controls HW vs SW video decoding.
    cfg.prefer_hardware = true;
    cfg.prefer_hardware_decode = prefer_hardware_decode();
    cfg.clipboard_enabled = req.clipboard_enabled;
    cfg.audio_enabled = req.audio_enabled;
    cfg.relay_grant = relay_grant;
    cfg.force_relay = force_relay;
    cfg.connection_mode = connection_mode;
    cfg.tools_only = req.tools_only;
    cfg.still_refinement_enabled = req.still_refinement_enabled.unwrap_or_else(|| {
        rc_client_core::app_prefs::default_still_refinement_for_bitrate(init_bps)
    });
    // mTLS 1.3 is enforced unconditionally across all paths.
    cfg.encrypt_connection = true;
    cfg.mtls_config = mtls_config;
    cfg.owner_grant = owner_grant;
    cfg.owner_signer = owner_signer;
    cfg.lan_direct_addr = lan_direct_addrs.first().copied();
    cfg.lan_direct_addrs = lan_direct_addrs;
    cfg.signal_client = signal_client;
    cfg.target_device_id = target_device_id;
    cfg.self_device_id = self_device_id;
    cfg.self_device_name = self_device_name;
    cfg.self_os = Some("android".to_string());
    cfg
}

impl AndroidRuntime {
    pub fn open_session(&self, req: OpenSessionRequest) -> Result<Value, UiError> {
        let my_epoch = self.session_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let trimmed = req.target.trim();
        let (connection_mode, force_relay) =
            resolve_connection_mode_and_relay(req.connection_mode.as_deref(), req.force_relay);

        let Some(did) = parse_device_id_input(trimmed) else {
            return Err(resolve_ui_error(
                codes::VALIDATION_INVALID_INPUT,
                ErrorPlatform::Android,
                &[],
                None,
                Some("请输入 9 位设备码".to_string()),
            ));
        };

        // Ensure signal is running and wait briefly if currently connecting.
        self.ensure_signal_started();
        let sig_clone = {
            let g = self.signal.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        let sig = sig_clone.ok_or_else(|| {
            resolve_ui_error(
                codes::SIGNAL_NOT_STARTED,
                ErrorPlatform::Android,
                &[],
                None,
                Some("信令尚未连接，请先登录并等待服务器连接就绪".to_string()),
            )
        })?;
        let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while sig.status().state != ServerConnectionState::Connected {
            if self.session_epoch.load(Ordering::Acquire) != my_epoch {
                return Ok(json!({ "cancelled": true }));
            }
            if std::time::Instant::now() >= wait_deadline {
                let st = sig.status();
                let detail = st
                    .error_message
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{:?}", st.state));
                return Err(classify_signal_error(&detail, ErrorPlatform::Android));
            }
            std::thread::sleep(Duration::from_millis(150));
        }

        let grant = sig
            .request_connect_with_takeover(&did, Duration::from_secs(12), req.takeover)
            .map_err(|detail| classify_signal_error(&detail, ErrorPlatform::Android))?;
        if self.session_epoch.load(Ordering::Acquire) != my_epoch {
            return Ok(json!({ "cancelled": true }));
        }

        let lan_direct_addrs = if !force_relay {
            self.lan
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|h| h.lookup_lan_addrs(&did))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let connect_addr = SocketAddr::from(([0, 0, 0, 0], 0));
        let relay_grant = Some(grant);
        let encrypt_connection = true;

        let owner_grant = relay_grant.as_ref().and_then(|g| g.owner_grant.clone());
        let owner_signer = match owner_grant.as_ref() {
            Some(grant) => Some(Arc::new(
                self.cert_mgr
                    .create_owner_ticket_signer(grant.clone())
                    .map_err(|e| {
                        resolve_ui_error(
                            codes::PKI_ERROR,
                            ErrorPlatform::Android,
                            &[],
                            None,
                            Some(format!("构造自控签名器失败：{e}")),
                        )
                    })?,
            ) as Arc<dyn OwnerTicketSigner>),
            None => None,
        };

        let expected_peer_user_id = if owner_grant.is_some() {
            self.auth.current_session().map(|s| s.user_id)
        } else {
            None
        };

        // Ensure device cert is issued before building mTLS bundle when possible.
        // Bind `local_did` first so the `signal_snapshot` MutexGuard drops before blocking HTTPS I/O.
        let mut cert_err: Option<UiError> = None;
        let local_did = self
            .signal_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .device_id
            .clone();
        if let Some(local_did) = local_did {
            if let Err(e) = self.auth.ensure_device_cert(&local_did) {
                cert_err = Some(e.to_ui_error(ErrorPlatform::Android));
            }
        }

        let mtls_config = self.build_mtls_bundle(Some(did.clone()), expected_peer_user_id);
        if mtls_config.is_none() {
            return Err(cert_err.unwrap_or_else(|| {
                resolve_ui_error(
                    codes::PKI_CERT_MISSING,
                    ErrorPlatform::Android,
                    &[],
                    None,
                    Some("本机设备证书未就绪，请重新登录或检查服务器证书".to_string()),
                )
            }));
        }

        // Follow host current display mode and auto-HiDPI by default (width = 0, height = 0)
        // with core v0.2.12 defaults (60fps / 14 Mbps) unless explicitly overridden.
        let is_lan_route = !lan_direct_addrs.is_empty();
        let (init_w, init_h, init_fps, init_bps) =
            resolve_initial_stream_params(req.width, req.height, req.fps, req.bitrate_bps);

        let signal_client = self
            .signal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let ui_cfg = build_ui_session_config(
            &req,
            connect_addr,
            init_w,
            init_h,
            init_fps,
            init_bps,
            connection_mode,
            force_relay,
            encrypt_connection,
            relay_grant,
            mtls_config,
            owner_grant,
            owner_signer,
            lan_direct_addrs,
            signal_client,
            Some(did.clone()),
            self.current_device_id(),
            Some(self.device_name()),
        );

        // Disconnect any previous session cleanly before spawning the new one.
        // Epoch is verified under the session write lock so a stale open never closes a newer handle.
        match active_session::prepare_for_open(
            &self.session,
            &self.session_epoch,
            my_epoch,
            WINDOW_DROP_SHUTDOWN_TIMEOUT,
            || {
                self.last_session_running.store(false, Ordering::Release);
                crate::window_media::reset()
            },
        ) {
            OpenPrepOutcome::Ready => {}
            OpenPrepOutcome::Cancelled => return Ok(json!({ "cancelled": true })),
            OpenPrepOutcome::CleanupIncomplete => {
                return Err(session_cleanup_incomplete_error());
            }
        }

        reset_media_diagnostics();
        let handle = SessionHandle::try_spawn_with_surface(ui_cfg, None).map_err(|err| {
            resolve_ui_error(
                codes::COMMON_UNKNOWN,
                ErrorPlatform::Android,
                &[],
                None,
                Some(format!("启动会话线程失败: {err}")),
            )
        })?;
        match active_session::install_session(
            &self.session,
            &self.session_epoch,
            my_epoch,
            handle,
            WINDOW_DROP_SHUTDOWN_TIMEOUT,
            || {
                self.last_session_running.store(false, Ordering::Release);
                crate::window_media::reset()
            },
            |h| {
                // Window-media generation changes only under the session lock (here and in
                // close/detach), so a delayed close can never invalidate this sink.
                let retired = crate::window_media::reset();
                h.set_window_frame_sink(Some(crate::window_media::frame_sink()));
                self.last_session_running.store(true, Ordering::Release);
                retired
            },
        ) {
            InstallOutcome::Installed => {}
            InstallOutcome::Cancelled => return Ok(json!({ "cancelled": true })),
            InstallOutcome::CleanupIncomplete => {
                return Err(session_cleanup_incomplete_error());
            }
        }

        Ok(json!({
            "started": true,
            "epoch": my_epoch,
            "lanHint": is_lan_route,
            "targetLabel": did,
        }))
    }

    pub(super) fn close_active_session_only(
        &self,
        lock_remote: bool,
        target: active_session::CloseCondition<'_>,
    ) {
        let res = active_session::close_slot(
            &self.session,
            target,
            lock_remote,
            WINDOW_DROP_SHUTDOWN_TIMEOUT,
            || {
                self.last_session_running.store(false, Ordering::Release);
                crate::window_media::reset()
            },
        );
        active_session::log_close_anomaly("close_active_session_only", res);
    }

    pub fn disconnect_session(&self, lock_remote: bool) {
        let guard = self.session.read().unwrap_or_else(|e| e.into_inner());
        self.disconnect_observed_session(guard, lock_remote);
    }

    fn disconnect_observed_session(
        &self,
        guard: RwLockReadGuard<'_, SessionSlot>,
        lock_remote: bool,
    ) {
        let target = guard.disconnect_target();
        self.session_epoch.fetch_add(1, Ordering::AcqRel);
        drop(guard);
        self.close_active_session_only(lock_remote, target);
    }

    pub fn on_network_changed(&self) {
        if let Some(lan) = self.lan.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            lan.clear_and_refresh();
        }
        let sig_opt = {
            self.signal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        };
        if let Some(sig) = sig_opt {
            sig.trigger_reconnect("network_route_changed");
            self.sync_host_signal_client(Some(sig));
        } else {
            self.ensure_signal_started();
        }
        let g = self.session.read().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = g.active_handle() {
            handle.send(SessionCommand::ProbeNow);
        }
    }

    pub fn request_idr(&self) {
        request_keyframe();
        let g = self.session.read().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = g.active_handle() {
            handle.request_idr();
        }
    }

    pub fn set_decode_mode(&self, prefer_hw: bool) {
        set_prefer_hardware_decode(prefer_hw);
        super::warm_hardware_caps_cache(&self.files_dir);
        self.request_idr();
    }

    pub fn codec_choice_snapshot(&self) -> Option<CodecChoiceSnapshot> {
        let g = self.session.read().unwrap_or_else(|e| e.into_inner());
        g.active_handle().and_then(|h| h.codec_choice_snapshot())
    }

    pub fn peer_supports_password_verify(&self) -> bool {
        let g = self.session.read().unwrap_or_else(|e| e.into_inner());
        g.active_handle()
            .is_some_and(|h| h.peer_supports_password_verify())
    }

    pub fn send_command(&self, cmd_json: &Value) -> Result<(), String> {
        active_session::dispatch_session_command(&self.session, cmd_json, |g, kind| {
            self.dispatch_locked_command(g, kind, cmd_json)
        })
    }

    fn dispatch_locked_command(
        &self,
        g: RwLockReadGuard<'_, SessionSlot>,
        kind: &str,
        cmd_json: &Value,
    ) -> Result<(), String> {
        let Some(handle) = g.active_handle() else {
            return Err(NO_ACTIVE_SESSION_MSG.to_string());
        };
        match kind {
            "disconnect" => {
                self.disconnect_observed_session(
                    g,
                    cmd_json["lockRemote"].as_bool().unwrap_or(false),
                );
            }
            "set_watch_only" => {
                let enabled = cmd_json["enabled"].as_bool().unwrap_or(false);
                handle.set_watch_only(enabled);
            }
            "set_bitrate" => {
                let bps = cmd_json["bps"].as_u64().unwrap_or(0) as u32;
                handle.send(SessionCommand::SetBitrate { bps });
            }
            "set_stream_params" => {
                let width = cmd_json["width"].as_u64().unwrap_or(0) as u32;
                let height = cmd_json["height"].as_u64().unwrap_or(0) as u32;
                let fps = cmd_json["fps"].as_u64().unwrap_or(0) as u32;
                handle.send(SessionCommand::SetStreamParams { width, height, fps });
            }
            "set_clipboard_enabled" => {
                let enabled = cmd_json["enabled"].as_bool().unwrap_or(true);
                handle.send(SessionCommand::SetClipboardEnabled { enabled });
            }
            "set_audio_muted" => {
                let muted = cmd_json["muted"].as_bool().unwrap_or(false);
                handle.send(SessionCommand::SetAudioMuted { muted });
            }
            "set_codec" => {
                if let Some(raw) = cmd_json["codec"].as_str() {
                    if let Some(codec) = StreamCodec::parse_lossy(raw) {
                        handle.send(SessionCommand::SetCodec { codec });
                    }
                }
            }
            "set_codec_choice" => {
                let mode = match cmd_json["mode"].as_str().unwrap_or("auto").trim() {
                    "manual" => CodecChoiceMode::Manual,
                    _ => CodecChoiceMode::Auto,
                };
                let codec = cmd_json["codec"]
                    .as_str()
                    .and_then(StreamCodec::parse_lossy);
                if mode == CodecChoiceMode::Manual && codec.is_none() {
                    return Err("手动切换编码缺少有效的 codec 参数".to_string());
                }
                handle.set_codec_choice(mode, codec);
            }
            "trigger_codec_reprobe" => {
                handle.trigger_codec_reprobe();
            }
            "set_decode_mode" => {
                let prefer_hw = cmd_json["preferHardware"].as_bool().unwrap_or(true);
                set_prefer_hardware_decode(prefer_hw);
                // 先释放会话读锁后再刷新磁盘缓存与全局能力存储，避免持会话锁做磁盘 I/O。
                request_keyframe();
                handle.request_idr();
                drop(g);
                super::warm_hardware_caps_cache(&self.files_dir);
                return Ok(());
            }
            "set_media_paused" => {
                let paused = cmd_json["paused"].as_bool().unwrap_or(false);
                handle.send(SessionCommand::SetMediaPaused { paused });
            }
            "probe_now" => {
                handle.send(SessionCommand::ProbeNow);
            }
            "set_still_refinement_enabled" => {
                let enabled = cmd_json["enabled"].as_bool().unwrap_or(false);
                handle.send(SessionCommand::SetStillRefinementEnabled { enabled });
            }
            "lock_remote_screen" => {
                handle.send(SessionCommand::LockRemoteScreen);
            }
            "request_idr" => {
                request_keyframe();
                handle.request_idr();
            }
            "set_privacy_mode" => {
                let mode = cmd_json["mode"].as_str().unwrap_or("off").to_string();
                let preset = cmd_json["preset"]
                    .as_str()
                    .unwrap_or(if mode == "privacy" { "preset-1" } else { "" })
                    .to_string();
                let custom_image_base64 = cmd_json["customImageBase64"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                handle.send_display_ctrl(DisplayControlMsg::SetPrivacyMode {
                    mode,
                    preset,
                    custom_image_base64,
                });
            }
            "set_host_mute" => {
                let muted = cmd_json["muted"].as_bool().unwrap_or(false);
                let restore_on_exit = cmd_json["restoreOnExit"].as_bool().unwrap_or(true);
                handle.send_display_ctrl(DisplayControlMsg::SetHostMute {
                    muted,
                    restore_on_exit,
                });
            }
            "list_displays" => {
                handle.send_display_ctrl(DisplayControlMsg::ListDisplays);
            }
            "switch_display" => {
                let display_id = cmd_json["displayId"].as_u64().unwrap_or(0) as u32;
                handle.send_display_ctrl(DisplayControlMsg::SwitchDisplay { display_id });
            }
            "create_virtual_display" => {
                let width = cmd_json["width"].as_u64().unwrap_or(1920) as u32;
                let height = cmd_json["height"].as_u64().unwrap_or(1080) as u32;
                let hidpi = cmd_json["hidpi"].as_bool().unwrap_or(false);
                handle.send_display_ctrl(DisplayControlMsg::CreateVirtualDisplay {
                    width,
                    height,
                    hidpi,
                });
            }
            "remove_virtual_display" => {
                let display_id = cmd_json["displayId"].as_u64().unwrap_or(0) as u32;
                handle.send_display_ctrl(DisplayControlMsg::RemoveVirtualDisplay { display_id });
            }
            "upgrade_to_desktop" => {
                handle.upgrade_to_desktop(None);
            }
            "terminal_unlock" => {
                let password = cmd_json["password"].as_str().unwrap_or("").to_string();
                let username = cmd_json["username"]
                    .as_str()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                handle.submit_terminal_unlock(password, username)?;
            }
            "set_mouse_mode" => {
                let mode = match cmd_json["mode"].as_str().unwrap_or("smart").trim() {
                    "remote" => "remote",
                    "local" => "local",
                    _ => "smart",
                }
                .to_string();
                handle.send_display_ctrl(DisplayControlMsg::SetMouseMode { mode });
            }
            "trigger_remote_update" => {
                let req_val = if cmd_json["request"].is_object() {
                    &cmd_json["request"]
                } else {
                    cmd_json
                };
                let req: rc_client_core::updater::RemoteUpdateRequest =
                    serde_json::from_value(req_val.clone())
                        .map_err(|e| format!("无效远程更新参数: {e}"))?;
                if req.target_version.trim().is_empty()
                    || req.download_url.trim().is_empty()
                    || req.expected_sha256.trim().is_empty()
                    || req.asset_name.trim().is_empty()
                {
                    return Err("远程更新参数缺少必填字段".to_string());
                }
                handle.trigger_remote_update(req);
            }
            "cancel_remote_update" => {
                handle.cancel_remote_update();
            }
            "window_ctrl" => {
                let msg: DisplayControlMsg = serde_json::from_value(cmd_json["msg"].clone())
                    .map_err(|_| "无效窗口控制指令".to_string())?;
                if !is_controller_window_msg(&msg) {
                    return Err("不支持的窗口控制指令".to_string());
                }
                handle.send_window_ctrl(msg);
            }
            "window_text" => {
                let window_id = parse_window_id(&cmd_json["windowId"])?;
                let text = cmd_json["text"]
                    .as_str()
                    .ok_or_else(|| "窗口文本缺少 text 字段".to_string())?;
                handle.send_window_unicode_text(window_id, text.to_string());
            }
            "desktop_unlock" => {
                let password = cmd_json["password"].as_str().unwrap_or("").to_string();
                let username = cmd_json["username"]
                    .as_str()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let privacy = parse_privacy_after_unlock(cmd_json.get("privacyAfterUnlock"))?;
                handle.submit_desktop_unlock(password, username, privacy)?;
            }
            "cancel_desktop_unlock" => handle.cancel_desktop_unlock(),
            "verify_system_password" => {
                let password = cmd_json["password"].as_str().unwrap_or("").to_string();
                let username = cmd_json["username"].as_str().map(str::to_string);
                handle.submit_verify_system_password(password, username)?;
            }
            other => return Err(format!("未知会话指令: {other}")),
        }
        Ok(())
    }

    /// Routes one input event to a shared remote app window (`window_id != 0`).
    #[inline]
    pub fn send_window_input_event(&self, window_id: u32, ev: InputEvent) {
        let g = self.session.read().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = g.active_handle() {
            handle.send_window_input_fast(window_id, ev);
        }
    }

    pub fn start_window_file_drop(
        &self,
        window_id: u32,
        x: i32,
        y: i32,
        source_path: std::path::PathBuf,
        override_filename: Option<String>,
    ) -> Result<u64, String> {
        active_session::start_window_file_drop(
            &self.session,
            window_id,
            x,
            y,
            source_path,
            override_filename,
        )
    }

    #[inline]
    pub fn send_input_event(&self, ev: InputEvent) {
        let g = self.session.read().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = g.active_handle() {
            handle.send_input(ev);
        }
    }

    pub fn poll_session_updates(&self, include_media: bool) -> Option<Value> {
        let mut updates: Vec<Value> = Vec::new();
        let mut file_events: Vec<Value> = Vec::new();
        let mut terminal_events: Vec<Value> = Vec::new();
        let mut portmap_rules = None;
        let running;
        let running_changed;
        {
            let g = self.session.read().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = g.active_handle() {
                running = handle.is_running();
                while let Some(u) = handle.try_recv_update() {
                    if let Ok(v) = serde_json::to_value(&u) {
                        updates.push(v);
                    }
                    if matches!(u, SessionUpdate::Ended { .. }) {
                        break;
                    }
                }
                while let Some(ev) = handle.try_recv_file_event() {
                    if let Ok(v) = serde_json::to_value(ev) {
                        file_events.push(v);
                    }
                }
                while let Some(ev) = handle.try_recv_terminal_event() {
                    if let Ok(v) = serde_json::to_value(ev) {
                        terminal_events.push(v);
                    }
                }
                portmap_rules = handle.take_portmap_update();
                let (idr_requests, idr_decoded) = crate::window_media::drain_signals();
                for stream_id in idr_requests {
                    handle.send_window_ctrl(DisplayControlMsg::WindowRequestIdr {
                        stream_id,
                        reason: WINDOW_IDR_REASON_DECODER_NEED_KEYFRAME,
                    });
                }
                for (stream_id, frame_seq) in idr_decoded {
                    handle.notify_window_idr_decoded(stream_id, frame_seq);
                }
            } else {
                running = false;
            }
            // Do not let a late poll overwrite the state of a newly installed session.
            running_changed = self.last_session_running.swap(running, Ordering::AcqRel) != running;
        }
        let clipboard_texts = drain_inbound_clipboard_texts();
        let emit_media = include_media || check_unreported_first_frame();

        if !running_changed
            && updates.is_empty()
            && clipboard_texts.is_empty()
            && file_events.is_empty()
            && terminal_events.is_empty()
            && portmap_rules.is_none()
            && !emit_media
        {
            return None;
        }

        let mut out = serde_json::Map::with_capacity(7);
        out.insert("running".to_string(), Value::Bool(running));
        if !updates.is_empty() {
            out.insert("updates".to_string(), Value::Array(updates));
        }
        if !clipboard_texts.is_empty() {
            out.insert(
                "clipboardTexts".to_string(),
                serde_json::to_value(clipboard_texts).unwrap_or(Value::Null),
            );
        }
        if !file_events.is_empty() {
            out.insert("fileEvents".to_string(), Value::Array(file_events));
        }
        if !terminal_events.is_empty() {
            out.insert("terminalEvents".to_string(), Value::Array(terminal_events));
        }
        if let Some(rules) = portmap_rules {
            out.insert(
                "portmapRules".to_string(),
                serde_json::to_value(rules).unwrap_or(Value::Null),
            );
        }
        if emit_media {
            out.insert(
                "media".to_string(),
                serde_json::to_value(media_diagnostics()).unwrap_or(Value::Null),
            );
        }
        Some(Value::Object(out))
    }

    pub fn push_clipboard_local(&self, text: String) {
        push_local_clipboard_text(text);
    }

    pub fn push_ime_silent(&self, text: String) {
        push_silent_ime_text(text);
    }

    fn map_tool_error(raw: String, fallback_code: &str) -> UiError {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("tool.forbidden")
            || raw.contains("已禁用")
            || raw.contains("禁止")
            || raw.contains("权限")
        {
            resolve_ui_error(
                codes::TOOL_FORBIDDEN,
                ErrorPlatform::Android,
                &[],
                None,
                Some(raw),
            )
        } else {
            resolve_ui_error(fallback_code, ErrorPlatform::Android, &[], None, Some(raw))
        }
    }

    pub fn terminal_cached_font(&self, font_id: &str) -> Result<Vec<u8>, UiError> {
        let session = self.session.read().unwrap_or_else(|e| e.into_inner());
        let handle = session.active_handle().ok_or_else(|| {
            resolve_ui_error(
                codes::SESSION_NOT_FOUND,
                ErrorPlatform::Android,
                &[],
                None,
                None,
            )
        })?;
        handle
            .tools()
            .terminal_get_cached_remote_font(font_id)
            .map_err(|error| Self::map_tool_error(error, codes::TOOL_TERMINAL_FAILED))
    }

    pub fn tool_call(&self, req: &Value) -> Result<Value, UiError> {
        let g = self.session.read().unwrap_or_else(|e| e.into_inner());
        let handle = g.active_handle().ok_or_else(|| {
            resolve_ui_error(
                codes::SESSION_NOT_FOUND,
                ErrorPlatform::Android,
                &[],
                None,
                Some("请先建立远控会话".to_string()),
            )
        })?;
        let tools = handle.tools();
        let action = req["action"].as_str().unwrap_or("");
        match action {
            // ── File Transfer ──
            "file_list_remote" => {
                let path = req["path"].as_str().map(str::to_string);
                tools
                    .file_list_remote(path)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "file_mkdir_remote" => {
                let parent = req["parent"].as_str().unwrap_or("").to_string();
                let name = req["name"].as_str().unwrap_or("").to_string();
                tools
                    .file_mkdir_remote(parent, name)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "file_delete_remote" => {
                let path = req["path"].as_str().unwrap_or("").to_string();
                tools
                    .file_delete_remote(path)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "file_rename_remote" => {
                let path = req["path"].as_str().unwrap_or("").to_string();
                let new_name = req["newName"].as_str().unwrap_or("").to_string();
                tools
                    .file_rename_remote(path, new_name)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "file_upload" => {
                let local_path = req["localPath"].as_str().unwrap_or("");
                let remote_dir = req["remoteDir"].as_str().unwrap_or("");
                let id = tools
                    .file_upload(local_path, remote_dir)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "id": id }))
            }
            "file_download" => {
                let remote_path = req["remotePath"].as_str().unwrap_or("");
                let local_dir = req["localDir"].as_str().unwrap_or("");
                let id = tools
                    .file_download(remote_path, local_dir)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "id": id }))
            }
            "file_cancel" => {
                let id = req["id"].as_u64().unwrap_or(0);
                tools
                    .file_cancel(id)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "file_list_transfers" => Ok(json!({ "transfers": tools.file_list_transfers() })),
            "file_clear_finished" => {
                tools
                    .file_clear_finished()
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "file_remove_transfer" => {
                let id = req["id"].as_u64().unwrap_or(0);
                tools
                    .file_remove_transfer(id)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_FILE_TRANSFER_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "file_poll_events" => {
                let mut events = Vec::new();
                while let Some(ev) = handle.try_recv_file_event() {
                    if let Ok(v) = serde_json::to_value(ev) {
                        events.push(v);
                    }
                }
                Ok(json!({ "events": events }))
            }

            // ── Terminal ──
            "terminal_list" => {
                tools
                    .terminal_list()
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "terminal_list_remote_fonts" => {
                tools
                    .terminal_list_remote_fonts()
                    .map_err(|error| Self::map_tool_error(error, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "terminal_fetch_remote_font" => {
                let font_id = req["fontId"].as_str().unwrap_or_default().to_string();
                let req_id = tools
                    .terminal_fetch_remote_font(font_id)
                    .map_err(|error| Self::map_tool_error(error, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "reqId": req_id }))
            }
            "terminal_open" => {
                let cols = req["cols"].as_u64().unwrap_or(80) as u16;
                let rows = req["rows"].as_u64().unwrap_or(24) as u16;
                let name = req["name"].as_str().map(str::to_string);
                let attach = req["attach"].as_bool().unwrap_or(true);
                let id = tools
                    .terminal_open_with_options(cols, rows, name, attach)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "termId": id }))
            }
            "terminal_attach" => {
                let term_id = req["termId"].as_u64().unwrap_or(0) as u32;
                let cols = req["cols"].as_u64().unwrap_or(80) as u16;
                let rows = req["rows"].as_u64().unwrap_or(24) as u16;
                tools
                    .terminal_attach(term_id, cols, rows)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "terminal_detach" => {
                let term_id = req["termId"].as_u64().unwrap_or(0) as u32;
                tools
                    .terminal_detach(term_id)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "terminal_rename" => {
                let term_id = req["termId"].as_u64().unwrap_or(0) as u32;
                let name = req["name"].as_str().unwrap_or("");
                tools
                    .terminal_rename(term_id, name)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "terminal_input" => {
                let term_id = req["termId"].as_u64().unwrap_or(0) as u32;
                let b64 = req["dataBase64"].as_str().unwrap_or("");
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| {
                        resolve_ui_error(
                            codes::VALIDATION_INVALID_INPUT,
                            ErrorPlatform::Android,
                            &[],
                            None,
                            Some(format!("无效终端输入编码: {e}")),
                        )
                    })?;
                tools
                    .terminal_input(term_id, &bytes)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "terminal_resize" => {
                let term_id = req["termId"].as_u64().unwrap_or(0) as u32;
                let cols = req["cols"].as_u64().unwrap_or(80) as u16;
                let rows = req["rows"].as_u64().unwrap_or(24) as u16;
                tools
                    .terminal_resize(term_id, cols, rows)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "terminal_close" => {
                let term_id = req["termId"].as_u64().unwrap_or(0) as u32;
                tools
                    .terminal_close(term_id)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_TERMINAL_FAILED))?;
                Ok(json!({ "ok": true }))
            }
            "terminal_poll_events" => {
                let mut events = Vec::new();
                while let Some(ev) = handle.try_recv_terminal_event() {
                    if let Ok(v) = serde_json::to_value(ev) {
                        events.push(v);
                    }
                }
                Ok(json!({ "events": events }))
            }

            // ── PortMap ──
            "portmap_list" => Ok(json!({ "rules": tools.portmap_list() })),
            "portmap_add" => {
                let name = req["name"].as_str().unwrap_or("").to_string();
                let local_port = req["localPort"].as_u64().unwrap_or(0) as u16;
                let target_addr = req["targetAddr"]
                    .as_str()
                    .unwrap_or("127.0.0.1")
                    .to_string();
                let target_port = req["targetPort"].as_u64().unwrap_or(0) as u16;
                let (rule, all) = tools
                    .portmap_add(name, local_port, target_addr, target_port)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_PORTMAP_BIND_FAILED))?;
                Ok(json!({ "rule": rule, "rules": all }))
            }
            "portmap_toggle" => {
                let id = req["id"].as_u64().unwrap_or(0);
                let enabled = req["enabled"].as_bool().unwrap_or(true);
                let (rule, all) = tools
                    .portmap_toggle(id, enabled)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_PORTMAP_BIND_FAILED))?;
                Ok(json!({ "rule": rule, "rules": all }))
            }
            "portmap_delete" => {
                let id = req["id"].as_u64().unwrap_or(0);
                let all = tools
                    .portmap_delete(id)
                    .map_err(|e| Self::map_tool_error(e, codes::TOOL_PORTMAP_BIND_FAILED))?;
                Ok(json!({ "rules": all }))
            }
            "portmap_poll_updates" => {
                let update = handle.take_portmap_update();
                Ok(json!({ "rules": update }))
            }
            other => Err(resolve_ui_error(
                codes::VALIDATION_INVALID_INPUT,
                ErrorPlatform::Android,
                &[],
                None,
                Some(format!("未知工具命令: {other}")),
            )),
        }
    }
}

pub fn decode_mouse_button(code: i32) -> Option<MouseButton> {
    match code {
        0 => Some(MouseButton::Left),
        1 => Some(MouseButton::Right),
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::X1),
        4 => Some(MouseButton::X2),
        _ => None,
    }
}
