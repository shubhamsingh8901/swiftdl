//! The download list: queueing, persistence, live progress, and the bridge
//! between the engine and the UI. All state sits behind one mutex that is
//! never held across an `.await`.

use crate::settings::Settings;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use swiftdl_engine::header::{HeaderMap, HeaderName, HeaderValue};
use swiftdl_engine::{CancellationToken, Client, Outcome, Progress, Request, SpeedLimiter};
use tauri::{AppHandle, Emitter};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Downloading,
    Paused,
    Completed,
    Error,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: u64,
    pub url: String,
    pub filename: String,
    pub path: PathBuf,
    pub size: Option<u64>,
    pub downloaded: u64,
    pub status: Status,
    pub error: Option<String>,
    pub category: String,
    /// Empty is the default queue.
    #[serde(default)]
    pub queue: String,
    /// This download's own speed cap in KiB/s; 0 = no cap. The app-wide
    /// `Settings::speed_limit_kib` still applies on top of it.
    #[serde(default)]
    pub speed_limit_kib: u64,
    pub added_at: u64,
    pub completed_at: Option<u64>,
    pub resumable: bool,
    /// Cookie/Referer/User-Agent captured by the browser extension. Kept so
    /// resuming still works on sites that need a login; cleared on completion.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Missing byte ranges, for the connection map. Empty when complete or
    /// when the server can't do ranges.
    #[serde(default)]
    pub remaining: Vec<(u64, u64)>,
    /// Live `(start, pos, end)` per connection segment, for the download
    /// window's connection view.
    #[serde(default, skip_deserializing)]
    pub segments: Vec<(u64, u64, u64)>,
    /// Bytes per second, smoothed. Live only, not meaningful on disk.
    #[serde(default, skip_deserializing)]
    pub speed: f64,
    #[serde(default, skip_deserializing)]
    pub connections: usize,
    /// yt-dlp format for downloads from video sites (YouTube and others),
    /// which go through yt-dlp instead of the engine.
    #[serde(default)]
    pub format: Option<String>,
    /// For a torrent or magnet link: the files chosen (empty = all). Its
    /// presence marks the download as a torrent.
    #[serde(default)]
    pub torrent_files: Option<Vec<usize>>,
    /// Live status text, such as "Merging video and audio".
    #[serde(default, skip_deserializing)]
    pub note: Option<String>,
    /// SHA-256 the user gave to check the finished file against.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Other addresses of the same file (from a Metalink).
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// The finished file matched `checksum`.
    #[serde(default)]
    pub verified: bool,
}

/// A download sent by the browser extension, waiting for the user to
/// confirm it in the Add dialog.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Incoming {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    /// A video's qualities, read by the extension from the page itself, so
    /// the New download window can show them without asking yt-dlp.
    #[serde(default)]
    pub qualities: Option<Vec<crate::media::Quality>>,
    /// Which of `qualities` the user clicked.
    #[serde(default)]
    pub pick: Option<usize>,
}

