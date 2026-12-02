//! Rust rewrite of profile-hd929/server.js (proof of concept, behavior-compatible).
use axum::{
    body::{to_bytes, Body},
    extract::{ConnectInfo, Request, State},
    http::{header, uri::Authority, HeaderMap, HeaderName, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Router,
};
use bytes::Bytes;
use flate2::{write::GzEncoder, Compression};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncWriteExt;
use tokio::sync::RwLock;

const SEC_HEADERS: &[(&str, &str)] = &[
    ("X-Frame-Options", "DENY"),
    ("X-Content-Type-Options", "nosniff"),
    ("Strict-Transport-Security", "max-age=31536000; includeSubDomains"),
];

// Compiled once instead of on every request
static RE_RANGE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^bytes=(\d*)-(\d*)$").unwrap());
static RE_YT_ID: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#""(?:contentId|videoId)":"([a-zA-Z0-9_-]{11})""#).unwrap());
static RE_YT_WATCH: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"/watch\?v=([a-zA-Z0-9_-]{11})").unwrap());

const YT_CACHE_MAX: usize = 32;
const YT_CACHE_TTL_MS: u128 = 1_800_000;
const VIEW_DEDUP_MS: u128 = 86_400_000;
const MESSAGE_COOLDOWN: Duration = Duration::from_secs(20);

struct Asset {
    bytes: Bytes,
    etag: String,
    gz: Option<Bytes>,
}

#[derive(Default)]
struct AppInner {
    rate: HashMap<IpAddr, Instant>,
    views: i64,
    viewed: HashMap<String, u128>,
    views_dirty: bool,
    yt_cache: HashMap<String, (u128, Vec<String>)>,
    assets: HashMap<String, Asset>,
}

struct AppState {
    inner: RwLock<AppInner>,
    root: PathBuf,
    data_dir: PathBuf,
    webhook: Option<String>,
    reset_token: Option<String>,
    view_salt: String,
    trusted_proxies: Vec<IpAddr>,
    trusted_proxy_header: HeaderName,
    http: reqwest::Client,
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn load_dotenv() {
    let p = PathBuf::from(".env");
    let Ok(content) = fs::read_to_string(p) else { return };
    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') { continue }
        if let Some(eq) = t.find('=') {
            let k = t[..eq].trim().to_string();
            let mut v = t[eq + 1..].trim().to_string();
            if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) {
                v = v[1..v.len() - 1].to_string();
            }
            if std::env::var(&k).is_err() { std::env::set_var(&k, v); }
        }
    }
}

fn hash_ip(salt: &str, ip: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("{}{}", salt, ip).as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{:02x}", b)).collect();
    hex[..16].to_string()
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::new(), Compression::new(6));
    let _ = e.write_all(bytes);
    e.finish().unwrap_or_default()
}

fn accepts_gzip(h: &HeaderMap) -> bool {
    h.get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_lowercase().contains("gzip"))
        .unwrap_or(false)
}

fn get_client_ip(h: &HeaderMap, peer: IpAddr, trusted_proxies: &[IpAddr], header: &HeaderName) -> IpAddr {
    let peer = peer.to_canonical();
    if trusted_proxies.contains(&peer) {
        let mut forwarded = h.get_all(header).iter();
        if let (Some(value), None) = (forwarded.next(), forwarded.next()) {
            if let Some(ip) = value.to_str().ok().and_then(|s| s.trim().parse::<IpAddr>().ok()) {
                return ip.to_canonical();
            }
        }
    }
    peer
}

fn percent_decode(input: &str) -> Option<String> {
    let mut bytes = input.bytes();
    let mut output = Vec::with_capacity(input.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            output.push(((high << 4) | low) as u8);
        } else {
            output.push(byte);
        }
    }
    String::from_utf8(output).ok()
}

fn add_sec(mut b: axum::http::response::Builder) -> axum::http::response::Builder {
    for (k, v) in SEC_HEADERS { b = b.header(*k, *v); }
    b
}

