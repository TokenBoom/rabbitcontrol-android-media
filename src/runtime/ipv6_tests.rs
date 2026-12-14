use std::collections::VecDeque;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rc_client_core::auth_client::AuthSessionManager;
use rc_client_core::cert_manager::CertManager;
use rc_client_core::host_bridge::{default_host_listen_addr, format_display_addr};
use rc_client_core::lan_discovery::{LanDiscoveryConfig, LanDiscoveryHandle};
use rc_client_core::net_iface::{
    discover_interfaces, rank_candidate_ips, rank_candidate_ula_ipv6s, InterfaceKind,
};
use rc_client_core::server_config::ServerConfig;

use super::{
    collect_signal_lan_addrs, normalize_external_lan_addr, AndroidRuntime, HostSlot, SessionSlot,
    StartHostRequest, GLOBAL_TEST_LOCK,
};
use crate::platform_android::{
    clear_network_interfaces_snapshot, parse_network_interfaces_json,
    set_network_interfaces_snapshot_json,
};

struct ClearIfacesGuard;

impl Drop for ClearIfacesGuard {
    fn drop(&mut self) {
        clear_network_interfaces_snapshot();
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_isolated_ipv6_runtime(tag: &str) -> (AndroidRuntime, PathBuf) {
    let temp_dir = std::env::temp_dir().join(format!(
        "rc-android-ipv6-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");
    let cert_mgr = Arc::new(CertManager::load_or_init(temp_dir.join("certs")).expect("cert_mgr"));
    let device_key = cert_mgr.device_pubkey_hex();
    let auth_path = temp_dir.join("auth.json");
    let auth = AuthSessionManager::new(
        ServerConfig::default(),
        auth_path.clone(),
        Arc::clone(&cert_mgr),
    );
    let rt = AndroidRuntime {
        files_dir: temp_dir.clone(),
        device_name: Mutex::new("android-ipv6-test".to_string()),
        device_key,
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
fn network_interface_snapshot_preserves_ula_gua_and_optional_ula_fields() {
    let _global = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _clear = ClearIfacesGuard;

    // 1) Mixed `globalIpv6s` (GUA + ULA + brackets + leading `/` + `%zone` + `/64` + link-local/mapped),
    //    separate `"ulaIpv6s"`, absent `globalIpv6s`, `globalIpv6s: null`, and dual `"ulaIpv6s"` + `"ula_ipv6s"`.
    let payload = r#"[
        {
            "name": "wlan0",
            "index": 11,
            "ipv4s": ["/192.168.88.10/24"],
            "globalIpv6s": [
                "/240e:1234::10/64",
                "[fd00:1234::10%wlan0]/64",
                "fe80::1%wlan0",
                "::ffff:192.168.88.10"
            ],
            "ulaIpv6s": ["fc00:abcd::20", 42, null],
            "ula_ipv6s": ["[fd11:2233::30]"],
            "kindHint": "physical"
        },
        {
            "name": "eth0",
            "index": 12,
            "globalIpv6s": null,
            "ulaIpv6s": ["fd22:3344::40/64"],
            "kindHint": "physical"
        },
        {
            "name": "tun0",
            "index": 13,
            "ulaIpv6s": ["fd33:4455::50"],
            "kindHint": "overlay_vpn"
        },
        {
            "name": "tun1",
            "index": 14,
            "ipv4s": ["198.18.0.2"],
            "globalIpv6s": ["fd99:8877::60"],
            "kindHint": "physical"
        }
    ]"#;
    let count = set_network_interfaces_snapshot_json(payload).expect("valid dual-stack json");
    assert_eq!(count, 4);

    let snap = discover_interfaces();
    assert_eq!(snap.interfaces.len(), 4);

    let wlan0 = &snap.interfaces[0];
    assert_eq!(wlan0.name, "wlan0");
    assert_eq!(wlan0.kind, InterfaceKind::Physical);
    assert_eq!(
        wlan0.global_ipv6s,
        vec!["240e:1234::10".parse::<Ipv6Addr>().unwrap()]
    );
    assert_eq!(
        wlan0.ula_ipv6s,
        vec![
            "fd00:1234::10".parse::<Ipv6Addr>().unwrap(),
            "fc00:abcd::20".parse::<Ipv6Addr>().unwrap(),
            "fd11:2233::30".parse::<Ipv6Addr>().unwrap(),
        ]
    );
    assert_eq!(
        wlan0.to_local_interface().ipv6,
        Some("240e:1234::10".parse::<Ipv6Addr>().unwrap())
    );

    // Pure ULA interface must keep ULA in `ula_ipv6s` and never leak ULA into WAN `to_local_interface().ipv6`.
    let eth0 = &snap.interfaces[1];
    assert_eq!(eth0.name, "eth0");
    assert!(eth0.global_ipv6s.is_empty());
    assert_eq!(
        eth0.ula_ipv6s,
        vec!["fd22:3344::40".parse::<Ipv6Addr>().unwrap()]
    );
    assert_eq!(eth0.to_local_interface().ipv6, None);

    let tun0 = &snap.interfaces[2];
    assert_eq!(tun0.kind, InterfaceKind::OverlayVpn);
    assert_eq!(
        tun0.ula_ipv6s,
        vec!["fd33:4455::50".parse::<Ipv6Addr>().unwrap()]
    );

    // ProxyFakeTun (198.18.0.2) must be excluded from candidate rankings.
    assert_eq!(snap.interfaces[3].kind, InterfaceKind::ProxyFakeTun);
    let (ranked_v4, ranked_gua) = rank_candidate_ips(&snap, &[], &[]);
    assert_eq!(
        ranked_v4,
        vec!["192.168.88.10".parse::<Ipv4Addr>().unwrap()]
    );
    assert_eq!(
        ranked_gua,
        vec!["240e:1234::10".parse::<Ipv6Addr>().unwrap()]
    );
    let ranked_ula = rank_candidate_ula_ipv6s(&snap, &[]);
    assert_eq!(
        ranked_ula,
        vec![
            "fd00:1234::10".parse::<Ipv6Addr>().unwrap(),
            "fc00:abcd::20".parse::<Ipv6Addr>().unwrap(),
            "fd11:2233::30".parse::<Ipv6Addr>().unwrap(),
            "fd22:3344::40".parse::<Ipv6Addr>().unwrap(),
            "fd33:4455::50".parse::<Ipv6Addr>().unwrap(),
        ]
    );

    // Environment-independent assertions on `collect_signal_lan_addrs(&[])` (OS route probes may add host IPs).
    let signal_addrs = collect_signal_lan_addrs(&[]);
    let unique: std::collections::HashSet<&String> = signal_addrs.iter().collect();
    assert_eq!(
        unique.len(),
        signal_addrs.len(),
        "signal LAN addrs must be deduplicated"
    );
    let pos_v4 = signal_addrs
        .iter()
        .position(|a| a == "192.168.88.10")
        .expect("injected IPv4 present");
    let pos_gua = signal_addrs
        .iter()
        .position(|a| a == "240e:1234::10")
        .expect("injected GUA IPv6 present");
    let pos_ula = signal_addrs
        .iter()
        .position(|a| a == "fd00:1234::10")
        .expect("injected ULA IPv6 present");
    assert!(pos_v4 < pos_gua && pos_gua < pos_ula);
    assert!(signal_addrs.iter().any(|a| a == "fc00:abcd::20"));
    assert!(signal_addrs.iter().any(|a| a == "fd22:3344::40"));
    assert!(!signal_addrs.iter().any(|a| a.starts_with("fe80:")));
    assert!(!signal_addrs.iter().any(|a| a.contains("::ffff:")));
    assert!(!signal_addrs.iter().any(|a| a == "198.18.0.2"));
    assert!(!signal_addrs.iter().any(|a| a == "fd99:8877::60"));

    // Invalid schema (`globalIpv6s: 123`) must NOT be overwritten and must fail cleanly.
    let bad_schema = r#"[{"name":"wlan0","globalIpv6s":123,"ulaIpv6s":["fd00::1"]}]"#;
    assert!(parse_network_interfaces_json(bad_schema).is_err());
    assert!(parse_network_interfaces_json("not-json").is_err());
    assert!(parse_network_interfaces_json("{}").is_err());
}

#[test]
fn normalize_external_lan_addr_and_peer_lookup_handle_ipv6_ula_zones_and_reject_malformed() {
    // Standard endpoints & IPv4-mapped canonicalization.
    assert_eq!(
        normalize_external_lan_addr("192.168.1.30:9901", None).as_deref(),
        Some("192.168.1.30:9901")
    );
    assert_eq!(
        normalize_external_lan_addr("/192.168.1.30:9901", None).as_deref(),
        Some("192.168.1.30:9901")
    );
    assert_eq!(
        normalize_external_lan_addr("[240e:1234::5]:9901", None).as_deref(),
        Some("[240e:1234::5]:9901")
    );
    assert_eq!(
        normalize_external_lan_addr("/[fd00::1%wlan0]:9905", None).as_deref(),
        Some("[fd00::1]:9905")
    );
    assert_eq!(
        normalize_external_lan_addr("[::ffff:192.168.1.5]:9901", None).as_deref(),
        Some("192.168.1.5:9901")
    );
    assert_eq!(
        normalize_external_lan_addr("[::ffff:192.168.1.5%wlan0]:9901", None).as_deref(),
        Some("192.168.1.5:9901")
    );

    // Explicit valid port overrides fallback_port; explicit port 0 fails immediately without fallback.
    assert_eq!(
        normalize_external_lan_addr("[fd00::1]:9905", Some(9901)).as_deref(),
        Some("[fd00::1]:9905")
    );
    assert_eq!(
        normalize_external_lan_addr("192.168.1.5:0", Some(9901)),
        None
    );
    assert_eq!(normalize_external_lan_addr("[fd00::1]:0", Some(9901)), None);
    assert_eq!(
        normalize_external_lan_addr("[fd00::1%wlan0]:0", Some(9901)),
        None
    );

    // Bare / bracketed IPs with fallback_port vs without fallback_port.
    assert_eq!(normalize_external_lan_addr("fd00::1", None), None);
    assert_eq!(normalize_external_lan_addr("[fd00::1]", None), None);
    assert_eq!(normalize_external_lan_addr("fd00::1:9901", None), None);
    assert_eq!(
        normalize_external_lan_addr("fd00::1", Some(9901)).as_deref(),
        Some("[fd00::1]:9901")
    );
    assert_eq!(
        normalize_external_lan_addr("[240e:1234::5]", Some(9901)).as_deref(),
        Some("[240e:1234::5]:9901")
    );
    assert_eq!(
        normalize_external_lan_addr("/fd00::2%wlan0", Some(9901)).as_deref(),
        Some("[fd00::2]:9901")
    );
    assert_eq!(
        normalize_external_lan_addr("192.168.1.30", Some(9901)).as_deref(),
        Some("192.168.1.30:9901")
    );

    // Strict rejections: bracketed IPv4, IPv4 %zone, malformed %zone, signed/leading-zero ports, unmatched brackets.
    for invalid in [
        "[192.168.1.5]",
        "[192.168.1.5]:9901",
        "[192.168.1.5%eth0]",
        "192.168.1.5%wlan0",
        "[fd00::1%]:9901",
        "fd00::1%",
        "[fd00::1%a%b]:9901",
        "[fd00::1%a b]:9901",
        "fd00::1%wlan0:9902",
        "fd00::1%wlan0:0",
        "fd00::1%wlan0/64",
        "[fd00::1%wlan0/64]:9901",
        "[fd00::1]:+9901",
        "[fd00::1%wlan0]:+9901",
        "[fd00::1]:-1",
        "[fd00::1%wlan0]:70000",
        "[fd00::1",
        "fd00::1]",
    ] {
        assert_eq!(
            normalize_external_lan_addr(invalid, Some(9901)),
            None,
            "expected rejection for {invalid:?}"
        );
    }

    // End-to-end external LAN peer injection & ranked lookup (IPv4 > GUA > ULA, fe80:: filtered).
    let (rt, temp_dir) = build_isolated_ipv6_runtime("lan-peer");
    let _temp_guard = TempDirGuard(temp_dir);
    *rt.lan.write().unwrap_or_else(|e| e.into_inner()) =
        Some(LanDiscoveryHandle::spawn_with_config(
            200,
            "AndroidIpv6Test".to_string(),
            LanDiscoveryConfig::passive_only(),
        ));

    assert!(rt.upsert_external_lan_peer_json(
        r#"{
            "instanceId": 7701,
            "name": "DualStackMac",
            "port": "9901",
            "addrs": [
                "fe80::1%wlan0",
                "fd00:abcd::1%wlan0",
                "[240e:1234::5]",
                "192.168.1.50",
                "[fd00:abcd::2]:9905"
            ],
            "deviceId": "777888999"
        }"#,
    ));
    let ranked: Vec<String> = serde_json::from_str(&rt.lookup_lan_addrs_json("777888999")).unwrap();
    assert_eq!(
        ranked,
        vec![
            "192.168.1.50:9901",
            "[240e:1234::5]:9901",
            "[fd00:abcd::1]:9901",
            "[fd00:abcd::2]:9905",
        ]
    );
    rt.remove_external_lan_peer(7701);

    // Invalid explicit port (`0`, `-1`, `70000`, `9901.5`, `"bad"`) with only bare IPv6 must NOT fabricate a port.
    for bad_port in ["0", "-1", "70000", "9901.5", "\"bad\"", "null"] {
        let payload = format!(
            r#"{{"instanceId": 7702, "name": "NoPort", "port": {bad_port}, "addrs": ["fd00::9"], "deviceId": "888999000"}}"#
        );
        assert!(
            !rt.upsert_external_lan_peer_json(&payload),
            "bare IPv6 without valid port ({bad_port}) must not upsert"
        );
    }

    // Inferred port from sibling explicit SocketAddr (`addr`) fills bare IPv6 in `addrs`.
    assert!(rt.upsert_external_lan_peer_json(
        r#"{
            "instanceId": 7703,
            "name": "InferredPortMac",
            "addr": "192.168.1.60:9907",
            "addrs": ["fd00::7", "[240e::8]:9909", "192.168.1.61:0"],
            "deviceId": "999000111"
        }"#,
    ));
    let inferred: Vec<String> =
        serde_json::from_str(&rt.lookup_lan_addrs_json("999000111")).unwrap();
    assert_eq!(
        inferred,
        vec!["192.168.1.60:9907", "[240e::8]:9909", "[fd00::7]:9907",]
    );
    rt.remove_external_lan_peer(7703);
}

#[test]
fn host_default_listen_addr_and_display_formatting_are_dual_stack() {
    let _global = GLOBAL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _host_q = crate::host_android::host_queue_test_lock();

    let default_addr = default_host_listen_addr();
    assert_eq!(default_addr, SocketAddr::from(([0u16; 8], 9901)));

    // Environment-independent invariants for `[::]:9901`.
    let formatted_unspecified = format_display_addr(default_addr);
    let parsed_unspec: SocketAddr = formatted_unspecified
        .parse()
        .expect("display addr for [::]:9901 must be a valid SocketAddr");
    assert_eq!(parsed_unspec.port(), 9901);
    assert!(!parsed_unspec.ip().is_unspecified());

    // Concrete IPv6 (ULA + GUA) and IPv4-mapped canonical formatting.
    assert_eq!(
        format_display_addr("[fd00::1]:9901".parse().unwrap()),
        "[fd00::1]:9901"
    );
    assert_eq!(
        format_display_addr("[240e:1234::5]:9901".parse().unwrap()),
        "[240e:1234::5]:9901"
    );
    assert_eq!(
        format_display_addr("[::ffff:192.168.1.10]:9901".parse().unwrap()),
        "192.168.1.10:9901"
    );

    // End-to-end `start_host` returns dual-stack `listenAddr` and formatted `displayAddr`.
    let (rt, temp_dir) = build_isolated_ipv6_runtime("host-dualstack");
    struct HostCleanup {
        rt: AndroidRuntime,
        temp_dir: PathBuf,
    }
    impl Drop for HostCleanup {
        fn drop(&mut self) {
            self.rt.stop_host();
            clear_network_interfaces_snapshot();
            let _ = std::fs::remove_dir_all(&self.temp_dir);
        }
    }
    let cleanup = HostCleanup { rt, temp_dir };

    let res = cleanup
        .rt
        .start_host(StartHostRequest::default())
        .expect("start_host");
    assert_eq!(res["started"].as_bool(), Some(true));
    let listen_sock: SocketAddr = res["listenAddr"]
        .as_str()
        .expect("listenAddr")
        .parse()
        .expect("valid listenAddr");
    assert_eq!(listen_sock, default_host_listen_addr());
    let display_sock: SocketAddr = res["displayAddr"]
        .as_str()
        .expect("displayAddr")
        .parse()
        .expect("valid displayAddr");
    assert_eq!(display_sock.port(), listen_sock.port());
    assert!(!display_sock.ip().is_unspecified());
}
