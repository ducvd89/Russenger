//! Picture / video cache on disk with a size limit, integrated as an egui `BytesLoader`.
//!
//! Anything shown from Facebook's CDN is stored under `<data_dir>/media-cache`, and media the
//! helper decrypted from end-to-end encrypted chats lives in `<APPDATA>/Relay/media`. The two
//! folders together are kept below the limit chosen in Settings: when they grow past it the least
//! recently used files are deleted. Emoji pictures are tiny and kept in their own folder that is
//! never trimmed.
//!
//! Remote images and emoji always use a stable `russenger-cache://` URI so `egui` never sees a URI
//! switch from `https://…` to `file://…` when background disk caching finishes (which previously
//! caused images, stickers, avatars, and emoji to blink out and collapse layout for several frames,
//! while downloading every remote image twice).
use eframe::egui::load::{Bytes, BytesLoadResult, BytesLoader, BytesPoll, LoadError};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

const IMAGE_MAX: u64 = 64 * 1024 * 1024;
const VIDEO_MAX: u64 = 600 * 1024 * 1024;
const MEM_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const DECODED_CACHE_BUDGET: usize = 96 * 1024 * 1024;
static IMAGE_USE: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
const TOUCH_EVERY: Duration = Duration::from_secs(600);
const MEDIA_PREFIX: &str = "russenger-cache://media/";
const EMOJI_PREFIX: &str = "russenger-cache://emoji/";

static CTX: OnceLock<eframe::egui::Context> = OnceLock::new();
static LIMIT: AtomicU64 = AtomicU64::new(1024 * 1024 * 1024);
static INDEX: Mutex<Option<HashMap<String, (PathBuf, Instant)>>> = Mutex::new(None);
static SOURCES: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static MEM: Mutex<Option<MemCache>> = Mutex::new(None);
static PENDING_VIDEO: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static TRIM_BUSY: Mutex<bool> = Mutex::new(false);
static ACCOUNT_GENERATION: RwLock<u64> = RwLock::new(0);

fn with_mem<R>(f: impl FnOnce(&mut MemCache) -> R) -> R {
    let mut g = MEM.lock().unwrap();
    f(g.get_or_insert_with(MemCache::new))
}

enum Entry {
    Pending,
    Ready {
        bytes: Arc<[u8]>,
        mime: Option<String>,
    },
    Failed {
        err: String,
        at: Instant,
        url: String,
    },
}

struct MemCache {
    entries: HashMap<String, Entry>,
    order: VecDeque<String>,
    bytes_used: usize,
}

impl MemCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes_used: 0,
        }
    }

    fn insert_ready(&mut self, uri: String, bytes: Arc<[u8]>, mime: Option<String>) {
        if let Some(Entry::Ready { bytes: old, .. }) = self.entries.remove(&uri) {
            self.bytes_used = self.bytes_used.saturating_sub(old.len());
        }
        self.bytes_used += bytes.len();
        self.entries.insert(uri.clone(), Entry::Ready { bytes, mime });
        self.order.retain(|old| old != &uri);
        self.order.push_back(uri);
        while self.bytes_used > MEM_LIMIT_BYTES {
            let Some(oldest) = self.order.pop_front() else { break };
            if let Some(Entry::Ready { bytes: evicted, .. }) = self.entries.remove(&oldest) {
                self.bytes_used = self.bytes_used.saturating_sub(evicted.len());
            }
        }
    }

    fn remove(&mut self, uri: &str) {
        self.order.retain(|old| old != uri);
        if let Some(Entry::Ready { bytes, .. }) = self.entries.remove(uri) {
            self.bytes_used = self.bytes_used.saturating_sub(bytes.len());
        }
    }

    fn clear_all(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes_used = 0;
    }

    fn retain_emoji_only(&mut self) {
        let mut used = 0usize;
        self.entries.retain(|uri, entry| {
            let keep = uri.starts_with(EMOJI_PREFIX);
            if keep {
                if let Entry::Ready { bytes, .. } = entry {
                    used += bytes.len();
                }
            }
            keep
        });
        self.order.retain(|uri| uri.starts_with(EMOJI_PREFIX));
        self.bytes_used = used;
    }
}