fn json_response(headers: &HeaderMap, status: StatusCode, obj: Value, extra: &[(&str, &str)]) -> Response {
    let body = serde_json::to_string(&obj).unwrap_or_else(|_| "{}".to_string());
    let mut b = add_sec(Response::builder())
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8");
    for (k, v) in extra { b = b.header(*k, *v); }
    if accepts_gzip(headers) {
        let gz = gzip(body.as_bytes());
        b = b.header(header::CONTENT_ENCODING, "gzip")
            .header(header::VARY, "Accept-Encoding")
            .header(header::CONTENT_LENGTH, gz.len());
        b.body(Body::from(gz)).unwrap()
    } else {
        b.header(header::CONTENT_LENGTH, body.len()).body(Body::from(body)).unwrap()
    }
}

fn text_response(status: StatusCode, body: &str) -> Response {
    add_sec(Response::builder())
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_LENGTH, body.len())
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn validate_host(req: Request, next: Next) -> Response {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    if let Some(host) = hosts.next() {
        let valid = host.to_str().is_ok_and(|host| {
            !host.contains('@') && host.parse::<Authority>().is_ok()
        });
        if !valid || hosts.next().is_some() {
            return text_response(StatusCode::BAD_REQUEST, "Bad Request");
        }
    }
    next.run(req).await
}

fn mime_for(ext: &str) -> &'static str {
    match ext {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "webm" => "audio/webm",
        "mp3" => "audio/mpeg",
        "json" => "application/json; charset=utf-8",
        "webmanifest" => "application/manifest+json; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    }
}

fn is_compressible(ct: &str) -> bool {
    ct.starts_with("text/") || ct.contains("json") || ct.contains("xml") || ct == "image/svg+xml"
}

async fn get_views(State(st): State<Arc<AppState>>, h: HeaderMap) -> Response {
    let count = st.inner.read().await.views;
    json_response(&h, StatusCode::OK, json!({ "count": count }), &[("Access-Control-Allow-Origin", "*")])
}

async fn up_views(State(st): State<Arc<AppState>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap) -> Response {
    let ip = get_client_ip(&h, peer.ip(), &st.trusted_proxies, &st.trusted_proxy_header);
    let mut w = st.inner.write().await;
    let key = hash_ip(&st.view_salt, &ip.to_string());
    let now = now_ms();
    if let Some(ts) = w.viewed.get(&key) {
        if now.saturating_sub(*ts) <= VIEW_DEDUP_MS {
            let c = w.views;
            return json_response(&h, StatusCode::OK, json!({ "count": c, "deduped": true }), &[("Access-Control-Allow-Origin", "*")]);
        }
    }
    w.views += 1;
    w.viewed.insert(key, now);
    w.views_dirty = true;
    let c = w.views;
    json_response(&h, StatusCode::OK, json!({ "count": c }), &[("Access-Control-Allow-Origin", "*")])
}

async fn reset_views(State(st): State<Arc<AppState>>, h: HeaderMap) -> Response {
    let token = h.get("x-reset-token").and_then(|v| v.to_str().ok()).unwrap_or("");
    let ok = st.reset_token.as_deref().map(|e| !e.is_empty() && ct_eq(e.as_bytes(), token.as_bytes())).unwrap_or(false);
    if !ok {
        return json_response(&h, StatusCode::FORBIDDEN, json!({ "success": false, "error": "Unauthorized" }), &[]);
    }
    let mut w = st.inner.write().await;
    w.views = 0;
    w.viewed.clear();
    w.views_dirty = true;
    drop(w);
    if let Err(err) = flush(&st.data_dir, &st.inner).await {
        eprintln!("[Views] Could not save reset: {err}");
    }
    json_response(&h, StatusCode::OK, json!({ "success": true, "count": 0 }), &[
        ("Access-Control-Allow-Origin", "*"),
        ("Referrer-Policy", "strict-origin-when-cross-origin"),
    ])
}

fn sanitize(s: &str) -> String {
    s.replace("@everyone", "@\u{200b}everyone")
        .replace("@here", "@\u{200b}here")
        .replace("```", "'''")
}

