use crate::bonding::client::BondingTunnelClient;
use crate::db::Database;
use crate::downloader::validator::{
    extract_filename, sanitize_windows_filename, unique_destination_path, validate_download_url,
};
use crate::logger::AppLogger;
use crate::models::{
    now_ms, ActivePathContribution, AddDownloadRequest, DownloadItem, DownloadPriority,
    DownloadSegmentInfo, DownloadStatus, InterfaceKind, UrlProbeResult,
};
use crate::network::monitor::NetworkMonitor;
use futures_util::StreamExt;
use md5::Md5;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;

const MIN_SPLITTABLE_REMAINING_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB work-stealing threshold

struct SharedSegmentState {
    start_byte: u64,
    end_byte: AtomicU64, // Dynamic so work-stealing can shrink a slow segment's end_byte safely!
    downloaded_bytes: AtomicU64,
    status: StdMutex<String>,
    assigned_if_id: StdMutex<Option<String>>,
    assigned_if_name: StdMutex<Option<String>>,
    speed_bps: AtomicU64,
    retries: AtomicU64,
}

struct ActiveTaskControl {
    cancel_flag: AtomicBool,
    pause_flag: AtomicBool,
    speed_limit_bps: AtomicU64, // 0 = unlimited
    stop_notify: Notify,
}

#[derive(Clone)]
struct PathRoute {
    interface_id: String,
    interface_name: String,
    kind: InterfaceKind,
    weight_pct: f64,
    #[allow(dead_code)]
    proxy_port: Option<u16>,
    via_tunnel: bool,
    client: reqwest::Client,
}

#[derive(Clone)]
struct CachedProbe {
    result: UrlProbeResult,
    verified_route_id: Option<String>,
    rejected_route_ids: HashSet<String>,
    probed_at: Instant,
}

struct TransferCoordination {
    alive_workers: AtomicUsize,
    active_streaming_workers: AtomicUsize,
    ever_streamed: AtomicBool,
    concurrency_capped: AtomicBool,
    logged_cap_notice: AtomicBool,
    first_stream_ready: Notify,
    candidate_urls: Vec<String>,
    route_preferred_url: StdMutex<HashMap<String, String>>,
    route_rejected_urls: StdMutex<HashMap<String, HashSet<String>>>,
    banned_route_ids: StdMutex<HashSet<String>>,
    verified_route_id: StdMutex<Option<String>>,
}

struct StreamingGuard<'a>(&'a AtomicUsize);

impl<'a> StreamingGuard<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for StreamingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct DownloadEngine {
    db: Arc<Database>,
    logger: AppLogger,
    monitor: Arc<NetworkMonitor>,
    bonding_client: Arc<BondingTunnelClient>,
    items: Mutex<Vec<DownloadItem>>,
    controls: Mutex<HashMap<String, Arc<ActiveTaskControl>>>,
    desired_segments: StdMutex<HashMap<String, usize>>,
    probe_cache: Mutex<HashMap<String, CachedProbe>>,
    app_handle: StdMutex<Option<AppHandle>>,
}

impl DownloadEngine {
    pub fn new(
        db: Arc<Database>,
        logger: AppLogger,
        monitor: Arc<NetworkMonitor>,
        bonding_client: Arc<BondingTunnelClient>,
    ) -> Arc<Self> {
        let initial_items = db.load_all_downloads();
        Arc::new(Self {
            db,
            logger,
            monitor,
            bonding_client,
            items: Mutex::new(initial_items),
            controls: Mutex::new(HashMap::new()),
            desired_segments: StdMutex::new(HashMap::new()),
            probe_cache: Mutex::new(HashMap::new()),
            app_handle: StdMutex::new(None),
        })
    }

    pub fn attach_app_handle(&self, handle: AppHandle) {
        if let Ok(mut g) = self.app_handle.lock() {
            *g = Some(handle);
        }
    }

