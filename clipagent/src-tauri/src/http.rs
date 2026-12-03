use std::path::{Path, PathBuf};
use std::hash::{Hash, Hasher};
use std::collections::hash_map::DefaultHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use hyper::{Response, StatusCode};
use hyper::body::Incoming;
use hyper::{Method, Request};
use http_body_util::BodyExt;
use crate::body::{self, Body};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use crate::commands::download;
use crate::preview_cache;
use crate::dash;
use once_cell::sync::Lazy;
use crate::paths::{ffmpeg_path, ffprobe_path, yt_dlp_path, running_from_sandboxed_app, skip_browser_cookies_for_yt_dlp, yt_dlp_cookies_browser};
use urlencoding::decode as url_decode;
use std::net::IpAddr;
use url::Url;

pub fn with_cors(mut res: Response<Body>) -> Response<Body> {
    let headers = res.headers_mut();
    headers.insert("Access-Control-Allow-Origin", "*".parse().unwrap());
    headers.insert(
        "Access-Control-Allow-Methods",
        "GET, HEAD, POST, OPTIONS".parse().unwrap(),
    );
    headers.insert(
        "Access-Control-Allow-Headers",
        "Content-Type, Range, X-Klipprr-Token".parse().unwrap(),
    );
    res
}

fn origin_is_allowed<B>(req: &Request<B>) -> bool {
    let Some(origin) = req.headers().get("origin") else {
        // Non-browser or same-process calls may not send Origin.
        return true;
    };
    let Ok(origin_str) = origin.to_str() else {
        return false;
    };
    let Ok(url) = Url::parse(origin_str) else {
        return false;
    };

    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "localhost" || host == "127.0.0.1" || host == "tauri.localhost" {
        return true;
    }
    url.scheme() == "tauri" && host == "localhost"
}