async fn send_message(
    State(st): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    h: HeaderMap,
    req: Request,
) -> Response {
    let ip = get_client_ip(&h, peer.ip(), &st.trusted_proxies, &st.trusted_proxy_header);
    let body = match to_bytes(req.into_body(), 10 * 1024).await {
        Ok(b) => b,
        Err(_) => return json_response(&h, StatusCode::PAYLOAD_TOO_LARGE, json!({
            "success": false, "error": "Message payload too large (max 10KB)."
        }), &[("Connection", "close")]),
    };
    let data: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return json_response(&h, StatusCode::BAD_REQUEST, json!({ "success": false, "error": "Invalid JSON payload." }), &[]),
    };
    let jsstr = |v: Option<&Value>| -> String {
        match v {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            Some(Value::Null) | None => "".to_string(),
            _ => "".to_string(),
        }
    };
    let name = sanitize(&jsstr(data.get("name")).trim().chars().take(50).collect::<String>());
    let name = if name.is_empty() { "Anonymous".to_string() } else { name };
    let msg = sanitize(&jsstr(data.get("msg")).trim().chars().take(1000).collect::<String>());
    if msg.is_empty() {
        return json_response(&h, StatusCode::BAD_REQUEST, json!({ "success": false, "error": "Message cannot be empty!" }), &[]);
    }
    let Some(webhook) = &st.webhook else {
        return json_response(&h, StatusCode::INTERNAL_SERVER_ERROR, json!({
            "success": false, "error": "Unable to send message at this time. Please try again later!"
        }), &[]);
    };
    // Atomic check-and-reserve right before sending, so concurrent requests can't all slip past the 20s limit
    let reservation = {
        let mut w = st.inner.write().await;
        let now = Instant::now();
        if let Some(ts) = w.rate.get(&ip) {
            let remaining = MESSAGE_COOLDOWN.saturating_sub(now.duration_since(*ts));
            if !remaining.is_zero() {
                let wait = remaining.as_millis().div_ceil(1000).max(1);
                return json_response(&h, StatusCode::TOO_MANY_REQUESTS, json!({
                    "success": false,
                    "error": format!("You are sending messages too fast! Please wait {}s before sending again.", wait)
                }), &[]);
            }
        }
        w.rate.insert(ip, now);
        now
    };
    let tz = chrono::FixedOffset::east_opt(7 * 3600).unwrap();
    let ts = chrono::Utc::now().with_timezone(&tz).format("%d/%m/%Y, %H:%M:%S").to_string();
    let iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let payload = json!({
        "username": "Aji Mailbox 💌",
        "allowed_mentions": { "parse": [] },
        "embeds": [{
            "title": "📬 You received a new anonymous message!",
            "color": 13346551,
            "fields": [
                { "name": "👤 Sender", "value": format!("**{}**", name), "inline": true },
                { "name": "⏰ Time", "value": ts, "inline": true },
                { "name": "💬 Message", "value": format!("```\n{}\n```", msg) }
            ],
            "footer": { "text": "Sent from https://ajitana.io.vn" },
            "timestamp": iso
        }]
    });
    match st.http.post(webhook).json(&payload).send().await {
        Ok(r) if r.status().is_success() => {
            json_response(&h, StatusCode::OK, json!({ "success": true, "message": "Your message has been sent to Aji!" }), &[])
        }
        _ => {
            // Failed to deliver: release the rate-limit slot so the sender can retry
            let mut w = st.inner.write().await;
            if w.rate.get(&ip) == Some(&reservation) {
                w.rate.remove(&ip);
            }
            json_response(&h, StatusCode::INTERNAL_SERVER_ERROR, json!({
                "success": false, "error": "Unable to send message at this time. Please try again later!"
            }), &[])
        }
    }
}