    pub fn start_scheduler_loop(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(600));
            loop {
                interval.tick().await;
                self.clone().tick_queue().await;
            }
        });
    }

    pub async fn list_downloads(&self) -> Vec<DownloadItem> {
        self.items.lock().await.clone()
    }

    async fn emit_downloads_updated(&self) {
        let snapshot = self.items.lock().await.clone();
        if let Ok(g) = self.app_handle.lock() {
            if let Some(ref app) = *g {
                let _ = app.emit("downloads-updated", &snapshot);
            }
        }
    }

    fn send_completion_notification(&self, title: &str, body: &str) {
        if !self.db.get_settings().notify_on_complete {
            return;
        }
        if let Ok(g) = self.app_handle.lock() {
            if let Some(ref app) = *g {
                let _ = app.notification().builder().title(title).body(body).show();
            }
        }
    }

    pub async fn probe_url(&self, raw_url: &str) -> Result<UrlProbeResult, String> {
        let parsed = validate_download_url(raw_url)?;
        let (_, routes) = self.resolve_multipath_routes().await;
        let cached = self.probe_url_across_routes(&parsed, &routes).await?;
        Ok(cached.result)
    }

    async fn probe_url_across_routes(
        &self,
        parsed: &url::Url,
        routes: &[PathRoute],
    ) -> Result<CachedProbe, String> {
        let url_key = parsed.to_string();
        {
            let cache = self.probe_cache.lock().await;
            if let Some(hit) = cache.get(&url_key) {
                if hit.probed_at.elapsed() < Duration::from_secs(45) {
                    return Ok(hit.clone());
                }
            }
        }

        // Build candidate list: each active multipath route + direct OS default fallback
        let mut candidates: Vec<(Option<String>, reqwest::Client)> = routes
            .iter()
            .map(|r| (Some(r.interface_id.clone()), r.client.clone()))
            .collect();
        if let Ok(direct_client) = build_http_client(None) {
            candidates.push((None, direct_client));
        }

        let mut total_bytes: Option<u64> = None;
        let mut supports_range = false;
        let mut content_type: Option<String> = None;
        let mut content_disp: Option<String> = None;
        let mut verified_route_id: Option<String> = None;
        let mut rejected_route_ids: HashSet<String> = HashSet::new();

        for (if_id_opt, client) in candidates {
            // Try GET Range: bytes=0-0 FIRST (works with GET-only signed tokens like S3/R2/dlproxy where HEAD returns 403/405!)
            let mut route_succeeded = false;
            if let Ok(resp) = client
                .get(parsed.as_str())
                .header(reqwest::header::RANGE, "bytes=0-0")
                .timeout(Duration::from_secs(10))
                .send()
                .await
            {
                let st = resp.status();
                if st == reqwest::StatusCode::PARTIAL_CONTENT {
                    supports_range = true;
                    route_succeeded = true;
                    if let Some(cr) = resp
                        .headers()
                        .get(reqwest::header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                    {
                        if let Some((_, tot_str)) = cr.rsplit_once('/') {
                            if let Ok(tot) = tot_str.trim().parse::<u64>() {
                                total_bytes = Some(tot);
                            }
                        }
                    }
                } else if st.is_success() {
                    route_succeeded = true;
                    supports_range = resp
                        .headers()
                        .get(reqwest::header::ACCEPT_RANGES)
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.eq_ignore_ascii_case("bytes"))
                        .unwrap_or(false);
                    total_bytes = resp
                        .headers()
                        .get(reqwest::header::CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok());
                } else if st == reqwest::StatusCode::UNAUTHORIZED
                    || st == reqwest::StatusCode::FORBIDDEN
                {
                    if let Some(ref if_id) = if_id_opt {
                        rejected_route_ids.insert(if_id.clone());
                    }
                }

                if route_succeeded {
                    content_type = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
                    content_disp = resp
                        .headers()
                        .get(reqwest::header::CONTENT_DISPOSITION)
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
                    drop(resp); // Immediately close the 1-byte probe stream so k=1 single-stream servers free the slot!
                    verified_route_id = if_id_opt;
                    break;
                }
                drop(resp);
            }

            // Fallback to HEAD only if Range GET was rejected with 405/416
            if !if_id_opt
                .as_ref()
                .map(|id| rejected_route_ids.contains(id))
                .unwrap_or(false)
            {
                if let Ok(resp) = client
                    .head(parsed.as_str())
                    .timeout(Duration::from_secs(8))
                    .send()
                    .await
                {
                    if resp.status().is_success() {
                        total_bytes = resp
                            .headers()
                            .get(reqwest::header::CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok());
                        supports_range = resp
                            .headers()
                            .get(reqwest::header::ACCEPT_RANGES)
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.eq_ignore_ascii_case("bytes"))
                            .unwrap_or(false);
                        content_type = resp
                            .headers()
                            .get(reqwest::header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.to_string());
                        content_disp = resp
                            .headers()
                            .get(reqwest::header::CONTENT_DISPOSITION)
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.to_string());
                        verified_route_id = if_id_opt;
                        break;
                    }
                }
            }
        }

        // Only keep rejected_route_ids if at least one route actually succeeded (proving IP-restriction rather than dead link)
        if verified_route_id.is_none() {
            rejected_route_ids.clear();
        }

        let suggested_file_name = extract_filename(parsed, content_disp.as_deref());
        let out = CachedProbe {
            result: UrlProbeResult {
                valid: true,
                normalized_url: parsed.to_string(),
                suggested_file_name,
                total_bytes,
                supports_range,
                content_type,
                warning: None,
            },
            verified_route_id,
            rejected_route_ids,
            probed_at: Instant::now(),
        };

        self.probe_cache
            .lock()
            .await
            .insert(url_key, out.clone());
        Ok(out)
    }

    pub async fn add_download(
        self: &Arc<Self>,
        req: AddDownloadRequest,
    ) -> Result<DownloadItem, String> {
        let parsed = validate_download_url(&req.url)?;
        let settings = self.db.get_settings();

        let save_dir_str = req
            .save_dir
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| settings.default_download_dir.clone());
        let save_dir_path = PathBuf::from(&save_dir_str);
        std::fs::create_dir_all(&save_dir_path)
            .map_err(|e| format!("Failed to create destination folder: {e}"))?;

        let raw_name = req
            .file_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .map(|n| sanitize_windows_filename(&n))
            .unwrap_or_else(|| extract_filename(&parsed, None));

        let cached_meta = {
            let cache = self.probe_cache.lock().await;
            cache
                .get(parsed.as_str())
                .filter(|c| c.probed_at.elapsed() < Duration::from_secs(60))
                .cloned()
        };

        let candidate_name = req
            .file_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .map(|n| sanitize_windows_filename(&n))
            .or_else(|| {
                cached_meta
                    .as_ref()
                    .map(|c| sanitize_windows_filename(&c.result.suggested_file_name))
            })
            .unwrap_or_else(|| raw_name.clone());

        // Smart Multi-Link & Resume Auto-Attach:
        // If an incomplete download with the exact same filename already exists (e.g. user generated a fresh
        // Wi-Fi link for a 28 GB paused/403 download, or a second link to bond Wi-Fi + Ethernet simultaneously),
        // attach the new URL directly to that existing download instead of restarting from 0 bytes!
        let existing_match_id = {
            let items = self.items.lock().await;
            items
                .iter()
                .find(|d| {
                    !matches!(
                        d.status,
                        DownloadStatus::Completed | DownloadStatus::Cancelled
                    ) && (d.file_name.eq_ignore_ascii_case(&candidate_name)
                        || d.file_name.eq_ignore_ascii_case(&raw_name))
                        && d.url != parsed.as_str()
                })
                .map(|d| d.id.clone())
        };

        if let Some(existing_id) = existing_match_id {
            return self
                .update_download_url(&existing_id, parsed.as_str(), req.start_immediately)
                .await;
        }

        let (final_name, target_path) = unique_destination_path(&save_dir_path, &candidate_name);
        let now = now_ms();

        let initial_status = if let Some(sched) = req.scheduled_at_ms {
            if sched > now {
                DownloadStatus::Scheduled
            } else {
                DownloadStatus::Queued
            }
        } else if req.start_immediately {
            DownloadStatus::Queued
        } else {
            DownloadStatus::Paused
        };

        let seg_count = req
            .max_segments
            .unwrap_or(settings.default_segments_per_download)
            .clamp(1, 32);

        let item_id = uuid::Uuid::new_v4().to_string();
        if let Ok(mut map) = self.desired_segments.lock() {
            map.insert(item_id.clone(), seg_count);
        }

        let item = DownloadItem {
            id: item_id,
            url: parsed.to_string(),
            mirror_urls: Vec::new(),
            file_name: final_name.clone(),
            save_dir: save_dir_str,
            target_path: target_path.to_string_lossy().to_string(),
            total_bytes: cached_meta.as_ref().and_then(|c| c.result.total_bytes),
            downloaded_bytes: 0,
            status: initial_status,
            priority: req.priority,
            supports_range: cached_meta
                .as_ref()
                .map(|c| c.result.supports_range)
                .unwrap_or(false),
            speed_bps: 0,
            avg_speed_bps: 0,
            eta_seconds: None,
            speed_limit_bps: req.speed_limit_bps,
            scheduled_at_ms: req.scheduled_at_ms,
            expected_checksum: req
                .expected_checksum
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_ascii_lowercase()),
            checksum_algorithm: req.checksum_algorithm,
            computed_checksum: None,
            checksum_verified: None,
            error_message: None,
            retry_count: 0,
            max_retries: settings.max_retries,
            created_at_ms: now,
            completed_at_ms: None,
            elapsed_ms: 0,
            used_bonding_tunnel: false,
            // Temporarily stash desired seg_count as a single marker if >0? Even simpler: probe uses settings or default_segments, or let's store desired segments cleanly
            segments: Vec::with_capacity(seg_count),
            active_paths: Vec::new(),
        };

        self.db.save_download(&item);
        self.items.lock().await.insert(0, item.clone());
        self.logger.info(
            "DOWNLOAD",
            format!("Queued download '{}' ({})", final_name, parsed),
        );
        self.emit_downloads_updated().await;

        let engine_clone = self.clone();
        tokio::spawn(async move {
            engine_clone.tick_queue().await;
        });

        Ok(item)
    }

    pub async fn pause_download(&self, download_id: &str) -> Result<(), String> {
        let had_active_ctrl = {
            let controls = self.controls.lock().await;
            if let Some(ctrl) = controls.get(download_id) {
                ctrl.pause_flag.store(true, Ordering::SeqCst);
                ctrl.stop_notify.notify_waiters();
                true
            } else {
                false
            }
        };

        // Wait briefly for active workers to flush their .nfdl file bytes and checkpoint exact offsets to SQLite
        if had_active_ctrl {
            for _ in 0..30 {
                if !self.controls.lock().await.contains_key(download_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        let mut paused_info: Option<(String, u64)> = None;
        let mut items = self.items.lock().await;
        if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
            if !matches!(
                item.status,
                DownloadStatus::Completed | DownloadStatus::Cancelled
            ) {
                item.status = DownloadStatus::Paused;
                item.speed_bps = 0;
                item.eta_seconds = None;
                item.active_paths.clear();
                for seg in &mut item.segments {
                    if seg.status == "Active" {
                        seg.status = "Pending".to_string();
                    }
                    seg.speed_bps = 0;
                }
                self.db.save_download(item);
                paused_info = Some((item.file_name.clone(), item.downloaded_bytes));
            }
        }
        drop(items);

        if let Some((name, bytes)) = paused_info {
            self.logger.info(
                "DOWNLOAD",
                format!(
                    "Paused '{}' at {} bytes (checkpoint saved for exact resume)",
                    name, bytes
                ),
            );
        }
        self.emit_downloads_updated().await;
        Ok(())
    }

    pub async fn resume_download(self: &Arc<Self>, download_id: &str) -> Result<(), String> {
        // Ensure any winding-down pause task has completely exited before re-queueing
        for _ in 0..25 {
            if !self.controls.lock().await.contains_key(download_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut resumed_info: Option<(String, u64)> = None;
        {
            let mut items = self.items.lock().await;
            if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
                if matches!(
                    item.status,
                    DownloadStatus::Paused | DownloadStatus::Scheduled | DownloadStatus::Failed
                ) {
                    item.status = DownloadStatus::Queued;
                    item.scheduled_at_ms = None;
                    item.error_message = None;
                    for seg in &mut item.segments {
                        if seg.status != "Completed" {
                            seg.status = "Pending".to_string();
                        }
                    }
                    self.db.save_download(item);
                    resumed_info = Some((item.file_name.clone(), item.downloaded_bytes));
                }
            }
        }
        if let Some((name, bytes)) = resumed_info {
            self.logger.info(
                "DOWNLOAD",
                format!("Resuming '{}' from byte offset {}", name, bytes),
            );
        }
        self.emit_downloads_updated().await;
        self.clone().tick_queue().await;
        Ok(())
    }

    /// Updates or attaches an additional signed/mirror URL (e.g. a Wi-Fi link alongside a USB Tethering link,
    /// or a refreshed signed token for an existing partial `.nfdl` download) without losing any downloaded bytes!
    pub async fn update_download_url(
        self: &Arc<Self>,
        download_id: &str,
        new_url: &str,
        resume_now: bool,
    ) -> Result<DownloadItem, String> {
        let parsed = validate_download_url(new_url)?;
        let new_url_str = parsed.to_string();

        let was_running = self.controls.lock().await.contains_key(download_id);
        if was_running {
            let _ = self.pause_download(download_id).await;
        }

        let updated_item = {
            let mut items = self.items.lock().await;
            let item = items
                .iter_mut()
                .find(|d| d.id == download_id)
                .ok_or_else(|| "Download not found".to_string())?;

            let old_primary = item.url.clone();
            if old_primary != new_url_str && !old_primary.is_empty() {
                if !item.mirror_urls.contains(&old_primary) {
                    item.mirror_urls.insert(0, old_primary);
                }
            }
            item.mirror_urls.retain(|u| u != &new_url_str);
            if item.mirror_urls.len() > 8 {
                item.mirror_urls.truncate(8);
            }
            item.url = new_url_str.clone();
            item.error_message = None;
            item.retry_count = 0;

            if (resume_now || was_running) && item.status != DownloadStatus::Completed {
                item.status = DownloadStatus::Queued;
                item.scheduled_at_ms = None;
                for seg in &mut item.segments {
                    if seg.status != "Completed" {
                        seg.status = "Pending".to_string();
                    }
                }
            }

            self.db.save_download(item);
            item.clone()
        };

        self.logger.success(
            "DOWNLOAD",
            format!(
                "Attached refreshed/mirror link for '{}' ({} total link(s)) — continuing from {} bytes",
                updated_item.file_name,
                1 + updated_item.mirror_urls.len(),
                updated_item.downloaded_bytes
            ),
        );
        self.emit_downloads_updated().await;

        if updated_item.status == DownloadStatus::Queued {
            self.clone().tick_queue().await;
        }

        Ok(updated_item)
    }

    pub async fn retry_download(self: &Arc<Self>, download_id: &str) -> Result<(), String> {
        {
            let mut items = self.items.lock().await;
            if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
                item.status = DownloadStatus::Queued;
                item.error_message = None;
                item.retry_count = 0;
                for seg in &mut item.segments {
                    if seg.status != "Completed" {
                        seg.status = "Pending".to_string();
                    }
                }
                self.db.save_download(item);
            }
        }
        self.emit_downloads_updated().await;
        self.clone().tick_queue().await;
        Ok(())
    }

    pub async fn cancel_download(&self, download_id: &str, delete_files: bool) -> Result<(), String> {
        if let Some(ctrl) = self.controls.lock().await.remove(download_id) {
            ctrl.cancel_flag.store(true, Ordering::SeqCst);
            ctrl.stop_notify.notify_waiters();
        }

        let removed = {
            let mut items = self.items.lock().await;
            if let Some(pos) = items.iter().position(|d| d.id == download_id) {
                Some(items.remove(pos))
            } else {
                None
            }
        };

        if let Some(item) = removed {
            self.db.delete_download(&item.id);
            if delete_files {
                let part_path = format!("{}.nfdl", item.target_path);
                let _ = tokio::fs::remove_file(&part_path).await;
                if item.status != DownloadStatus::Completed {
                    let _ = tokio::fs::remove_file(&item.target_path).await;
                }
            }
            self.logger
                .info("DOWNLOAD", format!("Removed download '{}'", item.file_name));
        }

        self.emit_downloads_updated().await;
        Ok(())
    }

    pub async fn update_priority(&self, download_id: &str, priority: DownloadPriority) {
        let mut items = self.items.lock().await;
        if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
            item.priority = priority;
            self.db.save_download(item);
        }
        drop(items);
        self.emit_downloads_updated().await;
    }

    pub async fn update_speed_limit(&self, download_id: &str, limit_bps: Option<u64>) {
        if let Some(ctrl) = self.controls.lock().await.get(download_id) {
            ctrl.speed_limit_bps
                .store(limit_bps.unwrap_or(0), Ordering::Relaxed);
        }
        let mut items = self.items.lock().await;
        if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
            item.speed_limit_bps = limit_bps;
            self.db.save_download(item);
        }
        drop(items);
        self.emit_downloads_updated().await;
    }

    pub async fn pause_all(&self) {
        let ids: Vec<String> = self
            .items
            .lock()
            .await
            .iter()
            .filter(|d| {
                matches!(
                    d.status,
                    DownloadStatus::Downloading | DownloadStatus::Queued | DownloadStatus::Probing
                )
            })
            .map(|d| d.id.clone())
            .collect();
        for id in ids {
            let _ = self.pause_download(&id).await;
        }
    }

    pub async fn resume_all(self: &Arc<Self>) {
        let ids: Vec<String> = self
            .items
            .lock()
            .await
            .iter()
            .filter(|d| matches!(d.status, DownloadStatus::Paused | DownloadStatus::Failed))
            .map(|d| d.id.clone())
            .collect();
        for id in ids {
            let _ = self.resume_download(&id).await;
        }
    }

    pub async fn clear_completed(&self) {
        let completed_ids: Vec<String> = self
            .items
            .lock()
            .await
            .iter()
            .filter(|d| d.status == DownloadStatus::Completed)
            .map(|d| d.id.clone())
            .collect();
        {
            let mut items = self.items.lock().await;
            items.retain(|d| d.status != DownloadStatus::Completed);
        }
        for id in completed_ids {
            self.db.delete_download(&id);
        }
        self.emit_downloads_updated().await;
    }

    async fn tick_queue(self: Arc<Self>) {
        let settings = self.db.get_settings();
        let now = now_ms();
        let mut to_launch: Vec<String> = Vec::new();

        {
            let mut items = self.items.lock().await;
            let active_controls = self.controls.lock().await;

            // Promote due Scheduled items to Queued
            for item in items.iter_mut() {
                if item.status == DownloadStatus::Scheduled {
                    if let Some(sched) = item.scheduled_at_ms {
                        if sched <= now {
                            item.status = DownloadStatus::Queued;
                            self.db.save_download(item);
                        }
                    }
                }
            }

            let running_count = active_controls.len();
            if running_count < settings.max_concurrent_downloads {
                let slots = settings.max_concurrent_downloads - running_count;
                let mut candidates: Vec<&mut DownloadItem> = items
                    .iter_mut()
                    .filter(|d| {
                        d.status == DownloadStatus::Queued && !active_controls.contains_key(&d.id)
                    })
                    .collect();

                // Highest priority first, then oldest created_at_ms
                candidates.sort_by(|a, b| {
                    b.priority
                        .rank()
                        .cmp(&a.priority.rank())
                        .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
                });

                for cand in candidates.into_iter().take(slots) {
                    cand.status = DownloadStatus::Probing;
                    to_launch.push(cand.id.clone());
                }
            }
        }

        for id in to_launch {
            let engine = self.clone();
            tokio::spawn(async move {
                engine.execute_download_task(id).await;
            });
        }
    }

    /// Builds available multipath HTTP routes:
    /// - If Encrypted Bonding Tunnel is connected: exposes tunnel SOCKS5 path (which stripes 32 KiB chunks across ALL subflows!)
    /// - Plus / Fallback: exposes one `IP_UNICAST_IF`-pinned SOCKS5 HTTP client per enabled Windows network interface!
    async fn resolve_multipath_routes(&self) -> (bool, Vec<PathRoute>) {
        let active_nics = self.monitor.active_bonding_interfaces().await;

        if self.bonding_client.is_remote_tunnel_connected() {
            if let Some(tunnel_port) = self.bonding_client.local_socks_port() {
                if let Ok(tunnel_http) = build_http_client(Some(tunnel_port)) {
                    let mut routes = Vec::new();
                    if active_nics.is_empty() {
                        routes.push(PathRoute {
                            interface_id: "bonded-tunnel".into(),
                            interface_name: "Bonded Multipath Tunnel".into(),
                            kind: InterfaceKind::Other,
                            weight_pct: 100.0,
                            proxy_port: Some(tunnel_port),
                            via_tunnel: true,
                            client: tunnel_http,
                        });
                    } else {
                        for nic in &active_nics {
                            routes.push(PathRoute {
                                interface_id: nic.id.clone(),
                                interface_name: nic.name.clone(),
                                kind: nic.kind,
                                weight_pct: nic.allocated_weight_pct.max(5.0),
                                proxy_port: Some(tunnel_port),
                                via_tunnel: true,
                                client: tunnel_http.clone(),
                            });
                        }
                    }
                    return (true, routes);
                }
            }
        }

        // Direct Multi-Interface IP_UNICAST_IF Mode
        let mut routes = Vec::new();
        for nic in &active_nics {
            if nic.allocated_weight_pct <= 0.1 {
                continue;
            }
            if let Ok(client) = build_http_client(nic.local_proxy_port) {
                routes.push(PathRoute {
                    interface_id: nic.id.clone(),
                    interface_name: nic.name.clone(),
                    kind: nic.kind,
                    weight_pct: nic.allocated_weight_pct,
                    proxy_port: nic.local_proxy_port,
                    via_tunnel: false,
                    client,
                });
            }
        }

        if routes.is_empty() {
            if let Ok(fallback) = build_http_client(None) {
                routes.push(PathRoute {
                    interface_id: "default-os".into(),
                    interface_name: "Default Windows Route".into(),
                    kind: InterfaceKind::Other,
                    weight_pct: 100.0,
                    proxy_port: None,
                    via_tunnel: false,
                    client: fallback,
                });
            }
        }

        (false, routes)
    }

    async fn execute_download_task(self: Arc<Self>, download_id: String) {
        let (url, target_path, initial_limit) = {
            let items = self.items.lock().await;
            let Some(item) = items.iter().find(|d| d.id == download_id) else {
                return;
            };
            (
                item.url.clone(),
                item.target_path.clone(),
                item.speed_limit_bps.unwrap_or(0),
            )
        };

        let ctrl = Arc::new(ActiveTaskControl {
            cancel_flag: AtomicBool::new(false),
            pause_flag: AtomicBool::new(false),
            speed_limit_bps: AtomicU64::new(initial_limit),
            stop_notify: Notify::new(),
        });
        self.controls
            .lock()
            .await
            .insert(download_id.clone(), ctrl.clone());
        self.emit_downloads_updated().await;

        let result = self
            .run_segmented_transfer(&download_id, &url, &target_path, ctrl.clone())
            .await;

        self.controls.lock().await.remove(&download_id);

        match result {
            Ok(()) => {
                let completed_info = {
                    let mut items = self.items.lock().await;
                    if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
                        item.status = DownloadStatus::Completed;
                        item.speed_bps = 0;
                        item.eta_seconds = Some(0);
                        item.completed_at_ms = Some(now_ms());
                        item.active_paths.clear();
                        self.db.save_download(item);
                        Some((item.file_name.clone(), item.elapsed_ms))
                    } else {
                        None
                    }
                };
                if let Some((name, elapsed_ms)) = completed_info {
                    let dur_label = format_duration_ms(elapsed_ms);
                    self.logger.success(
                        "DOWNLOAD",
                        format!("Completed download '{name}' in {dur_label}"),
                    );
                    self.send_completion_notification(
                        "NetFusion — Download Complete",
                        &format!("{name} finished downloading in {dur_label}."),
                    );
                }
            }
            Err(err_msg) => {
                if ctrl.cancel_flag.load(Ordering::Relaxed) {
                    return;
                }
                if ctrl.pause_flag.load(Ordering::Relaxed) {
                    let mut items = self.items.lock().await;
                    if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
                        item.status = DownloadStatus::Paused;
                        item.speed_bps = 0;
                        item.eta_seconds = None;
                        item.active_paths.clear();
                        for seg in &mut item.segments {
                            if seg.status == "Active" {
                                seg.status = "Pending".to_string();
                            }
                            seg.speed_bps = 0;
                        }
                        self.db.save_download(item);
                    }
                } else {
                    let settings = self.db.get_settings();
                    let mut should_requeue = false;
                    let mut failed_name = None;
                    {
                        let mut items = self.items.lock().await;
                        if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
                            item.speed_bps = 0;
                            item.active_paths.clear();
                            let is_auth_blocked =
                                err_msg.contains("HTTP 403") || err_msg.contains("HTTP 401");
                            if !is_auth_blocked
                                && settings.auto_retry_downloads
                                && item.retry_count < item.max_retries
                            {
                                item.retry_count += 1;
                                item.status = DownloadStatus::Queued;
                                item.error_message = Some(format!(
                                    "Auto-retry {}/{}: {}",
                                    item.retry_count, item.max_retries, err_msg
                                ));
                                should_requeue = true;
                            } else {
                                item.status = DownloadStatus::Failed;
                                item.error_message = Some(err_msg.clone());
                                failed_name = Some(item.file_name.clone());
                            }
                            self.db.save_download(item);
                        }
                    }
                    self.logger
                        .error("DOWNLOAD", format!("Download error: {err_msg}"));
                    if let Some(name) = failed_name {
                        self.send_completion_notification(
                            "NetFusion — Download Failed",
                            &format!("{name}: {err_msg}"),
                        );
                    }
                    if should_requeue {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        }

        self.emit_downloads_updated().await;
    }

    async fn run_segmented_transfer(
        &self,
        download_id: &str,
        url: &str,
        target_path: &str,
        ctrl: Arc<ActiveTaskControl>,
    ) -> Result<(), String> {
        let (via_tunnel, routes) = self.resolve_multipath_routes().await;
        if routes.is_empty() {
            return Err("No active network connection available".into());
        }

        // Probe metadata if we don't yet have persisted segments
        let (
            mut total_bytes,
            mut supports_range,
            mut existing_segments,
            existing_downloaded,
            mut base_elapsed_ms,
            mirror_urls,
        ) = {
            let items = self.items.lock().await;
            let item = items
                .iter()
                .find(|d| d.id == download_id)
                .ok_or("Download removed")?;
            (
                item.total_bytes,
                item.supports_range,
                item.segments.clone(),
                item.downloaded_bytes,
                item.elapsed_ms,
                item.mirror_urls.clone(),
            )
        };

        let mut candidate_urls = vec![url.to_string()];
        for m in mirror_urls {
            if !m.trim().is_empty() && !candidate_urls.contains(&m) {
                candidate_urls.push(m);
            }
        }

        let settings = self.db.get_settings();
        let part_path = PathBuf::from(format!("{target_path}.nfdl"));
        if let Some(parent) = part_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }

        // Verify partial file on disk so resume only uses bytes genuinely present in .nfdl
        let disk_len = tokio::fs::metadata(&part_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        if disk_len == 0 && !existing_segments.is_empty() {
            for seg in &mut existing_segments {
                seg.downloaded_bytes = 0;
                seg.status = "Pending".to_string();
            }
            base_elapsed_ms = 0;
        }

        let has_saved_progress = existing_segments.iter().any(|s| s.downloaded_bytes > 0)
            || (disk_len > 0 && existing_downloaded > 0);

        let mut verified_route_id: Option<String> = None;
        let mut rejected_route_ids: HashSet<String> = HashSet::new();

        if let Ok(parsed_url) = url::Url::parse(url) {
            if existing_segments.is_empty() || (!has_saved_progress && total_bytes.is_none()) {
                if let Ok(probed) = self.probe_url_across_routes(&parsed_url, &routes).await {
                    if total_bytes.is_none() {
                        total_bytes = probed.result.total_bytes;
                    }
                    supports_range = supports_range || probed.result.supports_range;
                    verified_route_id = probed.verified_route_id;
                    rejected_route_ids = probed.rejected_route_ids;
                }
            } else if let Some(hit) = self.probe_cache.lock().await.get(parsed_url.as_str()).cloned()
            {
                verified_route_id = hit.verified_route_id;
                rejected_route_ids = hit.rejected_route_ids;
            }
        }

        // Only pre-filter interfaces during single-URL downloads; when multiple mirror/IP links exist,
        // keep ALL active interfaces (e.g. Wi-Fi + Ethernet) so each interface binds to its matching link!
        let mut initial_route_rejected: HashMap<String, HashSet<String>> = HashMap::new();
        for bad_if in &rejected_route_ids {
            initial_route_rejected
                .entry(bad_if.clone())
                .or_default()
                .insert(url.to_string());
        }

        let mut usable_routes: Vec<PathRoute> = if candidate_urls.len() == 1 {
            routes
                .iter()
                .filter(|r| !rejected_route_ids.contains(&r.interface_id))
                .cloned()
                .collect()
        } else {
            routes.clone()
        };
        if usable_routes.is_empty() {
            usable_routes = routes.clone();
        } else if usable_routes.len() < routes.len() {
            let names: Vec<&str> = usable_routes
                .iter()
                .map(|r| r.interface_name.as_str())
                .collect();
            self.logger.info(
                "DOWNLOAD",
                format!(
                    "Server restricts this signed link by IP — routing via [{}]",
                    names.join(", ")
                ),
            );
        }

        // Prepare .nfdl file and enable Windows NTFS Sparse attribute BEFORE deciding segment layout!
        // On NTFS, FSCTL_SET_SPARSE makes 200+ GB pre-allocation & out-of-order segment writes instantaneous (<1ms)
        // instead of blocking in kernel mode zero-filling hundreds of gigabytes.
        let sparse_supported = prepare_part_file(&part_path, total_bytes).await?;

        let user_desired_segs = self
            .desired_segments
            .lock()
            .ok()
            .and_then(|m| m.get(download_id).copied());

        // Adaptive concurrency: scale segment count based on active network interfaces, file size & sparse support
        let can_multisegment = supports_range
            && total_bytes.unwrap_or(0) >= 512 * 1024
            && (sparse_supported || total_bytes.unwrap_or(0) <= 64 * 1024 * 1024);

        let desired_segments = if can_multisegment {
            let base = user_desired_segs
                .unwrap_or(settings.default_segments_per_download)
                .clamp(1, 32);
            let scaled = if user_desired_segs.is_none() && settings.adaptive_concurrency {
                base.max(usable_routes.len() * 3).min(16)
            } else {
                base
            };
            let max_by_size = ((total_bytes.unwrap() / (256 * 1024)) as usize).max(1);
            scaled.min(max_by_size)
        } else {
            1
        };

        // Initialize or restore segments (preserving any existing paused segments!)
        let initial_seg_infos: Vec<DownloadSegmentInfo> = if !existing_segments.is_empty() {
            existing_segments
                .into_iter()
                .map(|mut s| {
                    if s.end_byte > 0 && s.start_byte + s.downloaded_bytes > s.end_byte {
                        s.status = "Completed".into();
                    } else if s.status != "Completed" {
                        s.status = "Pending".into();
                    }
                    s.speed_bps = 0;
                    s
                })
                .collect()
        } else if let Some(total) = total_bytes {
            if can_multisegment && desired_segments > 1 && total > 0 {
                let chunk = total / desired_segments as u64;
                let mut v = Vec::with_capacity(desired_segments);
                for idx in 0..desired_segments {
                    let start = idx as u64 * chunk;
                    let end = if idx + 1 == desired_segments {
                        total - 1
                    } else {
                        (idx as u64 + 1) * chunk - 1
                    };
                    v.push(DownloadSegmentInfo {
                        index: idx,
                        start_byte: start,
                        end_byte: end,
                        downloaded_bytes: 0,
                        status: "Pending".into(),
                        assigned_interface_id: None,
                        assigned_interface_name: None,
                        speed_bps: 0,
                        retries: 0,
                    });
                }
                v
            } else {
                let resumed_bytes = if disk_len > 0 {
                    existing_downloaded.min(disk_len).min(total)
                } else {
                    0
                };
                vec![DownloadSegmentInfo {
                    index: 0,
                    start_byte: 0,
                    end_byte: total.saturating_sub(1),
                    downloaded_bytes: resumed_bytes,
                    status: "Pending".into(),
                    assigned_interface_id: None,
                    assigned_interface_name: None,
                    speed_bps: 0,
                    retries: 0,
                }]
            }
        } else {
            let resumed_bytes = if disk_len > 0 {
                existing_downloaded.min(disk_len)
            } else {
                0
            };
            vec![DownloadSegmentInfo {
                index: 0,
                start_byte: 0,
                end_byte: 0,
                downloaded_bytes: resumed_bytes,
                status: "Pending".into(),
                assigned_interface_id: None,
                assigned_interface_name: None,
                speed_bps: 0,
                retries: 0,
            }]
        };

        // Update item status to Downloading
        {
            let mut items = self.items.lock().await;
            if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
                item.status = DownloadStatus::Downloading;
                item.total_bytes = total_bytes;
                item.supports_range = supports_range;
                item.used_bonding_tunnel = via_tunnel;
                item.segments = initial_seg_infos.clone();
                self.db.save_download(item);
            }
        }
        self.emit_downloads_updated().await;

        // Shared segment table supporting dynamic work-stealing!
        let shared_segments: Arc<Mutex<Vec<Arc<SharedSegmentState>>>> = Arc::new(Mutex::new(
            initial_seg_infos
                .iter()
                .map(|s| {
                    Arc::new(SharedSegmentState {
                        start_byte: s.start_byte,
                        end_byte: AtomicU64::new(s.end_byte),
                        downloaded_bytes: AtomicU64::new(s.downloaded_bytes),
                        status: StdMutex::new(if s.status == "Completed" {
                            "Completed".into()
                        } else {
                            "Pending".into()
                        }),
                        assigned_if_id: StdMutex::new(None),
                        assigned_if_name: StdMutex::new(None),
                        speed_bps: AtomicU64::new(0),
                        retries: AtomicU64::new(s.retries as u64),
                    })
                })
                .collect(),
        ));

        // Per-interface byte counters for live ActivePathContribution telemetry
        let path_bytes: Arc<StdMutex<HashMap<String, (String, InterfaceKind, u64, bool)>>> =
            Arc::new(StdMutex::new(HashMap::new()));

        let started_at = Instant::now();
        let initial_done: u64 = initial_seg_infos.iter().map(|s| s.downloaded_bytes).sum();

        let stop_reporter = Arc::new(AtomicBool::new(false));
        let stop_rep_clone = stop_reporter.clone();
        let segs_rep = shared_segments.clone();
        let paths_rep = path_bytes.clone();
        let dl_id_rep = download_id.to_string();
        let db_rep = self.db.clone();
        let items_rep = &self.items;

        // Build weighted route ring so workers pick interfaces proportionally to allocated_weight_pct!
        let weighted_routes = build_weighted_route_ring(&usable_routes);
        let is_range_initial = can_multisegment && total_bytes.is_some() && initial_seg_infos.len() > 1;
        let worker_count = if is_range_initial {
            initial_seg_infos.len().min(16).max(1)
        } else {
            1
        };

        let mut initial_preferred_url: HashMap<String, String> = HashMap::new();
        if let Some(ref vid) = verified_route_id {
            initial_preferred_url.insert(vid.clone(), url.to_string());
        }
        let initial_banned = if candidate_urls.len() == 1 && verified_route_id.is_some() {
            rejected_route_ids
        } else {
            HashSet::new()
        };

        let coord = Arc::new(TransferCoordination {
            alive_workers: AtomicUsize::new(worker_count),
            active_streaming_workers: AtomicUsize::new(0),
            ever_streamed: AtomicBool::new(false),
            concurrency_capped: AtomicBool::new(false),
            logged_cap_notice: AtomicBool::new(false),
            first_stream_ready: Notify::new(),
            candidate_urls,
            route_preferred_url: StdMutex::new(initial_preferred_url),
            route_rejected_urls: StdMutex::new(initial_route_rejected),
            banned_route_ids: StdMutex::new(initial_banned),
            verified_route_id: StdMutex::new(verified_route_id.clone()),
        });

        let mut workers = JoinSet::new();
        for w_idx in 0..worker_count {
            // Guarantee every enabled connected interface (e.g. BOTH Ethernet and Wi-Fi!) gets dedicated
            // active workers first before cycling through the weighted ring!
            let route = if w_idx == 0 {
                verified_route_id
                    .as_ref()
                    .and_then(|vid| usable_routes.iter().find(|r| &r.interface_id == vid).cloned())
                    .unwrap_or_else(|| usable_routes[0].clone())
            } else if w_idx < usable_routes.len() {
                usable_routes[w_idx].clone()
            } else {
                weighted_routes[w_idx % weighted_routes.len()].clone()
            };
            let all_routes = routes.clone();
            let segs_ref = shared_segments.clone();
            let path_bytes_ref = path_bytes.clone();
            let ctrl_ref = ctrl.clone();
            let coord_ref = coord.clone();
            let logger_ref = self.logger.clone();
            let url_owned = url.to_string();
            let part_owned = part_path.clone();
            let db_for_limit = self.db.clone();
            let is_range = supports_range && total_bytes.is_some();

            workers.spawn(async move {
                worker_loop(
                    w_idx,
                    route,
                    all_routes,
                    segs_ref,
                    path_bytes_ref,
                    ctrl_ref,
                    coord_ref,
                    logger_ref,
                    url_owned,
                    part_owned,
                    is_range,
                    db_for_limit,
                )
                .await
            });
        }

        // Poll progress while workers run
        let mut prev_bytes = initial_done;
        let mut prev_tick = Instant::now();
        let mut prev_path_totals: HashMap<String, u64> = HashMap::new();
        let mut checkpoint_counter = 0u32;

        loop {
            let sleep_fut = tokio::time::sleep(Duration::from_millis(400));
            tokio::pin!(sleep_fut);

            tokio::select! {
                biased;
                _ = ctrl.stop_notify.notified() => {
                    let drain_deadline = Instant::now() + Duration::from_millis(200);
                    while !workers.is_empty() && Instant::now() < drain_deadline {
                        if tokio::time::timeout(Duration::from_millis(35), workers.join_next()).await.is_err() {
                            break;
                        }
                    }
                    workers.abort_all();
                    break;
                }
                Some(join_res) = workers.join_next() => {
                    if let Ok(Err(worker_err)) = join_res {
                        if !ctrl.pause_flag.load(Ordering::Relaxed) && !ctrl.cancel_flag.load(Ordering::Relaxed) {
                            // Only abort the entire download if NO other worker is actively streaming!
                            if coord.active_streaming_workers.load(Ordering::SeqCst) == 0 {
                                workers.abort_all();
                                stop_rep_clone.store(true, Ordering::Relaxed);
                                let cur_elapsed = (base_elapsed_ms + started_at.elapsed().as_millis() as u64).max(1);
                                self.sync_segments_to_item(&dl_id_rep, &segs_rep, 0, 0, None, cur_elapsed, Vec::new(), true).await;
                                return Err(worker_err);
                            }
                        }
                    }
                    if workers.is_empty() {
                        // Safety sweep: if extra workers stepped aside on a k=1 server right as Worker #0 exited,
                        // check whether any Pending segments remain and spawn 1 continuation worker to finish them!
                        if !ctrl.pause_flag.load(Ordering::Relaxed) && !ctrl.cancel_flag.load(Ordering::Relaxed) {
                            let has_pending = {
                                let segs_g = shared_segments.lock().await;
                                let mut found = false;
                                for s in segs_g.iter() {
                                    let mut st = s.status.lock().unwrap();
                                    if *st != "Completed" {
                                        *st = "Pending".into();
                                        found = true;
                                    }
                                }
                                found
                            };
                            if has_pending {
                                let best_route = {
                                    let ver = coord.verified_route_id.lock().unwrap().clone();
                                    let banned = coord.banned_route_ids.lock().unwrap().clone();
                                    ver.and_then(|vid| routes.iter().find(|r| r.interface_id == vid).cloned())
                                        .or_else(|| routes.iter().find(|r| !banned.contains(&r.interface_id)).cloned())
                                        .unwrap_or_else(|| weighted_routes[0].clone())
                                };
                                coord.alive_workers.store(1, Ordering::SeqCst);
                                let all_routes = routes.clone();
                                let segs_ref = shared_segments.clone();
                                let path_bytes_ref = path_bytes.clone();
                                let ctrl_ref = ctrl.clone();
                                let coord_ref = coord.clone();
                                let logger_ref = self.logger.clone();
                                let url_owned = url.to_string();
                                let part_owned = part_path.clone();
                                let db_for_limit = self.db.clone();
                                let is_range = supports_range && total_bytes.is_some();
                                workers.spawn(async move {
                                    worker_loop(
                                        0,
                                        best_route,
                                        all_routes,
                                        segs_ref,
                                        path_bytes_ref,
                                        ctrl_ref,
                                        coord_ref,
                                        logger_ref,
                                        url_owned,
                                        part_owned,
                                        is_range,
                                        db_for_limit,
                                    )
                                    .await
                                });
                                continue;
                            }
                        }
                        break;
                    }
                }
                _ = &mut sleep_fut => {
                    let dt = prev_tick.elapsed().as_secs_f64().max(0.1);
                    prev_tick = Instant::now();

                    let current_bytes = sum_downloaded_bytes(&segs_rep).await;
                    let delta = current_bytes.saturating_sub(prev_bytes);
                    prev_bytes = current_bytes;

                    let inst_speed_bps = ((delta as f64 * 8.0) / dt) as u64;
                    let current_elapsed_ms = (base_elapsed_ms + started_at.elapsed().as_millis() as u64).max(1);
                    let total_elapsed_secs = (current_elapsed_ms as f64 / 1000.0).max(0.2);
                    let avg_speed_bps = ((current_bytes as f64 * 8.0) / total_elapsed_secs) as u64;

                    let eta = total_bytes.and_then(|tot| {
                        if inst_speed_bps > 0 && tot > current_bytes {
                            let rem_bits = (tot - current_bytes) * 8;
                            Some(rem_bits / inst_speed_bps)
                        } else {
                            None
                        }
                    });

                    // Build live ActivePathContribution list
                    let mut active_paths = Vec::new();
                    {
                        let pmap = paths_rep.lock().unwrap();
                        for (if_id, (if_name, kind, contributed, via_tun)) in pmap.iter() {
                            let prev_c = prev_path_totals.insert(if_id.clone(), *contributed).unwrap_or(0);
                            let p_bps = (((contributed.saturating_sub(prev_c)) as f64 * 8.0) / dt) as u64;
                            active_paths.push(ActivePathContribution {
                                interface_id: if_id.clone(),
                                interface_name: if_name.clone(),
                                kind: *kind,
                                speed_bps: p_bps,
                                bytes_contributed: *contributed,
                                via_tunnel: *via_tun,
                            });
                        }
                    }

                    checkpoint_counter += 1;
                    let persist_now = checkpoint_counter % 4 == 0;
                    let _ = (&db_rep, items_rep);
                    self.sync_segments_to_item(
                        &dl_id_rep,
                        &segs_rep,
                        inst_speed_bps,
                        avg_speed_bps,
                        eta,
                        current_elapsed_ms,
                        active_paths,
                        persist_now,
                    ).await;
                    self.emit_downloads_updated().await;
                }
            }
        }

        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        if ctrl.pause_flag.load(Ordering::Relaxed) {
            {
                let segs_guard = segs_rep.lock().await;
                for s in segs_guard.iter() {
                    let mut st = s.status.lock().unwrap();
                    if *st == "Active" {
                        *st = "Pending".into();
                    }
                    s.speed_bps.store(0, Ordering::Relaxed);
                }
            }
            let paused_elapsed_ms = (base_elapsed_ms + started_at.elapsed().as_millis() as u64).max(1);
            self.sync_segments_to_item(&dl_id_rep, &segs_rep, 0, 0, None, paused_elapsed_ms, Vec::new(), true)
                .await;
            return Err("Paused".into());
        }

        // Verify all segments genuinely finished before finalizing the output file!
        let final_bytes = sum_downloaded_bytes(&segs_rep).await;
        if let Some(expected_total) = total_bytes {
            if expected_total > 0 && final_bytes < expected_total {
                return Err(format!(
                    "Transfer ended prematurely ({final_bytes} / {expected_total} bytes received)"
                ));
            }
        }

        // Finalize segment state
        let final_elapsed_ms = (base_elapsed_ms + started_at.elapsed().as_millis() as u64).max(1);
        let total_elapsed_secs = (final_elapsed_ms as f64 / 1000.0).max(0.2);
        let final_avg_bps = ((final_bytes as f64 * 8.0) / total_elapsed_secs) as u64;
        self.sync_segments_to_item(
            &dl_id_rep,
            &segs_rep,
            0,
            final_avg_bps,
            Some(0),
            final_elapsed_ms,
            Vec::new(),
            true,
        )
        .await;

        // Optional File Integrity Checksum Verification (SHA-256 or MD5)
        let (expected_hash, hash_algo) = {
            let mut items = self.items.lock().await;
            if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
                if item.checksum_algorithm.is_some() {
                    item.status = DownloadStatus::Verifying;
                } else {
                    item.status = DownloadStatus::Merging;
                }
                (
                    item.expected_checksum.clone(),
                    item.checksum_algorithm.clone(),
                )
            } else {
                (None, None)
            }
        };
        self.emit_downloads_updated().await;

        if let Some(algo) = hash_algo {
            let digest = compute_file_checksum(&part_path, &algo).await?;
            let verified = expected_hash
                .as_ref()
                .map(|exp| exp.eq_ignore_ascii_case(&digest));
            {
                let mut items = self.items.lock().await;
                if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
                    item.computed_checksum = Some(digest.clone());
                    item.checksum_verified = verified;
                    self.db.save_download(item);
                }
            }
            if verified == Some(false) {
                return Err(format!(
                    "{algo} integrity checksum mismatch! Expected {}, computed {}",
                    expected_hash.unwrap_or_default(),
                    digest
                ));
            }
        }

        // Atomic rename <target>.nfdl -> <target>
        if Path::new(target_path).exists() {
            let _ = tokio::fs::remove_file(target_path).await;
        }
        tokio::fs::rename(&part_path, target_path)
            .await
            .map_err(|e| format!("Failed to finalize output file: {e}"))?;

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn sync_segments_to_item(
        &self,
        download_id: &str,
        shared_segments: &Arc<Mutex<Vec<Arc<SharedSegmentState>>>>,
        speed_bps: u64,
        avg_speed_bps: u64,
        eta_seconds: Option<u64>,
        elapsed_ms: u64,
        active_paths: Vec<ActivePathContribution>,
        persist_to_sqlite: bool,
    ) {
        let segs_guard = shared_segments.lock().await;
        let mut out_segs = Vec::with_capacity(segs_guard.len());
        let mut total_done = 0u64;
        for (idx, s) in segs_guard.iter().enumerate() {
            let dl = s.downloaded_bytes.load(Ordering::Relaxed);
            total_done += dl;
            out_segs.push(DownloadSegmentInfo {
                index: idx,
                start_byte: s.start_byte,
                end_byte: s.end_byte.load(Ordering::Relaxed),
                downloaded_bytes: dl,
                status: s.status.lock().unwrap().clone(),
                assigned_interface_id: s.assigned_if_id.lock().unwrap().clone(),
                assigned_interface_name: s.assigned_if_name.lock().unwrap().clone(),
                speed_bps: s.speed_bps.load(Ordering::Relaxed),
                retries: s.retries.load(Ordering::Relaxed) as u32,
            });
        }
        drop(segs_guard);

        let mut items = self.items.lock().await;
        if let Some(item) = items.iter_mut().find(|d| d.id == download_id) {
            item.downloaded_bytes = total_done;
            item.speed_bps = speed_bps;
            if avg_speed_bps > 0 {
                item.avg_speed_bps = avg_speed_bps;
            }
            item.eta_seconds = eta_seconds;
            item.elapsed_ms = elapsed_ms;
            item.segments = out_segs;
            item.active_paths = active_paths;
            if persist_to_sqlite {
                self.db.save_download(item);
            }
        }
    }
}