#[derive(Default)]
struct CacheBytesLoader;

impl CacheBytesLoader {
    const ID: &'static str = "russenger::cache::CacheBytesLoader";
}

impl BytesLoader for CacheBytesLoader {
    fn id(&self) -> &str {
        Self::ID
    }

    fn load(&self, ctx: &eframe::egui::Context, uri: &str) -> BytesLoadResult {
        let (k, is_emoji) = if let Some(k) = uri.strip_prefix(MEDIA_PREFIX) {
            (k, false)
        } else if let Some(k) = uri.strip_prefix(EMOJI_PREFIX) {
            (k, true)
        } else {
            return Err(LoadError::NotSupported);
        };
        let generation = ACCOUNT_GENERATION.read().unwrap();

        let current_url = SOURCES
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|m| m.get(k).cloned())
            .unwrap_or_default();

        {
            let polled = with_mem(|mem| {
                if let Some(entry) = mem.entries.get(uri) {
                    match entry {
                        Entry::Pending => return Some(Ok(BytesPoll::Pending { size: None })),
                        Entry::Ready { bytes, mime } => {
                            return Some(Ok(BytesPoll::Ready {
                                size: None,
                                bytes: Bytes::Shared(Arc::clone(bytes)),
                                mime: mime.clone(),
                            }));
                        }
                        Entry::Failed { err, at, url } => {
                            if (*url == current_url || current_url.is_empty()) && at.elapsed() < Duration::from_secs(60) {
                                return Some(Err(LoadError::Loading(err.clone())));
                            }
                        }
                    }
                }
                mem.entries.insert(uri.to_owned(), Entry::Pending);
                None
            });
            if let Some(res) = polled {
                return res;
            }
        }

        let dir = if is_emoji { emoji_dir() } else { cache_dir() };
        let max = if is_emoji { 1024 * 1024 } else { IMAGE_MAX };
        let default_ext = if is_emoji { "png" } else { "jpg" };
        let trim_after = !is_emoji;

        if let Some(disk_path) = lookup_or_scan(k, &dir) {
            let _ = disk_sender().send(DiskJob {
                uri: uri.to_owned(),
                url: current_url,
                k: k.to_owned(),
                path: disk_path,
                dir,
                max,
                default_ext,
                trim_after,
                generation: *generation,
                ctx: ctx.clone(),
            });
        } else if !current_url.is_empty() {
            let _ = net_sender().send(NetJob {
                uri: Some(uri.to_owned()),
                url: current_url,
                k: k.to_owned(),
                dir,
                max,
                default_ext,
                trim_after,
                generation: *generation,
                ctx: Some(ctx.clone()),
            });
        } else {
            with_mem(|mem| {
                mem.entries.insert(
                    uri.to_owned(),
                    Entry::Failed {
                        err: "missing source URL".into(),
                        at: Instant::now(),
                        url: String::new(),
                    },
                );
            });
            return Err(LoadError::Loading("missing source URL".into()));
        }

        Ok(BytesPoll::Pending { size: None })
    }

    fn forget(&self, uri: &str) {
        with_mem(|mem| mem.remove(uri));
    }

    fn forget_all(&self) {
        with_mem(MemCache::clear_all);
    }

    fn byte_size(&self) -> usize {
        with_mem(|mem| mem.bytes_used)
    }
}