impl Incoming {
    /// A usable file name sent by the extension (e.g. a video page's title),
    /// if it has an extension; otherwise the server's name is better.
    pub fn suggested_name(&self) -> Option<String> {
        let name: String = self.filename.as_deref()?.chars().map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c }).collect();
        let name = name.trim().trim_end_matches('.').to_string();
        Path::new(&name).extension().is_some().then_some(name)
    }

    pub fn headers(&self) -> Vec<(String, String)> {
        let mut h = vec![];
        if let Some(c) = self.cookies.as_ref().filter(|c| !c.is_empty()) {
            h.push(("Cookie".into(), c.clone()));
        }
        if let Some(r) = self.referrer.as_ref().filter(|r| !r.is_empty()) {
            h.push(("Referer".into(), r.clone()));
        }
        if let Some(u) = self.user_agent.as_ref().filter(|u| !u.is_empty()) {
            h.push(("User-Agent".into(), u.clone()));
        }
        h
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddRequest {
    pub url: String,
    pub filename: String,
    pub dir: PathBuf,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// False adds it paused ("Download later").
    pub start: bool,
    /// Label of the window this was added from (the "New download"
    /// window), which then becomes the download's progress window.
    #[serde(default)]
    pub window: Option<String>,
    /// yt-dlp format, for a video-site download (see `Item::format`).
    #[serde(default)]
    pub format: Option<String>,
    /// Expected size, when known up front (video qualities).
    #[serde(default)]
    pub size: Option<u64>,
    /// SHA-256 to check the finished file against.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Other addresses of the same file.
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// A torrent: the files to download (see `Item::torrent_files`).
    #[serde(default)]
    pub torrent_files: Option<Vec<usize>>,
}

struct Running {
    path: PathBuf,
    cancel: CancellationToken,
    progress: Arc<Progress>,
    last: (u64, Instant),
    speed: f64,
    note: crate::media::Note,
    /// This download's own limiter, with the app-wide limiter as its parent.
    limiter: Arc<SpeedLimiter>,
    /// The per-download cap in KiB/s last given to `limiter`.
    limit_kib: u64,
}

struct Inner {
    items: Vec<Item>,
    settings: Settings,
    running: HashMap<u64, Running>,
    pending: Vec<Incoming>,
    /// Downloads caught from the browser, waiting in a "New download" window.
    confirms: HashMap<u64, Incoming>,
    next_confirm: u64,
    /// Download id -> label of the window showing its progress.
    windows: HashMap<u64, String>,
    /// Plain-file downloads asked to ignore saved progress on their next start.
    restart: std::collections::HashSet<u64>,
    next_id: u64,
    dirty: bool,
}

pub struct DownloadManager {
    app: AppHandle,
    client: Client,
    limiter: Arc<SpeedLimiter>,
    /// The tray's "Ignore speed limit" is on.
    limit_off: std::sync::atomic::AtomicBool,
    data_dir: PathBuf,
    inner: Mutex<Inner>,
}

impl DownloadManager {
    pub fn new(app: AppHandle, data_dir: PathBuf, default_download_dir: PathBuf) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        let mut settings: Settings = load_json(&data_dir.join("settings.json")).unwrap_or_default();
        settings.tidy_categories();
        if settings.download_dir.as_os_str().is_empty() {
            settings.download_dir = default_download_dir;
        }
        let mut items: Vec<Item> = load_json(&data_dir.join("downloads.json")).unwrap_or_default();
        tidy_loaded_items(&mut items, &settings.queues);
        for item in &mut items {
            if item.status != Status::Completed && item.remaining.is_empty() {
                item.remaining = swiftdl_engine::saved_remaining(&item.path).unwrap_or_default();
            }
        }
        let next_id = items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
        Ok(Arc::new(Self {
            app,
            client: {
                crate::media::set_proxy(&settings.proxy);
                crate::media::set_bind(&settings.bind_address);
                swiftdl_engine::build_client_opts(&settings.proxy, &settings.bind_address)?
            },
            limit_off: std::sync::atomic::AtomicBool::new(false),
            limiter: Arc::new(SpeedLimiter::new(settings.speed_limit_kib * 1024)),
            data_dir,
            inner: Mutex::new(Inner {
                items,
                settings,
                running: HashMap::new(),
                pending: vec![],
                confirms: HashMap::new(),
                next_confirm: 1,
                windows: HashMap::new(),
                restart: std::collections::HashSet::new(),
                next_id,
                dirty: false,
            }),
        }))
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn app_handle(&self) -> &AppHandle {
        &self.app
    }

    pub fn settings(&self) -> Settings {
        self.inner.lock().unwrap().settings.clone()
    }

    pub fn snapshot(&self) -> Vec<Item> {
        self.inner.lock().unwrap().items.clone()
    }

    /// Where a file of this category goes by default.
    pub fn default_dir(&self, category: &str) -> PathBuf {
        self.settings().category_dir(category)
    }

    /// The category of a file name, by the extensions set in Settings.
    pub fn category(&self, filename: &str) -> String {
        self.settings().category_of(filename)
    }

    pub fn add(self: &Arc<Self>, req: AddRequest) -> u64 {
        let filename = req.filename.trim().to_string();
        let path = swiftdl_engine::resolve_dest(&req.dir, &filename);
        // Before taking the lock: `category` takes it too (#32).
        let category = self.category(&filename);
        let id = {
            let mut g = self.inner.lock().unwrap();
            let id = g.next_id;
            g.next_id += 1;
            g.items.push(Item {
                id,
                url: req.url,
                filename: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(filename.clone()),
                category,
                queue: String::new(),
                speed_limit_kib: 0,
                path,
                size: req.size,
                downloaded: 0,
                status: if req.start { Status::Queued } else { Status::Paused },
                error: None,
                added_at: now_ms(),
                completed_at: None,
                resumable: true,
                headers: req.headers,
                remaining: vec![],
                segments: vec![],
                speed: 0.0,
                connections: 0,
                format: req.format,
                torrent_files: req.torrent_files,
                note: None,
                checksum: req.checksum,
                mirrors: req.mirrors,
                verified: false,
            });
            if let Some(label) = req.window {
                g.windows.insert(id, label);
            }
            id
        };
        self.changed();
        self.schedule();
        id
    }

    pub fn pause(self: &Arc<Self>, ids: &[u64]) {
        {
            let mut g = self.inner.lock().unwrap();
            for id in ids {
                if let Some(r) = g.running.get(id) {
                    r.cancel.cancel(); // the task marks it paused when it stops
                } else if let Some(item) = g.items.iter_mut().find(|i| i.id == *id && i.status == Status::Queued) {
                    item.status = Status::Paused;
                }
            }
        }
        self.changed();
    }

    pub fn resume(self: &Arc<Self>, ids: &[u64]) {
        {
            let mut g = self.inner.lock().unwrap();
            for item in g.items.iter_mut().filter(|i| ids.contains(&i.id)) {
                if matches!(item.status, Status::Paused | Status::Error) {
                    item.status = Status::Queued;
                    item.error = None;
                }
            }
        }
        self.changed();
        self.schedule();
    }

    /// Re-queues stopped downloads to start from byte 0 (discarding mismatched
    /// or non-resumable saved progress).
    pub fn restart(self: &Arc<Self>, ids: &[u64]) {
        {
            let mut g = self.inner.lock().unwrap();
            let marked = mark_restart(&mut g.items, ids);
            g.restart.extend(marked);
        }
        self.changed();
        self.schedule();
    }

    pub fn remove(self: &Arc<Self>, ids: &[u64], delete_files: bool) {
        let removed: Vec<Item> = {
            let mut g = self.inner.lock().unwrap();
            for id in ids {
                if let Some(r) = g.running.get(id) {
                    r.cancel.cancel();
                }
            }
            let (gone, keep) = std::mem::take(&mut g.items).into_iter().partition(|i| ids.contains(&i.id));
            g.items = keep;
            gone
        };
        for item in &removed {
            // Running ones clean up their own temp files when their task ends.
            if item.status != Status::Downloading {
                remove_temp_files(&item.path);
            }
            if delete_files && item.status == Status::Completed {
                let _ = std::fs::remove_file(&item.path);
            }
        }
        self.changed();
    }

    /// Makes the computer's start-up list match the setting.
    pub fn apply_autostart(&self) {
        use tauri_plugin_autostart::ManagerExt;
        let want = self.settings().run_at_startup;
        let launcher = self.app.autolaunch();
        match launcher.is_enabled() {
            Ok(now) if now != want => {
                if let Err(e) = if want { launcher.enable() } else { launcher.disable() } {
                    crate::log::line(&format!("could not change start with the computer: {e}"));
                }
            }
            Ok(_) => {}
            Err(e) => crate::log::line(&format!("could not read start with the computer: {e}")),
        }
    }

    pub fn set_settings(self: &Arc<Self>, mut settings: Settings) {
        settings.tidy_categories();
        crate::media::set_proxy(&settings.proxy);
        crate::media::set_bind(&settings.bind_address);
        self.apply_limit(settings.speed_limit_kib);
        if let Err(e) = crate::browser::offer_extension(settings.offer_extension) {
            crate::log::line(&format!("could not update browser extension offer: {e:#}"));
        }
        // Open windows (download windows) follow the theme at once.
        let _ = self.app.emit("settings", &settings);
        {
            let mut g = self.inner.lock().unwrap();
            clear_removed_queues(&mut g.items, &settings.queues);
            g.settings = settings;
        }
        self.changed();
        self.apply_autostart();
        self.save();
        self.schedule();
    }

    fn apply_limit(&self, kib: u64) {
        let off = self.limit_off.load(Ordering::Relaxed);
        self.limiter.set_rate(if off { 0 } else { kib * 1024 });
        // The tray's "Ignore speed limit" covers per-download caps too.
        for r in self.inner.lock().unwrap().running.values() {
            r.limiter.set_rate(if off { 0 } else { r.limit_kib.saturating_mul(1024) });
        }
    }

    /// The tray's "Ignore speed limit": flips it, and returns whether it is on.
    pub fn toggle_limit(&self) -> bool {
        let off = !self.limit_off.fetch_xor(true, Ordering::Relaxed);
        let kib = self.inner.lock().unwrap().settings.speed_limit_kib;
        self.apply_limit(kib);
        off
    }

    /// A Metalink link: fetches the list, then downloads the file from all its
    /// mirrors, checking the checksum it lists. Returns the file's name and
    /// how many addresses it has.
    pub async fn add_metalink(self: &Arc<Self>, url: &str) -> Result<(String, usize), String> {
        let text = self.client.get(url).send().await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?.text().await.map_err(|e| e.to_string())?;
        let m = crate::metalink::parse(&text).map_err(|e| format!("{e:#}"))?;
        let dir = self.default_dir(&self.category(&m.name));
        let n = m.urls.len();
        self.add(AddRequest {
            url: m.urls[0].clone(),
            filename: m.name.clone(),
            dir,
            headers: vec![],
            start: true,
            window: None,
            format: None,
            size: m.size,
            torrent_files: None,
            checksum: m.sha256,
            mirrors: m.urls[1..].to_vec(),
        });
        Ok((m.name, n))
    }

    /// Moves a waiting download to the front of the queue.
    pub fn download_next(&self, id: u64) -> bool {
        let moved = move_to_front_queued(&mut self.inner.lock().unwrap().items, id);
        if moved {
            self.changed();
            self.save();
        }
        moved
    }

    /// Move a stopped or queued item to a configured queue.
    pub fn set_queue(self: &Arc<Self>, id: u64, queue: String) -> Result<(), String> {
        let queue = queue.trim().to_string();
        {
            let mut g = self.inner.lock().unwrap();
            if !queue.is_empty() && !g.settings.queues.contains_key(&queue) {
                return Err("That queue no longer exists.".into());
            }
            let item = g.items.iter_mut().find(|item| item.id == id).ok_or("Download not found.")?;
            if item.status == Status::Downloading || item.status == Status::Completed {
                return Err("Pause the download before changing its queue.".into());
            }
            item.queue = queue;
        }
        self.changed();
        self.save();
        self.schedule();
        Ok(())
    }

    /// Sets one download's own speed cap in KiB/s (0 = no cap). It applies at
    /// once while the download is running, and at its next start otherwise.
    pub fn set_item_limit(self: &Arc<Self>, id: u64, kib: u64) -> Result<(), String> {
        let off = self.limit_off.load(Ordering::Relaxed);
        {
            let mut g = self.inner.lock().unwrap();
            let Some(item) = g.items.iter_mut().find(|i| i.id == id) else {
                return Err("Download not found.".into());
            };
            if item.status == Status::Completed {
                return Err("This download has already finished.".into());
            }
            if item.format.is_some() || item.torrent_files.is_some() || crate::ftp::is_ftp(&item.url) {
                return Err("Speed limits only apply to regular file downloads.".into());
            }
            item.speed_limit_kib = kib;
            if let Some(r) = g.running.get_mut(&id) {
                r.limit_kib = kib;
                r.limiter.set_rate(if off { 0 } else { kib.saturating_mul(1024) });
            }
        }
        self.changed();
        self.save();
        Ok(())
    }

    /// The chosen debrid service and its token.
    pub fn debrid(&self) -> (String, String) {
        let g = self.inner.lock().unwrap();
        (g.settings.debrid_provider.clone(), g.settings.debrid_token.clone())
    }

    pub fn item(&self, id: u64) -> Option<Item> {
        self.inner.lock().unwrap().items.iter().find(|i| i.id == id).cloned()
    }

    /// A download arrived from the browser extension. Like IDM, it gets its
    /// own small "New download" window rather than the main window.
    /// Starts looking a YouTube video up, so its download starts at once.
    pub fn prepare(self: &Arc<Self>, inc: &Incoming) {
        let (client, url, headers) = (self.client.clone(), inc.url.clone(), inc.headers());
        tauri::async_runtime::spawn(async move { crate::media::prepare(&client, &url, headers).await });
    }

    pub fn incoming(self: &Arc<Self>, inc: Incoming) {
        self.prepare(&inc);
        // A new address for a paused or failed download (its link expired and
        // was clicked again on the page): that download continues instead.
        if !crate::media::is_media_url(&inc.url) && !crate::torrent::is_torrent(&inc.url, inc.filename.as_deref()) && self.has_stopped_files() {
            let this = self.clone();
            tauri::async_runtime::spawn(async move {
                if !this.continue_with(&inc).await {
                    this.incoming_as_new(inc);
                }
            });
            return;
        }
        self.incoming_as_new(inc);
    }

    fn incoming_as_new(self: &Arc<Self>, inc: Incoming) {
        // Video sites always ask: there's a quality to choose.
        if self.settings().ask_before_download || crate::media::is_media_url(&inc.url) || crate::torrent::is_torrent(&inc.url, inc.filename.as_deref()) {
            self.new_download_window(inc);
            return;
        }
        self.add_quiet(inc);
    }

    /// A link from an AI assistant (MCP) or a script: started straight away,
    /// with no window. Videos download at `quality` ("high" = up to 1080p,
    /// "best" or "audio"); files get their real name from the server first,
    /// and a fresh link for a stopped download continues it.
    pub fn add_unattended(self: &Arc<Self>, url: &str, quality: Option<&str>) -> Result<(), String> {
        let url = url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("ftp://") || url.starts_with("magnet:")) {
            return Err("Only http, https, ftp and magnet links".into());
        }
        let inc = Incoming { url: url.to_string(), filename: None, referrer: None, cookies: None, user_agent: None, qualities: None, pick: None };
        let quality = match quality.unwrap_or("high") {
            q @ ("high" | "best" | "audio") => q.to_string(),
            other => return Err(format!("Unknown quality \"{other}\": use high, best or audio")),
        };
        if crate::torrent::is_torrent(url, None) {
            // A torrent's files are chosen in its window.
            self.new_download_window(inc);
        } else if crate::media::is_media_url(url) {
            self.prepare(&inc);
            self.add_video_quietly(inc, quality);
        } else {
            self.add_quiet(inc);
        }
        Ok(())
    }

    /// Links pasted in bulk (a list, or a pattern like `file[01-50].zip`):
    /// each is probed for its name and started, without a window per file.
    pub fn add_links(self: &Arc<Self>, text: &str) -> usize {
        let links = crate::batch::expand_links(text);
        for url in &links {
            let inc = Incoming { url: url.clone(), filename: None, referrer: None, cookies: None, user_agent: None, qualities: None, pick: None };
            if crate::media::is_media_url(url) || crate::torrent::is_torrent(url, None) {
                self.new_download_window(inc);
            } else {
                self.add_quiet(inc);
            }
        }
        links.len()
    }

    /// Probes for the real file name, then starts the download right away.
    fn add_quiet(self: &Arc<Self>, inc: Incoming) {
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            if this.has_stopped_files() && this.continue_with(&inc).await {
                return;
            }
            let headers = inc.headers();
            let probed = swiftdl_engine::probe(&this.client, &inc.url, &to_header_map(&headers)).await.ok().map(|r| r.filename);
            let filename = inc.suggested_name().or(probed).unwrap_or_else(|| "download.bin".into());
            let dir = this.default_dir(&this.category(&filename));
            this.add(AddRequest { url: inc.url, filename, dir, headers, start: true, window: None, format: None, size: None, torrent_files: None, checksum: None, mirrors: vec![] });
        });
    }

    /// Opens a "New download" window for `inc`.
    /// The videos picked from a playlist, each as its own download in the chosen
    /// shape ("high", "best" or "audio"). Returns how many were added.
    pub fn add_playlist(self: &Arc<Self>, entries: &[(String, String)], mode: &str) -> usize {
        let (format, ext, category) = crate::media::playlist_format(mode);
        for (url, title) in entries {
            self.add(AddRequest {
                url: url.clone(),
                filename: format!("{}.{ext}", clean_name(title)),
                dir: self.default_dir(category),
                headers: vec![],
                start: true,
                window: None,
                format: Some(format.to_string()),
                size: None,
                torrent_files: None,
                checksum: None,
                mirrors: vec![],
            });
        }
        entries.len()
    }

    /// A video link: opens the New download window to choose a quality, unless
    /// Settings says to start straight away with a default.
    pub fn new_download_window(self: &Arc<Self>, inc: Incoming) {
        let mode = self.settings().video_default;
        if mode != "ask" && crate::media::is_media_url(&inc.url) && !crate::torrent::is_torrent(&inc.url, inc.filename.as_deref()) {
            self.add_video_quietly(inc, mode);
            return;
        }
        self.open_confirm_window(inc);
    }

    /// Looks up the video's qualities (the extension may have sent them), picks
    /// one by the default, and starts. If anything goes wrong, the window opens
    /// so the person can see why and choose.
    fn add_video_quietly(self: &Arc<Self>, inc: Incoming, mode: String) {
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            let found: Result<(String, Vec<crate::media::Quality>), String> = match inc.qualities.clone().filter(|q| !q.is_empty()) {
                Some(q) => Ok((inc.filename.clone().unwrap_or_default(), q)),
                None => crate::media::probe(&this.client, &inc.url, inc.headers()).await.map(|i| (i.title, i.qualities)).map_err(|e| format!("{e:#}")),
            };
            let picked = found.ok().and_then(|(title, qs)| {
                // A quality chosen on the page beats the default.
                let at = inc.pick.filter(|&n| n < qs.len()).or_else(|| pick_quality(&qs, &mode))?;
                Some((title, qs[at].clone()))
            });
            let Some((title, q)) = picked else {
                this.open_confirm_window(inc);
                return;
            };
            let name = format!("{}.{}", clean_name(if title.trim().is_empty() { "video" } else { &title }), q.ext);
            let category = if matches!(q.ext.as_str(), "m4a" | "mp3" | "opus" | "ogg" | "webm" | "aac" | "flac") && q.label == "Audio only" { "Music" } else { "Video" };
            let dir = this.default_dir(category);
            this.add(AddRequest {
                url: inc.url.clone(),
                filename: name,
                dir,
                headers: inc.headers(),
                start: true,
                window: None,
                format: Some(q.format),
                size: q.size,
                torrent_files: None,
                checksum: None,
                mirrors: vec![],
            });
        });
    }

    fn open_confirm_window(&self, inc: Incoming) {
        let token = {
            let mut g = self.inner.lock().unwrap();
            let token = g.next_confirm;
            g.next_confirm += 1;
            g.confirms.insert(token, inc);
            token
        };
        if let Err(e) = crate::windows::open(&self.app, &format!("new-{token}"), &format!("confirm={token}"), "New download") {
            crate::log::line(&format!("could not open the New download window: {e:#}"));
        }
    }

    pub fn take_pending(&self) -> Vec<Incoming> {
        std::mem::take(&mut self.inner.lock().unwrap().pending)
    }

    /// What a "New download" window was opened for.
    pub fn confirm_info(&self, token: u64) -> Option<Incoming> {
        self.inner.lock().unwrap().confirms.get(&token).cloned()
    }

    pub fn forget_confirm(&self, token: u64) {
        self.inner.lock().unwrap().confirms.remove(&token);
    }

    /// Opens (or keeps) the progress window for each newly started
    /// download, unless the user turned that off.
    fn open_progress_windows(&self, ids: &[u64]) {
        use tauri::Manager as _;
        let to_open: Vec<(u64, String)> = {
            let mut g = self.inner.lock().unwrap();
            if !g.settings.show_progress_window {
                return;
            }
            let missing: Vec<u64> = ids
                .iter()
                .copied()
                .filter(|id| g.windows.get(id).is_none_or(|label| self.app.get_webview_window(label).is_none()))
                .collect();
            missing
                .into_iter()
                .map(|id| {
                    g.windows.insert(id, format!("dl-{id}"));
                    let title = g.items.iter().find(|i| i.id == id).map(|i| i.filename.clone()).unwrap_or_default();
                    (id, title)
                })
                .collect()
        };
        for (id, title) in to_open {
            if let Err(e) = crate::windows::open(&self.app, &format!("dl-{id}"), &format!("id={id}"), &title) {
                crate::log::line(&format!("could not open the download window: {e:#}"));
            }
        }
    }

    /// Starts queued downloads until `max_concurrent` are running.
    fn schedule(self: &Arc<Self>) {
        let to_start: Vec<(u64, Request, Kind, Arc<Progress>, crate::media::Note, CancellationToken, Arc<SpeedLimiter>)> = {
            let mut g = self.inner.lock().unwrap();
            let Inner { items, running, settings, restart, .. } = &mut *g;
            // A start time in the future holds the whole queue.
            let held = settings.start_at > now_ms() || !daily_window_open(&settings.daily_start, &settings.daily_end, chrono::Local::now().format("%H:%M").to_string().as_str());
            let free = if held { 0 } else { settings.max_concurrent.max(1).saturating_sub(running.len()) };
            let connections = settings.connections;
            let mut active: HashMap<String, usize> = HashMap::new();
            for item in items.iter().filter(|i| i.status == Status::Downloading) {
                *active.entry(item.queue.clone()).or_default() += 1;
            }
            items
                .iter_mut()
                .filter(|i| {
                    if i.status != Status::Queued { return false; }
                    claim_queue_slot(&mut active, &settings.queues, settings.max_concurrent, &i.queue)
                })
                .take(free)
                .map(|item| {
                    let id = item.id;
                    item.status = Status::Downloading;
                    let req = Request {
                        url: item.url.clone(),
                        dest: item.path.clone(),
                        connections,
                        headers: to_header_map(&item.headers),
                        restart: restart.remove(&id),
                        mirrors: item.mirrors.clone(),
                    };
                    let progress = Arc::new(Progress::default());
                    progress.downloaded.store(item.downloaded, Ordering::Relaxed);
                    progress.total.store(item.size.unwrap_or(0), Ordering::Relaxed);
                    let cancel = CancellationToken::new();
                    let note = crate::media::Note::default();
                    let limit_kib = item.speed_limit_kib;
                    let rate = if self.limit_off.load(Ordering::Relaxed) { 0 } else { limit_kib.saturating_mul(1024) };
                    let limiter = Arc::new(SpeedLimiter::for_download(rate, self.limiter.clone()));
                    running.insert(
                        id,
                        Running {
                            path: item.path.clone(),
                            cancel: cancel.clone(),
                            progress: progress.clone(),
                            last: (item.downloaded, Instant::now()),
                            speed: 0.0,
                            note: note.clone(),
                            limiter: limiter.clone(),
                            limit_kib,
                        },
                    );
                    let kind = match (&item.torrent_files, &item.format) {
                        _ if crate::ftp::is_ftp(&item.url) => Kind::Ftp,
                        (Some(files), _) => Kind::Torrent(files.clone()),
                        (None, Some(format)) => Kind::Media(format.clone()),
                        (None, None) => Kind::File,
                    };
                    (id, req, kind, progress, note, cancel, limiter)
                })
                .collect()
        };
        if to_start.is_empty() {
            return;
        }
        self.open_progress_windows(&to_start.iter().map(|t| t.0).collect::<Vec<_>>());
        for (id, req, kind, progress, note, cancel, limiter) in to_start {
            let this = self.clone();
            tauri::async_runtime::spawn(async move {
                let check_note = note.clone();
                let result = match kind {
                    // A stream picked in the extension: our own downloader.
                    Kind::Media(format) if crate::stream::parse_format(&format).is_some() => {
                        let (video, audio) = match crate::stream::parse_format(&format).unwrap_or_default() {
                            // Audio only: the sound track is the one to download.
                            (None, Some(a)) => (Some(a), None),
                            other => other,
                        };
                        let job = crate::stream::Job { video: video.unwrap_or_else(|| req.url.clone()), audio, dest: req.dest.clone(), headers: req.headers.clone() };
                        crate::stream::run(&this.client, job, progress, note, cancel).await
                    }
                    Kind::Media(format) => {
                        let headers = req.headers.iter()
                            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
                            .collect();
                        let job = crate::media::Job { url: req.url.clone(), format, dest: req.dest.clone(), headers, extras: this.settings().video_extras() };
                        crate::media::run(&this.client, job, progress, note, cancel).await
                    }
                    Kind::Torrent(files) => {
                        // A torrent saves into a folder; `dest` is its name inside it.
                        let dir = req.dest.parent().map(Path::to_path_buf).unwrap_or_default();
                        let seed = crate::torrent::Seed::from_setting(&this.settings().seed_until);
                        let job = crate::torrent::Job { url: req.url.clone(), headers: req.headers.clone(), dir, files, seed };
                        crate::torrent::run(&this.client, job, progress, note, cancel).await
                    }
                    Kind::Ftp => crate::ftp::run(req.url.clone(), req.dest.clone(), progress, cancel).await,
                    Kind::File => {
                        // A file-hosting link goes through Real-Debrid, when set up.
                        let mut req = req;
                        let (service, token) = this.debrid();
                        match crate::debrid::resolve(&this.client, &service, &token, &req.url).await {
                            Ok(Some(direct)) => {
                                req.url = direct.url;
                                req.headers = Default::default();
                                swiftdl_engine::run(&this.client, &req, progress, cancel, limiter.clone()).await
                            }
                            Ok(None) => swiftdl_engine::run(&this.client, &req, progress, cancel, limiter.clone()).await,
                            Err(e) => Err(e),
                        }
                    }
                };
                let result = this.verify(id, result, &check_note).await;
                this.finish(id, result);
            });
        }
        self.changed();
    }

    fn finish(self: &Arc<Self>, id: u64, result: Result<Outcome>) {
        let mut notify = None;
        let mut completed = false;
        let mut unpack: Option<PathBuf> = None;
        {
            let mut g = self.inner.lock().unwrap();
            let running = g.running.remove(&id);
            let notify_enabled = g.settings.notify_on_complete;
            let extract_enabled = g.settings.extract_archives;
            match g.items.iter_mut().find(|i| i.id == id) {
                None => {
                    // Removed while running: drop what it left behind.
                    if let Some(r) = &running {
                        remove_temp_files(&r.path);
                    }
                }
                Some(item) => {
                    if let Some(r) = &running {
                        item.downloaded = r.progress.downloaded.load(Ordering::Relaxed);
                        let total = r.progress.total.load(Ordering::Relaxed);
                        if total > 0 {
                            item.size = Some(total);
                        }
                        item.resumable = r.progress.resumable.load(Ordering::Relaxed);
                        item.remaining = r.progress.remaining.lock().unwrap().clone();
                        item.segments = r.progress.segments.lock().unwrap().clone();
                    }
                    item.speed = 0.0;
                    item.connections = 0;
                    item.note = None;
                    match result {
                        Ok(Outcome::Completed) => {
                            completed = true;
                            if extract_enabled && item.torrent_files.is_none() && crate::extract::is_archive(&item.filename) {
                                unpack = Some(item.path.clone());
                            }
                            item.status = Status::Completed;
                            item.completed_at = Some(now_ms());
                            item.size = item.size.or(Some(item.downloaded));
                            item.downloaded = item.size.unwrap_or(item.downloaded);
                            item.headers.clear();
                            item.remaining.clear();
                            if notify_enabled {
                                notify = Some(item.filename.clone());
                            }
                        }
                        Ok(Outcome::Paused) => item.status = Status::Paused,
                        Err(e) => {
                            item.status = Status::Error;
                            let plain = item.format.is_none() && item.torrent_files.is_none();
                            item.error = Some(explain_error(&format!("{e:#}"), plain && item.downloaded > 0));
                            crate::log::line(&format!("download {} failed ({}): {e:#}", item.filename, item.url));
                        }
                    }
                }
            }
        }
        if let Some(name) = notify {
            use tauri_plugin_notification::NotificationExt;
            let _ = self.app.notification().builder().title("Download complete").body(name).show();
        }
        if let Some(path) = unpack {
            let app = self.app.clone();
            std::thread::spawn(move || {
                use tauri_plugin_notification::NotificationExt;
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                match crate::extract::unpack(&path) {
                    Ok(dir) => {
                        crate::log::line(&format!("unpacked {name} into {}", dir.display()));
                        let _ = app.notification().builder().title("Unpacked").body(format!("{name} is in {}", dir.display())).show();
                    }
                    Err(e) => {
                        crate::log::line(&format!("couldn't unpack {name}: {e:#}"));
                        let _ = app.notification().builder().title("Couldn't unpack").body(format!("{name}: {e}")).show();
                    }
                }
            });
        }
        self.changed();
        self.save();
        self.schedule();
        // "When all downloads finish": once nothing is running or waiting.
        let action = {
            let mut g = self.inner.lock().unwrap();
            let idle = g.running.is_empty() && !g.items.iter().any(|i| i.status == Status::Queued);
            if completed && idle && g.settings.when_done != "nothing" {
                Some(std::mem::replace(&mut g.settings.when_done, "nothing".into()))
            } else {
                None
            }
        };
        if let Some(kind) = action {
            let settings = self.inner.lock().unwrap().settings.clone();
            let _ = self.app.emit("settings", &settings);
            self.save();
            self.power(&kind);
        }
    }

    /// Checks a finished file against the SHA-256 the user gave, if any.
    async fn verify(self: &Arc<Self>, id: u64, result: Result<Outcome>, note: &crate::media::Note) -> Result<Outcome> {
        if !matches!(result, Ok(Outcome::Completed)) {
            return result;
        }
        let Some((want, path)) = self.item(id).and_then(|i| i.checksum.clone().map(|c| (c, i.path.clone()))) else { return result };
        *note.lock().unwrap() = Some("Checking the file".into());
        match tauri::async_runtime::spawn_blocking(move || sha256_file(&path)).await {
            Ok(Ok(got)) if got.eq_ignore_ascii_case(want.trim()) => {
                if let Some(i) = self.inner.lock().unwrap().items.iter_mut().find(|i| i.id == id) {
                    i.verified = true;
                }
                result
            }
            Ok(Ok(got)) => Err(anyhow::anyhow!("The file's SHA-256 doesn't match. Expected {}, got {got}. It may be corrupted or not the file you meant.", want.trim())),
            _ => Err(anyhow::anyhow!("The file finished, but couldn't be read to check it.")),
        }
    }

    /// Paused or failed plain-file downloads that could take a new address.
    fn stopped_files(&self) -> Vec<(u64, PathBuf, String)> {
        let g = self.inner.lock().unwrap();
        g.items
            .iter()
            .filter(|i| matches!(i.status, Status::Paused | Status::Error) && i.format.is_none() && i.torrent_files.is_none() && i.size.is_some())
            .map(|i| (i.id, i.path.clone(), i.filename.clone()))
            .collect()
    }

    fn has_stopped_files(&self) -> bool {
        !self.stopped_files().is_empty()
    }

    /// Automatic link refresh: if `inc` is a new address for a paused or
    /// failed download (a link that expired, clicked again on the page), that
    /// download takes the new address and the browser's fresh cookies, and
    /// continues where it stopped. It must be the same file: the same size and
    /// server validators (ETag, Last-Modified), or with no validators to go
    /// on, also the same name. Anything else is a new download (false).
    async fn continue_with(self: &Arc<Self>, inc: &Incoming) -> bool {
        let stopped = self.stopped_files();
        if stopped.is_empty() {
            return false;
        }
        let headers = inc.headers();
        let header_map = to_header_map(&headers);
        let probe = swiftdl_engine::probe(&self.client, &inc.url, &header_map);
        let Ok(Ok(remote)) = tokio::time::timeout(Duration::from_secs(10), probe).await else { return false };
        let names: Vec<String> = [Some(remote.filename.clone()), inc.suggested_name()].into_iter().flatten().map(|n| plain_name(&n)).collect();
        let Some((id, name)) = stopped.into_iter().find_map(|(id, path, filename)| match swiftdl_engine::saved_match(&path, &remote) {
            Some(true) => Some((id, filename)),
            Some(false) if names.contains(&plain_name(&filename)) => Some((id, filename)),
            _ => None,
        }) else {
            return false;
        };
        if !headers.is_empty() {
            let mut g = self.inner.lock().unwrap();
            if let Some(item) = g.items.iter_mut().find(|i| i.id == id) {
                item.headers = headers;
            }
        }
        if let Err(e) = self.set_url(id, &inc.url) {
            crate::log::line(&format!("could not continue {name} with its new link: {e}"));
            return false;
        }
        crate::log::line(&format!("continued {name} with a new link"));
        use tauri_plugin_notification::NotificationExt;
        let _ = self.app.notification().builder().title("Continuing with the new link").body(format!("{name} picks up where it stopped.")).show();
        true
    }

    /// Replaces a stopped download's address (an expired link, refreshed) and
    /// resumes it where it left off.
    pub fn set_url(self: &Arc<Self>, id: u64, url: &str) -> Result<(), String> {
        let url = url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("That isn't a web link".into());
        }
        {
            let mut g = self.inner.lock().unwrap();
            let Some(item) = g.items.iter_mut().find(|i| i.id == id) else { return Err("Download not found".into()) };
            if item.format.is_some() || item.torrent_files.is_some() {
                return Err("Only regular file downloads can change address".into());
            }
            if matches!(item.status, Status::Completed | Status::Downloading) {
                return Err("Pause the download first".into());
            }
            item.url = url.to_string();
            item.error = None;
            swiftdl_engine::rebase_saved(&item.path, url);
        }
        self.resume(&[id]);
        Ok(())
    }

    /// Quit, sleep or shut down, with a notice first.
    fn power(&self, kind: &str) {
        use tauri_plugin_notification::NotificationExt;
        crate::log::line(&format!("all downloads finished: {kind}"));
        if kind == "close" {
            self.app.exit(0);
            return;
        }
        let body = if kind == "sleep" { "Going to sleep in a few seconds." } else { "Shutting down in 60 seconds. To cancel, run: shutdown /a" };
        let _ = self.app.notification().builder().title("Downloads finished").body(body).show();
        let kind = kind.to_string();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(5));
            let mut cmd;
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd = if kind == "sleep" {
                    let mut c = std::process::Command::new("rundll32.exe");
                    c.args(["powrprof.dll,SetSuspendState", "0,1,0"]);
                    c
                } else {
                    let mut c = std::process::Command::new("shutdown");
                    c.args(["/s", "/t", "60"]);
                    c
                };
                cmd.creation_flags(0x0800_0000);
            }
            #[cfg(target_os = "macos")]
            {
                cmd = if kind == "sleep" {
                    let mut c = std::process::Command::new("pmset");
                    c.arg("sleepnow");
                    c
                } else {
                    let mut c = std::process::Command::new("osascript");
                    c.args(["-e", "tell app \"System Events\" to shut down"]);
                    c
                };
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                cmd = std::process::Command::new("systemctl");
                cmd.arg(if kind == "sleep" { "suspend" } else { "poweroff" });
            }
            if let Err(e) = cmd.spawn() {
                crate::log::line(&format!("could not {kind}: {e}"));
            }
        });
    }

    /// Starts the held queue once its start time has come.
    fn check_start_time(self: &Arc<Self>) {
        let due = {
            let mut g = self.inner.lock().unwrap();
            if g.settings.start_at != 0 && now_ms() >= g.settings.start_at {
                g.settings.start_at = 0;
                true
            } else {
                false
            }
        };
        if due {
            let settings = self.inner.lock().unwrap().settings.clone();
            let _ = self.app.emit("settings", &settings);
            self.save();
            self.schedule();
        }
    }

    /// Called every 500 ms: copies live progress into items, computes
    /// speeds, and pushes a snapshot to the UI when something changed.
    pub fn tick(&self, n: u64) {
        let (snapshot, active) = {
            let mut g = self.inner.lock().unwrap();
            let Inner { items, running, dirty, .. } = &mut *g;
            let now = Instant::now();
            for (id, r) in running.iter_mut() {
                let done = r.progress.downloaded.load(Ordering::Relaxed);
                let dt = now.duration_since(r.last.1).as_secs_f64();
                if dt > 0.0 {
                    let instant = done.saturating_sub(r.last.0) as f64 / dt;
                    r.speed = if r.speed == 0.0 { instant } else { r.speed * 0.6 + instant * 0.4 };
                }
                r.last = (done, now);
                if let Some(item) = items.iter_mut().find(|i| i.id == *id) {
                    item.downloaded = done;
                    let total = r.progress.total.load(Ordering::Relaxed);
                    if total > 0 {
                        item.size = Some(total);
                    }
                    item.speed = r.speed;
                    item.connections = r.progress.connections.load(Ordering::Relaxed);
                    item.remaining = r.progress.remaining.lock().unwrap().clone();
                    item.segments = r.progress.segments.lock().unwrap().clone();
                    item.note = r.note.lock().unwrap().clone();
                }
            }
            let active = !running.is_empty();
            if !active && !*dirty {
                return;
            }
            *dirty = false;
            (items.clone(), active)
        };
        self.taskbar_progress(&snapshot);
        let _ = self.app.emit("downloads", snapshot);
        if active && n % 10 == 0 {
            self.save();
        }
    }

    /// Progress on taskbar buttons (#28): the main window shows all running
    /// downloads together, and each download's own window shows that download,
    /// so it's there when the main window is closed to the tray. A bar while
    /// sizes are known, a pulse while they aren't.
    fn taskbar_progress(&self, items: &[Item]) {
        use tauri::Manager;
        use tauri::window::{ProgressBarState, ProgressBarStatus};
        static LAST: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);
        const NONE: u64 = u64::MAX;
        const PULSE: u64 = u64::MAX - 1;
        fn state(running: &[&Item]) -> u64 {
            let (done, total) = running.iter().filter_map(|i| i.size.filter(|s| *s > 0).map(|s| (i.downloaded.min(s), s))).fold((0u64, 0u64), |a, b| (a.0 + b.0, a.1 + b.1));
            match (running.is_empty(), total) {
                (true, _) => NONE,
                (false, 0) => PULSE,
                (false, t) => done * 100 / t,
            }
        }
        let running: Vec<&Item> = items.iter().filter(|i| i.status == Status::Downloading).collect();
        let mut wanted = vec![("main".to_string(), state(&running))];
        {
            let g = self.inner.lock().unwrap();
            for (id, label) in &g.windows {
                let one: Vec<&Item> = running.iter().copied().filter(|i| i.id == *id).collect();
                wanted.push((label.clone(), state(&one)));
            }
        }
        let mut last = LAST.lock().unwrap();
        let last = last.get_or_insert_with(HashMap::new);
        last.retain(|label, _| wanted.iter().any(|(l, _)| l == label));
        for (label, s) in wanted {
            if last.insert(label.clone(), s) == Some(s) {
                continue;
            }
            let Some(w) = self.app.get_webview_window(&label) else {
                // Not open (yet): try again on the next tick.
                last.remove(&label);
                continue;
            };
            let bar = match s {
                NONE => ProgressBarState { status: Some(ProgressBarStatus::None), progress: None },
                PULSE => ProgressBarState { status: Some(ProgressBarStatus::Indeterminate), progress: None },
                p => ProgressBarState { status: Some(ProgressBarStatus::Normal), progress: Some(p) },
            };
            let _ = w.set_progress_bar(bar);
        }
    }

    fn changed(&self) {
        self.inner.lock().unwrap().dirty = true;
    }

    pub fn save(&self) {
        let (items, settings) = {
            let g = self.inner.lock().unwrap();
            (g.items.clone(), g.settings.clone())
        };
        let _ = save_json(&self.data_dir.join("downloads.json"), &items);
        let _ = save_json(&self.data_dir.join("settings.json"), &settings);
    }

    pub fn start_ticker(self: &Arc<Self>) {
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            for n in 0u64.. {
                tick.tick().await;
                this.check_start_time();
                if n % 10 == 0 { this.schedule(); }
                this.tick(n);
            }
        });
        self.schedule();
    }

}

