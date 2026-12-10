use std::sync::atomic::Ordering;
use std::sync::Arc;

use rc_client_core::auth_client::AuthHttpClient;
use rc_client_core::cert_manager::RcOwnerTicketVerifier;
use rc_client_core::host_bridge::{
    default_host_listen_addr, format_display_addr, generate_temp_code, HostHandle, UiHostConfig,
};
use rc_client_core::ui_error::{
    classify_host_error, codes, resolve_ui_error, ErrorPlatform, UiError,
};
use rc_session::auth::OwnerTicketVerifier;
use serde_json::{json, Value};

use crate::host_android;

use super::{AndroidRuntime, HostSlot, StartHostRequest};

impl AndroidRuntime {
    /// Synchronizes LAN/mDNS advertising from the authoritative `HostSlot` while holding `self.host`.
    /// Lock ordering: `self.host` -> `self.lan.read()` (pure in-memory leaf lock; never calls back).
    fn sync_host_lan_locked(&self, slot: &mut HostSlot) {
        let target = slot
            .handle
            .as_ref()
            .filter(|h| h.is_running())
            .map(|h| (h.listen_addr().port(), slot.requires_password));
        slot.advertised_port = target.map(|(port, _)| port);
        if let Some(lan) = self.lan.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            lan.set_advertising(target);
        }
    }

    fn build_owner_verifier(&self) -> Option<Arc<dyn OwnerTicketVerifier>> {
        let mut cfg = self.auth.server_config();
        let pubkey_hex = match cfg.server_auth_pubkey_hex.clone() {
            Some(pk) if !pk.trim().is_empty() => pk,
            _ => {
                if !cfg.is_configured() {
                    return None;
                }
                let client = AuthHttpClient::new(
                    cfg.server_host.clone(),
                    cfg.api_port,
                    true,
                    cfg.ca_cert_pem.clone(),
                )
                .ok()?;
                let bundle = client.fetch_ca_bundle().ok()?;
                cfg.server_auth_pubkey_hex = Some(bundle.auth_pubkey_hex.clone());
                self.auth.update_server_config(cfg.clone());
                bundle.auth_pubkey_hex
            }
        };
        let user_id = self.auth.current_session()?.user_id;
        let did = self
            .signal_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .device_id
            .clone()
            .or(cfg.cached_device_id)?;
        RcOwnerTicketVerifier::new(&pubkey_hex, user_id, did)
            .ok()
            .map(|v| Arc::new(v) as Arc<dyn OwnerTicketVerifier>)
    }

    pub fn start_host(&self, req: StartHostRequest) -> Result<Value, UiError> {
        self.stop_host();

        // Bind `local_did` before `if let` so the `signal_snapshot` MutexGuard drops before blocking HTTPS I/O.
        let local_did = self
            .signal_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .device_id
            .clone();
        if let Some(local_did) = local_did {
            let _ = self.auth.ensure_device_cert(&local_did);
        }

        let mtls_config = self.build_mtls_bundle(None, None);
        let owner_verifier = self.build_owner_verifier();
        let owner_ready = owner_verifier.is_some();

        self.host_allow_remote_assist
            .store(req.allow_remote_assist, Ordering::Release);
        self.host_allow_assist_file_transfer
            .store(req.allow_assist_file_transfer, Ordering::Release);

        let custom_pw = req.password.filter(|p| !p.trim().is_empty());
        let (password, auto_rotate_password, require_approval) =
            match req.auth_mode.as_deref().unwrap_or("") {
                "approval_only" => (None, false, true),
                "fixed_password" => (custom_pw, false, req.require_approval),
                "temp_code" => (
                    custom_pw.or_else(|| {
                        if req.allow_remote_assist {
                            Some(generate_temp_code())
                        } else {
                            None
                        }
                    }),
                    req.auto_rotate_password.unwrap_or(req.allow_remote_assist),
                    req.require_approval,
                ),
                _ => {
                    let pw = custom_pw.or_else(|| {
                        if req.allow_remote_assist {
                            Some(generate_temp_code())
                        } else {
                            None
                        }
                    });
                    (
                        pw,
                        req.auto_rotate_password.unwrap_or(req.allow_remote_assist),
                        req.require_approval,
                    )
                }
            };

        let ui_cfg = UiHostConfig {
            listen_addr: default_host_listen_addr(),
            password: password.clone(),
            prefer_hardware: true,
            require_approval,
            auto_accept_with_password: true,
            auto_rotate_password,
            clipboard_enabled: true,
            audio_enabled: false,
            allow_remote_assist: req.allow_remote_assist,
            owner_verifier,
            mtls_config,
            accept_mtls_lan: true,
            forbid_passwordless_auto_approve: false,
            allow_assist_file_transfer: req.allow_assist_file_transfer,
            ..Default::default()
        };

        host_android::reset_host_queues();
        let handle = HostHandle::spawn(ui_cfg)
            .map_err(|msg| classify_host_error(&msg, ErrorPlatform::Android))?;
        let listen_socket = handle.listen_addr();
        let listen_addr = listen_socket.to_string();
        let display_addr = format_display_addr(listen_socket);
        self.sync_lan_device_id(self.current_device_id());
        // Atomically install the new host handle & synchronize LAN advertising under `self.host`,
        // then stop/drop any superseded handle outside ALL locks to prevent 3s lock stalls.
        let superseded = {
            let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
            let prev = slot.handle.replace(handle);
            slot.epoch = slot.epoch.wrapping_add(1);
            slot.requires_password = password.is_some();
            self.last_host_running.store(true, Ordering::Release);
            self.sync_host_lan_locked(&mut slot);
            prev
        };
        if let Some(mut old_handle) = superseded {
            old_handle.set_signal_client(None);
            old_handle.stop();
        }
        self.ensure_signal_started();
        let sig_opt = self
            .signal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(sig) = sig_opt.as_ref() {
            let _ = sig.set_allow_remote_control(true);
            let _ = sig.set_allow_remote_assist(req.allow_remote_assist);
        }
        self.sync_host_signal_client(sig_opt);

        Ok(json!({
            "started": true,
            "listenAddr": listen_addr,
            "displayAddr": display_addr,
            "password": password,
            "allowRemoteAssist": req.allow_remote_assist,
            "allowAssistFileTransfer": req.allow_assist_file_transfer,
            "ownerSelfControlReady": owner_ready,
        }))
    }

    pub fn stop_host(&self) {
        self.host_allow_remote_assist
            .store(false, Ordering::Release);
        // Remove handle & stop LAN/mDNS advertising atomically under `self.host` so concurrent
        // `host_command` cannot resurrect a zombie broadcast; stop/join handle outside lock.
        let old = {
            let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
            let prev = slot.handle.take();
            slot.epoch = slot.epoch.wrapping_add(1);
            slot.requires_password = false;
            slot.advertised_port = None;
            self.last_host_running.store(false, Ordering::Release);
            self.sync_host_lan_locked(&mut slot);
            prev
        };
        if let Some(sig) = self
            .signal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = sig.set_allow_remote_control(false);
            let _ = sig.set_allow_remote_assist(false);
        }
        if let Some(mut handle) = old {
            handle.set_signal_client(None);
            handle.stop();
        }
        host_android::reset_host_queues();
    }

    pub fn host_command(&self, cmd: &Value) -> Result<Value, UiError> {
        let kind = cmd["type"].as_str().unwrap_or("");
        match kind {
            "set_allow_remote_assist" => {
                let enabled = cmd["enabled"].as_bool().unwrap_or(false);
                self.host_allow_remote_assist
                    .store(enabled, Ordering::Release);
                if let Some(sig) = self
                    .signal
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    let _ = sig.set_allow_remote_assist(enabled);
                }
                let new_pw = if enabled {
                    Some(generate_temp_code())
                } else {
                    None
                };
                {
                    let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(host) = slot.handle.as_ref() {
                        host.set_password_mode(new_pw.clone(), enabled);
                        host.set_allow_remote_assist(enabled);
                        slot.requires_password = new_pw.is_some();
                        self.sync_host_lan_locked(&mut slot);
                    }
                }
                Ok(json!({
                    "ok": true,
                    "allowRemoteAssist": enabled,
                    "password": new_pw,
                }))
            }
            "set_allow_assist_file_transfer" => {
                let allowed = cmd["allowed"].as_bool().unwrap_or(true);
                self.host_allow_assist_file_transfer
                    .store(allowed, Ordering::Release);
                if let Some(host) = self
                    .host
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .handle
                    .as_ref()
                {
                    host.set_allow_assist_file_transfer(allowed);
                }
                Ok(json!({
                    "ok": true,
                    "allowAssistFileTransfer": allowed,
                }))
            }
            "respond_approval" => {
                let generation = cmd["generation"].as_u64().unwrap_or(0);
                let accepted = cmd["accepted"].as_bool().unwrap_or(false);
                let applied = self
                    .host
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .handle
                    .as_ref()
                    .is_some_and(|h| h.respond_approval(generation, accepted));
                Ok(json!({ "ok": applied }))
            }
            "disconnect_client" => {
                if let Some(host) = self
                    .host
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .handle
                    .as_ref()
                {
                    host.disconnect_client();
                }
                Ok(json!({ "ok": true }))
            }
            "rotate_password" => {
                let new_pw = generate_temp_code();
                {
                    let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(host) = slot.handle.as_ref() {
                        host.set_password_mode(Some(new_pw.clone()), true);
                        slot.requires_password = true;
                        self.sync_host_lan_locked(&mut slot);
                    }
                }
                Ok(json!({ "password": new_pw }))
            }
            "set_password_mode" => {
                let mode = cmd["mode"].as_str().unwrap_or("temp_code").trim();
                let custom = cmd["password"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                match mode {
                    "fixed_password" => {
                        let pw = custom.ok_or_else(|| {
                            resolve_ui_error(
                                codes::VALIDATION_INVALID_INPUT,
                                ErrorPlatform::Android,
                                &[],
                                None,
                                Some("固定密码不能为空".to_string()),
                            )
                        })?;
                        {
                            let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(host) = slot.handle.as_ref() {
                                host.set_password_mode(Some(pw.clone()), false);
                                slot.requires_password = true;
                                self.sync_host_lan_locked(&mut slot);
                            }
                        }
                        Ok(json!({
                            "ok": true,
                            "mode": "fixed_password",
                            "password": pw,
                        }))
                    }
                    "approval_only" => {
                        {
                            let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(host) = slot.handle.as_ref() {
                                host.set_password_mode(None, false);
                                slot.requires_password = false;
                                self.sync_host_lan_locked(&mut slot);
                            }
                        }
                        Ok(json!({
                            "ok": true,
                            "mode": "approval_only",
                            "password": Value::Null,
                        }))
                    }
                    _ => {
                        let pw = custom.unwrap_or_else(generate_temp_code);
                        {
                            let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(host) = slot.handle.as_ref() {
                                host.set_password_mode(Some(pw.clone()), true);
                                slot.requires_password = true;
                                self.sync_host_lan_locked(&mut slot);
                            }
                        }
                        Ok(json!({
                            "ok": true,
                            "mode": "temp_code",
                            "password": pw,
                        }))
                    }
                }
            }
            other => Err(resolve_ui_error(
                codes::VALIDATION_INVALID_INPUT,
                ErrorPlatform::Android,
                &[],
                None,
                Some(format!("未知被控端指令: {other}")),
            )),
        }
    }

    pub fn poll_host_events(&self) -> Option<Value> {
        self.pump_incoming_relay();
        let mut updates = Vec::new();
        let running;
        let prev_running;
        let stopped_epoch;
        let dead_handle;
        {
            let mut slot = self.host.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = slot.handle.as_ref() {
                while let Some(u) = handle.try_recv_update() {
                    if let Ok(v) = serde_json::to_value(&u) {
                        updates.push(v);
                    }
                }
                let alive = handle.is_running();
                if alive {
                    running = true;
                    let live_port = handle.listen_addr().port();
                    if slot.advertised_port != Some(live_port) {
                        self.sync_host_lan_locked(&mut slot);
                    }
                    dead_handle = None;
                    prev_running = self.last_host_running.swap(true, Ordering::AcqRel);
                    stopped_epoch = None;
                } else {
                    running = false;
                    dead_handle = slot.handle.take();
                    slot.epoch = slot.epoch.wrapping_add(1);
                    slot.requires_password = false;
                    slot.advertised_port = None;
                    self.sync_host_lan_locked(&mut slot);
                    prev_running = self.last_host_running.swap(false, Ordering::AcqRel);
                    stopped_epoch = Some(slot.epoch);
                }
            } else {
                running = false;
                dead_handle = None;
                prev_running = self.last_host_running.swap(false, Ordering::AcqRel);
                stopped_epoch = None;
            }
        }
        // Drop any dead handle outside `self.host` lock.
        drop(dead_handle);

        let encoder_cmds = host_android::drain_host_encoder_commands();
        let input_events = host_android::drain_host_input_events();
        if let Some(ep) = stopped_epoch {
            // Only clear remote-control flags on signal if no newer host started after `ep`.
            let still_stopped = self.host.lock().unwrap_or_else(|e| e.into_inner()).epoch == ep;
            if still_stopped {
                self.host_allow_remote_assist
                    .store(false, Ordering::Release);
                if let Some(sig) = self
                    .signal
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    let _ = sig.set_allow_remote_control(false);
                    let _ = sig.set_allow_remote_assist(false);
                }
            }
        }
        if prev_running == running
            && updates.is_empty()
            && encoder_cmds.is_empty()
            && input_events.is_empty()
        {
            return None;
        }
        Some(json!({
            "running": running,
            "updates": updates,
            "encoderCommands": encoder_cmds,
            "inputEvents": input_events,
        }))
    }
}
