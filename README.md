# Aji - H | Profile (`profile-hd929`)

Interactive personal profile & bio site at **https://ajitana.io.vn** featuring live Discord Rich Presence, a YouTube BGM player with playlist drawer, theme switching, and an anonymous Discord guestbook.

## Features
- **Live Discord Presence (Lanyard):** Real-time status, custom status/emoji, collectible nameplate, Spotify / YouTube Music / Game Rich Presence with empty-state fallback.
- **BGM Player:** YouTube IFrame API sync via `/api/youtube-playlist`, playlist track drawer (`oEmbed` title caching), smooth marquee, scrubber, volume popup, shuffle/repeat, and automatic skip on unavailable videos.
- **Interactive UI:** 3D tilt card, theme switcher (`Tokyo Night`, `Atom One Dark`, `Catppuccin Mocha`) with live `<meta name="theme-color">` sync, WAI-ARIA keyboard-accessible tabs, sakura/stardust canvas, and Easter eggs.
- **Anonymous Guestbook & View Counter:** Rate-limited Discord Webhook guestbook (`/api/send-message`) with live character counter (`Ctrl+Enter` to send) and SHA-256 IP-deduped 24h view counter (`/api/views`).
- **SEO & PWA Ready:** Structured JSON-LD, Open Graph/Twitter cards, WebP imagery (`banner.webp`, `bg.webp`), `site.webmanifest`, `robots.txt`, and `sitemap.xml`.

---

## Running & Building

### 1. Rust Production Server (Recommended)
`src/main.rs` (`axum` + `tokio`) is 100% behavior-compatible with `server.js`, compiling to a single ~5 MB binary using ~9–10 MB RAM.

```bash
cargo build --release
PORT=3000 ./target/release/profile-rs
```

### 2. Node.js Rollback Server (Zero-Dependency)
```bash
npm start
```

### 3. Smoke Tests
Runs syntax checks and end-to-end HTTP smoke tests (`ETag`/`304`, `gzip`, `206` Range, SEO/PWA assets, path traversal & percent-encoding blocks, payload limits) against both `server.js` and `profile-rs`:

```bash
npm test
```

---

## Systemd Operations
`profile-web-rs.service` runs the Rust binary in production; `profile-web.service` (Node.js) is kept disabled for instant rollback:

```bash
# Restart live Rust service after rebuilding
sudo systemctl restart profile-web-rs

# Rollback to Node.js
sudo systemctl stop profile-web-rs && sudo systemctl start profile-web

# Switch back to Rust
sudo systemctl stop profile-web && sudo systemctl disable profile-web && sudo systemctl start profile-web-rs
```