/// How a download is fetched.
enum Kind {
    File,
    /// An ftp:// address.
    Ftp,
    /// A video site, through yt-dlp, with this format.
    Media(String),
    /// A torrent or magnet link, with these files (empty = all).
    Torrent(Vec<usize>),
}

pub fn to_header_map(headers: &[(String, String)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            map.insert(k, v);
        }
    }
    map
}

fn tidy_loaded_items(items: &mut [Item], queues: &std::collections::BTreeMap<String, usize>) {
    for item in items.iter_mut() {
        // The app was closed mid-download: leave it paused, like IDM.
        if item.status == Status::Downloading {
            item.status = Status::Paused;
        }
    }
    clear_removed_queues(items, queues);
}

fn clear_removed_queues(items: &mut [Item], queues: &std::collections::BTreeMap<String, usize>) {
    for item in items.iter_mut() {
        if !item.queue.is_empty() && !queues.contains_key(&item.queue) {
            item.queue.clear();
        }
    }
}

fn move_to_front_queued(items: &mut Vec<Item>, id: u64) -> bool {
    let pos = items.iter().position(|i| i.id == id && i.status == Status::Queued);
    let first = items.iter().position(|i| i.status == Status::Queued);
    match (pos, first) {
        (Some(pos), Some(first)) => {
            let item = items.remove(pos);
            items.insert(first, item);
            true
        }
        _ => false,
    }
}