pub fn cache_dir() -> PathBuf {
    let d = crate::vault::data_dir().join("media-cache");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn emoji_dir() -> PathBuf {
    let d = crate::vault::data_dir().join("emoji-cache");
    let _ = std::fs::create_dir_all(&d);
    d
}

/// Where the helper writes decrypted end-to-end encrypted media.
pub fn e2ee_dir() -> PathBuf {
    crate::paths::helper_data_dir().join("media")
}

pub fn init(ctx: &eframe::egui::Context, limit_mb: u64) {
    let _ = CTX.set(ctx.clone());
    if !ctx.is_loader_installed(CacheBytesLoader::ID) {
        ctx.add_bytes_loader(Arc::new(CacheBytesLoader));
    }
    set_limit_mb(limit_mb);
    std::thread::spawn(|| {
        build_index();
        trim();
    });
}

pub fn set_limit_mb(mb: u64) {
    LIMIT.store(mb.max(64) * 1024 * 1024, Ordering::Relaxed);
}

fn build_index() {
    let _generation = ACCOUNT_GENERATION.read().unwrap();
    let mut scanned = HashMap::new();
    for dir in [cache_dir(), emoji_dir()] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().map(|x| x == "part").unwrap_or(false) {
                    if e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > Duration::from_secs(3600)) {
                        let _ = std::fs::remove_file(&p);
                    }
                    continue;
                }
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    scanned.insert(stem.to_string(), (p, Instant::now()));
                }
            }
        }
    }
    let mut g = INDEX.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    for (stem, entry) in scanned {
        map.entry(stem).or_insert(entry);
    }
}

/// Stable name for a URL: Facebook's links carry a changing signature after '?', which is dropped.
fn key(url: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    let mut h: u64 = 0xcbf29ce484222325;
    for b in base.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn ext_of(data: &[u8], url: &str, default: &str) -> String {
    let sniff = if data.starts_with(&[0xFF, 0xD8]) {
        Some("jpg")
    } else if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if data.starts_with(b"GIF8") {
        Some("gif")
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("webp")
    } else if data.len() > 8 && &data[4..8] == b"ftyp" {
        Some("mp4")
    } else if data.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        Some("webm")
    } else {
        None
    };
    if let Some(s) = sniff {
        return s.into();
    }
    let path = url.split(['?', '#']).next().unwrap_or("");
    match path.rsplit('.').next().map(|e| e.to_ascii_lowercase()) {
        Some(e) if matches!(e.as_str(), "jpg" | "jpeg" | "png" | "gif" | "webp" | "mp4" | "webm" | "m4a" | "mp3") => e,
        _ => default.into(),
    }
}

fn mime_of_bytes(data: &[u8], path_or_url: &str) -> Option<String> {
    let ext = ext_of(data, path_or_url, "");
    match ext.as_str() {
        "jpg" | "jpeg" => Some("image/jpeg".into()),
        "png" => Some("image/png".into()),
        "gif" => Some("image/gif".into()),
        "webp" => Some("image/webp".into()),
        _ => None,
    }
}

fn lookup(k: &str) -> Option<PathBuf> {
    let mut g = INDEX.lock().ok()?;
    let map = g.as_mut()?;
    let (p, touched) = map.get_mut(k)?;
    if touched.elapsed() > TOUCH_EVERY {
        // recently used files survive the next trim
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&*p) {
            let _ = f.set_modified(SystemTime::now());
        }
        *touched = Instant::now();
    }
    Some(p.clone())
}

/// Look up `k` in `INDEX`, or probe common extensions directly on disk if `build_index` is still running.
fn lookup_or_scan(k: &str, dir: &Path) -> Option<PathBuf> {
    if let Some(p) = lookup(k) {
        return Some(p);
    }
    for ext in ["jpg", "png", "webp", "gif", "jpeg"] {
        let candidate = dir.join(format!("{k}.{ext}"));
        if candidate.is_file() {
            let mut g = INDEX.lock().unwrap();
            g.get_or_insert_with(HashMap::new).insert(k.to_owned(), (candidate.clone(), Instant::now()));
            return Some(candidate);
        }
    }
    None
}