struct WorkerAliveGuard<'a>(&'a AtomicUsize);

impl Drop for WorkerAliveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Creates or opens `<target>.nfdl`, enables Windows NTFS Sparse file allocation (`FSCTL_SET_SPARSE`)
/// so multi-hundred-gigabyte segmented downloads never block zero-filling disk sectors, and sets file size.
pub async fn prepare_part_file(part_path: &Path, total_bytes: Option<u64>) -> Result<bool, String> {
    let path_owned = part_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(&path_owned)
            .map_err(|e| format!("Cannot open temporary file: {e}"))?;

        let sparse_ok = set_windows_sparse_file(&file);

        if let Some(tot) = total_bytes {
            let cur_len = file.metadata().map(|m| m.len()).unwrap_or(0);
            if cur_len < tot && (sparse_ok || tot <= 64 * 1024 * 1024) {
                file.set_len(tot)
                    .map_err(|e| format!("Disk pre-allocation failed: {e}"))?;
            }
        }

        Ok(sparse_ok)
    })
    .await
    .map_err(|e| format!("File preparation join error: {e}"))?
}

#[cfg(windows)]
fn set_windows_sparse_file(file: &std::fs::File) -> bool {
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            hDevice: *mut std::ffi::c_void,
            dwIoControlCode: u32,
            lpInBuffer: *const std::ffi::c_void,
            nInBufferSize: u32,
            lpOutBuffer: *mut std::ffi::c_void,
            nOutBufferSize: u32,
            lpBytesReturned: *mut u32,
            lpOverlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    const FSCTL_SET_SPARSE: u32 = 0x000900C4;
    let mut bytes_returned: u32 = 0;
    let rc = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as *mut std::ffi::c_void,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    rc != 0
}