fn mark_restart(items: &mut [Item], ids: &[u64]) -> Vec<u64> {
    let mut marked = vec![];
    for item in items.iter_mut().filter(|i| ids.contains(&i.id)) {
        if matches!(item.status, Status::Paused | Status::Error) && item.format.is_none() && item.torrent_files.is_none() {
            item.status = Status::Queued;
            item.error = None;
            item.downloaded = 0;
            item.remaining.clear();
            item.segments.clear();
            marked.push(item.id);
        }
    }
    marked
}

fn claim_queue_slot(active: &mut HashMap<String, usize>, limits: &std::collections::BTreeMap<String, usize>, fallback: usize, queue: &str) -> bool {
    let count = active.entry(queue.to_string()).or_default();
    let limit = limits.get(queue).copied().unwrap_or(fallback).max(1);
    if *count >= limit { return false; }
    *count += 1;
    true
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    #[test]
    fn full_queue_does_not_block_another_queue() {
        let mut counts = std::collections::HashMap::from([("Large".to_string(), 1)]);
        let limits = std::collections::BTreeMap::from([("Large".to_string(), 1), ("Small".to_string(), 2), ("Zero".to_string(), 0)]);
        assert!(!claim_queue_slot(&mut counts, &limits, 3, "Large"));
        assert!(claim_queue_slot(&mut counts, &limits, 3, "Small"));
        assert!(claim_queue_slot(&mut counts, &limits, 3, "Small"));
        assert!(!claim_queue_slot(&mut counts, &limits, 3, "Small"));
        assert!(claim_queue_slot(&mut counts, &limits, 3, ""));
        // A zero limit is clamped to 1 so a queue never stalls permanently.
        assert!(claim_queue_slot(&mut counts, &limits, 3, "Zero"));
        assert!(!claim_queue_slot(&mut counts, &limits, 3, "Zero"));
    }

    #[test]
    fn migrates_items_clears_removed_queues_moves_next_and_restarts() {
        let mut items: Vec<Item> = serde_json::from_str(
            r#"[
                {"id":1,"url":"https://a/1.bin","filename":"1.bin","path":"1.bin","size":100,"downloaded":50,"status":"downloading","error":null,"category":"Other","addedAt":1,"completedAt":null,"resumable":true},
                {"id":2,"url":"https://a/2.bin","filename":"2.bin","path":"2.bin","size":100,"downloaded":20,"status":"queued","error":null,"category":"Other","queue":"Gone","addedAt":2,"completedAt":null,"resumable":true},
                {"id":3,"url":"https://a/3.bin","filename":"3.bin","path":"3.bin","size":100,"downloaded":30,"status":"queued","error":null,"category":"Other","queue":"Keep","addedAt":3,"completedAt":null,"resumable":true},
                {"id":4,"url":"https://a/4.bin","filename":"4.bin","path":"4.bin","size":100,"downloaded":40,"status":"error","error":"mismatch","category":"Other","queue":"Keep","addedAt":4,"completedAt":null,"resumable":true},
                {"id":5,"url":"https://youtube.com/watch?v=x","filename":"v.mp4","path":"v.mp4","size":null,"downloaded":0,"status":"error","error":"fail","category":"Video","format":"best","addedAt":5,"completedAt":null,"resumable":true}
            ]"#,
        )
        .unwrap();
        let queues = std::collections::BTreeMap::from([("Keep".to_string(), 1usize)]);
        tidy_loaded_items(&mut items, &queues);
        assert_eq!(items[0].status, Status::Paused);
        assert_eq!(items[0].queue, "");
        assert_eq!(items[0].speed_limit_kib, 0, "older items start with no per-download limit");
        assert_eq!(items[1].queue, "", "orphaned queue cleared on startup");
        assert_eq!(items[2].queue, "Keep");

        // Download next moves id 3 ahead of queued id 2, while skipping paused id 1.
        assert!(move_to_front_queued(&mut items, 3));
        let queued_ids: Vec<u64> = items.iter().filter(|i| i.status == Status::Queued).map(|i| i.id).collect();
        assert_eq!(queued_ids, vec![3, 2]);

        // Restart only re-queues plain-file stopped items (4, not video item 5).
        let marked = mark_restart(&mut items, &[4, 5]);
        assert_eq!(marked, vec![4]);
        assert_eq!(items.iter().find(|i| i.id == 4).unwrap().status, Status::Queued);
        assert_eq!(items.iter().find(|i| i.id == 4).unwrap().downloaded, 0);
        assert_eq!(items.iter().find(|i| i.id == 5).unwrap().status, Status::Error);

        // Removing a queue moves its items back to Default ("").
        clear_removed_queues(&mut items, &std::collections::BTreeMap::new());
        assert!(items.iter().all(|i| i.queue.is_empty()));
    }
}