pub fn cached_path(source: &str) -> Option<PathBuf> {
    if !(source.starts_with("http://") || source.starts_with("https://")) {
        let p = PathBuf::from(source);
        return p.is_file().then_some(p);
    }
    lookup_or_scan(&key(source), &cache_dir())
}

fn remember_source(k: &str, url: &str) {
    let mut g = SOURCES.lock().unwrap();
    g.get_or_insert_with(HashMap::new).insert(k.to_owned(), url.to_owned());
}

fn fetch(url: &str, max: u64) -> Result<Vec<u8>, String> {
    fetch_with_timeout(url, max, Duration::from_secs(120))
}

fn fetch_with_timeout(url: &str, max: u64, timeout: Duration) -> Result<Vec<u8>, String> {
    let resp = ureq::get(url).timeout(timeout).call().map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    resp.into_reader().take(max + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
    if data.is_empty() || data.len() as u64 > max {
        return Err("empty or too large".into());
    }
    Ok(data)
}

// Spool large downloads directly to the destination filesystem for an atomic rename.
fn download_file(url: &str, max: u64, mut file: tempfile::NamedTempFile, default_ext: &str) -> Result<(tempfile::NamedTempFile, String), String> {
    let resp = ureq::get(url).timeout(Duration::from_secs(120)).call().map_err(|e| e.to_string())?;
    let mut reader = std::io::BufReader::new(resp.into_reader().take(max + 1));
    let ext = ext_of(reader.fill_buf().map_err(|e| e.to_string())?, url, default_ext);
    let size = std::io::copy(&mut reader, file.as_file_mut()).map_err(|e| e.to_string())?;
    if size == 0 || size > max {
        return Err("empty or too large".into());
    }
    Ok((file, ext))
}

struct DiskJob {
    uri: String,
    url: String,
    k: String,
    path: PathBuf,
    dir: PathBuf,
    max: u64,
    default_ext: &'static str,
    trim_after: bool,
    generation: u64,
    ctx: eframe::egui::Context,
}

struct NetJob {
    uri: Option<String>,
    url: String,
    k: String,
    dir: PathBuf,
    max: u64,
    default_ext: &'static str,
    trim_after: bool,
    generation: u64,
    ctx: Option<eframe::egui::Context>,
}

static DISK_QUEUE: Mutex<Option<std::sync::mpsc::Sender<DiskJob>>> = Mutex::new(None);
static NET_QUEUE: Mutex<Option<std::sync::mpsc::Sender<NetJob>>> = Mutex::new(None);

/// Local SSD reads run on their own fast worker so slow network downloads never stall cached avatars/emoji.
fn disk_sender() -> std::sync::mpsc::Sender<DiskJob> {
    let mut g = DISK_QUEUE.lock().unwrap();
    if let Some(tx) = g.as_ref() {
        return tx.clone();
    }
    let (tx, rx) = std::sync::mpsc::channel::<DiskJob>();
    std::thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            run_disk(job);
        }
    });
    *g = Some(tx.clone());
    tx
}

/// Network downloads run on a small worker pool (a chat full of pictures must not spawn hundreds).
fn net_sender() -> std::sync::mpsc::Sender<NetJob> {
    let mut g = NET_QUEUE.lock().unwrap();
    if let Some(tx) = g.as_ref() {
        return tx.clone();
    }
    let (tx, rx) = std::sync::mpsc::channel::<NetJob>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..4 {
        let rx = Arc::clone(&rx);
        std::thread::spawn(move || loop {
            let job = match rx.lock().unwrap().recv() {
                Ok(j) => j,
                Err(_) => return,
            };
            run_net(job);
        });
    }
    *g = Some(tx.clone());
    tx
}