#[cfg(not(windows))]
fn set_windows_sparse_file(_file: &std::fs::File) -> bool {
    true
}

#[allow(clippy::too_many_arguments)]
async fn worker_loop(
    worker_idx: usize,
    primary_route: PathRoute,
    fallback_routes: Vec<PathRoute>,
    shared_segments: Arc<Mutex<Vec<Arc<SharedSegmentState>>>>,
    path_bytes: Arc<StdMutex<HashMap<String, (String, InterfaceKind, u64, bool)>>>,
    ctrl: Arc<ActiveTaskControl>,
    coord: Arc<TransferCoordination>,
    logger: AppLogger,
    url: String,
    part_path: PathBuf,
    is_range_mode: bool,
    db: Arc<Database>,
) -> Result<(), String> {
    let _alive_guard = WorkerAliveGuard(&coord.alive_workers);
    let mut current_route = primary_route;

    // Stagger secondary workers briefly behind Worker #0 so single-stream (k=1) & IP-locked servers
    // cleanly establish the primary stream first without triggering false rate-limit rejections!
    if worker_idx > 0 {
        if !coord.ever_streamed.load(Ordering::Relaxed) {
            tokio::select! {
                biased;
                _ = ctrl.stop_notify.notified() => return Ok(()),
                _ = tokio::time::timeout(Duration::from_millis(350), coord.first_stream_ready.notified()) => {}
            }
        }
        let stagger_ms = (worker_idx as u64).min(8) * 80;
        tokio::select! {
            biased;
            _ = ctrl.stop_notify.notified() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(stagger_ms)) => {}
        }
        if coord.concurrency_capped.load(Ordering::Relaxed) {
            return Ok(());
        }
    }

    loop {
        if ctrl.cancel_flag.load(Ordering::Relaxed) || ctrl.pause_flag.load(Ordering::Relaxed) {
            return Ok(());
        }
        if worker_idx > 0 && coord.concurrency_capped.load(Ordering::Relaxed) {
            return Ok(());
        }

        // Switch away immediately if current_route was discovered to be IP-restricted (401/403)
        if coord
            .banned_route_ids
            .lock()
            .unwrap()
            .contains(&current_route.interface_id)
        {
            if let Some(next_r) = select_non_banned_route(&fallback_routes, &coord, worker_idx) {
                current_route = next_r;
            }
        }

        let allow_steal = is_range_mode && !coord.concurrency_capped.load(Ordering::Relaxed);
        let acquired = acquire_or_steal_segment(&shared_segments, allow_steal).await;
        let Some(seg) = acquired else {
            return Ok(()); // All segments complete!
        };

        *seg.assigned_if_id.lock().unwrap() = Some(current_route.interface_id.clone());
        *seg.assigned_if_name.lock().unwrap() = Some(current_route.interface_name.clone());

        let mut attempt = 0usize;
        loop {
            if ctrl.cancel_flag.load(Ordering::Relaxed) || ctrl.pause_flag.load(Ordering::Relaxed) {
                *seg.status.lock().unwrap() = "Pending".into();
                return Ok(());
            }

            let Some(active_url) = pick_url_for_route(&current_route.interface_id, &coord, &url)
            else {
                // All candidate URLs returned 401/403 on current_route!
                coord
                    .banned_route_ids
                    .lock()
                    .unwrap()
                    .insert(current_route.interface_id.clone());
                if let Some(next_r) =
                    select_non_banned_route(&fallback_routes, &coord, worker_idx + attempt)
                {
                    if next_r.interface_id != current_route.interface_id {
                        current_route = next_r;
                        *seg.assigned_if_id.lock().unwrap() =
                            Some(current_route.interface_id.clone());
                        *seg.assigned_if_name.lock().unwrap() =
                            Some(current_route.interface_name.clone());
                        continue;
                    }
                }
                if coord.active_streaming_workers.load(Ordering::SeqCst) > 0 {
                    *seg.status.lock().unwrap() = "Pending".into();
                    seg.speed_bps.store(0, Ordering::Relaxed);
                    return Ok(());
                }
                *seg.status.lock().unwrap() = "Pending".into();
                return Err(format!(
                    "HTTP 403 Forbidden on {} — Signed download link is locked to your previous IP or expired. Click 'Refresh / Add Wi-Fi Link' and paste a fresh link to continue from saved progress.",
                    current_route.interface_name
                ));
            };

            let res = download_single_segment(
                &current_route,
                &seg,
                &shared_segments,
                &path_bytes,
                &ctrl,
                &coord,
                &active_url,
                &part_path,
                is_range_mode,
                &db,
            )
            .await;

            match res {
                Ok(()) => {
                    coord
                        .route_preferred_url
                        .lock()
                        .unwrap()
                        .insert(current_route.interface_id.clone(), active_url);
                    *seg.status.lock().unwrap() = "Completed".into();
                    seg.speed_bps.store(0, Ordering::Relaxed);
                    break;
                }
                Err(_)
                    if ctrl.pause_flag.load(Ordering::Relaxed)
                        || ctrl.cancel_flag.load(Ordering::Relaxed) =>
                {
                    *seg.status.lock().unwrap() = "Pending".into();
                    return Ok(());
                }
                Err(e) => {
                    let is_auth_or_ip_reject = e.contains("HTTP 401") || e.contains("HTTP 403");
                    let is_rate_or_cap_reject = e.contains("HTTP 429")
                        || e.contains("HTTP 503")
                        || e.contains("HTTP 403")
                        || e.contains("Network request failed");

                    // Record URL-level 401/403 rejection on this interface and immediately try any alternate mirror URL!
                    if is_auth_or_ip_reject {
                        {
                            let mut rej = coord.route_rejected_urls.lock().unwrap();
                            rej.entry(current_route.interface_id.clone())
                                .or_default()
                                .insert(active_url.clone());
                        }
                        if pick_url_for_route(&current_route.interface_id, &coord, &url).is_some() {
                            continue;
                        }

                        // No more candidate URLs work on current_route: switch to another interface if available!
                        if fallback_routes.len() > 1 {
                            let newly_banned = coord
                                .banned_route_ids
                                .lock()
                                .unwrap()
                                .insert(current_route.interface_id.clone());
                            if newly_banned {
                                logger.info(
                                    "DOWNLOAD",
                                    format!(
                                        "Interface '{}' rejected by server (IP-locked token) — add a link generated on '{}' via 'Refresh / Add Wi-Fi Link' to bond both networks simultaneously",
                                        current_route.interface_name,
                                        current_route.interface_name
                                    ),
                                );
                            }
                            if let Some(next_r) =
                                select_non_banned_route(&fallback_routes, &coord, worker_idx)
                            {
                                if next_r.interface_id != current_route.interface_id {
                                    current_route = next_r;
                                    *seg.assigned_if_id.lock().unwrap() =
                                        Some(current_route.interface_id.clone());
                                    *seg.assigned_if_name.lock().unwrap() =
                                        Some(current_route.interface_name.clone());
                                    continue;
                                }
                            }
                        } else {
                            // Only 1 interface is connected and all URLs returned 401/403 on it — fail fast with clear guidance!
                            *seg.status.lock().unwrap() = "Pending".into();
                            return Err(format!(
                                "HTTP 403 Forbidden on {} — Signed download link is locked to your previous IP or expired. Click 'Refresh / Add Wi-Fi Link' and paste a fresh link to continue from saved progress.",
                                current_route.interface_name
                            ));
                        }
                    }

                    // Case 2: Server enforces a concurrent stream cap (e.g. k=1 on dlproxy.uk / file hosters)
                    // while another worker IS actively streaming! Step aside gracefully without aborting active streams!
                    let active_streams = coord.active_streaming_workers.load(Ordering::SeqCst);
                    if active_streams > 0
                        && is_rate_or_cap_reject
                        && (e.contains("HTTP 429") || e.contains("HTTP 503") || attempt >= 1)
                    {
                        coord.concurrency_capped.store(true, Ordering::Relaxed);
                        if !coord.logged_cap_notice.swap(true, Ordering::Relaxed) {
                            logger.info(
                                "DOWNLOAD",
                                format!(
                                    "Server limits concurrent connections ({active_streams} active stream) — continuing smoothly without dropping download"
                                ),
                            );
                        }
                        *seg.status.lock().unwrap() = "Pending".into();
                        seg.speed_bps.store(0, Ordering::Relaxed);
                        return Ok(());
                    }

                    attempt += 1;
                    seg.retries.fetch_add(1, Ordering::Relaxed);
                    if attempt >= 6 {
                        if coord.active_streaming_workers.load(Ordering::SeqCst) > 0 {
                            *seg.status.lock().unwrap() = "Pending".into();
                            seg.speed_bps.store(0, Ordering::Relaxed);
                            return Ok(());
                        }
                        *seg.status.lock().unwrap() = "Failed".into();
                        return Err(format!(
                            "Segment failed after {attempt} retries across available interfaces: {e}"
                        ));
                    }

                    // Failover to another non-banned active network interface route
                    if let Some(next_r) =
                        select_non_banned_route(&fallback_routes, &coord, worker_idx + attempt)
                    {
                        current_route = next_r;
                        *seg.assigned_if_id.lock().unwrap() =
                            Some(current_route.interface_id.clone());
                        *seg.assigned_if_name.lock().unwrap() =
                            Some(current_route.interface_name.clone());
                    }

                    let backoff_ms = 400 * attempt as u64;
                    tokio::select! {
                        biased;
                        _ = ctrl.stop_notify.notified() => {
                            *seg.status.lock().unwrap() = "Pending".into();
                            return Ok(());
                        }
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    }
                }
            }
        }
    }
}