/// Addresses the preview proxy must never reach: this Mac, the local network, cloud
/// metadata endpoints.
fn ip_is_blocked(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_broadcast() || v4.is_documentation(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Resolves the target's host and refuses it when any address is a blocked one, so a
/// public name pointing at 127.0.0.1 (localtest.me, or a rebinding domain) gets nowhere.
async fn resolves_to_blocked_ip(decoded: &str) -> bool {
    let Ok(url) = Url::parse(decoded) else { return true };
    let Some(host) = url.host_str().map(str::to_string) else { return true };
    if matches!(url.host(), Some(url::Host::Ipv4(_)) | Some(url::Host::Ipv6(_))) {
        return false; // literal addresses were already checked
    }
    let port = url.port_or_known_default().unwrap_or(443);
    match tokio::net::lookup_host(format!("{}:{}", host, port)).await {
        Ok(addrs) => addrs.into_iter().any(|a| ip_is_blocked(a.ip())),
        Err(_) => false, // the request itself will fail
    }
}

fn is_blocked_preview_target(decoded: &str) -> bool {
    let Ok(url) = Url::parse(decoded) else {
        return true;
    };

    let Some(host) = url.host_str() else {
        return true;
    };
    let host_lc = host.to_ascii_lowercase();
    if host_lc == "localhost" || host_lc.ends_with(".localhost") || host_lc.ends_with(".local") {
        return true;
    }

    // `host_str` keeps the brackets of an IPv6 literal ("[::1]"), which never parses as
    // an address; `host()` gives the address itself.
    let ip = match url.host() {
        Some(url::Host::Ipv4(v4)) => Some(IpAddr::V4(v4)),
        Some(url::Host::Ipv6(v6)) => Some(match v6.to_ipv4_mapped() {
            // ::ffff:127.0.0.1 reaches the IPv4 loopback.
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        }),
        _ => host_lc.parse::<IpAddr>().ok(),
    };
    if let Some(ip) = ip {
        if ip_is_blocked(ip) {
            return true;
        }
    }
    false
}

fn needs_pcm_preview_fix(file_path: &Path) -> bool {
    let path_str = file_path.to_string_lossy().to_string();
    let out = crate::proc::command(ffprobe_path())
        .args([
            "-v", "error",
            "-select_streams", "a:0",
            "-show_entries", "stream=codec_name",
            "-of", "default=noprint_wrappers=1:nokey=1",
            path_str.as_str(),
        ])
        .output();
    let codec = match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_ascii_lowercase(),
        Err(_) => return false,
    };
    // PCM variants, Apple Lossless (ALAC), FLAC — none of these are natively playable
    // in a browser <video> element embedded in Tauri's WebView.
    if codec.starts_with("pcm") || codec == "lpcm" || codec == "alac" || codec == "flac" {
        return true;
    }
    // The webview plays only MP4/MOV with H.264 (or HEVC on macOS). OBS records to .mkv by
    // default, and .webm/.avi arrive from downloads; the picker offered all three and they
    // failed to load. The same proxy fixes them: it copies H.264 into MP4 and re-encodes the
    // rest (HEVC, VP9, MPEG-4 Part 2).
    !container_is_playable(file_path) || !video_codec_is_playable(file_path)
}

fn container_is_playable(file_path: &Path) -> bool {
    matches!(
        file_path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("mp4") | Some("m4v") | Some("mov")
    )
}

fn video_codec_is_playable(file_path: &Path) -> bool {
    let out = crate::proc::command(ffprobe_path())
        .args([
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=codec_name",
            "-of", "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(file_path)
        .output();
    match out {
        // No video stream (an audio file) or no answer: nothing for a proxy to fix. HEVC is
        // not playable here: a 4K iPhone .MOV (HEVC, AAC plus Apple spatial audio and five
        // metadata tracks) failed to load, so only H.264 goes to the webview directly.
        Ok(o) => {
            let codec = String::from_utf8_lossy(&o.stdout).trim().to_ascii_lowercase();
            codec.is_empty() || codec == "h264"
        }
        Err(_) => true,
    }
}

/// True when the query string carries `name=1`.
fn query_flag(query: &str, name: &str) -> bool {
    query.split('&').any(|part| {
        let mut it = part.splitn(2, '=');
        it.next() == Some(name) && it.next() == Some("1")
    })
}

/// Compute a stable cache key for `file_path` based on path + size + mtime.
fn file_cache_key(file_path: &Path) -> u64 {
    let meta = std::fs::metadata(file_path).ok();
    let mut hasher = DefaultHasher::new();
    file_path.to_string_lossy().hash(&mut hasher);
    if let Some(m) = meta {
        m.len().hash(&mut hasher);
        if let Ok(modified) = m.modified() {
            if let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH) {
                since_epoch.as_secs().hash(&mut hasher);
                since_epoch.subsec_nanos().hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// How much of the file the head proxy covers, chosen against how long the full proxy
/// will take to arrive. When the video can be stream-copied the full proxy is seconds
/// away, so a short head is enough to bridge the gap and is ready almost instantly. A
/// re-encode (ProRes, DNxHD) can take minutes, so the head has to carry the user longer.
fn head_proxy_seconds(copy_video: bool) -> u32 {
    if copy_video { 30 } else { 120 }
}

/// True when the source's video stream is something the webview can decode as-is, so the
/// proxy only has to fix the audio and can stream-copy the video. H.264 covers camera and
/// screen-recorder output; ProRes/DNxHD and friends genuinely need a re-encode.
fn source_video_is_playable(file_path: &Path) -> bool {
    match source_video_codec(file_path).as_str() {
        "h264" => true,
        // WKWebView decodes HEVC. WebView2 on Windows only does with the paid HEVC
        // extension, so there the preview re-encodes it to H.264 instead.
        "hevc" => cfg!(target_os = "macos"),
        _ => false,
    }
}

/// Codec name of the first video stream, lower case ("" when unknown).
fn source_video_codec(file_path: &Path) -> String {
    let path_str = file_path.to_string_lossy().to_string();
    crate::proc::command(ffprobe_path())
        .args([
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=codec_name",
            "-of", "default=noprint_wrappers=1:nokey=1",
            path_str.as_str(),
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Video arguments for a copied preview. HEVC is retagged hvc1, the only tag WebKit plays:
/// copying a 1-hour OBS HEVC recording takes seconds, where the 720p re-encode it got
/// before took about 10 minutes, and seeking past the head proxy jumped back to the start
/// until then.
fn copy_video_args(file_path: &Path) -> Vec<String> {
    let mut a = vec!["-c:v".to_string(), "copy".to_string()];
    if source_video_codec(file_path) == "hevc" {
        a.extend(["-tag:v".to_string(), "hvc1".to_string()]);
    }
    a
}

/// Suffix that keeps a forced re-encode apart from a copy of the same file. Without it a
/// copied proxy (H.264 video, fixed audio) would be served again for a file whose H.264
/// the webview cannot decode, which is the reason the re-encode was asked for.
fn proxy_variant(reencode: bool) -> &'static str {
    if reencode { "_re" } else { "" }
}

/// Whether a proxy of this file copies the video. `reencode` is the frontend's fallback
/// for H.264 the webview refuses: an Instant Replay recording that starts mid-GOP, with
/// missing references and frame_num gaps. ffmpeg conceals those errors and writes a clean
/// stream; WebView2 fails on them (MEDIA_ERR_DECODE), and a copy would keep them.
fn proxy_copies_video(file_path: &Path, reencode: bool) -> bool {
    !reencode && source_video_is_playable(file_path)
}

fn head_proxy_path(file_path: &Path, reencode: bool) -> PathBuf {
    let key = file_cache_key(file_path);
    let cache_dir = std::env::temp_dir().join("clipagent_preview_cache");
    cache_dir.join(format!("local_preview_head_{key:x}{}.mp4", proxy_variant(reencode)))
}

/// A scratch name no other ffmpeg uses, so two builds of the same proxy can never write
/// into one file. Whichever finishes renames its complete copy into place.
fn unique_partial_path(out_path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    out_path.with_extension(format!("{}-{n}.partial.mp4", std::process::id()))
}

/// Build (or wait for) the head proxy: the first `HEAD_PROXY_SECONDS` of the source with
/// playable audio, so the viewport has something real within about a second.
///
/// Two things this must never do, both of which the previous full-file remux did:
///
///  * **Serve a partially written file.** ffmpeg creates the output immediately and only
///    writes the index at the end, so "the file exists" means nothing. A concurrent range
///    request — and the video element always makes several — was handed a file with no
///    moov atom, could not parse it, and stalled until the whole remux finished and it
///    happened to retry. That was the reported "seeking takes 30 seconds".
///  * **Read the entire source.** Remuxing 2.6 GB just to fix the audio track costs
///    seconds of pure I/O before the first frame, and the full proxy re-reads it anyway.
fn ensure_head_proxy(file_path: &Path, reencode: bool) -> Option<PathBuf> {
    let out_path = head_proxy_path(file_path, reencode);
    let lock = out_path.with_extension("lock");
    if let Some(dir) = out_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }

    // Another request is already building it. Wait for that one rather than starting a
    // second ffmpeg over the same source or, worse, serving its half-written output.
    if lock_is_active(&lock) {
        for _ in 0..600 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !lock.is_file() || out_path.is_file() {
                break;
            }
        }
    }
    // The cache path only ever appears through the rename below, so when it exists it is
    // complete, whatever the lock says.
    if out_path.is_file() {
        return Some(out_path);
    }

    // Still no file after a minute: the other build is slow or its lock was left by a
    // crash. Build our own, but into a scratch name of our own, so the two ffmpegs never
    // write the same file; the rename is atomic and the cache path only ever exists as a
    // complete, playable file.
    let _ = std::fs::write(&lock, b"");
    let tmp_path = unique_partial_path(&out_path);
    let in_str = file_path.to_string_lossy().to_string();
    let tmp_str = tmp_path.to_string_lossy().to_string();
    let copy_video = proxy_copies_video(file_path, reencode);
    let secs = head_proxy_seconds(copy_video).to_string();

    let mut args: Vec<String> = vec![
        "-y".into(),
        "-i".into(), in_str,
        "-t".into(), secs,
        "-map".into(), "0:v:0".into(),
        "-map".into(), crate::commands::media::preferred_audio_map(file_path),
    ];
    if copy_video {
        // Already H.264 or HEVC: copying keeps the source resolution and costs well under a second.
        args.extend(copy_video_args(file_path));
    } else {
        #[cfg(target_os = "macos")]
        {
            args.extend(["-vf".to_string(), "scale=-2:720".to_string()]);
            args.extend(["-c:v".to_string(), "h264_videotoolbox".to_string()]);
            args.extend(crate::commands::media::videotoolbox_speed_args().iter().map(|s| s.to_string()));
            args.extend(["-b:v".to_string(), "6M".to_string()]);
            args.extend(["-pix_fmt".to_string(), "yuv420p".to_string()]);
        }
        #[cfg(not(target_os = "macos"))]
        {
            args.extend(["-vf".to_string(), "scale=-2:720".to_string()]);
            args.extend(["-c:v".to_string(), "libx264".to_string()]);
            args.extend(["-preset".to_string(), "ultrafast".to_string()]);
            args.extend(["-b:v".to_string(), "6M".to_string()]);
            args.extend(["-pix_fmt".to_string(), "yuv420p".to_string()]);
        }
    }
    args.extend([
        "-c:a".to_string(), "aac".to_string(),
        "-movflags".to_string(), "+faststart".to_string(),
        tmp_str,
    ]);

    let ok = crate::proc::command(ffmpeg_path())
        .args(&args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok && tmp_path.is_file() {
        let _ = std::fs::rename(&tmp_path, &out_path);
    }
    // A rename that lost to the other build (Windows refuses to replace a file that is
    // being served) leaves our copy behind; theirs is already in place.
    let _ = std::fs::remove_file(&tmp_path);
    let _ = std::fs::remove_file(&lock);

    if out_path.is_file() { Some(out_path) } else { None }
}

/// Path for the smooth HQ proxy (hardware-accelerated 720p H.264 re-encode).
fn hq_proxy_path(file_path: &Path, reencode: bool) -> PathBuf {
    let key = file_cache_key(file_path);
    let cache_dir = std::env::temp_dir().join("clipagent_preview_cache");
    cache_dir.join(format!("local_preview_hq_{key:x}{}.mp4", proxy_variant(reencode)))
}

/// Sentinel written while the HQ encode is in-flight so a second request doesn't
/// spawn a duplicate FFmpeg process.
fn hq_proxy_lock_path(hq: &Path) -> PathBuf {
    hq.with_extension("lock")
}

/// A lock only means "in flight" for as long as this process lives. Quitting the app
/// mid-download leaves the sentinel behind, and nothing ever removes it: the background
/// job then refuses to start ("already running") while the status endpoint reports it as
/// still running, so the quality upgrade never arrives again for that file or URL.
/// Treat a lock older than an hour — far longer than any real encode or download — as
/// abandoned, and delete it so the next request restarts the work.
fn lock_is_active(lock: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(lock) else {
        return false;
    };
    let stale = meta
        .modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map(|age| age.as_secs() > 3600)
        .unwrap_or(false);
    if stale {
        let _ = std::fs::remove_file(lock);
        return false;
    }
    true
}

/// Kick off a background thread that re-encodes `file_path` to a smooth 720p H.264
/// proxy. Returns immediately; the caller polls `/local-proxy-status` for readiness.
/// The proxy is cached keyed on file identity so it is only generated once.
fn start_hq_proxy_bg(file_path: &Path, reencode: bool) {
    let hq = hq_proxy_path(file_path, reencode);
    // Already done or already in progress — no-op.
    if hq.is_file() { return; }
    let lock = hq_proxy_lock_path(&hq);
    if lock_is_active(&lock) { return; }

    // Mark in-flight
    let _ = std::fs::write(&lock, b"");

    let in_str = file_path.to_string_lossy().into_owned();
    // Encode to a scratch name and rename on success. A rename is atomic, so the cache
    // path only ever exists as a finished, playable file — even if the process is killed
    // mid-encode, or a lock is lost, no reader can be handed a half-written proxy.
    let final_path = hq.clone();
    let tmp_path = hq.with_extension("partial.mp4");
    let out_str = tmp_path.to_string_lossy().into_owned();
    let lock_str = lock.to_string_lossy().into_owned();
    let ffmpeg = ffmpeg_path();

    let copy_video = proxy_copies_video(file_path, reencode);
    let audio_map = crate::commands::media::preferred_audio_map(file_path);
    let copy_args = copy_video_args(file_path);

    std::thread::spawn(move || {
        let mut args: Vec<&str> = vec![
            "-y",
            "-i", &in_str,
            "-map", "0:v:0",
            "-map", &audio_map,
        ];

        // Re-encoding is only worth it when the webview cannot play the source video at
        // all (ProRes, DNxHD, a 10 GB 4K master). When the source is already H.264 —
        // every screen recorder and most cameras — copying the video keeps the original
        // resolution, finishes several times faster, and is just as scrubbable, because
        // what makes a file scrub badly is the codec, not its size.
        #[cfg(target_os = "macos")]
        let vcodec_args: Vec<&str> = if copy_video {
            copy_args.iter().map(String::as_str).collect()
        } else {
            // Built from a capability probe rather than hard-coded: -power_efficient only
            // exists from ffmpeg 6.1, and an unknown option aborts the entire command.
            let mut a = vec!["-vf", "scale=-2:720", "-c:v", "h264_videotoolbox"];
            a.extend(crate::commands::media::videotoolbox_speed_args());
            a.extend(["-b:v", "4M", "-pix_fmt", "yuv420p"]);
            a
        };
        #[cfg(not(target_os = "macos"))]
        let vcodec_args: Vec<&str> = if copy_video {
            copy_args.iter().map(String::as_str).collect()
        } else {
            vec!["-vf", "scale=-2:720", "-c:v", "libx264", "-preset", "ultrafast",
                 "-b:v", "4M", "-pix_fmt", "yuv420p"]
        };

        args.extend(vcodec_args.iter().copied());
        args.extend_from_slice(&[
            "-c:a", "aac",
            "-movflags", "+faststart",
            &out_str,
        ]);

        let ok = crate::proc::command(ffmpeg)
            .args(&args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        if ok && tmp_path.is_file() {
            let _ = std::fs::rename(&tmp_path, &final_path);
        } else {
            // FFmpeg failed: drop the scratch file so nothing can ever report "ready" for
            // an invalid or incomplete encode.
            let _ = std::fs::remove_file(&tmp_path);
        }
        // Always remove the lock so a retry is possible on the next load.
        let _ = std::fs::remove_file(&lock_str);
    });
}

/// Cache path for a yt-dlp-built preview, keyed on source URL + quality tier.
/// Tiers are independent files so the fast low-res copy stays playable while the
/// high-res one is still downloading.
pub(crate) fn yt_preview_path(url: &str, tier: &str) -> PathBuf {
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    let key = h.finish();
    let cache_dir = std::env::temp_dir().join("clipagent_preview_cache");
    cache_dir.join(format!("yt_preview_{key:x}_{tier}.mp4"))
}

/// Sentinel written while a download is in flight so a second request does not
/// spawn a duplicate yt-dlp process.
fn yt_preview_lock_path(p: &Path) -> PathBuf {
    p.with_extension("lock")
}

/// Selector for the TikTok preview (requests without `q`): the smallest version that
/// carries its own sound, H.264 first so every webview can play it (WebView2 cannot decode
/// HEVC). Never TikTok's "download" (it has the TikTok watermark burned in and an end card)
/// or its "audio" MP3 (the post's sound, which on a post using a song can be the song
/// without the creator's voice). The export reads this file's frame rate to line its cut up
/// with the picture the user marked on (download.rs, `preview_alignment`).
const YT_PREVIEW_SELECTOR_WORST: &str =
    "worst[vcodec^=h264][acodec!=none][format_id!=download]/worst[acodec!=none][format_id!=download]/\
     worstvideo[ext=mp4]+worstaudio[ext=m4a]/worstvideo+worstaudio/worst[ext=mp4]/worst";

/// Format selector capped at `max_h` px tall, pinned to H.264 + AAC.
/// WKWebView cannot decode VP9 or AV1, and YouTube serves those by default at most
/// heights, so avc1/m4a is requested explicitly with progressively wider fallbacks.
fn yt_preview_format_selector(max_h: u32) -> String {
    format!(
        "bestvideo[height<={h}][vcodec^=avc1]+bestaudio[ext=m4a]/\
         bestvideo[height<={h}][vcodec^=avc1]+bestaudio/\
         best[height<={h}][vcodec^=avc1]/best[height<={h}]/best",
        h = max_h
    )
}

/// Download a merged preview to `out_path`. Blocking; returns whether it succeeded.
/// `max_secs` caps the downloaded span; `None` fetches the whole video so the entire
/// timeline can be scrubbed.
fn run_yt_preview_download(
    url: &str,
    out_path: &Path,
    selector: &str,
    max_secs: Option<u32>,
) -> bool {
    // yt-dlp appends the real container extension, so hand it a stem.
    let stem = out_path.with_extension("");
    let out_template = format!("{}.%(ext)s", stem.to_string_lossy());

    let mut args: Vec<String> = vec![];
    if !running_from_sandboxed_app() && !skip_browser_cookies_for_yt_dlp() {
        args.push("--cookies-from-browser".to_string());
        args.push(yt_dlp_cookies_browser().to_string());
    }
    args.extend([
        "-f".to_string(),
        selector.to_string(),
        "--merge-output-format".to_string(),
        "mp4".to_string(),
        "--no-playlist".to_string(),
        "--ffmpeg-location".to_string(),
        ffmpeg_path().to_string_lossy().to_string(),
    ]);
    if let Some(secs) = max_secs {
        args.push("--download-sections".to_string());
        args.push(format!("*0-{}", secs));
    }
    args.push("-o".to_string());
    args.push(out_template);
    args.push(url.to_string());

    // YouTube intermittently rejects one of two concurrent downloads (seen with the 360p
    // copy failing while the 720p one succeeded), and a second attempt seconds later
    // usually works. Without the retry the preview dead-ends on a DRM message.
    for attempt in 1..=2 {
        match crate::proc::command(yt_dlp_path()).args(&args).output() {
            Ok(o) if o.status.success() => return true,
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                let tail: Vec<&str> = stderr.lines().rev().take(6).collect();
                download::log_to_file(&format!(
                    "[YT-PREVIEW] attempt {attempt} failed ({}) for {}: {}",
                    o.status,
                    out_path.display(),
                    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
                ));
            }
            Err(e) => {
                download::log_to_file(&format!("[YT-PREVIEW] attempt {attempt} could not start yt-dlp: {e}"));
            }
        }
    }
    false
}

/// Kick off a background high-quality download for `url`. Returns immediately; the
/// frontend polls `/yt-proxy-status` and swaps the video source once it is ready.
/// Mirrors `start_hq_proxy_bg`, which does the same for local PCM files.
fn start_yt_hq_bg(url: &str, max_h: u32) {
    let out = yt_preview_path(url, "hq");
    if out.is_file() {
        return;
    }
    let lock = yt_preview_lock_path(&out);
    if lock_is_active(&lock) {
        return;
    }
    if let Some(dir) = out.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&lock, b"");

    let url_owned = url.to_string();
    std::thread::spawn(move || {
        let out = yt_preview_path(&url_owned, "hq");
        let selector = yt_preview_format_selector(max_h);
        let ok = run_yt_preview_download(&url_owned, &out, &selector, None);
        if !ok {
            // Drop any partial file so the status endpoint never reports it ready.
            let _ = std::fs::remove_file(&out);
        }
        let _ = std::fs::remove_file(yt_preview_lock_path(&out));
    });
}


/// Resolve which file `/local-preview` should actually stream: the whole-file proxy when
/// it exists, otherwise a freshly built head. Blocking — call it from spawn_blocking.
fn resolve_local_preview_path(decoded: &str, force_pcm_fix: bool, reencode: bool) -> Result<PathBuf, String> {
    let mut resolved_path = PathBuf::from(decoded);
    if force_pcm_fix || reencode {
        let p = Path::new(decoded);
        // A forced re-encode always needs the proxy: the source plays as far as the probe
        // can tell, and still fails in the webview.
        if p.is_file() && (reencode || needs_pcm_preview_fix(p)) {
            let hq = hq_proxy_path(p, reencode);
            // The lock has to be checked first, exactly as /local-proxy-status does. While
            // ffmpeg is writing, the output already exists and is enormous — a 2.6 GB
            // source is hundreds of megabytes in within seconds — but has no moov atom
            // yet, so the video element cannot parse it and fails. Size proves nothing.
            let hq_ready = !lock_is_active(&hq_proxy_lock_path(&hq))
                && hq.is_file()
                && std::fs::metadata(&hq).map(|m| m.len()).unwrap_or(0) > 1024;

            if hq_ready {
                // Best path: the whole-file proxy exists, so every seek is local and cheap.
                resolved_path = hq;
            } else {
                // Head first, then the full proxy. Overlapping them means two ffmpeg
                // processes writing gigabytes to the same disk at once; on a 40 Mbps
                // source that contention pushed the first frame from ~1s out to ~12s.
                //
                // The timeline still spans the whole source — its duration comes from
                // ffprobe on the original, not from this file — so scrubbing past the
                // head just waits for the full proxy to land.
                match ensure_head_proxy(p, reencode) {
                    Some(head) => {
                        resolved_path = head;
                        start_hq_proxy_bg(p, reencode);
                    }
                    None => {
                        return Err("pcm_fix_failed: ffmpeg could not build a preview-safe copy of this file. This usually means the container/streams are unusual or the file is partially corrupted.".to_string());
                    }
                }
            }
        }
    }
    Ok(resolved_path)
}

/// Shared so gap fetches reuse pooled connections instead of a fresh TLS handshake
/// on every seek.
static PREVIEW_CLIENT: Lazy<Option<reqwest::Client>> = Lazy::new(|| {
    reqwest::Client::builder()
        // A redirect must not lead the proxy where a direct request may not go.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 || is_blocked_preview_target(attempt.url().as_str()) {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
        .build()
        .ok()
});

/// Largest slice read from the cache file per body chunk.
const CACHE_READ_CHUNK: u64 = 256 * 1024;

/// yt-dlp's `cookies` field for a format, as (name, value, domain, path). It reads like
/// `a=1; Domain=.x.com; Path=/; Secure; Expires=…; b="2=="; Domain=…`: attributes follow
/// the cookie they belong to, and a value with `=` in it comes quoted. TikTok refuses the
/// quoted form.
pub(crate) fn parse_yt_dlp_cookies(s: &str) -> Vec<(String, String, String, String)> {
    let mut jar: Vec<(String, String, String, String)> = Vec::new();
    for tok in s.split(';').map(str::trim).filter(|t| !t.is_empty()) {
        let (k, v) = tok.split_once('=').unwrap_or((tok, ""));
        match k.to_ascii_lowercase().as_str() {
            "domain" => { if let Some(c) = jar.last_mut() { c.2 = v.to_string(); } }
            "path" => { if let Some(c) = jar.last_mut() { c.3 = v.to_string(); } }
            "expires" | "max-age" | "samesite" | "secure" | "httponly" | "priority" | "partitioned" => {}
            _ => jar.push((k.to_string(), v.trim_matches('"').to_string(), String::new(), "/".to_string())),
        }
    }
    jar
}

/// What a stream link needs on every request: yt-dlp's headers for its format and its
/// cookies. Recorded by resolve for TikTok, whose links answer 403 without the cookies of
/// the session that listed them, so the preview can stream through this proxy instead of
/// being downloaded first. Keyed by stream link; `PREVIEW_STREAM_BY_PAGE` maps the page
/// link to the stream the preview plays, for the export's frame alignment.
#[derive(Clone)]
pub(crate) struct StreamAuth {
    pub(crate) headers: serde_json::Map<String, serde_json::Value>,
    pub(crate) cookies: String,
}
static STREAM_AUTH: once_cell::sync::Lazy<std::sync::Mutex<std::collections::HashMap<String, StreamAuth>>> =
    once_cell::sync::Lazy::new(Default::default);
static PREVIEW_STREAM_BY_PAGE: once_cell::sync::Lazy<std::sync::Mutex<std::collections::HashMap<String, String>>> =
    once_cell::sync::Lazy::new(Default::default);

pub(crate) fn remember_preview_stream(page_url: &str, stream_url: &str, format: &serde_json::Value) {
    let auth = StreamAuth {
        headers: format.get("http_headers").and_then(|h| h.as_object()).cloned().unwrap_or_default(),
        cookies: format.get("cookies").and_then(|c| c.as_str()).unwrap_or("").to_string(),
    };
    if let (Ok(mut a), Ok(mut p)) = (STREAM_AUTH.lock(), PREVIEW_STREAM_BY_PAGE.lock()) {
        // A session opens a few dozen videos at most; this only keeps it from growing forever.
        if a.len() > 200 { a.clear(); p.clear(); }
        a.insert(stream_url.to_string(), auth);
        p.insert(page_url.to_string(), stream_url.to_string());
    }
}

/// The stream the preview of `page_url` plays and what it needs to be fetched, if resolve
/// recorded one.
pub(crate) fn preview_stream_for_page(page_url: &str) -> Option<(String, StreamAuth)> {
    let stream = PREVIEW_STREAM_BY_PAGE.lock().ok()?.get(page_url).cloned()?;
    let auth = STREAM_AUTH.lock().ok()?.get(&stream).cloned()?;
    Some((stream, auth))
}

fn with_preview_referer(rb: reqwest::RequestBuilder, url: &str) -> reqwest::RequestBuilder {
    let auth = STREAM_AUTH.lock().ok().and_then(|m| m.get(url).cloned());
    if let Some(a) = auth {
        let mut rb = rb;
        for (k, v) in a.headers.iter() {
            if let Some(v) = v.as_str() {
                rb = rb.header(k.as_str(), v);
            }
        }
        let cookie: String = parse_yt_dlp_cookies(&a.cookies)
            .iter()
            .map(|(k, v, _, _)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        if !cookie.is_empty() {
            rb = rb.header("Cookie", cookie);
        }
        return rb;
    }
    if url.contains("youtube.com") || url.contains("youtu.be") {
        rb.header("Referer", "https://www.youtube.com/")
    } else if url.contains("tiktok.com") {
        rb.header("Referer", "https://www.tiktok.com/")
    } else if url.contains("twimg.com") || url.contains("twitter.com") || url.contains("t.co") {
        rb.header("Referer", "https://x.com/")
    } else {
        rb
    }
}

/// The byte range a `/preview-stream` request asks for. Suffix and multi-range
/// requests are not modelled; they fall through to the uncached relay.
#[derive(Clone, Copy)]
enum PreviewRange {
    Whole,
    From(u64, Option<u64>),
}

fn parse_preview_range<B>(req: &Request<B>) -> Option<PreviewRange> {
    let Some(v) = req.headers().get(hyper::header::RANGE) else {
        return Some(PreviewRange::Whole);
    };
    let spec = v.to_str().ok()?.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (s, e) = spec.split_once('-')?;
    let start = s.trim().parse::<u64>().ok()?;
    let end = match e.trim() {
        "" => None,
        e => Some(e.parse::<u64>().ok()?),
    };
    if end.map_or(false, |e| e < start) {
        return None;
    }
    Some(PreviewRange::From(start, end))
}

fn range_starts_at_zero(range: &Option<PreviewRange>) -> bool {
    matches!(range, Some(PreviewRange::Whole) | Some(PreviewRange::From(0, _)))
}

/// `bytes a-b/total` → (a, b, total). `*` totals are rejected: without a size there
/// is nothing to cache against.
fn parse_content_range(v: &str) -> Option<(u64, u64, u64)> {
    let rest = v.trim().strip_prefix("bytes ")?;
    let (span, total) = rest.split_once('/')?;
    let (a, b) = span.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?, total.trim().parse().ok()?))
}

/// Answers a preview request for a URL whose size is known, without waiting on the
/// origin for any byte already on disk.
fn serve_cached_preview(
    method: &Method,
    url: String,
    total: u64,
    content_type: String,
    range: PreviewRange,
) -> Response<Body> {
    let (start, end, partial) = match range {
        PreviewRange::Whole => (0, total - 1, false),
        PreviewRange::From(s, e) => (s, e.unwrap_or(total - 1).min(total - 1), true),
    };
    if start >= total {
        let mut res = text_response(416, "range_not_satisfiable");
        res.headers_mut()
            .insert("Content-Range", format!("bytes */{}", total).parse().unwrap());
        res.headers_mut()
            .insert("Access-Control-Allow-Origin", "*".parse().unwrap());
        return res;
    }
    let len = end - start + 1;
    let body = if *method == Method::HEAD {
        body::empty()
    } else {
        let (tx, body) = body::channel();
        tokio::spawn(fill_from_cache(tx, url, start, end + 1));
        body
    };
    let mut res = Response::new(body);
    *res.status_mut() = if partial { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
    let h = res.headers_mut();
    if let Ok(hv) = content_type.parse() {
        h.insert("Content-Type", hv);
    }
    h.insert("Accept-Ranges", "bytes".parse().unwrap());
    h.insert("Content-Length", len.to_string().parse().unwrap());
    if partial {
        h.insert(
            "Content-Range",
            format!("bytes {}-{}/{}", start, end, total).parse().unwrap(),
        );
    }
    h.insert("Access-Control-Allow-Origin", "*".parse().unwrap());
    res
}

/// Streams `[pos, end)`: cached runs from disk, gaps from the origin (caching them
/// as they pass). Stops quietly when the player hangs up, which it does on every seek.
async fn fill_from_cache(mut tx: body::Sender, url: String, mut pos: u64, end: u64) {
    let Some(path) = preview_cache::path_for(&url) else {
        tx.abort();
        return;
    };
    while pos < end {
        if let Some(run_end) = preview_cache::cached_run_end(&url, pos) {
            let stop = run_end.min(end);
            while pos < stop {
                let n = (stop - pos).min(CACHE_READ_CHUNK) as usize;
                let Ok(buf) = preview_cache::read_at(&path, pos, n) else {
                    tx.abort();
                    return;
                };
                if tx.send_data(buf.into()).await.is_err() {
                    return;
                }
                pos += n as u64;
            }
            continue;
        }

        let gap_end = preview_cache::next_cached_start(&url, pos, end);
        let Some(client) = PREVIEW_CLIENT.as_ref() else {
            tx.abort();
            return;
        };
        let req = with_preview_referer(client.get(&url), &url)
            .header(hyper::header::RANGE, format!("bytes={}-{}", pos, gap_end - 1));
        let mut resp = match req.send().await {
            Ok(r) if r.status().as_u16() == 206 => r,
            _ => {
                tx.abort();
                return;
            }
        };
        // Bytes from anywhere but `pos` would be written at the wrong offset and
        // corrupt the cache for the rest of the session.
        let starts_right = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .map_or(false, |(a, _, _)| a == pos);
        if !starts_right {
            tx.abort();
            return;
        }
        while pos < gap_end {
            let chunk = match resp.chunk().await {
                Ok(Some(c)) => c,
                _ => {
                    tx.abort();
                    return;
                }
            };
            let take = chunk.len().min((gap_end - pos) as usize);
            let chunk = chunk.slice(..take);
            if preview_cache::write_at(&path, pos, &chunk).is_ok() {
                preview_cache::record(&url, pos, take as u64);
            }
            if tx.send_data(chunk).await.is_err() {
                return;
            }
            pos += take as u64;
        }
    }
}

/// Relays an origin response to the player while writing each chunk into the cache
/// at its offset in the file.
async fn tee_into_cache(mut upstream: reqwest::Response, mut tx: body::Sender, url: String, mut pos: u64) {
    let path = preview_cache::path_for(&url);
    loop {
        let chunk = match upstream.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(_) => {
                tx.abort();
                return;
            }
        };
        if let Some(ref p) = path {
            if preview_cache::write_at(p, pos, &chunk).is_ok() {
                preview_cache::record(&url, pos, chunk.len() as u64);
            }
        }
        pos += chunk.len() as u64;
        if tx.send_data(chunk).await.is_err() {
            return;
        }
    }
}

/// Reads the first 64 KB of a DASH media file for its init and index ranges, caching the
/// bytes so the player's first requests for them are served from disk.
async fn probe_dash_layout(url: String) -> Option<dash::Layout> {
    let client = PREVIEW_CLIENT.as_ref()?;
    let resp = with_preview_referer(client.get(&url), &url)
        .header(hyper::header::RANGE, "bytes=0-65535")
        .send()
        .await
        .ok()?;
    if resp.status().as_u16() != 206 {
        return None;
    }
    let total = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range)
        .map(|(_, _, t)| t)?;
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("video/mp4")
        .to_string();
    let buf = resp.bytes().await.ok()?;
    if preview_cache::ensure_entry(&url, total, &content_type) {
        if let Some(path) = preview_cache::path_for(&url) {
            if preview_cache::write_at(&path, 0, &buf).is_ok() {
                preview_cache::record(&url, 0, buf.len() as u64);
            }
        }
    }
    dash::layout(&buf)
}

pub fn json_response(status: u16, body: String) -> Response<Body> {
    let mut res = Response::new(body::full(body));
    *res.status_mut() = StatusCode::from_u16(status).unwrap();
    res.headers_mut()
        .insert("Content-Type", "application/json".parse().unwrap());
    with_cors(res)
}

pub fn text_response(status: u16, body: &str) -> Response<Body> {
    let mut res = Response::new(body::full(body.to_string()));
    *res.status_mut() = StatusCode::from_u16(status).unwrap();
    with_cors(res)
}

pub async fn handle_http(
    req: Request<Incoming>,
    app: AppHandle,
) -> Result<Response<Body>, hyper::Error> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if method == Method::OPTIONS {
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        return Ok(with_cors(Response::new(body::empty())));
    }

    if method == Method::GET && path == "/ping" {
        return Ok(json_response(200, "{\"status\":\"ok\"}".to_string()));
    }

    if method == Method::GET && path == "/capabilities" {
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let caps = crate::license::get_capabilities(&app);
        let body = serde_json::to_string(&caps)
            .unwrap_or_else(|_| "{}".to_string());
        return Ok(json_response(200, body));
    }

    // Stream a local file for video preview; supports Range for seeking (long videos)
    if method == Method::GET && path == "/local-preview" {
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let query = req.uri().query().unwrap_or("");
        let mut raw_path: Option<String> = None;
        for part in query.split('&') {
            let mut it = part.splitn(2, '=');
            if it.next() == Some("path") {
                raw_path = it.next().map(|s| s.to_string());
                break;
            }
        }
        let encoded = match raw_path {
            Some(p) if !p.is_empty() => p,
            _ => return Ok(json_response(400, "{\"error\":\"missing_path\"}".to_string())),
        };
        let decoded = match url_decode(&encoded) {
            Ok(u) => u.into_owned(),
            Err(_) => return Ok(text_response(400, "bad_path_encoding")),
        };
        let force_pcm_fix = query_flag(query, "pcm_fix");
        let reencode = query_flag(query, "reencode");

        // ffprobe and ffmpeg below block for seconds. The video element opens several
        // range requests at once, so doing this inline would tie up one tokio worker per
        // request and stall every other endpoint until they finished.
        let decoded_for_fix = decoded.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            resolve_local_preview_path(&decoded_for_fix, force_pcm_fix, reencode)
        })
        .await
        .unwrap_or_else(|_| Err("preview_resolution_panicked".to_string()));

        let resolved_path = match resolved {
            Ok(p) => p,
            Err(msg) => return Ok(text_response(500, &msg)),
        };

        let file_path = resolved_path.as_path();
        if !file_path.is_file() {
            return Ok(text_response(404, "not_a_file"));
        }
        let file_size = match tokio::fs::metadata(file_path).await {
            Ok(m) => m.len(),
            Err(_) => return Ok(text_response(403, "cannot_stat")),
        };
        let mut file = match tokio::fs::File::open(file_path).await {
            Ok(f) => f,
            Err(_) => return Ok(text_response(403, "cannot_open")),
        };
        let content_type = match file_path.extension().and_then(|e| e.to_str()) {
            Some("mp4") | Some("m4v") => "video/mp4",
            Some("webm") => "video/webm",
            Some("mov") => "video/quicktime",
            Some("avi") => "video/x-msvideo",
            Some("mkv") => "video/x-matroska",
            _ => "application/octet-stream",
        };
        let (status, body, content_range_opt, content_length_opt) = if let Some(range_hdr) = req.headers().get("range") {
            let range_str = range_hdr.to_str().unwrap_or("");
            let (start, end) = if range_str.starts_with("bytes=") {
                let rest = range_str.trim_start_matches("bytes=").trim();
                let parts: Vec<&str> = rest.split('-').collect();
                match parts.as_slice() {
                    [s, e] if !s.is_empty() && !e.is_empty() => {
                        let start: u64 = s.parse().unwrap_or(0);
                        let end: u64 = e.parse().unwrap_or(file_size.saturating_sub(1));
                        (start, end.min(file_size.saturating_sub(1)))
                    }
                    [s, ""] if !s.is_empty() => {
                        let start: u64 = s.parse().unwrap_or(0);
                        (start, file_size.saturating_sub(1))
                    }
                    _ => (0, file_size.saturating_sub(1)),
                }
            } else {
                (0, file_size.saturating_sub(1))
            };
            let start = start.min(file_size);
            let end = end.min(file_size.saturating_sub(1)).max(start);
            let len = end - start + 1;
            if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                return Ok(text_response(500, "seek_failed"));
            }
            let limited = file.take(len);
            let stream = ReaderStream::new(limited);
            let body = body::stream(stream);
            let content_range = format!("bytes {}-{}/{}", start, end, file_size);
            (StatusCode::PARTIAL_CONTENT, body, Some(content_range), Some(len))
        } else {
            let stream = ReaderStream::new(file);
            let body = body::stream(stream);
            (StatusCode::OK, body, None, Some(file_size))
        };
        let mut res = Response::new(body);
        *res.status_mut() = status;
        res.headers_mut()
            .insert("Content-Type", content_type.parse().unwrap());
        res.headers_mut()
            .insert("Accept-Ranges", "bytes".parse().unwrap());
        if let Some(cl) = content_length_opt {
            res.headers_mut()
                .insert("Content-Length", cl.to_string().parse().unwrap());
        }
        if let Some(cr) = content_range_opt {
            res.headers_mut()
                .insert("Content-Range", cr.parse().unwrap());
        }
        res.headers_mut()
            .insert("Access-Control-Allow-Origin", "*".parse().unwrap());
        return Ok(res);
    }

    // Proxy remote preview URLs (forward Range + HEAD so <video> can seek on Chromium / WebView2).
    if (method == Method::GET || method == Method::HEAD) && path == "/preview-stream" {
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let query = req.uri().query().unwrap_or("");
        let mut raw_url: Option<String> = None;
        for part in query.split('&') {
            let mut it = part.splitn(2, '=');
            if it.next() == Some("url") {
                raw_url = it.next().map(|s| s.to_string());
                break;
            }
        }
        let encoded = match raw_url {
            Some(u) if !u.is_empty() => u,
            _ => return Ok(json_response(400, "{\"error\":\"missing_url\"}".to_string())),
        };
        let decoded = match url_decode(&encoded) {
            Ok(u) => u.into_owned(),
            Err(_) => return Ok(text_response(400, "bad_url_encoding")),
        };
        if !decoded.starts_with("https://") && !decoded.starts_with("http://") {
            return Ok(text_response(400, "url_must_be_http_or_https"));
        }
        if is_blocked_preview_target(&decoded) || resolves_to_blocked_ip(&decoded).await {
            return Ok(text_response(400, "blocked_target_host"));
        }
        let Some(client) = PREVIEW_CLIENT.as_ref() else {
            return Ok(text_response(500, "client_build"));
        };
        let range = parse_preview_range(&req);

        // Size already known: answer locally, reading cached runs from disk and
        // fetching (and caching) only the gaps.
        if let (Some((total, content_type)), Some(range)) = (preview_cache::lookup(&decoded), range) {
            return Ok(serve_cached_preview(&method, decoded, total, content_type, range));
        }

        let upstream_method = if method == Method::HEAD {
            reqwest::Method::HEAD
        } else {
            reqwest::Method::GET
        };

        let mut proxy_req = with_preview_referer(client.request(upstream_method, &decoded), &decoded);
        if method == Method::GET {
            if let Some(range_val) = req.headers().get(hyper::header::RANGE) {
                if let Ok(s) = range_val.to_str() {
                    proxy_req = proxy_req.header(hyper::header::RANGE, s);
                }
            }
        }

        let upstream = match proxy_req.send().await {
            Ok(r) => r,
            Err(e) => {
                let msg = format!(
                    r#"{{"error":"proxy_fetch","details":"{}"}}"#,
                    e.to_string().replace('"', "\\\"")
                );
                return Ok(json_response(502, msg));
            }
        };

        if !upstream.status().is_success() {
            return Ok(text_response(502, "upstream_error"));
        }

        let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::OK);
        let headers = upstream.headers();
        let content_type = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("video/mp4")
            .to_string();
        let content_length = headers.get("content-length").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
        let content_range = headers
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let accept_ranges = headers
            .get("accept-ranges")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        // Where this response's bytes sit in the file, and the file's size. Caching
        // needs both, and later gap fetches need the origin to honour Range, so a 200
        // only qualifies when it starts at 0 and advertises byte ranges.
        let origin_takes_ranges = accept_ranges.as_deref().map_or(false, |v| v.eq_ignore_ascii_case("bytes"));
        let placement = if status == StatusCode::PARTIAL_CONTENT {
            content_range
                .as_deref()
                .and_then(parse_content_range)
                .map(|(start, _, total)| (start, total))
        } else if status == StatusCode::OK && origin_takes_ranges && range_starts_at_zero(&range) {
            content_length.as_deref().and_then(|s| s.parse::<u64>().ok()).map(|len| (0, len))
        } else {
            None
        };
        let cacheable = placement
            .map_or(false, |(_, total)| preview_cache::ensure_entry(&decoded, total, &content_type));

        if method == Method::HEAD {
            let mut res = Response::new(body::empty());
            *res.status_mut() = status;
            res.headers_mut()
                .insert("Content-Type", content_type.parse().unwrap());
            if let Some(ref cl) = content_length {
                if let Ok(hv) = cl.parse() {
                    res.headers_mut().insert("Content-Length", hv);
                }
            }
            if let Some(ref cr) = content_range {
                if let Ok(hv) = cr.parse() {
                    res.headers_mut().insert("Content-Range", hv);
                }
            }
            if let Some(ref ar) = accept_ranges {
                if let Ok(hv) = ar.parse() {
                    res.headers_mut().insert("Accept-Ranges", hv);
                }
            } else if content_length.is_some() || content_range.is_some() {
                res.headers_mut()
                    .insert("Accept-Ranges", "bytes".parse().unwrap());
            }
            res.headers_mut()
                .insert("Access-Control-Allow-Origin", "*".parse().unwrap());
            return Ok(res);
        }

        // GET: stream body; preserve 200 vs 206 and range headers from upstream.
        let body = match placement {
            Some((start, _)) if cacheable => {
                let (tx, body) = body::channel();
                tokio::spawn(tee_into_cache(upstream, tx, decoded, start));
                body
            }
            _ => body::stream(upstream.bytes_stream()),
        };
        let mut res = Response::new(body);
        *res.status_mut() = status;
        res.headers_mut()
            .insert("Content-Type", content_type.parse().unwrap());
        if let Some(ref cl) = content_length {
            if let Ok(hv) = cl.parse() {
                res.headers_mut().insert("Content-Length", hv);
            }
        }
        if let Some(ref cr) = content_range {
            if let Ok(hv) = cr.parse() {
                res.headers_mut().insert("Content-Range", hv);
            }
        }
        if let Some(ref ar) = accept_ranges {
            if let Ok(hv) = ar.parse() {
                res.headers_mut().insert("Accept-Ranges", hv);
            }
        } else if content_length.is_some() || content_range.is_some() {
            res.headers_mut()
                .insert("Accept-Ranges", "bytes".parse().unwrap());
        }
        res.headers_mut()
            .insert("Access-Control-Allow-Origin", "*".parse().unwrap());
        return Ok(res);
    }

    // Poll for the HQ proxy generated by start_hq_proxy_bg (background 720p H.264 re-encode).
    // Frontend calls this every few seconds after loading a PCM local file; when status=="ready"
    // it swaps the video src to the smooth proxy path.
    if method == Method::GET && path == "/local-proxy-status" {
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let query = req.uri().query().unwrap_or("");
        let mut raw_path: Option<String> = None;
        for part in query.split('&') {
            let mut it = part.splitn(2, '=');
            if it.next() == Some("path") {
                raw_path = it.next().map(|s| s.to_string());
                break;
            }
        }
        let encoded = match raw_path {
            Some(p) if !p.is_empty() => p,
            _ => return Ok(json_response(400, r#"{"error":"missing_path"}"#.to_string())),
        };
        let decoded = match url_decode(&encoded) {
            Ok(u) => u.into_owned(),
            Err(_) => return Ok(text_response(400, "bad_path_encoding")),
        };
        let orig = Path::new(&decoded);
        let hq = hq_proxy_path(orig, query_flag(query, "reencode"));
        let lock = hq_proxy_lock_path(&hq);

        // Check lock FIRST: while FFmpeg is writing, the output file may already exist
        // with >1024 bytes but not yet be a valid MP4. Reporting "ready" at that point
        // would send the frontend a broken file and trigger onError in the video element.
        let status_json = if lock_is_active(&lock) {
            r#"{"status":"encoding"}"#.to_string()
        } else if hq.is_file()
            && std::fs::metadata(&hq).map(|m| m.len()).unwrap_or(0) > 65536
        {
            // Lock is gone and file is substantial (>64 KB) — safe to use.
            let path_str = hq.to_string_lossy().to_string();
            let escaped = path_str.replace('\\', "\\\\").replace('"', "\\\"");
            format!(r#"{{"status":"ready","path":"{}"}}"#, escaped)
        } else {
            r#"{"status":"not_started"}"#.to_string()
        };

        return Ok(json_response(200, status_json));
    }

    // yt-dlp backed preview cache.
    //
    // Two platforms need this, for different reasons:
    //   * TikTok  — CDN URLs require signed tokens WKWebView cannot obtain.
    //   * YouTube — it no longer publishes muxed formats at all, so there is no single
    //     progressive URL to stream; video and audio must be fetched and merged locally.
    //
    // Query params:
    //   url   source page URL (required)
    //   q     max height for this download; omitted = legacy "worst" (TikTok behaviour)
    //   full  "1" downloads the whole video instead of only the first 60s, so the
    //         entire timeline is scrubbable
    //   hq    if set, also starts a background download at that height, collected
    //         later via /yt-proxy-status and swapped in transparently
    //   bg    "1" returns as soon as the hq job is queued, without downloading anything
    //         inline. Used when the source already has a directly playable URL and only
    //         the quality upgrade has to be fetched.
    if method == Method::GET && path == "/yt-preview-cache" {
        if !crate::agent_token::is_valid(&req) {
            return Ok(text_response(401, "missing_agent_token"));
        }
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let query = req.uri().query().unwrap_or("");
        let mut raw_url: Option<String> = None;
        let mut q_param: Option<u32> = None;
        let mut hq_param: Option<u32> = None;
        let mut full = false;
        let mut background_only = false;
        for part in query.split('&') {
            let mut it = part.splitn(2, '=');
            match it.next() {
                Some("url") => raw_url = it.next().map(|s| s.to_string()),
                Some("q") => q_param = it.next().and_then(|v| v.parse::<u32>().ok()),
                Some("hq") => hq_param = it.next().and_then(|v| v.parse::<u32>().ok()),
                Some("full") => full = it.next() == Some("1"),
                Some("bg") => background_only = it.next() == Some("1"),
                _ => {}
            }
        }
        let encoded = match raw_url {
            Some(u) if !u.is_empty() => u,
            _ => return Ok(json_response(400, r#"{"error":"missing_url"}"#.to_string())),
        };
        let original_url = match url_decode(&encoded) {
            Ok(u) => u.into_owned(),
            Err(_) => return Ok(text_response(400, "bad_url_encoding")),
        };

        // A whole-video TikTok copy gets its own name: copies made before 0.1.45 hold only
        // the first 60 s, and must not be served when the whole video is asked for.
        let tier = match q_param {
            Some(h) => h.to_string(),
            None if full => "lqfull".to_string(),
            None => "lq".to_string(),
        };
        let out_mp4 = yt_preview_path(&original_url, &tier);
        if let Some(dir) = out_mp4.parent() {
            let _ = std::fs::create_dir_all(dir);
        }

        // Nothing to download inline: the caller already has something to play and is
        // only asking for the upgrade to be queued.
        if background_only {
            if let Some(hq_h) = hq_param {
                start_yt_hq_bg(&original_url, hq_h);
            }
            return Ok(json_response(200, r#"{"ok":true,"background":true}"#.to_string()));
        }

        // Serve from cache when a previous run already produced a usable file.
        if out_mp4.is_file() {
            let sz = std::fs::metadata(&out_mp4).map(|m| m.len()).unwrap_or(0);
            if sz > 1024 {
                if let Some(hq_h) = hq_param {
                    start_yt_hq_bg(&original_url, hq_h);
                }
                let path_str = out_mp4.to_string_lossy().to_string();
                let escaped = path_str.replace('\\', "\\\\").replace('"', "\\\"");
                return Ok(json_response(200, format!(r#"{{"ok":true,"path":"{}"}}"#, escaped)));
            }
            let _ = std::fs::remove_file(&out_mp4);
        }

        let selector = match q_param {
            Some(h) => yt_preview_format_selector(h),
            None => YT_PREVIEW_SELECTOR_WORST.to_string(),
        };
        let max_secs = if full { None } else { Some(60) };
        let url_for_dl = original_url.clone();
        let out_for_dl = out_mp4.clone();

        let lq_lock = yt_preview_lock_path(&out_mp4);
        // A second request for a download already running (the viewport retrying, or the
        // same video opened again) must not start another yt-dlp into the same file.
        if lock_is_active(&lq_lock) {
            return Ok(json_response(202, r#"{"ok":false,"reason":"in_progress"}"#.to_string()));
        }
        let _ = std::fs::write(&lq_lock, b"");
        let lock_for_dl = lq_lock.clone();
        let url_for_hq = original_url.clone();
        let result = tokio::task::spawn_blocking(move || {
            let ok = run_yt_preview_download(&url_for_dl, &out_for_dl, &selector, max_secs);
            // Everything that must follow the download happens here, not after the await.
            // When the webview abandons this request (it does on long sources), hyper drops
            // the handler at the await and nothing after it runs. 0.1.30 did this work after
            // the await: a 2-hour video's 360p copy finished in 36 s, but its lock was never
            // removed and the HQ copy never started, so the viewport waited forever.
            let _ = std::fs::remove_file(&lock_for_dl);
            // The HQ copy starts only now. Running both at once split YouTube's bandwidth
            // and delayed the first frame by ~50% (14.5 s alone vs 22 s concurrent,
            // 44-min source). It starts even when this download failed, so the upgrade can
            // still rescue the preview.
            if let Some(hq_h) = hq_param {
                start_yt_hq_bg(&url_for_hq, hq_h);
            }
            ok
        })
        .await;

        let dl_ok = result.unwrap_or(false);
        if !dl_ok {
            return Ok(json_response(500, r#"{"ok":false,"reason":"yt_dlp_failed"}"#.to_string()));
        }
        if !out_mp4.is_file() || std::fs::metadata(&out_mp4).map(|m| m.len()).unwrap_or(0) < 1024 {
            return Ok(json_response(500, r#"{"ok":false,"reason":"output_missing_or_empty"}"#.to_string()));
        }

        let path_str = out_mp4.to_string_lossy().to_string();
        let escaped = path_str.replace('\\', "\\\\").replace('"', "\\\"");
        return Ok(json_response(200, format!(r#"{{"ok":true,"path":"{}"}}"#, escaped)));
    }

    // Streamed YouTube preview (FR-7): a DASH manifest over the renditions resolve found,
    // with media fetched through the caching /preview-stream proxy.
    if method == Method::GET && path == "/yt-dash.mpd" {
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let query = req.uri().query().unwrap_or("");
        let encoded = query
            .split('&')
            .find_map(|p| p.strip_prefix("url="))
            .unwrap_or("");
        let page_url = match url_decode(encoded) {
            Ok(u) if !u.is_empty() => u.into_owned(),
            _ => return Ok(json_response(400, r#"{"error":"missing_url"}"#.to_string())),
        };
        let Some(src) = dash::source(&page_url) else {
            return Ok(json_response(404, r#"{"error":"not_resolved"}"#.to_string()));
        };

        // All renditions are probed at once: each is one ~60 ms request.
        let audio_task = tokio::spawn(probe_dash_layout(src.audio.url.clone()));
        let video_tasks: Vec<_> = src
            .video
            .iter()
            .map(|r| (r.clone(), tokio::spawn(probe_dash_layout(r.url.clone()))))
            .collect();
        let Some(audio_layout) = audio_task.await.ok().flatten() else {
            download::log_to_file("[DASH] audio index unreadable; falling back to a downloaded preview");
            return Ok(json_response(502, r#"{"error":"audio_unindexed"}"#.to_string()));
        };
        let mut video = Vec::new();
        for (r, t) in video_tasks {
            if let Some(l) = t.await.ok().flatten() {
                video.push((r, l));
            }
        }
        if video.is_empty() {
            download::log_to_file("[DASH] no video index readable; falling back to a downloaded preview");
            return Ok(json_response(502, r#"{"error":"video_unindexed"}"#.to_string()));
        }

        // The index's own total is exact; resolve's duration is rounded to the second.
        let duration = video
            .iter()
            .map(|(_, l)| l.duration)
            .fold(0.0_f64, f64::max);
        let duration = if duration > 0.0 { duration } else { src.duration };
        let body = dash::manifest(duration, &video, &(src.audio.clone(), audio_layout), |u| {
            format!("preview-stream?url={}", urlencoding::encode(u))
        });
        download::log_to_file(&format!(
            "[DASH] manifest: {} video renditions ({}), {:.1}s",
            video.len(),
            video.iter().map(|(r, _)| format!("{}p", r.height)).collect::<Vec<_>>().join(", "),
            duration
        ));
        let mut res = Response::new(body::full(body));
        res.headers_mut()
            .insert("Content-Type", "application/dash+xml".parse().unwrap());
        res.headers_mut()
            .insert("Access-Control-Allow-Origin", "*".parse().unwrap());
        return Ok(res);
    }

    // Poll for the background high-quality preview started by start_yt_hq_bg.
    // Returns "ready" only once the lock is gone AND the file is substantial, so the
    // frontend never swaps to a half-written MP4.
    if method == Method::GET && path == "/yt-proxy-status" {
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let query = req.uri().query().unwrap_or("");
        let mut raw_url: Option<String> = None;
        let mut q_param: Option<u32> = None;
        for part in query.split('&') {
            let mut it = part.splitn(2, '=');
            match it.next() {
                Some("url") => raw_url = it.next().map(|s| s.to_string()),
                Some("q") => q_param = it.next().and_then(|v| v.parse::<u32>().ok()),
                _ => {}
            }
        }
        let encoded = match raw_url {
            Some(u) if !u.is_empty() => u,
            _ => return Ok(json_response(400, r#"{"error":"missing_url"}"#.to_string())),
        };
        let original_url = match url_decode(&encoded) {
            Ok(u) => u.into_owned(),
            Err(_) => return Ok(text_response(400, "bad_url_encoding")),
        };
        // The HQ job only starts once the low-res download ends, so "not_started" alone
        // does not mean nothing is coming. With `q`, report that download as well.
        let lq = q_param.map(|h| yt_preview_path(&original_url, &h.to_string()));
        let lq_running = lq.as_ref().map_or(false, |p| lock_is_active(&yt_preview_lock_path(p)));
        // A finished low-res copy, reported so the viewport can play it even when its own
        // /yt-preview-cache request was abandoned before the download completed.
        let lq_ready = lq.filter(|p| {
            !lq_running && p.is_file() && std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) > 65536
        });

        let hq = yt_preview_path(&original_url, "hq");
        let lock = yt_preview_lock_path(&hq);

        let status_json = if lock_is_active(&lock) {
            r#"{"status":"downloading"}"#.to_string()
        } else if hq.is_file() && std::fs::metadata(&hq).map(|m| m.len()).unwrap_or(0) > 65536 {
            let path_str = hq.to_string_lossy().to_string();
            let escaped = path_str.replace('\\', "\\\\").replace('"', "\\\"");
            format!(r#"{{"status":"ready","path":"{}"}}"#, escaped)
        } else if lq_running {
            r#"{"status":"waiting_for_low_res"}"#.to_string()
        } else {
            r#"{"status":"not_started"}"#.to_string()
        };

        let status_json = match lq_ready {
            Some(p) => {
                let escaped = p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
                format!(r#"{},"lq_path":"{}"}}"#, &status_json[..status_json.len() - 1], escaped)
            }
            None => status_json,
        };

        return Ok(json_response(200, status_json));
    }


    if method == Method::GET && path == "/resolve" {
        if !crate::agent_token::is_valid(&req) {
            return Ok(text_response(401, "missing_agent_token"));
        }
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let query = req.uri().query().unwrap_or("");

        let mut url: Option<String> = None;
        for part in query.split('&') {
            let mut it = part.splitn(2, '=');
            if it.next() == Some("url") {
                url = it.next().map(|v| v.to_string());
                break;
            }
        }

        let url = match url {
            Some(u) if !u.is_empty() => u,
            _ => {
                return Ok(json_response(
                    400,
                    "{\"error\":\"missing_url\"}".to_string(),
                ));
            }
        };

        // handle_resolve shells out to yt-dlp and ffprobe and blocks for seconds. Running
        // it directly on the executor stalled every other request on the same worker —
        // including the /local-preview range reads the player issues while a second tab
        // resolves.
        let json = tokio::task::spawn_blocking(move || crate::commands::resolve::handle_resolve(url))
            .await
            .unwrap_or_else(|_| r#"{"error":"resolve_panicked"}"#.to_string());
        return Ok(json_response(200, json));
    }

    if method == Method::POST && path == "/download-all" {
        if !crate::agent_token::is_valid(&req) {
            return Ok(text_response(401, "missing_agent_token"));
        }
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let body_bytes = req.into_body().collect().await?.to_bytes();
        let body_str = String::from_utf8_lossy(&body_bytes).to_string();

        // Answer as soon as the export has started. Progress, completion and errors all
        // arrive as events; the UI used to hold this request open for the whole export,
        // the webview abandoned it on long ones, and the panel said "Connection lost" while
        // the export carried on fine.
        //
        // The export itself runs on the blocking pool: it drives yt-dlp and ffmpeg for
        // minutes, and a tokio worker held that long starves /ping and /local-preview.
        let parsed_body = serde_json::from_str::<serde_json::Value>(&body_str).ok();
        let export_id = parsed_body
            .as_ref()
            .and_then(|v| v.get("client_export_id").and_then(|x| x.as_str()).map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty());
        let clip_count = parsed_body
            .as_ref()
            .and_then(|v| v.get("clips").and_then(|c| c.as_array()).map(|a| a.len()))
            .unwrap_or(0);
        if clip_count == 0 {
            return Ok(json_response(400, r#"{"error":"no_clips"}"#.to_string()));
        }
        // Charge the month before anything runs. The UI cannot skip this, and neither can
        // anything else that talks to this port.
        let ui_token = parsed_body
            .as_ref()
            .and_then(|v| v.get("access_token").and_then(|x| x.as_str()).map(String::from));
        let reservation = match crate::quota::reserve(&app, ui_token.as_deref(), clip_count).await {
            Ok(r) => r,
            Err(crate::quota::Refused::SignIn) => {
                return Ok(json_response(401, r#"{"error":"sign_in_required"}"#.to_string()));
            }
            Err(crate::quota::Refused::Limit { used, limit, remaining }) => {
                return Ok(json_response(
                    402,
                    serde_json::json!({
                        "error": "clip_limit_reached",
                        "used": used,
                        "limit": limit,
                        "remaining": remaining,
                    })
                    .to_string(),
                ));
            }
            Err(crate::quota::Refused::Unavailable(e)) => {
                download::log_to_file(&format!("[QUOTA] reservation failed: {}", e));
                return Ok(json_response(503, r#"{"error":"quota_unavailable"}"#.to_string()));
            }
        };
        if let Some(id) = &export_id {
            crate::export_control::begin(id);
        }
        let app_for_export = app.clone();
        tokio::task::spawn_blocking(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                download::handle_download_all(app_for_export.clone(), &body_str)
            }))
            .unwrap_or_else(|_| r#"{"error":"export_panicked"}"#.to_string());
            // Errors that end an export before any clip ran (missing file, no clips, a
            // failed full download) have no event of their own otherwise.
            let error = serde_json::from_str::<serde_json::Value>(&result)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from));
            if let Some(error) = &error {
                download::log_to_file(&format!("[EXPORT] ended with error: {}", error));
                let _ = app_for_export.emit("export-error", serde_json::json!({
                    "error": error,
                    "client_export_id": export_id,
                }));
            }
            // Why the clips that did not export went unused: cancelled by the user, or the
            // first failure's internal code (top-level error, else the first failed clip
            // that was not cancelled). Read before export_control::end forgets the cancels.
            let cancelled = crate::export_control::cancelled_count(export_id.as_deref(), clip_count);
            let error_code = error.clone().or_else(|| {
                let v: serde_json::Value = serde_json::from_str(&result).ok()?;
                v.get("results")?.as_array()?.iter().find_map(|r| {
                    if r.get("ok").and_then(|o| o.as_bool()) != Some(false) {
                        return None;
                    }
                    let reason = r.get("reason").and_then(|x| x.as_str()).unwrap_or("unknown");
                    let index = r.get("index").and_then(|x| x.as_u64()).map(|x| x as usize);
                    let was_cancelled = reason == "cancelled"
                        || index.map_or(false, |clip| {
                            crate::export_control::is_cancelled(crate::export_control::Job {
                                export_id: export_id.as_deref(),
                                clip,
                            })
                        });
                    (!was_cancelled).then(|| reason.to_string())
                })
            });
            crate::quota::settle(
                &app_for_export,
                export_id.as_deref(),
                reservation,
                crate::quota::Ending { cancelled, error_code },
            );
            if let Some(id) = &export_id {
                crate::export_control::end(id);
            }
        });
        return Ok(json_response(202, r#"{"ok":true,"started":true}"#.to_string()));
    }

    // Cancels one clip of a running export, or all of it when `clipIndex` is absent.
    if method == Method::POST && path == "/export-cancel" {
        if !crate::agent_token::is_valid(&req) {
            return Ok(text_response(401, "missing_agent_token"));
        }
        if !origin_is_allowed(&req) {
            return Ok(text_response(403, "forbidden_origin"));
        }
        let body_bytes = req.into_body().collect().await?.to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap_or_default();
        let Some(id) = body.get("client_export_id").and_then(|x| x.as_str()) else {
            return Ok(json_response(400, r#"{"error":"missing_client_export_id"}"#.to_string()));
        };
        let clip = body.get("clipIndex").and_then(|x| x.as_u64()).map(|x| x as usize);
        // Killing processes blocks briefly; keep it off the async workers.
        let id = id.to_string();
        let running = tokio::task::spawn_blocking(move || crate::export_control::cancel(&id, clip))
            .await
            .unwrap_or(false);
        return Ok(json_response(200, format!(r#"{{"ok":true,"running":{}}}"#, running)));
    }

    Ok(text_response(404, "not_found"))
}
#[cfg(test)]
mod tests {
    use super::*;

    fn req_with_origin(origin: Option<&str>) -> Request<()> {
        let mut b = Request::builder().uri("/download-all");
        if let Some(o) = origin {
            b = b.header("origin", o);
        }
        b.body(()).unwrap()
    }

    #[test]
    fn only_the_app_and_localhost_may_call_the_agent() {
        assert!(origin_is_allowed(&req_with_origin(None)));
        assert!(origin_is_allowed(&req_with_origin(Some("tauri://localhost"))));
        assert!(origin_is_allowed(&req_with_origin(Some("http://tauri.localhost"))));
        assert!(origin_is_allowed(&req_with_origin(Some("http://localhost:3000"))));
        assert!(!origin_is_allowed(&req_with_origin(Some("https://evil.example"))));
        assert!(!origin_is_allowed(&req_with_origin(Some("https://localhost.evil.example"))));
        assert!(!origin_is_allowed(&req_with_origin(Some("null"))));
    }

    #[test]
    fn preview_proxy_refuses_local_and_private_targets() {
        for blocked in [
            "http://localhost:4000/ping",
            "http://127.0.0.1/x",
            "http://192.168.1.10/x",
            "http://10.0.0.1/x",
            "http://169.254.169.254/latest/meta-data",
            "http://printer.local/x",
            "http://[::1]/x",
            "http://[::ffff:127.0.0.1]/x",
            "http://[fd00::1]/x",
            "http://0.0.0.0/x",
            "not a url",
        ] {
            assert!(is_blocked_preview_target(blocked), "{blocked} should be blocked");
        }
        assert!(!is_blocked_preview_target("https://rr4---sn-2oh0j5-54.googlevideo.com/videoplayback?x=1"));
    }

    #[tokio::test]
    async fn names_that_resolve_to_this_mac_are_refused() {
        // localtest.me is public DNS that answers 127.0.0.1. Without DNS (offline CI)
        // there is nothing to check.
        if tokio::net::lookup_host("localtest.me:80").await.is_err() {
            return;
        }
        assert!(resolves_to_blocked_ip("http://localtest.me/x").await);
        assert!(!resolves_to_blocked_ip("https://www.youtube.com/").await);
    }

    #[test]
    fn copied_and_reencoded_proxies_never_share_a_file() {
        let src = Path::new("/nonexistent/Replay DVR.mp4");
        assert_ne!(head_proxy_path(src, false), head_proxy_path(src, true));
        assert_ne!(hq_proxy_path(src, false), hq_proxy_path(src, true));
        let out = head_proxy_path(src, true);
        assert_ne!(unique_partial_path(&out), unique_partial_path(&out));

        assert!(query_flag("path=a%20b&pcm_fix=1&reencode=1", "reencode"));
        assert!(query_flag("path=a%20b&pcm_fix=1&reencode=1", "pcm_fix"));
        assert!(!query_flag("path=a%20b&pcm_fix=1", "reencode"));
        assert!(!query_flag("path=reencode=1", "reencode"));
    }

    /// (first video packet is a keyframe, decoded frames, video packets)
    fn probe_video(path: &Path) -> (bool, u64, u64) {
        let first = crate::proc::command(ffprobe_path())
            .args(["-v", "error", "-select_streams", "v:0", "-show_packets",
                   "-read_intervals", "%+#1", "-show_entries", "packet=flags", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        let counts = crate::proc::command(ffprobe_path())
            .args(["-v", "error", "-select_streams", "v:0", "-count_frames", "-count_packets",
                   "-show_entries", "stream=nb_read_frames,nb_read_packets", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        let counts = String::from_utf8_lossy(&counts.stdout);
        let n: Vec<u64> = counts.trim().split(',').map(|s| s.parse().unwrap_or(0)).collect();
        (String::from_utf8_lossy(&first.stdout).trim().starts_with('K'), n[0], n[1])
    }

    /// An Instant Replay recording starts mid-GOP: its first pictures reference frames the
    /// buffer already dropped. WebView2 fails on it while ffmpeg conceals the damage, so the
    /// forced re-encode must hand the webview a stream that starts on a keyframe and
    /// decodes every frame.
    #[test]
    fn reencoded_proxy_repairs_a_recording_that_starts_mid_gop() {
        if !ffmpeg_path().is_file() || !ffprobe_path().is_file() {
            eprintln!("skipped: no bundled ffmpeg/ffprobe");
            return;
        }
        let dir = std::env::temp_dir().join(format!("klipprr_midgop_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("full.h264");
        let ok = crate::proc::command(ffmpeg_path())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30",
                   "-t", "4", "-c:v", "libx264", "-g", "60", "-bf", "0", "-pix_fmt", "yuv420p",
                   "-f", "h264"])
            .arg(&raw)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("skipped: this ffmpeg has no libx264");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        // Drop the first IDR picture, keeping SPS/PPS, so the stream opens on P-frames.
        let data = std::fs::read(&raw).unwrap();
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 <= data.len() {
            if data[i..i + 3] == [0, 0, 1] {
                starts.push(i + 3);
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut broken = Vec::new();
        let mut seen_p = false;
        for (k, &s) in starts.iter().enumerate() {
            let mut e = starts.get(k + 1).map(|n| n - 3).unwrap_or(data.len());
            while e > s && starts.get(k + 1).is_some() && data[e - 1] == 0 {
                e -= 1;
            }
            let nal_type = data[s] & 0x1f;
            if nal_type == 1 {
                seen_p = true;
            }
            if nal_type == 5 && !seen_p {
                continue;
            }
            broken.extend_from_slice(&[0, 0, 0, 1]);
            broken.extend_from_slice(&data[s..e]);
        }
        let broken_raw = dir.join("broken.h264");
        std::fs::write(&broken_raw, &broken).unwrap();

        let src = dir.join("Replay DVR.mp4");
        let ok = crate::proc::command(ffmpeg_path())
            .args(["-v", "error", "-y", "-fflags", "+genpts", "-r", "30", "-i"])
            .arg(&broken_raw)
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", "3.9",
                   "-map", "0:v", "-map", "1:a", "-c:v", "copy", "-copyinkf", "-c:a", "aac"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "could not build the mid-GOP source");
        let (key, frames, packets) = probe_video(&src);
        assert!(!key && frames < packets, "source should start mid-GOP: {key} {frames}/{packets}");

        let fixed = ensure_head_proxy(&src, true).expect("re-encoded proxy");
        assert!(fixed.to_string_lossy().contains("_re."));
        let (key, frames, packets) = probe_video(&fixed);
        assert!(key && frames == packets && frames > 0, "re-encode should be clean: {key} {frames}/{packets}");
        // Re-encoded, not copied: the proxy encoder scales to 720 lines, the source has 240.
        let h = crate::proc::command(ffprobe_path())
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=height", "-of", "csv=p=0"])
            .arg(&fixed)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&h.stdout).trim(), "720");

        let _ = std::fs::remove_file(&fixed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
