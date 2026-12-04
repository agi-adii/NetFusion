use netfusion_lib::{
    bonding::client::BondingTunnelClient,
    db::Database,
    downloader::engine::DownloadEngine,
    logger::AppLogger,
    models::{AddDownloadRequest, DownloadPriority, DownloadStatus},
    network::{
        monitor::NetworkMonitor,
        wifi::{parse_netsh_wlan_interfaces, parse_netsh_wlan_networks},
        win_api::enumerate_windows_adapters,
    },
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn test_real_windows_adapter_enumeration_and_encrypted_vault() {
    let adapters = enumerate_windows_adapters();
    println!("Detected {} Windows network adapter(s):", adapters.len());
    for a in &adapters {
        println!(
            "  - [if_index={}] {} ({:?}) up={} ipv4={:?} link_bps={} rx={} tx={}",
            a.if_index, a.name, a.kind, a.is_up, a.ipv4, a.link_speed_bps, a.rx_octets, a.tx_octets
        );
    }
    assert!(
        !adapters.is_empty(),
        "Expected at least one Windows network adapter from GetAdaptersAddresses"
    );

    // Verify SQLite vault never stores PSK in plaintext
    let temp_dir = std::env::temp_dir().join(format!("netfusion_test_{}", uuid::Uuid::new_v4()));
    let db_file = temp_dir.join("vault_test.db");
    let db = Database::open(db_file.clone()).unwrap();
    let secret = "my-ultra-sensitive-bonding-secret-998877";
    db.store_bonding_psk(secret).unwrap();
    assert_eq!(db.load_bonding_psk(), secret);

    let raw_sqlite_bytes = std::fs::read(&db_file).unwrap();
    let raw_lossy = String::from_utf8_lossy(&raw_sqlite_bytes);
    assert!(
        !raw_lossy.contains(secret),
        "Security violation: plaintext secret must never appear in SQLite file"
    );
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_segmented_download_pause_resume_and_sha256_verification() {
    // 1. Spin up a real local HTTP/1.1 Range-capable file server serving a 3 MiB file
    let payload: Vec<u8> = (0..(3 * 1024 * 1024))
        .map(|i| ((i * 73 + 19) % 256) as u8)
        .collect();
    let mut sha = Sha256::new();
    sha.update(&payload);
    let expected_sha256 = hex::encode(sha.finalize());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload_srv = Arc::new(payload.clone());

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let data = payload_srv.clone();
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 4096];
                let n = stream.read(&mut req_buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let is_head = first_line.starts_with("HEAD ");
                let total = data.len();

                let mut range_opt: Option<(usize, usize)> = None;
                for line in req_str.lines() {
                    if line.to_ascii_lowercase().starts_with("range: bytes=") {
                        let spec = line[13..].trim();
                        if let Some((s, e)) = spec.split_once('-') {
                            let start = s.parse::<usize>().unwrap_or(0);
                            let end = if e.is_empty() {
                                total - 1
                            } else {
                                e.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                            };
                            if start <= end && start < total {
                                range_opt = Some((start, end));
                            }
                        }
                    }
                }

                if is_head {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                } else if let Some((start, end)) = range_opt {
                    let len = end - start + 1;
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    for chunk in data[start..=end].chunks(64 * 1024) {
                        if stream.write_all(chunk).await.is_err() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&data).await;
                }
                let _ = stream.shutdown().await;
            });
        }
    });

    // 2. Initialize Engine & start 6-segment parallel download
    let temp_dir = std::env::temp_dir().join(format!("netfusion_dl_{}", uuid::Uuid::new_v4()));
    let db = Arc::new(Database::open(temp_dir.join("dl.db")).unwrap());
    let logger = AppLogger::new(db.clone());
    let bonding = BondingTunnelClient::new(db.clone(), logger.clone());
    let monitor = NetworkMonitor::new(db.clone(), logger.clone(), bonding.clone());
    let engine = DownloadEngine::new(db.clone(), logger.clone(), monitor.clone(), bonding.clone());

    let url = format!("http://127.0.0.1:{port}/test_release.bin");
    let added = engine
        .add_download(AddDownloadRequest {
            url,
            file_name: Some("test_release.bin".into()),
            save_dir: Some(temp_dir.to_string_lossy().to_string()),
            priority: DownloadPriority::Critical,
            max_segments: Some(6),
            speed_limit_bps: None,
            scheduled_at_ms: None,
            expected_checksum: Some(expected_sha256.clone()),
            checksum_algorithm: Some("SHA256".into()),
            start_immediately: true,
        })
        .await
        .unwrap();

    // Pause briefly mid-flight once downloading starts, then resume!
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    engine.pause_download(&added.id).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    engine.resume_download(&added.id).await.unwrap();

    // Wait up to 12 seconds for completion
    let mut final_item = None;
    for _ in 0..120 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let list = engine.list_downloads().await;
        if let Some(it) = list.into_iter().find(|d| d.id == added.id) {
            if it.status == DownloadStatus::Completed || it.status == DownloadStatus::Failed {
                final_item = Some(it);
                break;
            }
        }
    }

    let completed = final_item.expect("Download should finish within timeout");
    assert_eq!(
        completed.status,
        DownloadStatus::Completed,
        "Download failed with: {:?}",
        completed.error_message
    );
    assert_eq!(completed.checksum_verified, Some(true));
    assert!(
        completed.elapsed_ms > 0,
        "Completed download must record positive elapsed_ms"
    );
    assert_eq!(
        completed.computed_checksum.as_deref(),
        Some(expected_sha256.as_str())
    );

    let disk_bytes = std::fs::read(&completed.target_path).unwrap();
    assert_eq!(disk_bytes.len(), payload.len());
    assert_eq!(disk_bytes, payload);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_multi_wifi_interface_and_network_scan_parser() {
    let sample_interfaces = r#"
There are 2 interfaces on the system:

    Name                   : Wi-Fi
    Description            : Intel(R) Wi-Fi 6E AX211 160MHz
    GUID                   : 11111111-2222-3333-4444-555555555555
    Physical address       : aa:bb:cc:dd:ee:01
    State                  : connected
    SSID                   : FiberRouter_5G
    BSSID                  : 10:20:30:40:50:60
    Network type           : Infrastructure
    Radio type             : 802.11ax
    Authentication         : WPA2-Personal
    Cipher                 : CCMP
    Connection mode        : Auto Connect
    Channel                : 36
    Receive rate (Mbps)    : 1201
    Transmit rate (Mbps)   : 1201
    Signal                 : 94%
    Profile                : FiberRouter_5G

    Name                   : Wi-Fi 2
    Description            : TP-Link Wireless USB Adapter
    GUID                   : 66666666-7777-8888-9999-000000000000
    Physical address       : aa:bb:cc:dd:ee:02
    State                  : connected
    SSID                   : MobileHotspot_2
    BSSID                  : 70:80:90:a0:b0:c0
    Network type           : Infrastructure
    Radio type             : 802.11ac
    Authentication         : WPA2-Personal
    Cipher                 : CCMP
    Connection mode        : Auto Connect
    Channel                : 149
    Receive rate (Mbps)    : 866.7
    Transmit rate (Mbps)   : 866.7
    Signal                 : 82%
    Profile                : MobileHotspot_2
"#;

    let parsed = parse_netsh_wlan_interfaces(sample_interfaces);
    assert_eq!(parsed.len(), 2);
    let w1 = parsed.get("wi-fi").unwrap();
    assert!(w1.connected);
    assert_eq!(w1.ssid.as_deref(), Some("FiberRouter_5G"));
    assert_eq!(w1.signal_pct, Some(94));
    assert_eq!(w1.radio_type.as_deref(), Some("802.11ax"));

    let w2 = parsed.get("wi-fi 2").unwrap();
    assert!(w2.connected);
    assert_eq!(w2.ssid.as_deref(), Some("MobileHotspot_2"));
    assert_eq!(w2.signal_pct, Some(82));
    assert_eq!(w2.radio_type.as_deref(), Some("802.11ac"));

    let sample_scan = r#"
Interface name : Wi-Fi 2
There are 2 networks currently visible.

SSID 1 : MobileHotspot_2
    Network type            : Infrastructure
    Authentication          : WPA2-Personal
    Encryption              : CCMP
    BSSID 1                 : 70:80:90:a0:b0:c0
         Signal             : 82%
         Radio type         : 802.11ac
         Channel            : 149

SSID 2 : BackupOfficeWiFi
    Network type            : Infrastructure
    Authentication          : WPA2-Personal
    Encryption              : CCMP
    BSSID 1                 : 12:34:56:78:9a:bc
         Signal             : 65%
         Radio type         : 802.11n
         Channel            : 6
"#;
    let mut saved = std::collections::HashSet::new();
    saved.insert("MobileHotspot_2".to_string());
    let networks = parse_netsh_wlan_networks(sample_scan, &saved, Some("MobileHotspot_2"));
    assert_eq!(networks.len(), 2);
    assert!(networks[0].connected);
    assert!(networks[0].has_saved_profile);
    assert_eq!(networks[0].signal_pct, 82);
    assert_eq!(networks[1].ssid, "BackupOfficeWiFi");
    assert_eq!(networks[1].signal_pct, 65);
}