async fn youtube_playlist(State(st): State<Arc<AppState>>, h: HeaderMap, uri: Uri) -> Response {
    let id = uri.query()
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("id=")))
        .map(|raw| percent_decode(raw).unwrap_or_else(|| raw.to_owned()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "PLsDvPWj1sLN61RtOJQyXQowMt7rAo4nYd".to_string());
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return json_response(&h, StatusCode::BAD_REQUEST, json!({ "success": false, "error": "Invalid playlist id" }), &[
            ("Referrer-Policy", "strict-origin-when-cross-origin")
        ]);
    }
    {
        let r = st.inner.read().await;
        if let Some((ts, videos)) = r.yt_cache.get(&id) {
            if now_ms().saturating_sub(*ts) < YT_CACHE_TTL_MS {
                return json_response(&h, StatusCode::OK, json!({ "success": !videos.is_empty(), "list": videos }), &[
                    ("Access-Control-Allow-Origin", "*"),
                    ("Referrer-Policy", "strict-origin-when-cross-origin"),
                    ("Cache-Control", "public, max-age=1800"),
                ]);
            }
        }
    }
    let url = format!("https://www.youtube.com/playlist?list={}", id);
    let html = match st.http.get(&url)
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
        .header("Accept-Language", "en-US,en;q=0.9")
        .send().await
    {
        Ok(r) if r.status().is_success() => r.text().await.unwrap_or_default(),
        _ => String::new(),
    };
    let mut vids: Vec<String> = Vec::new();
    for cap in RE_YT_ID.captures_iter(&html) {
        let v = cap[1].to_string();
        if !vids.contains(&v) { vids.push(v); }
    }
    if vids.is_empty() {
        for cap in RE_YT_WATCH.captures_iter(&html) {
            let v = cap[1].to_string();
            if !vids.contains(&v) { vids.push(v); }
        }
    }
    if !vids.is_empty() {
        let mut w = st.inner.write().await;
        let now = now_ms();
        w.yt_cache.retain(|_, (ts, _)| now.saturating_sub(*ts) < YT_CACHE_TTL_MS);
        if w.yt_cache.len() >= YT_CACHE_MAX && !w.yt_cache.contains_key(&id) {
            if let Some(oldest) = w.yt_cache.iter().min_by_key(|(_, (ts, _))| *ts).map(|(id, _)| id.clone()) {
                w.yt_cache.remove(&oldest);
            }
        }
        w.yt_cache.insert(id, (now, vids.clone()));
    }
    json_response(&h, StatusCode::OK, json!({ "success": !vids.is_empty(), "list": vids }), &[
        ("Access-Control-Allow-Origin", "*"),
        ("Referrer-Policy", "strict-origin-when-cross-origin"),
        ("Cache-Control", if vids.is_empty() { "no-cache" } else { "public, max-age=1800" }),
    ])
}

