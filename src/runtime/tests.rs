use super::session::build_ui_session_config;
use super::*;
use rc_client_core::auth_client::load_auth_session;
use rc_client_core::host_bridge::UiHostConfig;

#[test]
fn resolve_device_key_prefers_valid_override_and_falls_back_on_invalid() {
    let fallback = "fallback_pubkey_hex";
    assert_eq!(resolve_device_key(None, fallback), fallback);
    assert_eq!(resolve_device_key(Some(""), fallback), fallback);
    assert_eq!(resolve_device_key(Some("   \t\n"), fallback), fallback);
    assert_eq!(resolve_device_key(Some("bad key"), fallback), fallback);
    assert_eq!(resolve_device_key(Some("bad\nkey"), fallback), fallback);
    assert_eq!(
        resolve_device_key(Some(&"a".repeat(129)), fallback),
        fallback
    );
    let valid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    assert_eq!(resolve_device_key(Some(valid), fallback), valid);
    assert_eq!(
        resolve_device_key(Some(&format!("  {valid}  ")), fallback),
        valid
    );
}

#[test]
fn close_active_session_only_preserves_epoch() {
    let _guard = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _media_guard = crate::ndk_media::media_test_lock();
    struct Cleanup {
        prev_cfg_dir: Option<std::ffi::OsString>,
        prev_cands: Vec<CodecCandidate>,
        temp_dir: PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            set_explicit_debug_log_dir(None);
            match &self.prev_cfg_dir {
                Some(v) => std::env::set_var(ENV_CONFIG_DIR, v),
                None => std::env::remove_var(ENV_CONFIG_DIR),
            }
            set_codec_candidates(std::mem::take(&mut self.prev_cands));
            let _ = std::fs::remove_dir_all(&self.temp_dir);
        }
    }
    let temp_dir = std::env::temp_dir().join(format!(
        "rc-runtime-epoch-test-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::create_dir_all(&temp_dir);
    let _cleanup = Cleanup {
        prev_cfg_dir: std::env::var_os(ENV_CONFIG_DIR),
        prev_cands: crate::ndk_media::get_codec_candidates(),
        temp_dir: temp_dir.clone(),
    };
    let rt = init_runtime(
        temp_dir.clone(),
        "test-android".to_string(),
        None,
        Vec::new(),
    )
    .expect("init_runtime");
    let my_epoch = rt.session_epoch.fetch_add(1, Ordering::AcqRel) + 1;
    let target = rt.session.read().unwrap().disconnect_target();
    rt.close_active_session_only(false, target);
    assert_eq!(rt.session_epoch.load(Ordering::Acquire), my_epoch);

    rt.disconnect_session(false);
    assert_eq!(rt.session_epoch.load(Ordering::Acquire), my_epoch + 1);
}

#[test]
fn apply_and_persist_session_writes_auth_json_and_updates_memory() {
    let temp_dir = std::env::temp_dir().join(format!(
        "rc-runtime-auth-persist-test-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let certs_dir = temp_dir.join("certs");
    let auth_path = temp_dir.join("auth.json");
    let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).expect("cert_mgr"));
    let device_key = cert_mgr.device_pubkey_hex();
    let auth = AuthSessionManager::new(
        ServerConfig::default(),
        auth_path.clone(),
        Arc::clone(&cert_mgr),
    );
    let rt = AndroidRuntime {
        files_dir: temp_dir.clone(),
        device_name: Mutex::new("test-android".to_string()),
        device_key,
        auth_path: auth_path.clone(),
        auth,
        cert_mgr,
        signal: Mutex::new(None),
        signal_events: Arc::new(Mutex::new(VecDeque::new())),
        signal_snapshot: Arc::new(Mutex::new(ServerConfig::default().disabled_snapshot())),
        signal_dirty: Arc::new(AtomicBool::new(true)),
        last_reported_refresh: Mutex::new(String::new()),
        last_lan_device_id: Mutex::new(None),
        lan: RwLock::new(None),
        session: RwLock::new(SessionSlot::default()),
        last_session_running: AtomicBool::new(false),
        session_epoch: AtomicU64::new(0),
        host: Mutex::new(HostSlot::default()),
        last_host_running: AtomicBool::new(false),
        host_allow_remote_assist: AtomicBool::new(false),
        host_allow_assist_file_transfer: AtomicBool::new(true),
        upnp_enabled: AtomicBool::new(false),
    };

    let stored = StoredAuthSession {
        user_id: "user-123".to_string(),
        email: "user@example.com".to_string(),
        display_name: "Test".to_string(),
        role: "user".to_string(),
        must_change_password: false,
        access_token: "acc-token".to_string(),
        refresh_token: "ref-token".to_string(),
        access_expires_at_unix_sec: 1234567890,
        server_host: "example.com".to_string(),
        api_port: 21118,
    };

    rt.apply_and_persist_session(stored.clone());

    let disk = load_auth_session(&auth_path).expect("auth.json should exist on disk");
    assert_eq!(disk.user_id, stored.user_id);
    assert_eq!(disk.refresh_token, stored.refresh_token);
    let mem = rt
        .auth
        .current_session()
        .expect("in-memory session should be set");
    assert_eq!(mem.user_id, stored.user_id);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn proxy_config_validation_error_redacts_password_in_ui_error() {
    use rc_client_core::proxy::{ProxyMode, ProxyProtocol};

    let invalid = ProxyConfig {
        mode: ProxyMode::Manual,
        protocol: Some(ProxyProtocol::Socks5),
        host: String::new(),
        port: 1080,
        username: Some("alice".to_string()),
        password: Some("super-secret-password".to_string()),
    };
    let err = invalid.validate().unwrap_err();
    let ui_err = err.to_ui_error(ErrorPlatform::Android);
    let serialized = serde_json::to_string(&ui_err).unwrap();
    assert!(!serialized.contains("super-secret-password"));
}

#[test]
fn upnp_status_payload_reflects_disabled_and_unconnected_states() {
    let temp_dir = std::env::temp_dir().join(format!(
        "rc-android-upnp-test-{}",
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let cert_mgr = Arc::new(CertManager::load_or_init(temp_dir.join("certs")).unwrap());
    let auth_path = temp_dir.join("auth.json");
    let auth = AuthSessionManager::new(
        ServerConfig::default(),
        auth_path.clone(),
        Arc::clone(&cert_mgr),
    );
    let rt = AndroidRuntime {
        files_dir: temp_dir.clone(),
        device_name: Mutex::new("test-android".to_string()),
        device_key: "key".to_string(),
        auth_path,
        auth,
        cert_mgr,
        signal: Mutex::new(None),
        signal_events: Arc::new(Mutex::new(VecDeque::new())),
        signal_snapshot: Arc::new(Mutex::new(ServerConfig::default().disabled_snapshot())),
        signal_dirty: Arc::new(AtomicBool::new(true)),
        last_reported_refresh: Mutex::new(String::new()),
        last_lan_device_id: Mutex::new(None),
        lan: RwLock::new(None),
        session: RwLock::new(SessionSlot::default()),
        last_session_running: AtomicBool::new(false),
        session_epoch: AtomicU64::new(0),
        host: Mutex::new(HostSlot::default()),
        last_host_running: AtomicBool::new(false),
        host_allow_remote_assist: AtomicBool::new(false),
        host_allow_assist_file_transfer: AtomicBool::new(true),
        upnp_enabled: AtomicBool::new(false),
    };

    let off = rt.upnp_status_payload();
    assert_eq!(off["enabled"], json!(false));
    assert_eq!(off["status"]["state"], json!("disabled"));

    let on_unconnected = rt.set_upnp_enabled(true);
    assert_eq!(on_unconnected["enabled"], json!(true));
    assert_eq!(on_unconnected["status"]["state"], json!("unavailable"));
    assert!(!on_unconnected["status"]["reason"]
        .as_str()
        .unwrap_or("")
        .is_empty());

    let off_again = rt.set_upnp_enabled(false);
    assert_eq!(off_again["enabled"], json!(false));
    assert_eq!(off_again["status"]["state"], json!("disabled"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn resolve_connection_mode_and_relay_maps_modes_and_skips_lan_for_relay() {
    assert_eq!(
        resolve_connection_mode_and_relay(Some("auto"), false),
        (ConnectionMode::Auto, false)
    );
    assert_eq!(
        resolve_connection_mode_and_relay(Some("p2p_only"), false),
        (ConnectionMode::P2pOnly, false)
    );
    assert_eq!(
        resolve_connection_mode_and_relay(Some("tcp_relay"), false),
        (ConnectionMode::TcpRelay, true)
    );
    assert_eq!(
        resolve_connection_mode_and_relay(None, true),
        (ConnectionMode::TcpRelay, true)
    );
    assert_eq!(
        resolve_connection_mode_and_relay(None, false),
        (ConnectionMode::Auto, false)
    );
}

pub(super) fn build_isolated_test_runtime(tag: &str) -> (AndroidRuntime, PathBuf) {
    let temp_dir = std::env::temp_dir().join(format!(
        "rc-android-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let cert_mgr = Arc::new(CertManager::load_or_init(temp_dir.join("certs")).unwrap());
    let auth_path = temp_dir.join("auth.json");
    let auth = AuthSessionManager::new(
        ServerConfig::default(),
        auth_path.clone(),
        Arc::clone(&cert_mgr),
    );
    let rt = AndroidRuntime {
        files_dir: temp_dir.clone(),
        device_name: Mutex::new("test-android".to_string()),
        device_key: "key".to_string(),
        auth_path,
        auth,
        cert_mgr,
        signal: Mutex::new(None),
        signal_events: Arc::new(Mutex::new(VecDeque::new())),
        signal_snapshot: Arc::new(Mutex::new(ServerConfig::default().disabled_snapshot())),
        signal_dirty: Arc::new(AtomicBool::new(true)),
        last_reported_refresh: Mutex::new(String::new()),
        last_lan_device_id: Mutex::new(None),
        lan: RwLock::new(None),
        session: RwLock::new(SessionSlot::default()),
        last_session_running: AtomicBool::new(false),
        session_epoch: AtomicU64::new(0),
        host: Mutex::new(HostSlot::default()),
        last_host_running: AtomicBool::new(false),
        host_allow_remote_assist: AtomicBool::new(false),
        host_allow_assist_file_transfer: AtomicBool::new(true),
        upnp_enabled: AtomicBool::new(false),
    };
    (rt, temp_dir)
}

#[test]
fn build_signal_client_options_enables_dynamic_lan_discovery_and_reflects_runtime_flags() {
    let (rt, temp_dir) = build_isolated_test_runtime("sig-opts");
    rt.host_allow_remote_assist.store(true, Ordering::Release);
    rt.last_host_running.store(true, Ordering::Release);
    rt.upnp_enabled.store(true, Ordering::Release);

    let opts = rt.build_signal_client_options(None, None);
    assert!(opts.dynamic_lan_discovery);
    assert!(opts.allow_remote_assist);
    assert_eq!(opts.allow_remote_control, Some(true));
    assert!(opts.upnp_enabled);
    assert_eq!(
        opts.device_pubkey.as_deref(),
        Some(rt.cert_mgr.device_pubkey_hex().as_str())
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn signal_lifecycle_syncs_host_signal_client_without_deadlock() {
    let _guard = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _queue_guard = crate::host_android::host_queue_test_lock();
    let (rt, temp_dir) = build_isolated_test_runtime("sig-lifecycle");
    let host = HostHandle::spawn(UiHostConfig::default()).expect("spawn local host handle");
    rt.host.lock().unwrap_or_else(|e| e.into_inner()).handle = Some(host);
    rt.last_host_running.store(true, Ordering::Release);

    let sig = Arc::new(SignalClientHandle::spawn_with_options(
        ServerConfig::default(),
        "test-android".to_string(),
        Vec::new(),
        rt.build_signal_client_options(None, None),
        |_| {},
    ));
    *rt.signal.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&sig));

    // Verify network change and full stop path release `self.signal` before locking `self.host`
    // and terminate cleanly without deadlocking.
    rt.sync_host_signal_client(Some(Arc::clone(&sig)));
    rt.on_network_changed();
    rt.stop_signal_and_session();

    assert!(rt
        .signal
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_none());
    assert!(rt
        .host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .handle
        .is_none());

    let _ = std::fs::remove_dir_all(&temp_dir);
}

fn build_ephemeral_loopback_tls() -> (String, Arc<rustls::ServerConfig>) {
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    const OID_EC_PUB: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
    const OID_P256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
    const OID_ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
    const OID_CN: &[u8] = &[0x55, 0x04, 0x03];

    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len() + 4);
        out.push(tag);
        if body.len() < 128 {
            out.push(body.len() as u8);
        } else if body.len() <= 0xFF {
            out.push(0x81);
            out.push(body.len() as u8);
        } else {
            out.push(0x82);
            out.push((body.len() >> 8) as u8);
            out.push((body.len() & 0xFF) as u8);
        }
        out.extend_from_slice(body);
        out
    }
    let seq = |b: &[u8]| tlv(0x30, b);
    let oid = |o: &[u8]| tlv(0x06, o);
    let bit_str = |b: &[u8]| {
        let mut v = Vec::with_capacity(b.len() + 1);
        v.push(0x00);
        v.extend_from_slice(b);
        tlv(0x03, &v)
    };
    let spki = |pub_bytes: &[u8]| {
        let alg = [oid(OID_EC_PUB), oid(OID_P256)].concat();
        seq(&[seq(&alg), bit_str(pub_bytes)].concat())
    };
    let cn_dn = |cn: &str| {
        let atv = [oid(OID_CN), tlv(0x0C, cn.as_bytes())].concat();
        seq(&tlv(0x31, &seq(&atv)))
    };
    let sign_cert = |ca_kp: &EcdsaKeyPair,
                     serial: u8,
                     issuer: &[u8],
                     subject: &[u8],
                     key: &[u8],
                     exts: &[u8]|
     -> Vec<u8> {
        let sig_alg = seq(&oid(OID_ECDSA_SHA256));
        let validity = seq(&[tlv(0x17, b"250101000000Z"), tlv(0x17, b"350101000000Z")].concat());
        let mut tbs_body = Vec::new();
        tbs_body.extend_from_slice(&tlv(0xA0, &tlv(0x02, &[0x02])));
        tbs_body.extend_from_slice(&tlv(0x02, &[serial]));
        tbs_body.extend_from_slice(&sig_alg);
        tbs_body.extend_from_slice(issuer);
        tbs_body.extend_from_slice(&validity);
        tbs_body.extend_from_slice(subject);
        tbs_body.extend_from_slice(key);
        tbs_body.extend_from_slice(exts);
        let tbs = seq(&tbs_body);
        let sig = ca_kp.sign(&SystemRandom::new(), &tbs).unwrap();
        seq(&[tbs, sig_alg, bit_str(sig.as_ref())].concat())
    };

    let rng = SystemRandom::new();
    let ca_pk8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let ca_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pk8.as_ref(), &rng).unwrap();
    let ca_dn = cn_dn("rc-android-test-ca");
    let ca_bc = [
        oid(&[0x55, 0x1D, 0x13]),
        tlv(0x01, &[0xFF]),
        tlv(0x04, &seq(&tlv(0x01, &[0xFF]))),
    ]
    .concat();
    let ca_ku = [
        oid(&[0x55, 0x1D, 0x0F]),
        tlv(0x01, &[0xFF]),
        tlv(0x04, &tlv(0x03, &[0x01, 0x86])),
    ]
    .concat();
    let ca_exts = tlv(0xA3, &seq(&[seq(&ca_bc), seq(&ca_ku)].concat()));
    let ca_der = sign_cert(
        &ca_kp,
        1,
        &ca_dn,
        &ca_dn,
        &spki(ca_kp.public_key().as_ref()),
        &ca_exts,
    );

    let srv_pk8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let srv_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, srv_pk8.as_ref(), &rng).unwrap();
    let srv_dn = cn_dn("127.0.0.1");
    let srv_bc = [oid(&[0x55, 0x1D, 0x13]), tlv(0x04, &seq(&[]))].concat();
    let srv_ku = [
        oid(&[0x55, 0x1D, 0x0F]),
        tlv(0x01, &[0xFF]),
        tlv(0x04, &tlv(0x03, &[0x05, 0xA0])),
    ]
    .concat();
    let srv_eku = [
        oid(&[0x55, 0x1D, 0x25]),
        tlv(
            0x04,
            &seq(&oid(&[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])),
        ),
    ]
    .concat();
    let srv_san = [
        oid(&[0x55, 0x1D, 0x11]),
        tlv(0x04, &seq(&tlv(0x87, &[127, 0, 0, 1]))),
    ]
    .concat();
    let srv_exts = tlv(
        0xA3,
        &seq(&[seq(&srv_bc), seq(&srv_ku), seq(&srv_eku), seq(&srv_san)].concat()),
    );
    let srv_der = sign_cert(
        &ca_kp,
        2,
        &ca_dn,
        &srv_dn,
        &spki(srv_kp.public_key().as_ref()),
        &srv_exts,
    );

    let b64 = B64.encode(&ca_der);
    let mut ca_pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        ca_pem.push_str(std::str::from_utf8(chunk).unwrap());
        ca_pem.push('\n');
    }
    ca_pem.push_str("-----END CERTIFICATE-----\n");

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(srv_der)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(srv_pk8.as_ref().to_vec())),
        )
        .unwrap();
    (ca_pem, Arc::new(tls_cfg))
}

#[test]
fn open_session_sends_explicit_takeover_after_busy_error() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let _guard = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _queue_guard = crate::host_android::host_queue_test_lock();

    fn read_frame<R: Read>(conn: &mut R) -> Value {
        let mut header = [0; 4];
        conn.read_exact(&mut header).unwrap();
        let len = u32::from_be_bytes(header) as usize;
        assert!(len <= 65536);
        let mut body = vec![0; len];
        conn.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn write_frame<W: Write>(conn: &mut W, frame: Value) {
        let body = serde_json::to_vec(&frame).unwrap();
        conn.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
        conn.write_all(&body).unwrap();
        conn.flush().unwrap();
    }

    let (ca_pem, tls_cfg) = build_ephemeral_loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let signal_port = listener.local_addr().unwrap().port();
    let (seen_tx, seen_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(8))).unwrap();
        let srv_conn = rustls::ServerConnection::new(tls_cfg).unwrap();
        let mut conn = rustls::StreamOwned::new(srv_conn, tcp);
        assert_eq!(read_frame(&mut conn)["type"], "register");
        write_frame(
            &mut conn,
            json!({
                "type": "registered",
                "device_id": "123456789",
                "formatted_id": "123 456 789",
                "relay_addr": "127.0.0.1:21117",
            }),
        );
        for _ in 0..2 {
            let request = loop {
                let frame = read_frame(&mut conn);
                if frame["type"] == "connect_request" {
                    break frame;
                }
            };
            assert_eq!(request["target_id"], "987654321");
            seen_tx.send(request["takeover"].clone()).unwrap();
            write_frame(
                &mut conn,
                json!({
                    "type": "error",
                    "code": "target_in_session",
                    "message": "目标设备正在被控制",
                }),
            );
        }
    });

    let (rt, temp_dir) = build_isolated_test_runtime("session-takeover");
    let signal = SignalClientHandle::spawn(
        ServerConfig {
            enabled: true,
            server_host: "127.0.0.1".into(),
            signal_port,
            use_https: true,
            ca_cert_pem: Some(ca_pem),
            ..ServerConfig::default()
        },
        "android-takeover-test".into(),
        Vec::new(),
    );
    *rt.signal.lock().unwrap() = Some(Arc::new(signal));

    let mut request = json!({ "target": "987654321", "watchOnly": false, "toolsOnly": true });
    for explicit in [false, true] {
        if explicit {
            request["takeover"] = json!(true);
        }
        let res = rt.open_session(serde_json::from_value(request.clone()).unwrap());
        let err = res.expect_err("mock target is occupied");
        assert_eq!(err.code, codes::SIGNAL_TARGET_IN_SESSION);
    }

    let flags: Vec<_> = seen_rx.into_iter().collect();
    server.join().unwrap();
    rt.stop_signal_and_session();
    let _ = std::fs::remove_dir_all(temp_dir);
    assert_eq!(flags, vec![json!(false), json!(true)]);
}