#[tokio::test]
async fn test_sparse_200gb_file_allocation_and_high_offset_write_is_instant() {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let temp_dir =
        std::env::temp_dir().join(format!("netfusion_sparse_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let part_path = temp_dir.join("huge_archive_200gb.zip.nfdl");
    let two_hundred_gib: u64 = 200 * 1024 * 1024 * 1024;
    let high_offset: u64 = 199 * 1024 * 1024 * 1024;

    let started = std::time::Instant::now();
    let sparse_supported =
        netfusion_lib::downloader::engine::prepare_part_file(&part_path, Some(two_hundred_gib))
            .await
            .expect("200 GiB sparse part file preparation must succeed");

    assert!(
        sparse_supported,
        "Expected Windows NTFS temp directory to support FSCTL_SET_SPARSE"
    );

    let mut f = tokio::fs::OpenOptions::new()
        .write(true)
        .read(true)
        .open(&part_path)
        .await
        .unwrap();
    f.seek(std::io::SeekFrom::Start(high_offset)).await.unwrap();
    let sample = vec![0xABu8; 64 * 1024];
    f.write_all(&sample).await.unwrap();
    f.flush().await.unwrap();
    drop(f);

    let elapsed = started.elapsed();
    println!("200 GiB sparse init + write at 199 GiB completed in {:?}", elapsed);
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "Writing at 199 GiB offset took {:?} — NTFS sparse attribute failed to prevent zero-fill stall!",
        elapsed
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_single_connection_capped_server_like_dlproxy_completes_without_aborting() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Mimics signed file-hoster proxies (e.g. dlproxy.uk with k=1):
    // - Rejects HEAD requests with 403 Forbidden
    // - Allows only 1 active data stream at a time; concurrent connections get 429/403
    let payload: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 37 + 11) % 256) as u8)
        .collect();
    let mut sha = Sha256::new();
    sha.update(&payload);
    let expected_sha256 = hex::encode(sha.finalize());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload_srv = Arc::new(payload.clone());
    let active_streams = Arc::new(AtomicUsize::new(0));

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let data = payload_srv.clone();
            let active_ref = active_streams.clone();
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 4096];
                let n = stream.read(&mut req_buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                if first_line.starts_with("HEAD ") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }

                let total = data.len();
                let mut range_opt: Option<(usize, usize)> = None;
                for line in req_str.lines() {
                    if line.to_ascii_lowercase().starts_with("range: bytes=") {
                        let spec = line[13..].trim();
                        if let Some((s, e)) = spec.split_once('-') {
                            let start = s.parse::<usize>().unwrap_or(0);
                            let end = if e.is_empty() {
                                total - 1
                            } else {
                                e.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                            };
                            if start <= end && start < total {
                                range_opt = Some((start, end));
                            }
                        }
                    }
                }

                let is_tiny_probe = matches!(range_opt, Some((0, 0)));
                if !is_tiny_probe {
                    let prev = active_ref.fetch_add(1, Ordering::SeqCst);
                    if prev >= 1 {
                        active_ref.fetch_sub(1, Ordering::SeqCst);
                        let _ = stream
                            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                }

                if let Some((start, end)) = range_opt {
                    let len = end - start + 1;
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    for chunk in data[start..=end].chunks(32 * 1024) {
                        if stream.write_all(chunk).await.is_err() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(8)).await;
                    }
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&data).await;
                }

                if !is_tiny_probe {
                    active_ref.fetch_sub(1, Ordering::SeqCst);
                }
                let _ = stream.shutdown().await;
            });
        }
    });

    let temp_dir = std::env::temp_dir().join(format!("netfusion_k1_{}", uuid::Uuid::new_v4()));
    let db = Arc::new(Database::open(temp_dir.join("dl.db")).unwrap());
    let logger = AppLogger::new(db.clone());
    let bonding = BondingTunnelClient::new(db.clone(), logger.clone());
    let monitor = NetworkMonitor::new(db.clone(), logger.clone(), bonding.clone());
    let engine = DownloadEngine::new(db.clone(), logger.clone(), monitor.clone(), bonding.clone());

    let url = format!("http://127.0.0.1:{port}/download/signed_k1_archive.zip");
    let added = engine
        .add_download(AddDownloadRequest {
            url,
            file_name: Some("signed_k1_archive.zip".into()),
            save_dir: Some(temp_dir.to_string_lossy().to_string()),
            priority: DownloadPriority::Critical,
            max_segments: Some(8),
            speed_limit_bps: None,
            scheduled_at_ms: None,
            expected_checksum: Some(expected_sha256.clone()),
            checksum_algorithm: Some("SHA256".into()),
            start_immediately: true,
        })
        .await
        .unwrap();

    let mut final_item = None;
    for _ in 0..160 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let list = engine.list_downloads().await;
        if let Some(it) = list.into_iter().find(|d| d.id == added.id) {
            if it.status == DownloadStatus::Completed || it.status == DownloadStatus::Failed {
                final_item = Some(it);
                break;
            }
        }
    }

    let completed = final_item.expect("k=1 download should finish within timeout");
    assert_eq!(
        completed.status,
        DownloadStatus::Completed,
        "k=1 capped download failed with: {:?}",
        completed.error_message
    );
    assert_eq!(completed.checksum_verified, Some(true));
    let disk_bytes = std::fs::read(&completed.target_path).unwrap();
    assert_eq!(disk_bytes, payload);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_refresh_wifi_link_resumes_403_ip_locked_download_preserving_progress() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let payload: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 53 + 29) % 256) as u8)
        .collect();
    let mut sha = Sha256::new();
    sha.update(&payload);
    let expected_sha256 = hex::encode(sha.finalize());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload_srv = Arc::new(payload.clone());
    let link1_blocked = Arc::new(AtomicBool::new(false));
    let link1_blocked_srv = link1_blocked.clone();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let data = payload_srv.clone();
            let blocked = link1_blocked_srv.clone();
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 4096];
                let n = stream.read(&mut req_buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                if first_line.contains("/token_eth/") && blocked.load(Ordering::SeqCst) {
                    let _ = stream
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }

                let total = data.len();
                let mut range_opt: Option<(usize, usize)> = None;
                for line in req_str.lines() {
                    if line.to_ascii_lowercase().starts_with("range: bytes=") {
                        let spec = line[13..].trim();
                        if let Some((s, e)) = spec.split_once('-') {
                            let start = s.parse::<usize>().unwrap_or(0);
                            let end = if e.is_empty() {
                                total - 1
                            } else {
                                e.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                            };
                            if start <= end && start < total {
                                range_opt = Some((start, end));
                            }
                        }
                    }
                }

                if let Some((start, end)) = range_opt {
                    let len = end - start + 1;
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    for chunk in data[start..=end].chunks(32 * 1024) {
                        if stream.write_all(chunk).await.is_err() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(12)).await;
                    }
                }
                let _ = stream.shutdown().await;
            });
        }
    });

    let temp_dir = std::env::temp_dir().join(format!("netfusion_wifi_link_{}", uuid::Uuid::new_v4()));
    let db = Arc::new(Database::open(temp_dir.join("dl.db")).unwrap());
    let logger = AppLogger::new(db.clone());
    let bonding = BondingTunnelClient::new(db.clone(), logger.clone());
    let monitor = NetworkMonitor::new(db.clone(), logger.clone(), bonding.clone());
    let engine = DownloadEngine::new(db.clone(), logger.clone(), monitor.clone(), bonding.clone());

    let url_eth = format!("http://127.0.0.1:{port}/token_eth/Grand-Theft-Auto.zip");
    let url_wifi = format!("http://127.0.0.1:{port}/token_wifi/Grand-Theft-Auto.zip");

    let added = engine
        .add_download(AddDownloadRequest {
            url: url_eth,
            file_name: Some("Grand-Theft-Auto.zip".into()),
            save_dir: Some(temp_dir.to_string_lossy().to_string()),
            priority: DownloadPriority::Critical,
            max_segments: Some(4),
            speed_limit_bps: None,
            scheduled_at_ms: None,
            expected_checksum: Some(expected_sha256.clone()),
            checksum_algorithm: Some("SHA256".into()),
            start_immediately: true,
        })
        .await
        .unwrap();

    // Let partial progress accumulate, then pause & simulate switching from Ethernet IP to Wi-Fi IP (403 on url_eth!)
    tokio::time::sleep(std::time::Duration::from_millis(140)).await;
    engine.pause_download(&added.id).await.unwrap();
    let saved_before = engine
        .list_downloads()
        .await
        .into_iter()
        .find(|d| d.id == added.id)
        .unwrap()
        .downloaded_bytes;
    assert!(saved_before > 0, "Expected partial bytes saved before IP switch");

    link1_blocked.store(true, Ordering::SeqCst);

    // Attach fresh Wi-Fi URL via update_download_url and verify it resumes from saved_before to 100%!
    let refreshed = engine
        .update_download_url(&added.id, &url_wifi, true)
        .await
        .unwrap();
    assert_eq!(refreshed.mirror_urls.len(), 1);

    let mut final_item = None;
    for _ in 0..150 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let list = engine.list_downloads().await;
        if let Some(it) = list.into_iter().find(|d| d.id == added.id) {
            if it.status == DownloadStatus::Completed || it.status == DownloadStatus::Failed {
                final_item = Some(it);
                break;
            }
        }
    }

    let completed = final_item.expect("Refreshed Wi-Fi download must complete");
    assert_eq!(completed.status, DownloadStatus::Completed, "Err: {:?}", completed.error_message);
    assert_eq!(completed.checksum_verified, Some(true));
    assert_eq!(std::fs::read(&completed.target_path).unwrap(), payload);

    let _ = std::fs::remove_dir_all(&temp_dir);
}


