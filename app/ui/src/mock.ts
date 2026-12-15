// Preview backend: only active when the page is opened in a normal browser
// (no Tauri). Simulates downloads, including per-connection segments and
// dynamic splitting, so the UI can be developed without building Rust.
// In the real app this file does nothing.
import type { Item, Settings, Status, Commands } from "./api";
import { catOf, catDir, defaultCategories } from "./util";

declare global { interface Window { __video?: unknown } }

(() => {
  if (window.__TAURI__) return;
  // ?video: the launch film drives this page frame by frame (video/launch.html),
  // so nothing runs on timers and answers come back at once.
  const VIDEO = location.search.includes("video");

  const MB = 1024 * 1024, GB = 1024 * MB;
  const now = Date.now();
  let nextId = 1;
  let settings: Settings = {
    downloadDir: "C:\\Users\\you\\Downloads", connections: 8, maxConcurrent: 3, queues: {}, speedLimitKib: 0,
    sortIntoCategories: true, categories: defaultCategories(), askBeforeDownload: true, notifyOnComplete: true,
    offerExtension: true, onboardingDismissed: false, showProgressWindow: true, closeToTray: true, theme: "system", seedUntil: "stop", whenDone: "nothing", startAt: 0, dailyStart: "", dailyEnd: "", proxy: "", bindAddress: "", watchClipboard: false, runAtStartup: true, extractArchives: false, debridProvider: "realdebrid", debridToken: "", uiScale: 100, videoDefault: "ask", videoSubtitles: "", videoSponsorblock: "off", videoEmbedInfo: true, apiEnabled: false, apiPort: 6800, apiSecret: "", apiLan: false,
  };
  if (VIDEO) Object.assign(settings, { downloadDir: "C:\\Users\\Harsh\\Downloads", onboardingDismissed: true });
  // A stand-in QR code: a grid with a few dark squares.
  const phoneReady = () => ({ state: "ready" as const, url: `http://192.168.1.20:${settings.apiPort}/#s=${settings.apiSecret}`,
    qr: `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 21 21"><rect width="21" height="21" fill="#fff"/><path fill="#000" d="M0 0h7v7H0zM14 0h7v7h-7zM0 14h7v7H0zM9 9h3v3H9zM15 15h2v2h-2z"/></svg>` });
  const catFor = (name: string) => catOf(name, settings.categories);
  const dirFor = (cat: string) => catDir(settings, cat);

  // Each simulated download keeps a list of segments {pos, end} like the engine.
  interface Seg { start: number; pos: number; end: number; rate: number }
  const sims = new Map<number, Seg[]>();
  function makeSegs(size: number, n: number, doneFrac = 0): Seg[] {
    const chunk = size / n, segs: Seg[] = [];
    for (let i = 0; i < n; i++) {
      const start = Math.floor(i * chunk), end = i === n - 1 ? size : Math.floor((i + 1) * chunk);
      segs.push({ start, pos: Math.floor(start + (end - start) * doneFrac * (0.6 + Math.random() * 0.8)), end, rate: 0.6 + Math.random() * 0.8 });
      segs[i].pos = Math.min(segs[i].pos, end);
    }
    return segs;
  }
  function item(filename: string, size: number, status: Status, ago: number, extra: Partial<Item> & { frac?: number } = {}): Item {
    const category = catFor(filename);
    const { frac = 0, ...rest } = extra;
    const it: Item = {
      id: nextId++, url: `https://downloads.example.com/files/${encodeURIComponent(filename)}`, filename,
      path: `${dirFor(category)}\\${filename}`, size, downloaded: status === "completed" ? size : 0, status, error: null, category, queue: "", speedLimitKib: 0,
      addedAt: now - ago * 60000, completedAt: status === "completed" ? now - ago * 60000 + 90000 : null,
      resumable: true, headers: [], remaining: [], segments: [], speed: 0, connections: 0, format: null, torrentFiles: null, note: null, ...rest,
    };
    if (status !== "completed" && size) sims.set(it.id, makeSegs(size, settings.connections, frac));
    sync(it);
    return it;
  }
  function sync(it: Item) {
    const segs = sims.get(it.id);
    if (!segs) return;
    it.remaining = segs.filter((s) => s.pos < s.end).map((s): [number, number] => [s.pos, s.end]);
    it.segments = segs.map((s): [number, number, number] => [s.start, s.pos, s.end]).sort((a, b) => a[0] - b[0]);
    it.downloaded = (it.size || 0) - it.remaining.reduce((a, [p, e]) => a + (e - p), 0);
  }

  const items = [
    item("ubuntu-26.04-desktop-amd64.iso", 6.1 * GB, "downloading", 3, { frac: 0.36 }),
    item("Big_Buck_Bunny_4K_60fps.mp4", 812 * MB, "downloading", 5, { frac: 0.18 }),
    item("blender-5.2-windows-x64.msi", 412 * MB, "queued", 6),
    item("lofi-sessions-vol3.flac", 286 * MB, "paused", 75, { frac: 0.34 }),
    item("dataset-images-2026.tar.gz", 3.4 * GB, "error", 180, { frac: 0.31, error: "Server returned 403 Forbidden (link may have expired)" }),
    item("Annual-Report-2026.pdf", 14.2 * MB, "completed", 40),
    item("wallpaper-pack-aurora.zip", 88 * MB, "completed", 1500),
    item("VSCodeUserSetup-x64-1.108.exe", 98 * MB, "completed", 1520),
    item("podcast-episode-212.mp3", 61 * MB, "completed", 4000),
  ];

  type Listener = (e: { payload: unknown }) => void;
  const listeners: Record<string, Listener[]> = {};
  const emit = (ev: string, payload: unknown) => (listeners[ev] || []).forEach((cb) => cb({ payload }));
  const clone = (): Item[] => JSON.parse(JSON.stringify(items));

  function schedule() {
    const d = new Date();
    const time = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
    const { dailyStart: start, dailyEnd: end } = settings;
    const outside = start && end && start !== end && (start < end ? time < start || time >= end : time < start && time >= end);
    if (settings.startAt > Date.now() || outside) return;
    let running = items.filter((i) => i.status === "downloading").length;
    const active: Record<string, number> = {};
    items.filter((i) => i.status === "downloading").forEach((i) => { active[i.queue] = (active[i.queue] || 0) + 1; });
    for (const it of items) {
      if (running >= settings.maxConcurrent) break;
      const limit = settings.queues[it.queue] || settings.maxConcurrent;
      if (it.status === "queued" && (active[it.queue] || 0) < limit) { it.status = "downloading"; active[it.queue] = (active[it.queue] || 0) + 1; running++; }
    }
  }

  function step() {
    const globalLimit = settings.speedLimitKib * 1024;
    const active = items.filter((i) => i.status === "downloading");
    for (const it of items) {
      if (it.status !== "downloading") { it.speed = 0; it.connections = 0; continue; }
      const segs = sims.get(it.id) || (sims.set(it.id, makeSegs(it.size || 0, settings.connections)), sims.get(it.id)!);
      let perConn = (1.1 + Math.random() * 0.6) * MB; // like a server capping each connection
      const ownLimit = (it.speedLimitKib || 0) * 1024;
      const cap = Math.min(globalLimit ? globalLimit / active.length : Infinity, ownLimit || Infinity);
      if (Number.isFinite(cap)) perConn = Math.min(perConn, cap / Math.max(1, segs.length));
      let got = 0;
      for (const s of segs) {
        if (s.pos >= s.end) continue;
        const step = Math.min(s.end - s.pos, perConn * s.rate * 0.5);
        s.pos += step; got += step;
      }
      // Dynamic segmentation: a finished connection takes half of the biggest gap.
      const busy = segs.filter((s) => s.pos < s.end);
      while (busy.length < settings.connections) {
        const big = busy.sort((a, b) => (b.end - b.pos) - (a.end - a.pos))[0];
        if (!big || big.end - big.pos < 4 * MB) break;
        const mid = Math.floor(big.pos + (big.end - big.pos) / 2);
        const s: Seg = { start: mid, pos: mid, end: big.end, rate: 0.6 + Math.random() * 0.8 };
        big.end = mid; segs.push(s); busy.push(s);
      }
      const inst = got * 2;
      it.speed = it.speed ? it.speed * 0.6 + inst * 0.4 : inst;
      it.connections = busy.length;
      sync(it);
      if (!it.remaining.length) {
        Object.assign(it, { status: "completed", completedAt: Date.now(), speed: 0, connections: 0, downloaded: it.size || 0 });
        sims.delete(it.id);
      }
    }
    schedule();
    emit("downloads", clone());
  }
  if (VIDEO) {
    window.__video = {
      step,
      set(id: number, patch: Partial<Item>) { const it = items.find((i) => i.id === id); if (it) { Object.assign(it, patch); sims.delete(id); } emit("downloads", clone()); },
      last: () => items.at(-1),
    };
  } else setInterval(step, 500);

  type Impl = { [K in keyof Commands]: (args: Commands[K][0]) => Commands[K][1] | Promise<Commands[K][1]> };
  const commands: Impl = {
    get_state: () => ({ items: clone(), settings: { ...settings }, pending: [], version: "0.6.5 (preview)" }),
    probe_url: async ({ url }) => {
      if (!VIDEO) await new Promise((r) => setTimeout(r, 700));
      const name = decodeURIComponent(new URL(url).pathname.split("/").filter(Boolean).pop() || "download.bin");
      const category = catFor(name);
      const size = VIDEO && /ubuntu/.test(name) ? 5.9 * GB : Math.round((40 + Math.random() * 900) * MB);
      return { filename: name, size, resumable: true, category, dir: dirFor(category) };
    },
    add_download: ({ req }) => {
      const it = item(req.filename, Math.round((120 + Math.random() * 600) * MB), req.start ? "queued" : "paused", 0);
      it.url = req.url; it.path = `${req.dir}\\${req.filename}`; it.addedAt = Date.now();
      items.push(it); schedule(); return it.id;
    },
    pause: ({ ids }) => items.filter((i) => ids.includes(i.id) && ["downloading", "queued"].includes(i.status)).forEach((i) => { i.status = "paused"; i.speed = 0; }),
    resume: ({ ids }) => { items.filter((i) => ids.includes(i.id) && ["paused", "error"].includes(i.status)).forEach((i) => { i.status = "queued"; i.error = null; }); schedule(); },
    restart: ({ ids }) => { items.filter((i) => ids.includes(i.id) && ["paused", "error"].includes(i.status) && !i.format && !i.torrentFiles).forEach((i) => { i.status = "queued"; i.error = null; i.downloaded = 0; i.remaining = []; i.segments = []; }); schedule(); },
    remove: ({ ids }) => { for (const id of ids) { const k = items.findIndex((i) => i.id === id); if (k >= 0) items.splice(k, 1); sims.delete(id); } },
    set_settings: ({ settings: s }) => { settings = s; schedule(); },
    set_zoom: ({ percent }) => { document.documentElement.style.zoom = String(percent / 100); },
    phone_link: () => (settings.apiEnabled && settings.apiLan ? phoneReady() : { state: "off", url: null, qr: null }),
    connect_phone: () => { Object.assign(settings, { apiEnabled: true, apiLan: true, apiSecret: settings.apiSecret || "0123456789abcdef0123456789abcdef" }); return phoneReady(); },
    restart_app: () => location.reload(),
    ai_setup: ({ enable }) => {
      if (enable) Object.assign(settings, { apiEnabled: true, apiSecret: settings.apiSecret || "0123456789abcdef0123456789abcdef" });
      return { state: settings.apiEnabled ? "ready" : "off", exe: "C:\\Program Files\\SwiftDL\\swiftdl-app.exe" };
    },
    pick_folder: () => "C:\\Users\\you\\Desktop",
    open_file: () => {}, open_folder: () => {}, open_url: () => {}, open_extension_folder: () => {},
    extension_dir: () => "C:\\Users\\you\\AppData\\Local\\SwiftDL\\extension",
    default_dir: ({ filename }) => dirFor(catFor(filename)),
    // ?noext previews the not-connected case.
    integration_status: () => (location.search.includes("noext") ? {
      browsers: [
        { id: "chrome", name: "Chrome", installed: true, autoOffer: true },
        { id: "edge", name: "Edge", installed: true, autoOffer: true },
        { id: "brave", name: "Brave", installed: true, autoOffer: true },
        { id: "vivaldi", name: "Vivaldi", installed: false, autoOffer: false },
        { id: "chromium", name: "Chromium", installed: false, autoOffer: false },
        { id: "firefox", name: "Firefox", installed: true, autoOffer: false },
      ],
      lastSeen: null, storeUrl: "", storeAvailable: false,
    } : {
      browsers: [
        { id: "chrome", name: "Chrome", installed: true, autoOffer: true },
        { id: "edge", name: "Edge", installed: true, autoOffer: true },
        { id: "brave", name: "Brave", installed: true, autoOffer: true, lastSeen: Date.now() - 16 * 60000 },
        { id: "vivaldi", name: "Vivaldi", installed: false, autoOffer: false },
        { id: "chromium", name: "Chromium", installed: false, autoOffer: false },
        { id: "firefox", name: "Firefox", installed: true, autoOffer: false },
      ],
      lastSeen: Date.now() - 16 * 60000,
      storeUrl: "https://chromewebstore.google.com/detail/knmfjbmojepkdiflnckpfjimfmjfcbgh",
      storeAvailable: false,
    }),
    open_store: () => {}, open_extensions_page: () => {}, open_log: () => {},
    get_item: ({ id }) => JSON.parse(JSON.stringify(items.find((i) => i.id === id) || null)),
    confirm_info: () => (location.search.includes("torrent") ? { url: "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Blender+Open+Movies", filename: "" } : VIDEO && !location.search.includes("yt") ? { url: "https://releases.ubuntu.com/26.04.1/ubuntu-26.04.1-desktop-amd64.iso", filename: "", referrer: "https://ubuntu.com/download/desktop" } : location.search.includes("yt") ? { url: "https://www.youtube.com/watch?v=aqz-KE-bpKQ", filename: "" } : { url: "https://cdn.example.net/releases/Obsidian-2.4.1-setup.exe", filename: "", referrer: "https://obsidian.example.net/download" }),
    forget_confirm: () => {}, probe_note: () => null, set_url: () => {}, download_next: () => true, set_queue: ({ id, queue }) => { const it = items.find((i) => i.id === id); if (it) it.queue = queue; schedule(); }, set_item_limit: ({ id, kib }) => { const it = items.find((i) => i.id === id); if (it) { it.speedLimitKib = kib; emit("downloads", clone()); } }, add_metalink: async () => ["ubuntu.iso", 3],
    is_playlist_url: ({ url }: { url: string }) => /playlist\?list=/.test(url),
    probe_playlist: async () => ({ title: "Popular Music Videos", entries: [
      { url: "https://www.youtube.com/watch?v=a1", title: "BELLAKEO (Video Oficial) - Peso Pluma, Anitta", duration: 235 },
      { url: "https://www.youtube.com/watch?v=a2", title: "Arcangel - FN8 (Video Lyric)", duration: 650 },
      { url: "https://www.youtube.com/watch?v=a3", title: "Becky G - POR EL CONTRARIO (Performance Video)", duration: 235 },
      { url: "https://www.youtube.com/watch?v=a4", title: "A very long title that needs to be cut off at the end of the row because it just keeps going", duration: 3723 },
    ] }),
    add_playlist: ({ entries }: { entries: unknown[] }) => entries.length,
    grab_page: async () => [
      { url: "https://example.com/guide.pdf", name: "guide.pdf" }, { url: "https://example.com/report.docx", name: "report.docx" },
      { url: "https://example.com/photo1.jpg", name: "photo1.jpg" }, { url: "https://example.com/photo2.jpg", name: "photo2.jpg" },
      { url: "https://example.com/talk.mp4", name: "talk.mp4" }, { url: "https://example.com/data.zip", name: "data.zip" },
      { url: "https://example.com/about", name: "about" },
    ], open_in_browser: () => {}, add_links: ({ text }: { text: string }) => text.split(/\s+/).filter((t) => /^https?:/i.test(t)).length, show_main: () => {},
    check_update: () => ({ version: "0.6.6", page: "https://github.com/harshsinghsv/swiftdl/releases/latest", size: 31 * MB, canInstall: true }),
    install_update: () => new Promise<void>((resolve) => {
      let percent = 8;
      const timer = setInterval(() => {
        percent += 8;
        emit("update-progress", { phase: "downloading", downloaded: Math.round(31 * MB * percent / 100), total: 31 * MB });
        if (percent >= 80) {
          clearInterval(timer);
          setTimeout(() => {
            emit("update-progress", { phase: "verifying", downloaded: 31 * MB, total: 31 * MB });
            setTimeout(resolve, 700);
          }, 300);
        }
      }, 250);
    }),
    is_media_url: ({ url }) => /(^|\.)(youtube\.com|youtu\.be|vimeo\.com)\//.test(url.replace(/^https?:\/\//, "").replace(/^www\./, "")),
    open_new_download: () => {},
    is_torrent_url: ({ url, filename }) => /^magnet:|\.torrent($|\?)/i.test(url) || /\.torrent$/i.test(filename || ""),
    probe_torrent: async () => {
      if (!VIDEO) await new Promise((r) => setTimeout(r, 1200));
      return { name: "Blender Open Movies Collection", size: 9.4 * GB, files: [
        { path: "Big Buck Bunny/big_buck_bunny_1080p.mp4", size: 3.1 * GB }, { path: "Big Buck Bunny/subtitles/en.srt", size: 42 * 1024 },
        { path: "Sintel/sintel_1080p.mkv", size: 2.6 * GB }, { path: "Tears of Steel/tears_of_steel_1080p.mov", size: 3.7 * GB },
        { path: "README.txt", size: 3 * 1024 }] };
    },
    probe_media: async () => {
      if (!VIDEO) await new Promise((r) => setTimeout(r, 900));
      return { title: "Big Buck Bunny 60fps 4K - Official Blender Foundation Short Film", site: "Youtube", duration: 634, qualities: [
        { label: "2160p60", format: "bv*[height=2160]+ba", ext: "mp4", size: 1.9 * GB }, { label: "1440p60", format: "bv*[height=1440]+ba", ext: "mp4", size: 980 * MB },
        { label: "1080p60", format: "bv*[height=1080]+ba", ext: "mp4", size: 412 * MB }, { label: "720p60", format: "bv*[height=720]+ba", ext: "mp4", size: 198 * MB },
        { label: "Audio only", format: "ba[ext=m4a]/ba", ext: "m4a", size: 9.8 * MB }] };
    },
  };

  window.__TAURI__ = {
    core: {
      invoke: async (cmd: string, args: unknown = {}) => {
        const fn = (commands as Record<string, (a: unknown) => unknown>)[cmd];
        if (!fn) throw new Error(`mock: unknown command ${cmd}`);
        return fn(args);
      },
    },
    event: { listen: async (ev: string, cb: Listener) => { (listeners[ev] ||= []).push(cb); return () => {}; } },
  };

  if (!VIDEO) document.addEventListener("DOMContentLoaded", () => {
    const b = document.createElement("div");
    b.className = "preview-banner";
    b.textContent = "Preview · simulated downloads";
    document.body.append(b);
  });
})();