/// Empty or invalid settings leave the queue unrestricted.
fn daily_window_open(start: &str, end: &str, now: &str) -> bool {
    fn minute(s: &str) -> Option<u16> {
        let (h, m) = s.split_once(':')?;
        if h.len() != 2 || m.len() != 2 { return None; }
        let (h, m) = (h.parse::<u16>().ok()?, m.parse::<u16>().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    }
    let (Some(start), Some(end), Some(now)) = (minute(start), minute(end), minute(now)) else { return true };
    if start == end { return true; }
    if start < end { now >= start && now < end } else { now >= start || now < end }
}

#[cfg(test)]
mod daily_window_tests {
    use super::daily_window_open;
    #[test]
    fn daytime_and_overnight_windows() {
        assert!(daily_window_open("09:00", "17:00", "09:00"));
        assert!(!daily_window_open("09:00", "17:00", "17:00"));
        assert!(daily_window_open("22:00", "06:00", "02:00"));
        assert!(!daily_window_open("22:00", "06:00", "12:00"));
        assert!(daily_window_open("22:00", "06:00", "22:00"));
        assert!(!daily_window_open("22:00", "06:00", "06:00"));
        assert!(daily_window_open("", "", "12:00"));
        assert!(daily_window_open("09:00", "", "12:00"));
        assert!(daily_window_open("12:00", "12:00", "03:00"));
    }
}

/// A failure in plain words. A started file whose server now refuses it
/// (401, 403, 410) almost always has a link that expired, and the fix is
/// clicking it on the site again, which continues it (`continue_with`).
fn explain_error(msg: &str, resumable_progress: bool) -> String {
    let refused = ["401", "403", "410"].iter().any(|code| msg.contains(&format!("returned {code}")) || msg.contains(&format!("got {code}")));
    if refused && resumable_progress {
        format!("The link may have expired or the site may require you to sign in. Open the original page and click the download again to try to continue. ({msg})")
    } else {
        msg.to_string()
    }
}

/// A file name to compare by: lowercase, without the " (2)" that a name
/// already taken in the folder gets.
fn plain_name(name: &str) -> String {
    let name = name.trim().to_lowercase();
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name.as_str(), ""),
    };
    let stem = match stem.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
        Some((base, n)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => base,
        _ => stem,
    };
    format!("{stem}{ext}")
}