async fn static_file(State(st): State<Arc<AppState>>, h: HeaderMap, method: Method, uri: Uri) -> Response {
    if method != Method::GET && method != Method::HEAD { return text_response(StatusCode::FORBIDDEN, "Forbidden"); }
    let Some(mut path) = percent_decode(uri.path()) else {
        return text_response(StatusCode::BAD_REQUEST, "Bad Request");
    };
    if path == "/" { path = "/index.html".to_string(); }
    let lower = path.to_lowercase();
    let allowed = lower.starts_with("/assets/")
        || matches!(lower.as_str(), "/favicon.ico" | "/index.html" | "/robots.txt" | "/sitemap.xml" | "/site.webmanifest");
    if lower.contains("..") || lower.contains(['\0', '\\']) || !allowed {
        return text_response(StatusCode::FORBIDDEN, "Forbidden");
    }
    let file = match tokio::fs::canonicalize(st.root.join(&path[1..])).await {
        Ok(file) if file.starts_with(&st.root) => file,
        Ok(_) => return text_response(StatusCode::FORBIDDEN, "Forbidden"),
        Err(_) => return text_response(StatusCode::NOT_FOUND, "Not Found"),
    };
    let meta = match tokio::fs::metadata(&file).await {
        Ok(m) if m.is_file() => m,
        _ => return text_response(StatusCode::NOT_FOUND, "Not Found"),
    };
    let size = meta.len();
    let mtime = meta.modified().ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64).unwrap_or(0);
    let etag = format!("W/\"{}-{}\"", size, mtime);
    let ext = Path::new(&path).extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let ct = mime_for(&ext);
    let cc = if matches!(ext.as_str(), "html" | "js" | "txt" | "xml" | "webmanifest") {
        "no-cache, must-revalidate"
    } else {
        "public, max-age=2592000"
    };

    let range = h.get(header::RANGE).and_then(|v| v.to_str().ok());
    if range.is_none() && h.get(header::IF_NONE_MATCH).is_some_and(|value| value == etag.as_str()) {
            return add_sec(Response::builder()).status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, etag).header(header::CACHE_CONTROL, cc)
                .header(header::VARY, "Accept-Encoding")
                .body(Body::empty()).unwrap();
    }

    let cached = st.inner.read().await.assets.get(&path)
        .filter(|asset| asset.etag == etag)
        .map(|asset| (asset.bytes.clone(), asset.gz.clone()));
    let (bytes, gz) = if let Some(cached) = cached {
        cached
    } else {
        let data = match tokio::fs::read(&file).await {
            Ok(data) => Bytes::from(data),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return text_response(StatusCode::NOT_FOUND, "Not Found");
            }
            Err(_) => return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Could not read asset"),
        };
        let compressed = is_compressible(ct).then(|| Bytes::from(gzip(&data)));
        st.inner.write().await.assets.insert(path, Asset {
            bytes: data.clone(),
            etag: etag.clone(),
            gz: compressed.clone(),
        });
        (data, compressed)
    };

    if let Some(r) = range {
        let size = bytes.len() as u64;
        let caps = RE_RANGE.captures(r);
        let (start, end) = match caps {
            Some(c) => {
                let s = if c[1].is_empty() { 0 } else { c[1].parse::<u64>().unwrap_or(u64::MAX) };
                let e = if c[2].is_empty() { size.saturating_sub(1) } else { c[2].parse::<u64>().unwrap_or(u64::MAX) };
                (s, e)
            }
            None => return add_sec(Response::builder()).status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("Content-Range", format!("bytes */{}", size))
                .body(Body::from("Range Not Satisfiable")).unwrap(),
        };
        if start == u64::MAX || end == u64::MAX || start > end || start >= size {
            return add_sec(Response::builder()).status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("Content-Range", format!("bytes */{}", size))
                .body(Body::from("Range Not Satisfiable")).unwrap();
        }
        let end = end.min(size - 1);
        let chunk = bytes.slice(start as usize..=end as usize);
        return add_sec(Response::builder()).status(StatusCode::PARTIAL_CONTENT)
            .header("Content-Range", format!("bytes {}-{}/{}", start, end, size))
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, chunk.len())
            .header(header::CONTENT_TYPE, ct)
            .header(header::ETAG, etag)
            .header("Access-Control-Allow-Origin", "*")
            .header("Referrer-Policy", "strict-origin-when-cross-origin")
            .body(Body::from(chunk)).unwrap();
    }

    let mut b = add_sec(Response::builder()).status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ct)
        .header(header::ETAG, etag)
        .header("Access-Control-Allow-Origin", "*")
        .header("Referrer-Policy", "strict-origin-when-cross-origin")
        .header(header::CACHE_CONTROL, cc);
    if accepts_gzip(&h) {
        if let Some(g) = gz {
            b = b.header(header::CONTENT_ENCODING, "gzip")
                .header(header::VARY, "Accept-Encoding")
                .header(header::CONTENT_LENGTH, g.len());
            return b.body(Body::from(g)).unwrap();
        }
    }
    b.header(header::CONTENT_LENGTH, bytes.len())
        .header(header::ACCEPT_RANGES, "bytes")
        .body(Body::from(bytes)).unwrap()
}