#[test]
fn resolve_initial_stream_params_defaults_to_host_mode_and_14m_60fps() {
    assert_eq!(
        resolve_initial_stream_params(0, 0, 0, 0),
        (0, 0, 60, 14_000_000)
    );
    assert_eq!(
        resolve_initial_stream_params(1512, 982, 120, 30_000_000),
        (1512, 982, 120, 30_000_000)
    );
}

#[test]
fn warm_hardware_caps_cache_exposes_hevc_and_av1_decode_while_supports_hevc_is_false() {
    use crate::ndk_media::CodecCandidate;
    use rc_client_core::codec_selector::HardwareCapsStore;
    use rc_encode::Codec;

    let _guard = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _media_guard = crate::ndk_media::media_test_lock();
    let prev_cands = crate::ndk_media::get_codec_candidates();
    let prev_pref = prefer_hardware_decode();
    set_prefer_hardware_decode(true);
    register_android_hooks();
    set_codec_candidates(vec![
        CodecCandidate {
            codec: "av1".to_string(),
            name: "c2.qti.av1.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
    ]);

    assert!(!rc_pipeline::platform_supports_hevc());

    let temp_dir = std::env::temp_dir().join(format!(
        "rc-android-hw-caps-{}",
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::env::set_var(ENV_CONFIG_DIR, &temp_dir);
    warm_hardware_caps_cache(&temp_dir);

    let disk_store = HardwareCapsStore::new_from_disk(
        default_hardware_caps_cache_path(),
        HardwareCapsCacheKey::current_default(),
    );
    let disk_entry = disk_store
        .cached_snapshot()
        .expect("disk hardware-caps-cache.json should be populated by warm_hardware_caps_cache");
    assert_eq!(
        disk_entry.encode_caps.len(),
        1,
        "enc={:?}",
        disk_entry.encode_caps
    );
    assert_eq!(disk_entry.encode_caps[0].codec, Codec::H264);
    assert!(
        disk_entry
            .decode_caps
            .iter()
            .any(|c| c.codec == Codec::Hevc && c.hardware),
        "expected Hevc hw decode cap at {:?}, got {:?}",
        default_hardware_caps_cache_path(),
        disk_entry.decode_caps
    );
    assert!(
        disk_entry
            .decode_caps
            .iter()
            .any(|c| c.codec == Codec::Av1 && c.hardware),
        "expected Av1 hw decode cap, got {:?}",
        disk_entry.decode_caps
    );

    let mut decode_codecs: Vec<Codec> = Vec::new();
    let mut encode_codecs: Vec<Codec> = Vec::new();
    for _ in 0..40 {
        decode_codecs = cached_or_platform_decode_caps(true)
            .into_iter()
            .map(|c| c.codec)
            .collect();
        encode_codecs = cached_or_platform_encode_caps(true)
            .into_iter()
            .map(|c| c.codec)
            .collect();
        if decode_codecs.contains(&Codec::Hevc)
            && decode_codecs.contains(&Codec::H264)
            && encode_codecs == vec![Codec::H264]
        {
            break;
        }
        let _ = trigger_default_hardware_caps_probe();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(decode_codecs.contains(&Codec::Hevc));
    assert!(decode_codecs.contains(&Codec::H264));
    assert_eq!(encode_codecs, vec![Codec::H264]);

    std::env::remove_var(ENV_CONFIG_DIR);
    set_prefer_hardware_decode(prev_pref);
    set_codec_candidates(prev_cands);
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn warm_hardware_caps_cache_refreshes_encode_caps_when_hw_hevc_encoder_is_present() {
    use crate::ndk_media::{get_codec_candidates, CodecCandidate};
    use rc_client_core::codec_selector::HardwareCapsStore;
    use rc_encode::Codec;

    let _guard = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _media_guard = crate::ndk_media::media_test_lock();
    let prev_cands = get_codec_candidates();
    let prev_pref = prefer_hardware_decode();
    set_prefer_hardware_decode(true);
    register_android_hooks();
    set_codec_candidates(vec![
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.encoder".to_string(),
            hardware: true,
            low_latency: false,
            max_width: 4096,
            max_height: 2176,
            encoder: true,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "av1".to_string(),
            name: "c2.qti.av1.encoder".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 3840,
            max_height: 2160,
            encoder: true,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
        CodecCandidate {
            codec: "h264".to_string(),
            name: "c2.qti.avc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        },
    ]);

    assert!(rc_pipeline::platform_supports_hevc());

    let temp_dir = std::env::temp_dir().join(format!(
        "rc-android-hw-enc-caps-{}",
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::env::set_var(ENV_CONFIG_DIR, &temp_dir);
    warm_hardware_caps_cache(&temp_dir);

    let disk_store = HardwareCapsStore::new_from_disk(
        default_hardware_caps_cache_path(),
        HardwareCapsCacheKey::current_default(),
    );
    let disk_entry = disk_store
        .cached_snapshot()
        .expect("disk hardware-caps-cache.json populated");
    assert!(disk_entry
        .encode_caps
        .iter()
        .any(|c| c.codec == Codec::Hevc && c.hardware));
    assert!(!disk_entry.encode_caps.iter().any(|c| c.codec == Codec::Av1));

    let mut encode_codecs: Vec<Codec> = Vec::new();
    let mut decode_codecs: Vec<Codec> = Vec::new();
    for _ in 0..40 {
        encode_codecs = cached_or_platform_encode_caps(true)
            .into_iter()
            .map(|c| c.codec)
            .collect();
        decode_codecs = cached_or_platform_decode_caps(true)
            .into_iter()
            .map(|c| c.codec)
            .collect();
        if encode_codecs.contains(&Codec::Hevc)
            && encode_codecs.contains(&Codec::H264)
            && !encode_codecs.contains(&Codec::Av1)
            && decode_codecs.contains(&Codec::Hevc)
            && decode_codecs.contains(&Codec::H264)
        {
            break;
        }
        let _ = trigger_default_hardware_caps_probe();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(encode_codecs.contains(&Codec::Hevc));
    assert!(encode_codecs.contains(&Codec::H264));
    assert!(!encode_codecs.contains(&Codec::Av1));
    assert!(decode_codecs.contains(&Codec::Hevc));
    assert!(decode_codecs.contains(&Codec::H264));

    std::env::remove_var(ENV_CONFIG_DIR);
    set_prefer_hardware_decode(prev_pref);
    set_codec_candidates(prev_cands);
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn open_session_config_keeps_prefer_hardware_true_when_software_decode_requested() {
    let _guard = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _media_guard = crate::ndk_media::media_test_lock();
    let prev = prefer_hardware_decode();
    set_prefer_hardware_decode(false);

    let req = OpenSessionRequest {
        target: "604928235".to_string(),
        password: None,
        watch_only: false,
        force_relay: false,
        takeover: false,
        encrypt_connection: false,
        audio_enabled: true,
        clipboard_enabled: true,
        width: 0,
        height: 0,
        fps: 60,
        bitrate_bps: 14_000_000,
        connection_mode: None,
        tools_only: false,
        still_refinement_enabled: None,
    };
    let cfg = build_ui_session_config(
        &req,
        SocketAddr::from(([0, 0, 0, 0], 0)),
        0,
        0,
        60,
        14_000_000,
        ConnectionMode::Auto,
        false,
        false,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        Some("604928235".to_string()),
        None,
        Some("test-android".to_string()),
    );
    assert!(cfg.prefer_hardware);
    assert!(!cfg.prefer_hardware_decode);
    assert!(
        cfg.encrypt_connection,
        "build_ui_session_config must enforce encrypt_connection = true"
    );

    set_prefer_hardware_decode(true);
    let hw_cfg = build_ui_session_config(
        &req,
        SocketAddr::from(([0, 0, 0, 0], 0)),
        0,
        0,
        60,
        14_000_000,
        ConnectionMode::Auto,
        false,
        false,
        None,
        None,
        None,
        None,
        Vec::new(),
        None,
        Some("604928235".to_string()),
        None,
        Some("test-android".to_string()),
    );
    assert!(hw_cfg.prefer_hardware);
    assert!(hw_cfg.prefer_hardware_decode);
    assert!(hw_cfg.encrypt_connection);

    set_prefer_hardware_decode(prev);
}

#[test]
fn open_session_rejects_raw_ip_target_with_validation_invalid_input() {
    let (rt, temp_dir) = build_isolated_test_runtime("reject-raw-ip");
    let req = OpenSessionRequest {
        target: "192.168.1.10:9901".to_string(),
        password: None,
        watch_only: false,
        force_relay: false,
        takeover: false,
        encrypt_connection: false,
        audio_enabled: true,
        clipboard_enabled: true,
        width: 0,
        height: 0,
        fps: 60,
        bitrate_bps: 14_000_000,
        connection_mode: None,
        tools_only: false,
        still_refinement_enabled: None,
    };
    let err = rt
        .open_session(req)
        .expect_err("raw ip:port target must be rejected");
    assert_eq!(err.code, codes::VALIDATION_INVALID_INPUT);
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn external_lan_peer_injection_and_multi_addr_lookup_roundtrip() {
    use rc_client_core::lan_discovery::{LanDiscoveryConfig, LanDiscoveryHandle};

    let (rt, temp_dir) = build_isolated_test_runtime("lan-ext");
    *rt.lan.write().unwrap_or_else(|e| e.into_inner()) =
        Some(LanDiscoveryHandle::spawn_with_config(
            100,
            "AndroidTest".to_string(),
            LanDiscoveryConfig::passive_only(),
        ));
    assert!(rt.upsert_external_lan_peer_json(
        r#"{"instance_id": 4242, "name": "Studio Mac", "addrs": ["192.168.1.30:9901", "10.0.0.30:9905"], "requires_password": true, "device_id": "604928235"}"#,
    ));
    let addrs: Vec<String> =
        serde_json::from_str(&rt.lookup_lan_addrs_json("604 928 235")).unwrap();
    assert_eq!(addrs, vec!["10.0.0.30:9905", "192.168.1.30:9901"]);

    let peers: Vec<Value> = serde_json::from_str(&rt.lan_peers_json()).unwrap();
    assert!(peers.iter().any(|p| p["instance_id"] == 4242));

    rt.remove_external_lan_peer(4242);
    let after: Vec<String> = serde_json::from_str(&rt.lookup_lan_addrs_json("604928235")).unwrap();
    assert!(after.is_empty());

    // Verify signed negative JVM Long (high-bit u64), camelCase aliases, and null addrs.
    let high_bit_id: u64 = 0xf001_0002_0003_0004;
    let signed_id: i64 = high_bit_id as i64;
    let signed_json = format!(
        r#"{{"instanceId": {signed_id}, "name": "SignedLongPeer", "addr": "192.168.1.44:9901", "addrs": null, "requiresPassword": true, "deviceId": "111222333"}}"#
    );
    assert!(rt.upsert_external_lan_peer_json(&signed_json));
    let addrs_signed: Vec<String> =
        serde_json::from_str(&rt.lookup_lan_addrs_json("111222333")).unwrap();
    assert_eq!(addrs_signed, vec!["192.168.1.44:9901"]);
    // Bit-preserving removal via jlong as u64.
    rt.remove_external_lan_peer(signed_id as u64);
    let after_signed: Vec<String> =
        serde_json::from_str(&rt.lookup_lan_addrs_json("111222333")).unwrap();
    assert!(after_signed.is_empty());

    // Verify 16-hex string instanceId support.
    assert!(rt.upsert_external_lan_peer_json(
        r#"{"instanceId": "f001000200030005", "name": "HexPeer", "addr": "192.168.1.45:9901", "deviceId": "222333444"}"#,
    ));
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&rt.lookup_lan_addrs_json("222333444")).unwrap(),
        vec!["192.168.1.45:9901"]
    );
    rt.remove_external_lan_peer(0xf001_0002_0003_0005);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn window_command_ids_reject_zero_overflow_and_non_integers() {
    use super::session::parse_window_id;
    assert_eq!(parse_window_id(&serde_json::json!(42)), Ok(42));
    assert_eq!(parse_window_id(&serde_json::json!(u32::MAX)), Ok(u32::MAX));
    assert!(parse_window_id(&serde_json::json!(0)).is_err());
    assert!(parse_window_id(&serde_json::json!(u64::from(u32::MAX) + 1)).is_err());
    assert!(parse_window_id(&serde_json::json!(-1)).is_err());
    assert!(parse_window_id(&serde_json::json!("42")).is_err());
    assert!(parse_window_id(&serde_json::Value::Null).is_err());
}

#[test]
fn privacy_after_unlock_rejects_explicit_invalid_values() {
    use super::session::parse_privacy_after_unlock;
    assert_eq!(parse_privacy_after_unlock(None), Ok(None));
    assert_eq!(
        parse_privacy_after_unlock(Some(&serde_json::Value::Null)),
        Ok(None)
    );
    let ok = parse_privacy_after_unlock(Some(
        &serde_json::json!({"mode": "privacy", "preset": "preset-2"}),
    ))
    .unwrap()
    .unwrap();
    assert_eq!(ok.mode, "privacy");
    assert_eq!(ok.preset, "preset-2");
    assert!(parse_privacy_after_unlock(Some(&serde_json::json!("privacy"))).is_err());
    assert!(parse_privacy_after_unlock(Some(&serde_json::json!({"preset": "preset-1"}))).is_err());
}

#[test]
fn only_controller_window_messages_are_forwarded() {
    use super::session::is_controller_window_msg;
    use rc_client_core::display_ctrl::DisplayControlMsg;
    assert!(is_controller_window_msg(
        &DisplayControlMsg::WindowListAppsReq
    ));
    assert!(is_controller_window_msg(
        &DisplayControlMsg::WindowFocusReq { window_id: 7 }
    ));
    assert!(!is_controller_window_msg(
        &DisplayControlMsg::WindowListAppsResp { apps: vec![] }
    ));
    assert!(!is_controller_window_msg(&DisplayControlMsg::ListDisplays));
}

#[test]
fn recheck_explicit_unknown_privacy_mode_must_be_rejected() {
    use super::session::parse_privacy_after_unlock;
    for mode in ["privacy", "black"] {
        let raw = serde_json::json!({"mode": mode});
        assert_eq!(
            parse_privacy_after_unlock(Some(&raw))
                .unwrap()
                .unwrap()
                .mode,
            mode
        );
    }
    let raw = serde_json::json!({"mode": "typo"});
    let parsed = parse_privacy_after_unlock(Some(&raw));
    assert!(parsed.is_err(), "unsupported mode accepted: {parsed:?}");
    for bad in [
        serde_json::json!({"mode": ""}),
        serde_json::json!({"mode": null}),
        serde_json::json!({"mode": 1}),
        serde_json::json!({}),
        serde_json::json!([]),
        serde_json::json!(true),
    ] {
        assert!(
            parse_privacy_after_unlock(Some(&bad)).is_err(),
            "accepted {bad}"
        );
    }
}

#[test]
fn only_window_and_unlock_commands_report_errors_to_kotlin() {
    for kind in [
        "window_ctrl",
        "window_text",
        "window_cancel_file_drop",
        "desktop_unlock",
        "verify_system_password",
    ] {
        assert!(crate::reports_command_errors(kind), "{kind}");
    }
    for kind in [
        "set_watch_only",
        "terminal_unlock",
        "request_idr",
        "cancel_desktop_unlock",
        "",
    ] {
        assert!(!crate::reports_command_errors(kind), "{kind}");
    }
}

#[test]
fn idle_runtime_peer_supports_password_verify_is_false_and_unlock_commands_fail_without_session() {
    let (rt, temp_dir) = build_isolated_test_runtime("idle-unlock-bridge");

    assert!(!rt.peer_supports_password_verify());

    let mut verify_cmd = serde_json::json!({
        "type": "verify_system_password",
        "password": "hunter2-secret",
        "username": "alice",
    });
    let verify_err = rt
        .send_command(&mut verify_cmd)
        .expect_err("verify_system_password without active session must fail");
    assert_eq!(verify_err, "当前无活动会话");
    assert_eq!(
        crate::map_session_command_jni_error("verify_system_password", Err(verify_err)),
        Some((
            rc_client_core::ui_error::codes::SESSION_NOT_FOUND,
            "当前无活动会话".to_string()
        ))
    );

    let mut cancel_cmd = serde_json::json!({ "type": "cancel_desktop_unlock" });
    let cancel_err = rt
        .send_command(&mut cancel_cmd)
        .expect_err("cancel_desktop_unlock without active session returns internal err");
    assert_eq!(cancel_err, "当前无活动会话");
    assert_eq!(
        crate::map_session_command_jni_error("cancel_desktop_unlock", Err(cancel_err)),
        None
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn window_command_errors_never_echo_payloads() {
    use super::session::{parse_privacy_after_unlock, parse_window_id};
    let id_err = parse_window_id(&serde_json::json!("secret-window-42")).unwrap_err();
    assert!(!id_err.contains("secret"));
    let privacy_err =
        parse_privacy_after_unlock(Some(&serde_json::json!({"mode": "hunter2"}))).unwrap_err();
    assert!(!privacy_err.contains("hunter2"));
}

#[test]
fn build_ui_session_config_still_refinement_follows_30m_threshold_and_explicit_override() {
    let make_cfg = |req: &OpenSessionRequest, init_bps: u32| {
        build_ui_session_config(
            req,
            SocketAddr::from(([0, 0, 0, 0], 0)),
            0,
            0,
            60,
            init_bps,
            ConnectionMode::Auto,
            false,
            false,
            None,
            None,
            None,
            None,
            Vec::new(),
            None,
            Some("604928235".to_string()),
            None,
            Some("test-android".to_string()),
        )
    };

    // Omitted field follows 30 Mbps boundary (< 30M => true, >= 30M => false).
    let req_default: OpenSessionRequest =
        serde_json::from_str(r#"{"target":"604928235","watchOnly":false}"#).unwrap();
    assert!(req_default.still_refinement_enabled.is_none());
    assert!(make_cfg(&req_default, 29_999_999).still_refinement_enabled);
    assert!(!make_cfg(&req_default, 30_000_000).still_refinement_enabled);
    assert!(!make_cfg(&req_default, 60_000_000).still_refinement_enabled);

    // Explicit override always wins regardless of bitrate.
    let req_on: OpenSessionRequest = serde_json::from_str(
        r#"{"target":"604928235","watchOnly":false,"stillRefinementEnabled":true}"#,
    )
    .unwrap();
    assert!(make_cfg(&req_on, 30_000_000).still_refinement_enabled);

    let req_off: OpenSessionRequest = serde_json::from_str(
        r#"{"target":"604928235","watchOnly":false,"stillRefinementEnabled":false}"#,
    )
    .unwrap();
    assert!(!make_cfg(&req_off, 14_000_000).still_refinement_enabled);
}