fn remove_temp_files(path: &Path) {
    crate::media::cleanup(path);
    let _ = std::fs::remove_file(swiftdl_engine::part_path(path));
    let mut state = path.as_os_str().to_owned();
    state.push(".swiftdl");
    let _ = std::fs::remove_file(PathBuf::from(state));
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod checksum_tests {
    #[test]
    fn hashes_a_file() {
        let p = std::env::temp_dir().join("swiftdl-sha-test.txt");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(super::sha256_file(&p).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let _ = std::fs::remove_file(p);
    }
}

/// The quality a default means: "audio" is sound only, "best" the first (highest)
/// video, "high" the best up to 1080p that isn't HDR.
fn pick_quality(qs: &[crate::media::Quality], mode: &str) -> Option<usize> {
    let height = |q: &crate::media::Quality| q.label.split(|c: char| !c.is_ascii_digit()).next().and_then(|d| d.parse::<u32>().ok());
    let video = |q: &crate::media::Quality| q.label != "Audio only";
    match mode {
        "audio" => qs.iter().position(|q| q.label == "Audio only"),
        "best" => qs.iter().position(video),
        _ => qs.iter().position(|q| video(q) && !q.label.contains("HDR") && height(q).is_some_and(|h| h <= 1080)).or_else(|| qs.iter().position(video)),
    }
}

/// A file name from a video's title: no characters Windows refuses, no extension left over.
pub fn clean_name(title: &str) -> String {
    let t = title.trim();
    let t = match t.rsplit_once('.') {
        Some((stem, ext)) if (2..=4).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()) && !stem.is_empty() => stem,
        _ => t,
    };
    let cleaned: String = t.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { ' ' } else { c }).collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = cleaned.chars().take(120).collect();
    let cut = cut.trim().trim_end_matches('.').to_string();
    if cut.is_empty() { "video".into() } else { cut }
}