fn pick_url_for_route(
    route_id: &str,
    coord: &TransferCoordination,
    fallback_url: &str,
) -> Option<String> {
    let rejected = coord
        .route_rejected_urls
        .lock()
        .unwrap()
        .get(route_id)
        .cloned()
        .unwrap_or_default();

    if let Some(pref) = coord.route_preferred_url.lock().unwrap().get(route_id) {
        if !rejected.contains(pref) {
            return Some(pref.clone());
        }
    }

    for cand in &coord.candidate_urls {
        if !rejected.contains(cand) {
            return Some(cand.clone());
        }
    }

    if coord.candidate_urls.is_empty() && !rejected.contains(fallback_url) {
        return Some(fallback_url.to_string());
    }

    None
}

fn select_non_banned_route(
    routes: &[PathRoute],
    coord: &TransferCoordination,
    seed: usize,
) -> Option<PathRoute> {
    if routes.is_empty() {
        return None;
    }
    let banned = coord.banned_route_ids.lock().unwrap();
    let eligible: Vec<&PathRoute> = routes
        .iter()
        .filter(|r| !banned.contains(&r.interface_id))
        .collect();
    if eligible.is_empty() {
        return None;
    }
    Some(eligible[seed % eligible.len()].clone())
}

async fn acquire_or_steal_segment(
    shared_segments: &Arc<Mutex<Vec<Arc<SharedSegmentState>>>>,
    allow_steal: bool,
) -> Option<Arc<SharedSegmentState>> {
    let mut segs = shared_segments.lock().await;

    // First look for any Pending segment
    for s in segs.iter() {
        let mut st = s.status.lock().unwrap();
        if *st == "Pending" {
            *st = "Active".into();
            return Some(s.clone());
        }
    }

    if !allow_steal || segs.len() >= 32 {
        return None;
    }

    // Dynamic Work-Stealing: Find active segment with largest remaining bytes >= 2 MiB and split it in half!
    let mut best_victim: Option<Arc<SharedSegmentState>> = None;
    let mut best_rem = 0u64;

    for s in segs.iter() {
        if *s.status.lock().unwrap() == "Active" {
            let cur_pos = s.start_byte + s.downloaded_bytes.load(Ordering::Relaxed);
            let end = s.end_byte.load(Ordering::Relaxed);
            if end > cur_pos {
                let rem = end - cur_pos + 1;
                if rem >= MIN_SPLITTABLE_REMAINING_BYTES && rem > best_rem {
                    best_rem = rem;
                    best_victim = Some(s.clone());
                }
            }
        }
    }

    if let Some(victim) = best_victim {
        let cur_pos = victim.start_byte + victim.downloaded_bytes.load(Ordering::Relaxed);
        let old_end = victim.end_byte.load(Ordering::Relaxed);
        if old_end > cur_pos + MIN_SPLITTABLE_REMAINING_BYTES / 2 {
            let mid = cur_pos + (old_end - cur_pos) / 2;
            victim.end_byte.store(mid, Ordering::Relaxed);

            let stolen = Arc::new(SharedSegmentState {
                start_byte: mid + 1,
                end_byte: AtomicU64::new(old_end),
                downloaded_bytes: AtomicU64::new(0),
                status: StdMutex::new("Active".into()),
                assigned_if_id: StdMutex::new(None),
                assigned_if_name: StdMutex::new(None),
                speed_bps: AtomicU64::new(0),
                retries: AtomicU64::new(0),
            });
            segs.push(stolen.clone());
            return Some(stolen);
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
async fn download_single_segment(
    route: &PathRoute,
    seg: &Arc<SharedSegmentState>,
    shared_segments: &Arc<Mutex<Vec<Arc<SharedSegmentState>>>>,
    path_bytes: &Arc<StdMutex<HashMap<String, (String, InterfaceKind, u64, bool)>>>,
    ctrl: &Arc<ActiveTaskControl>,
    coord: &Arc<TransferCoordination>,
    url: &str,
    part_path: &Path,
    is_range_mode: bool,
    db: &Arc<Database>,
) -> Result<(), String> {
    if ctrl.cancel_flag.load(Ordering::Relaxed) || ctrl.pause_flag.load(Ordering::Relaxed) {
        return Err("Interrupted".into());
    }

    let already = seg.downloaded_bytes.load(Ordering::Relaxed);
    let range_start = seg.start_byte + already;
    let initial_end = seg.end_byte.load(Ordering::Relaxed);

    if is_range_mode && initial_end > 0 && range_start > initial_end {
        return Ok(());
    }

    let mut req = route.client.get(url);
    let requested_range = if is_range_mode && initial_end > 0 {
        req = req.header(
            reqwest::header::RANGE,
            format!("bytes={range_start}-{initial_end}"),
        );
        true
    } else if already > 0 {
        if initial_end > 0 && range_start <= initial_end {
            req = req.header(
                reqwest::header::RANGE,
                format!("bytes={range_start}-{initial_end}"),
            );
        } else {
            req = req.header(reqwest::header::RANGE, format!("bytes={range_start}-"));
        }
        true
    } else {
        false
    };

    let send_res = tokio::select! {
        biased;
        _ = ctrl.stop_notify.notified() => return Err("Interrupted".into()),
        timed = tokio::time::timeout(Duration::from_secs(25), req.send()) => {
            timed.map_err(|_| format!("Connection timed out on {}", route.interface_name))?
        }
    };

    let resp = send_res
        .map_err(|e| format!("Network request failed on {}: {e}", route.interface_name))?;

    let status = resp.status();
    if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(format!(
            "HTTP {} from server on {}",
            status, route.interface_name
        ));
    }

    // Mark this stream & interface as actively streaming!
    let _stream_guard = StreamingGuard::enter(&coord.active_streaming_workers);
    {
        let mut ver = coord.verified_route_id.lock().unwrap();
        if ver.is_none() {
            *ver = Some(route.interface_id.clone());
        }
    }
    if !coord.ever_streamed.swap(true, Ordering::Relaxed) {
        coord.first_stream_ready.notify_waiters();
    }

    // Determine exact file write offset based on whether the server honored our Range header (206 Partial Content)
    let mut effective_range_mode = is_range_mode;
    let mut write_offset = if status == reqwest::StatusCode::PARTIAL_CONTENT {
        range_start
    } else if requested_range && range_start > 0 {
        if seg.start_byte > 0 {
            return Err(format!(
                "Server returned HTTP {} instead of 206 Partial Content for byte range starting at {}",
                status, range_start
            ));
        }
        seg.downloaded_bytes.store(0, Ordering::Relaxed);
        effective_range_mode = false;
        0
    } else {
        // Server returned 200 OK for offset 0 even if Range was requested: collapse untouched segments into single stream!
        if requested_range && seg.start_byte == 0 {
            coord.concurrency_capped.store(true, Ordering::Relaxed);
            effective_range_mode = false;
            let mut segs_g = shared_segments.lock().await;
            let max_end = segs_g
                .iter()
                .map(|s| s.end_byte.load(Ordering::Relaxed))
                .max()
                .unwrap_or(0);
            seg.end_byte.store(max_end, Ordering::Relaxed);
            segs_g.retain(|s| Arc::ptr_eq(s, seg));
        }
        seg.downloaded_bytes.store(0, Ordering::Relaxed);
        0
    };

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .open(part_path)
        .await
        .map_err(|e| format!("File open failed: {e}"))?;

    file.seek(SeekFrom::Start(write_offset))
        .await
        .map_err(|e| format!("File seek failed: {e}"))?;

    // 512 KiB buffered writer reduces cross-thread disk write syscalls by 98% on high-speed streams!
    let mut writer = BufWriter::with_capacity(512 * 1024, file);
    let mut stream = resp.bytes_stream();
    let mut window_bytes = 0u64;
    let mut window_start = Instant::now();

    loop {
        if ctrl.cancel_flag.load(Ordering::Relaxed) || ctrl.pause_flag.load(Ordering::Relaxed) {
            let _ = writer.flush().await;
            return Err("Interrupted".into());
        }

        let next_item = tokio::select! {
            biased;
            _ = ctrl.stop_notify.notified() => {
                let _ = writer.flush().await;
                return Err("Interrupted".into());
            }
            timed = tokio::time::timeout(Duration::from_secs(30), stream.next()) => {
                match timed {
                    Ok(opt) => opt,
                    Err(_) => {
                        let _ = writer.flush().await;
                        return Err(format!("Stream read timed out on {}", route.interface_name));
                    }
                }
            }
        };

        let Some(chunk_res) = next_item else {
            break;
        };

        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                let _ = writer.flush().await;
                return Err(format!("Stream read error on {}: {e}", route.interface_name));
            }
        };
        if chunk.is_empty() {
            continue;
        }

        // Respect dynamic end_byte in case work-stealing shrank our segment while we were streaming!
        let current_end = seg.end_byte.load(Ordering::Relaxed);
        let to_write = if effective_range_mode && current_end > 0 {
            if write_offset > current_end {
                break;
            }
            let max_rem = (current_end - write_offset + 1) as usize;
            chunk.len().min(max_rem)
        } else {
            chunk.len()
        };

        if let Err(e) = writer.write_all(&chunk[..to_write]).await {
            let _ = writer.flush().await;
            return Err(format!("Disk write error: {e}"));
        }

        write_offset += to_write as u64;
        seg.downloaded_bytes
            .fetch_add(to_write as u64, Ordering::Relaxed);

        {
            let mut pmap = path_bytes.lock().unwrap();
            let entry = pmap.entry(route.interface_id.clone()).or_insert_with(|| {
                (
                    route.interface_name.clone(),
                    route.kind,
                    0,
                    route.via_tunnel,
                )
            });
            entry.2 += to_write as u64;
        }

        // Update per-segment instantaneous speed & enforce token-bucket speed limit
        window_bytes += to_write as u64;
        let elapsed = window_start.elapsed().as_secs_f64();
        if elapsed >= 0.25 {
            seg.speed_bps
                .store(((window_bytes as f64 * 8.0) / elapsed) as u64, Ordering::Relaxed);

            let task_limit = ctrl.speed_limit_bps.load(Ordering::Relaxed);
            let global_limit = db.get_settings().global_speed_limit_bps.unwrap_or(0);
            let effective_limit = match (task_limit, global_limit) {
                (0, 0) => 0,
                (a, 0) => a,
                (0, b) => b,
                (a, b) => a.min(b),
            };
            if effective_limit > 0 {
                let target_secs = (window_bytes as f64 * 8.0) / (effective_limit as f64 / 2.0);
                if target_secs > elapsed {
                    let sleep_dur = Duration::from_secs_f64((target_secs - elapsed).min(1.0));
                    tokio::select! {
                        biased;
                        _ = ctrl.stop_notify.notified() => {
                            let _ = writer.flush().await;
                            return Err("Interrupted".into());
                        }
                        _ = tokio::time::sleep(sleep_dur) => {}
                    }
                }
            }

            window_bytes = 0;
            window_start = Instant::now();
        }

        if effective_range_mode && current_end > 0 && write_offset > seg.end_byte.load(Ordering::Relaxed) {
            break;
        }
    }

    writer
        .flush()
        .await
        .map_err(|e| format!("File flush failed: {e}"))?;
    Ok(())
}