fn run_disk(job: DiskJob) {
    let DiskJob { uri, url, k, path, dir, max, default_ext, trim_after, generation, ctx } = job;
    let current = ACCOUNT_GENERATION.read().unwrap();
    if trim_after && *current != generation {
        return;
    }
    match std::fs::read(&path) {
        Ok(data) if !data.is_empty() => {
            let mime = mime_of_bytes(&data, &path.to_string_lossy());
            let shared: Arc<[u8]> = data.into();
            with_mem(|mem| mem.insert_ready(uri, shared, mime));
            ctx.request_repaint();
        }
        _ => {
            if let Some(map) = INDEX.lock().unwrap().as_mut() {
                map.remove(&k);
            }
            if !url.is_empty() {
                let _ = net_sender().send(NetJob {
                    uri: Some(uri),
                    url,
                    k,
                    dir,
                    max,
                    default_ext,
                    trim_after,
                    generation,
                    ctx: Some(ctx),
                });
            } else {
                with_mem(|mem| {
                    mem.entries.insert(
                        uri,
                        Entry::Failed {
                            err: "cached file unreadable".into(),
                            at: Instant::now(),
                            url: String::new(),
                        },
                    );
                });
                ctx.request_repaint();
            }
        }
    }
}

fn run_net(job: NetJob) {
    let NetJob { uri, url, k, dir, max, default_ext, trim_after, generation, ctx } = job;
    let current = ACCOUNT_GENERATION.read().unwrap();
    if trim_after && *current != generation {
        return;
    }
    // Check disk once more in case another worker just saved the same key.
    if let Some(existing) = lookup_or_scan(&k, &dir) {
        if let Some(uri_str) = &uri {
            if let Ok(data) = std::fs::read(&existing) {
                if !data.is_empty() {
                    let mime = mime_of_bytes(&data, &existing.to_string_lossy());
                    with_mem(|mem| mem.insert_ready(uri_str.clone(), data.into(), mime));
                    if let Some(c) = ctx.as_ref().or_else(|| CTX.get()) {
                        c.request_repaint();
                    }
                    return;
                }
            }
        } else {
            if let Some(set) = PENDING_VIDEO.lock().unwrap().as_mut() {
                set.remove(&k);
            }
            return;
        }
    }

    if uri.is_none() {
        let file = tempfile::Builder::new().suffix(".part").tempfile_in(&dir);
        drop(current);
        let result = file.map_err(|e| e.to_string()).and_then(|file| download_file(&url, max, file, default_ext));
        let current = ACCOUNT_GENERATION.read().unwrap();
        if *current != generation {
            return;
        }
        let saved = result.and_then(|(file, ext)| {
            let dest = dir.join(format!("{k}.{ext}"));
            file.persist(&dest).map_err(|e| e.to_string())?;
            INDEX.lock().unwrap().get_or_insert_with(HashMap::new).insert(k.clone(), (dest, Instant::now()));
            Ok(())
        });
        if saved.is_err() {
            FAILED.lock().unwrap().get_or_insert_with(HashMap::new).insert(url, Instant::now());
        }
        if let Some(set) = PENDING_VIDEO.lock().unwrap().as_mut() {
            set.remove(&k);
        }
        drop(current);
        if saved.is_ok() { trim(); }
        return;
    }
    drop(current);
    let result = fetch(&url, max);
    let current = ACCOUNT_GENERATION.read().unwrap();
    if trim_after && *current != generation {
        return;
    }
    let fetched = result.is_ok();
    match result {
        Ok(data) => {
            let ext = ext_of(&data, &url, default_ext);
            let dest = dir.join(format!("{k}.{ext}"));
            let part = dir.join(format!("{k}-{}.part", std::thread::current().id().as_u64_hash()));
            if std::fs::write(&part, &data).is_ok() && std::fs::rename(&part, &dest).is_ok() {
                let mut g = INDEX.lock().unwrap();
                g.get_or_insert_with(HashMap::new).insert(k.clone(), (dest, Instant::now()));
            } else {
                let _ = std::fs::remove_file(&part);
            }
            if let Some(uri_str) = uri {
                let mime = mime_of_bytes(&data, &url);
                with_mem(|mem| mem.insert_ready(uri_str, data.into(), mime));
            }
            if let Some(c) = ctx.as_ref().or_else(|| CTX.get()) {
                c.request_repaint();
            }
        }
        Err(err) => {
            let mut failures = FAILED.lock().unwrap();
            let failures = failures.get_or_insert_with(HashMap::new);
            if failures.len() >= 2048 {
                failures.retain(|_, at| at.elapsed() < Duration::from_secs(60));
            }
            failures.insert(url.clone(), Instant::now());
            if let Some(uri_str) = uri {
                with_mem(|mem| {
                    mem.entries.insert(
                        uri_str,
                        Entry::Failed { err, at: Instant::now(), url },
                    );
                });
            }
            if let Some(c) = ctx.as_ref().or_else(|| CTX.get()) {
                c.request_repaint();
            }
        }
    }
    if let Some(set) = PENDING_VIDEO.lock().unwrap().as_mut() {
        set.remove(&k);
    }
    drop(current);
    if fetched && trim_after {
        trim();
    }
}