#[cfg(test)]
mod video_default_tests {
    use super::*;
    use crate::media::Quality;

    fn q(label: &str, ext: &str) -> Quality {
        Quality { label: label.into(), format: format!("f-{label}"), ext: ext.into(), size: None }
    }

    #[test]
    fn picks_by_default() {
        let qs = [q("2160p HDR", "mp4"), q("2160p", "mp4"), q("1080p60", "mp4"), q("1080p HDR", "mp4"), q("720p", "mp4"), q("Audio only", "m4a")];
        assert_eq!(pick_quality(&qs, "high"), Some(2), "best up to 1080p, never HDR by default");
        assert_eq!(pick_quality(&qs, "best"), Some(0));
        assert_eq!(pick_quality(&qs, "audio"), Some(5));
        assert_eq!(pick_quality(&[q("4320p", "mp4")], "high"), Some(0), "nothing at or under 1080p: take the first video");
        assert_eq!(pick_quality(&[q("720p", "mp4")], "audio"), None);
    }

    #[test]
    fn names_from_titles() {
        assert_eq!(clean_name("Noor, Khan - Aarzu (Official Music Video).mp4"), "Noor, Khan - Aarzu (Official Music Video)");
        assert_eq!(clean_name("a/b: c*d?"), "a b c d");
        assert_eq!(clean_name("Version 2.0"), "Version 2.0", "a long tail after the dot isn't an extension");
        assert_eq!(clean_name("  "), "video");
    }
}

#[cfg(test)]
mod link_refresh_tests {
    #[test]
    fn compares_names_without_the_taken_name_number() {
        let p = super::plain_name;
        assert_eq!(p("Win11_25H2.iso"), p("win11_25h2 (1).iso"));
        assert_eq!(p("report (2).pdf"), "report.pdf");
        // A year in brackets reads like a number too; that only loosens the
        // name check, and the size must still match.
        assert_eq!(p("Album (2024).zip"), "album.zip");
        assert_ne!(p("a.zip"), p("b.zip"));
        assert_eq!(p("noext (3)"), "noext");
    }

    #[test]
    fn explains_an_expired_link() {
        let e = super::explain_error("server returned 403 Forbidden", true);
        assert!(e.starts_with("The link may have expired"), "{e}");
        assert_eq!(super::explain_error("server returned 403 Forbidden", false), "server returned 403 Forbidden", "nothing saved yet: nothing to continue");
        assert_eq!(super::explain_error("server returned 404 Not Found", true), "server returned 404 Not Found");
    }
}