async fn sum_downloaded_bytes(
    shared_segments: &Arc<Mutex<Vec<Arc<SharedSegmentState>>>>,
) -> u64 {
    let segs = shared_segments.lock().await;
    segs.iter()
        .map(|s| s.downloaded_bytes.load(Ordering::Relaxed))
        .sum()
}

fn build_weighted_route_ring(routes: &[PathRoute]) -> Vec<PathRoute> {
    let mut ring = Vec::new();
    for r in routes {
        let slots = ((r.weight_pct / 10.0).round() as usize).clamp(1, 10);
        for _ in 0..slots {
            ring.push(r.clone());
        }
    }
    if ring.is_empty() && !routes.is_empty() {
        ring.push(routes[0].clone());
    }
    ring
}

pub fn build_http_client(socks_port: Option<u16>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .connect_timeout(Duration::from_secs(20))
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_keepalive(Some(Duration::from_secs(15)))
        .redirect(reqwest::redirect::Policy::limited(10))
        .tcp_nodelay(true);

    if let Some(port) = socks_port {
        let proxy = reqwest::Proxy::all(format!("socks5h://127.0.0.1:{port}"))
            .map_err(|e| format!("Proxy config error: {e}"))?;
        builder = builder.proxy(proxy);
    }

    builder
        .build()
        .map_err(|e| format!("HTTP client init error: {e}"))
}

async fn compute_file_checksum(path: &Path, algorithm: &str) -> Result<String, String> {
    let mut file = File::open(path)
        .await
        .map_err(|e| format!("Cannot open file for checksum verification: {e}"))?;
    let mut buf = vec![0u8; 256 * 1024];

    if algorithm.eq_ignore_ascii_case("MD5") {
        let mut hasher = Md5::new();
        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| format!("Checksum read error: {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    } else {
        let mut hasher = Sha256::new();
        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| format!("Checksum read error: {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        return format!("{:.2}s", (ms as f64 / 1000.0).max(0.01));
    }
    let total_secs = ms as f64 / 1000.0;
    if total_secs < 60.0 {
        return format!("{total_secs:.1}s");
    }
    let total_whole_secs = ms / 1000;
    if total_whole_secs < 3600 {
        let mins = total_whole_secs / 60;
        let rem_secs = (ms % 60_000) as f64 / 1000.0;
        return format!("{mins}m {rem_secs:.1}s");
    }
    let hours = total_whole_secs / 3600;
    let mins = (total_whole_secs % 3600) / 60;
    let secs = total_whole_secs % 60;
    format!("{hours}h {mins}m {secs}s")
}