trait ThreadIdHash {
    fn as_u64_hash(&self) -> u64;
}

impl ThreadIdHash for std::thread::ThreadId {
    fn as_u64_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }
}

fn file_uri(p: &Path) -> String {
    format!("file://{}", p.to_string_lossy().replace('\\', "/"))
}

/// Stable address to show a picture from: local files use `file://`, remote URLs use a constant
/// `russenger-cache://media/<hash>` URI served by `CacheBytesLoader` so the URI never changes when
/// background disk caching completes.
pub fn image_uri(url: &str) -> String {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return track_image(file_uri(Path::new(url)));
    }
    let k = key(url);
    remember_source(&k, url);
    track_image(format!("{MEDIA_PREFIX}{k}"))
}

/// Same for emoji pictures (never trimmed).
pub fn emoji_uri(url: &str) -> String {
    let k = key(url);
    remember_source(&k, url);
    track_image(format!("{EMOJI_PREFIX}{k}"))
}

pub fn track_image(uri: String) -> String {
    IMAGE_USE.lock().unwrap().get_or_insert_with(HashMap::new).insert(uri.clone(), Instant::now());
    uri
}

pub fn trim_image_memory(ctx: &eframe::egui::Context) {
    let loaders = ctx.loaders();
    let images: usize = loaders.image.lock().iter().map(|loader| loader.byte_size()).sum();
    let textures: usize = loaders.texture.lock().iter().map(|loader| loader.byte_size()).sum();
    let idle = if images.saturating_add(textures) > DECODED_CACHE_BUDGET { 2 } else { 90 };
    let expired: Vec<_> = IMAGE_USE.lock().unwrap().get_or_insert_with(HashMap::new)
        .extract_if(|_, used| used.elapsed() >= Duration::from_secs(idle)).map(|(uri, _)| uri).collect();
    for uri in expired {
        ctx.forget_image(&uri);
        if let Some(key) = uri.strip_prefix(MEDIA_PREFIX).or_else(|| uri.strip_prefix(EMOJI_PREFIX)) {
            if let Some(map) = SOURCES.lock().unwrap().as_mut() { map.remove(key); }
        }
    }
}