#[derive(Default, Deserialize)]
struct ViewSnapshot {
    #[serde(default)]
    count: i64,
    viewed: Option<HashMap<String, u128>>,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::File::open(path) {
        Ok(file) => serde_json::from_reader(io::BufReader::new(file))
            .map(Some).map_err(io::Error::other),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn load_views(data_dir: &Path) -> io::Result<AppInner> {
    let saved: ViewSnapshot = read_json(&data_dir.join("views.json"))?.unwrap_or_default();
    let mut viewed = match saved.viewed {
        Some(viewed) => viewed,
        None => read_json::<HashMap<String, Value>>(&data_dir.join("viewed_ips.json"))?
            .unwrap_or_default().into_iter()
            .filter_map(|(key, value)| value.as_u64().map(|ts| (key, u128::from(ts))))
            .collect(),
    };
    let now = now_ms();
    viewed.retain(|key, ts| {
        key.len() == 16
            && key.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && now.saturating_sub(*ts) <= VIEW_DEDUP_MS
    });
    Ok(AppInner { views: saved.count, viewed, ..Default::default() })
}

async fn flush(data_dir: &Path, inner: &RwLock<AppInner>) -> io::Result<()> {
    // Serialize flushes and keep the snapshot dirty until the replacement succeeds.
    let mut w = inner.write().await;
    w.rate.retain(|_, ts| ts.elapsed() < MESSAGE_COOLDOWN);
    if !w.views_dirty {
        return Ok(());
    }
    let now = now_ms();
    w.viewed.retain(|_, ts| now.saturating_sub(*ts) <= VIEW_DEDUP_MS);
    let data = serde_json::to_vec(&json!({ "count": w.views, "viewed": w.viewed }))?;
    let temp = data_dir.join("views.json.tmp");
    let mut file = tokio::fs::File::create(&temp).await?;
    file.write_all(&data).await?;
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(&temp, data_dir.join("views.json")).await?;
    w.views_dirty = false;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("register SIGTERM handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.expect("listen for Ctrl+C"),
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.expect("listen for Ctrl+C");
}

#[tokio::main]
async fn main() {
    load_dotenv();
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = fs::canonicalize(&root).expect("resolve profile root");
    let data_dir = std::env::var_os("PROFILE_DATA_DIR").filter(|path| !path.is_empty())
        .map(PathBuf::from).unwrap_or_else(|| root.clone());
    fs::create_dir_all(&data_dir).expect("create profile data directory");
    let trusted_proxies = std::env::var("TRUSTED_PROXY_IPS").unwrap_or_default()
        .split(',').map(str::trim).filter(|ip| !ip.is_empty())
        .map(|ip| ip.parse::<IpAddr>().expect("invalid IP in TRUSTED_PROXY_IPS").to_canonical())
        .collect();
    let trusted_proxy_header = match std::env::var("TRUSTED_PROXY_HEADER").as_deref() {
        Err(_) | Ok("x-real-ip") => HeaderName::from_static("x-real-ip"),
        Ok("cf-connecting-ip") => HeaderName::from_static("cf-connecting-ip"),
        Ok(_) => panic!("TRUSTED_PROXY_HEADER must be x-real-ip or cf-connecting-ip"),
    };
    let st = Arc::new(AppState {
        inner: RwLock::new(load_views(&data_dir).expect("load profile data")),
        root,
        data_dir,
        webhook: std::env::var("DISCORD_WEBHOOK_URL").ok().filter(|s| !s.is_empty()),
        reset_token: std::env::var("RESET_TOKEN").or_else(|_| std::env::var("VIEWS_RESET_TOKEN")).ok().filter(|s| !s.is_empty()),
        view_salt: std::env::var("VIEW_SALT").unwrap_or_else(|_| "profile-views-salt".to_string()),
        trusted_proxies,
        trusted_proxy_header,
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build().expect("build HTTP client"),
    });

    // Periodic flush
    let flush_st = st.clone();
    let (stop_flushing, mut stop) = tokio::sync::oneshot::channel();
    let flush_task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                _ = &mut stop => break,
                _ = tick.tick() => {}
            }
            if let Err(err) = flush(&flush_st.data_dir, &flush_st.inner).await {
                eprintln!("[Views] Could not save snapshot: {err}");
            }
        }
    });

    let app = Router::new()
        .route("/api/send-message", post(send_message))
        .route("/api/views", get(get_views))
        .route("/api/views/up", post(up_views))
        .route("/api/views/reset", post(reset_views))
        .route("/api/youtube-playlist", get(youtube_playlist))
        .fallback(static_file)
        .layer(middleware::from_fn(validate_host))
        .with_state(st.clone());

    let port: u16 = std::env::var("PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(3000);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await.expect("bind failed");
    println!("[Profile RS] Listening on http://localhost:{}", listener.local_addr().unwrap().port());
    let result = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal()).await;
    let _ = stop_flushing.send(());
    flush_task.await.expect("join views flush task");
    flush(&st.data_dir, &st.inner).await.expect("save profile data before exit");
    result.expect("serve profile");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_ip_respects_the_proxy_allowlist_and_falls_back_to_peer() {
        let proxy: IpAddr = "127.0.0.1".parse().unwrap();
        let peer: IpAddr = "192.0.2.1".parse().unwrap();
        let visitor: IpAddr = "2001:db8::1".parse().unwrap();
        let header = HeaderName::from_static("cf-connecting-ip");
        let mut headers = HeaderMap::new();
        assert_eq!(get_client_ip(&headers, peer, &[proxy], &header), peer);
        headers.insert("x-real-ip", "192.0.2.2".parse().unwrap());
        assert_eq!(get_client_ip(&headers, proxy, &[proxy], &header), proxy);
        headers.insert(&header, "2001:db8::1".parse().unwrap());
        assert_eq!(get_client_ip(&headers, peer, &[proxy], &header), peer);
        assert_eq!(get_client_ip(&headers, proxy, &[proxy], &header), visitor);
        headers.append(&header, "192.0.2.2".parse().unwrap());
        assert_eq!(get_client_ip(&headers, proxy, &[proxy], &header), proxy);
    }

    #[tokio::test]
    async fn flush_retries_and_migrates_legacy_data_without_losing_views() {
        let data_dir = std::env::temp_dir().join(format!(
            "profile-views-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir(&data_dir).unwrap();
        let views = data_dir.join("views.json");
        let legacy = data_dir.join("viewed_ips.json");
        let temp = data_dir.join("views.json.tmp");
        let viewer = "0123456789abcdef";
        let now = now_ms();
        fs::write(&views, r#"{"count":42}"#).unwrap();
        fs::write(&legacy, format!(r#"{{"{viewer}":{now}}}"#)).unwrap();

        let mut state = load_views(&data_dir).unwrap();
        assert_eq!(state.views, 42);
        assert_eq!(state.viewed.get(viewer), Some(&now));
        state.views += 1;
        state.views_dirty = true;
        let inner = RwLock::new(state);

        fs::create_dir(&temp).unwrap();
        assert!(flush(&data_dir, &inner).await.is_err());
        assert!(inner.read().await.views_dirty);
        assert_eq!(load_views(&data_dir).unwrap().views, 42);

        fs::remove_dir(&temp).unwrap();
        flush(&data_dir, &inner).await.unwrap();
        assert!(!inner.read().await.views_dirty);
        let saved = load_views(&data_dir).unwrap();
        assert_eq!(saved.views, 43);
        assert_eq!(saved.viewed.get(viewer), Some(&now));

        {
            let mut state = inner.write().await;
            state.views = 0;
            state.viewed.clear();
            state.views_dirty = true;
        }
        flush(&data_dir, &inner).await.unwrap();
        let saved = load_views(&data_dir).unwrap();
        assert_eq!(saved.views, 0);
        assert!(saved.viewed.is_empty());

        fs::remove_file(views).unwrap();
        fs::remove_file(legacy).unwrap();
        fs::remove_dir(data_dir).unwrap();
    }
}