/// Load the original image bytes for copying even if the rendered texture was resized.
pub fn read_image(source: &str) -> Result<image::RgbaImage, String> {
    let local = |path: &Path| {
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(IMAGE_MAX + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        decode_image(&bytes)
    };
    if source.starts_with("https://") || source.starts_with("http://") {
        if let Some(path) = lookup_or_scan(&key(source), &cache_dir()) {
            if let Ok(image) = local(&path) {
                return Ok(image);
            }
        }
        decode_image(&fetch_with_timeout(source, IMAGE_MAX, Duration::from_secs(15))?)
    } else {
        local(Path::new(source))
    }
}

pub fn decode_image(bytes: &[u8]) -> Result<image::RgbaImage, String> {
    if bytes.len() as u64 > IMAGE_MAX {
        return Err("image exceeds cache size limit".into());
    }
    image::load_from_memory(bytes).map(|image| image.into_rgba8()).map_err(|e| e.to_string())
}

/// What to give the player: the cached file if present, else the address itself while a copy is
/// saved for next time.
/// Is this an https link to one of Meta's media hosts? Only those are fetched and played in-app.
pub fn meta_media_url(u: &str) -> bool {
    let host = u.strip_prefix("https://").and_then(|r| r.split(['/', '\\', '?', '#']).next()).unwrap_or("");
    host.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && !host.contains("..")
        && [".fbcdn.net", ".fbsbx.com", ".facebook.com"].iter().any(|s| host.len() > s.len() && host.ends_with(s))
}

#[cfg(test)]
#[test]
fn meta_media_url_rejects_other_hosts() {
    assert!(meta_media_url("https://video.xx.fbcdn.net/v/a.mp4?x=1"));
    for bad in [
        "http://video.xx.fbcdn.net/a.mp4",
        "https://evil.example/a.fbcdn.net",
        "https://x.fbcdn.net@evil.example/a.mp4",
        "https://fbcdn.net.evil.example/a.mp4",
        "https://evil.example\\.fbcdn.net/x",
        "https://.fbcdn.net/x",
        "https://x.fbcdn.net:444/x",
        "file://host/share/a.html",
    ] {
        assert!(!meta_media_url(bad), "{bad}");
    }
}

pub fn video_target(url: &str) -> String {
    if !meta_media_url(url) {
        return url.to_string();
    }
    let generation = ACCOUNT_GENERATION.read().unwrap();
    let k = key(url);
    if let Some(p) = lookup_or_scan(&k, &cache_dir()) {
        return p.to_string_lossy().to_string();
    }
    {
        let mut g = PENDING_VIDEO.lock().unwrap();
        let set = g.get_or_insert_with(HashSet::new);
        if set.len() <= 200 && !set.contains(&k) {
            let recently_failed = FAILED
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|m| m.get(url))
                .is_some_and(|at| at.elapsed() < Duration::from_secs(60));
            if !recently_failed {
                set.insert(k.clone());
                let _ = net_sender().send(NetJob {
                    uri: None,
                    url: url.to_string(),
                    k,
                    dir: cache_dir(),
                    max: VIDEO_MAX,
                    default_ext: "mp4",
                    trim_after: true,
                    generation: *generation,
                    ctx: None,
                });
            }
        }
    }
    url.to_string()
}

static EXISTS: Mutex<Option<HashMap<String, (bool, Instant)>>> = Mutex::new(None);
static FAILED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

/// Does a local media file still exist (end-to-end encrypted media can be trimmed away)?
/// The answer is remembered for a few seconds: this is asked for every picture on every frame.
pub fn exists(path: &str) -> bool {
    if path.starts_with("http") {
        return true;
    }
    let mut g = EXISTS.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    if let Some((ok, at)) = map.get(path) {
        if at.elapsed() < Duration::from_secs(5) {
            return *ok;
        }
    }
    let ok = Path::new(path).exists();
    if map.len() > 5000 {
        map.clear();
    }
    map.insert(path.to_string(), (ok, Instant::now()));
    ok
}

fn files_in(dir: &Path, out: &mut Vec<(PathBuf, u64, SystemTime)>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|ext| ext == "part") { continue; }
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    out.push((e.path(), m.len(), m.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
                }
            }
        }
    }
}

/// Bytes used by the picture/video cache.
pub fn usage() -> u64 {
    let mut v = Vec::new();
    files_in(&cache_dir(), &mut v);
    files_in(&e2ee_dir(), &mut v);
    v.iter().map(|f| f.1).sum()
}

/// Delete least recently used files until the cache is under the limit.
pub fn trim() {
    {
        let mut busy = TRIM_BUSY.lock().unwrap();
        if *busy {
            return;
        }
        *busy = true;
    }
    let limit = LIMIT.load(Ordering::Relaxed);
    let mut v = Vec::new();
    files_in(&cache_dir(), &mut v);
    files_in(&e2ee_dir(), &mut v);
    let mut total: u64 = v.iter().map(|f| f.1).sum();
    if total > limit {
        v.sort_by_key(|f| f.2);
        for (p, len, _) in v {
            if total <= limit {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(len);
                if let (Some(map), Some(stem)) = (INDEX.lock().unwrap().as_mut(), p.file_stem().and_then(|s| s.to_str())) {
                    map.remove(stem);
                }
            }
        }
    }
    *TRIM_BUSY.lock().unwrap() = false;
}

/// Empty the picture/video cache.
pub fn clear() {
    for dir in [cache_dir(), e2ee_dir()] {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    if let Some(map) = INDEX.lock().unwrap().as_mut() {
        map.retain(|_, (p, _)| p.starts_with(emoji_dir()));
    }
    if let Some(exists) = EXISTS.lock().unwrap().as_mut() {
        exists.clear();
    }
    with_mem(MemCache::retain_emoji_only);
    if let Some(ctx) = CTX.get() {
        ctx.forget_all_images();
        ctx.request_repaint();
    }
}

/// Prevent work queued for the previous account from repopulating the cache.
pub fn clear_account(erase_files: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut generation = ACCOUNT_GENERATION.write().unwrap();
    *generation += 1;
    let erased = erase_files();
    *SOURCES.lock().unwrap() = None;
    *PENDING_VIDEO.lock().unwrap() = None;
    *FAILED.lock().unwrap() = None;
    clear();
    erased
}

/// Save a picture or file (local path or URL) to a path the user chose.
pub fn save_to(source: &str, dest: &Path) -> Result<(), String> {
    if source.starts_with("http://") || source.starts_with("https://") {
        if let Some(cached) = lookup_or_scan(&key(source), &cache_dir()) {
            if std::fs::copy(&cached, dest).is_ok() {
                return Ok(());
            }
        }
        let part = tempfile::Builder::new().suffix(".part").tempfile_in(dest.parent().unwrap_or(Path::new("."))).map_err(|e| e.to_string())?;
        let (file, _) = download_file(source, VIDEO_MAX, part, "")?;
        file.persist(dest).map(|_| ()).map_err(|e| e.to_string())
    } else {
        std::fs::copy(source, dest).map(|_| ()).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_a_cached_image_releases_its_eviction_record() {
        let mut mem = MemCache::new();
        for _ in 0..10 {
            mem.insert_ready("image".into(), Arc::from([0u8; 16]), None);
        }
        assert_eq!(mem.order.len(), 1);
        assert_eq!(mem.bytes_used, 16);
        mem.remove("image");
        assert!(mem.order.is_empty());
        assert_eq!(mem.bytes_used, 0);
    }

    #[test]
    fn clipboard_decode_preserves_pixels_and_alpha() {
        let source = image::RgbaImage::from_pixel(2, 3, image::Rgba([31, 42, 53, 127]));
        let mut png = std::io::Cursor::new(Vec::new());
        source.write_to(&mut png, image::ImageFormat::Png).unwrap();
        assert_eq!(decode_image(png.get_ref()).unwrap(), source);
        assert!(decode_image(b"Photo").is_err());
    }

    #[test]
    fn remote_image_uri_stays_stable_across_query_signatures_and_caching() {
        let url_a = "https://scontent.xx.fbcdn.net/v/t1.15752-9/photo.jpg?ccb=1-7&oe=111";
        let url_b = "https://scontent.xx.fbcdn.net/v/t1.15752-9/photo.jpg?ccb=1-7&oe=222";
        let uri_a = image_uri(url_a);
        let uri_b = image_uri(url_b);
        assert!(uri_a.starts_with(MEDIA_PREFIX));
        assert_eq!(uri_a, uri_b);
    }
}
