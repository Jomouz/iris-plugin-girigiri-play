//! Iris plugin `girigiri.player`.
//!
//! Turns a GiriGiri anime play-page link into a real HLS stream and hands it to Iris:
//!   1. The host matches the link against `url_patterns` below and sends `HostEvent::ResolveUrl`.
//!   2. The plugin asks GiriGiri's own `Vod/get_detail` endpoint for the VOD, then reads the
//!      requested source (`sourceIndex`) and episode (`episodeIndex`, 0-based) from it.
//!   3. It looks up OP/ED skip times (AniList title search → AniSkip, with TheIntroDB as a
//!      fallback) and attaches them to `ResolvedMedia.skip` so Iris draws clickable skip ranges.
//!   4. When `control_playback` and `read_state` are granted, `Tick` events drive one-shot
//!      automatic seeks past each range (`SeekAbsolute` + OSD), and the episode later resolves
//!      with a fresh playlist as before.
//!
//! The host only accepts a `ResolveStream` answer against the `request_id` it issued with a
//! `ResolveUrl` request, so links are opened through Iris's own URL entry (`Ctrl+U` on Windows).

mod resolve;
mod skip;

use iris_plugin_sdk::{
    api::{
        MediaKind,
        SourceErrorKind,
        v2::{
            Capability, ErrorCode, Generation, HostCommand, HostEvent, Id,
            source::{PlaybackSnapshot, PlaylistEntry, ResolvedMedia},
            stream::{RemoteResource, StreamSource, StreamSpec},
            task::Task,
            task_result::{HttpResult, ReadResult},
        },
    },
    client::{Host, completed},
    serde_json::Value,
    source::source_error,
    ui::{playback::show_osd, toast},
};
use std::collections::BTreeMap;

/// Public detail API used by the GiriGiri web player itself.
const DETAIL_ENDPOINT: &str = "https://m3u8.girigirilove.com/api.php/vod/get_detail";
/// Public AniList GraphQL endpoint used only to map a GiriGiri title to AniList/MAL ids.
const ANILIST_ENDPOINT: &str = "https://graphql.anilist.co";
/// Sent with GiriGiri API calls so requests look like the website's own front end.
const REFERER: &str = "https://ani.girigirilove.com/";
/// Guard against an unexpectedly huge API response; details are a few KiB in practice.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Skip providers are best-effort; a slow provider must not stall playback for long.
const SKIP_TIMEOUT_MS: u32 = 5_000;
/// Max simultaneous outstanding HTTP operations; one resolve can hold a detail read plus
/// three skip lookups (AniList, AniSkip, TheIntroDB).
const MAX_PENDING: usize = 8;
/// Keep diagnostic output comfortably below host command argument quotas.
const MAX_LOG_BYTES: usize = 220;
const MAX_LOGS_PER_EVENT: usize = 4;
/// Keep the in-memory AniList cache bounded for long playback sessions.
const MAX_ANILIST_CACHE_ENTRIES: usize = 64;
/// Wait before probing AniList again after a 429. The host clock is monotonic.
const ANILIST_COOLDOWN_MS: u64 = 60_000;
/// Fallback for hosts without clock support.
const ANILIST_RATE_LIMIT_COOLDOWN: u8 = 3;

#[derive(Clone, Copy, Default)]
struct Caps {
    control_playback: bool,
    read_state: bool,
    notifications: bool,
}

/// What an in-flight HTTP operation is for. Each job stores its purpose so the shared
/// response/body draining code can route the completed body without per-call closures.
enum FetchPurpose {
    Detail {
        request_id: Id,
        target: resolve::PlayTarget,
        via_url: bool,
    },
    AniList {
        job: u64,
    },
    AniSkip {
        job: u64,
    },
    IntroDb {
        job: u64,
    },
}

#[derive(Clone, Copy)]
enum SkipSource {
    AniSkip,
    IntroDb,
}

/// An HTTP request in flight; `body_handle` is set once response headers arrive.
struct Pending {
    purpose: FetchPurpose,
    /// HTTP handle of the response body while it is being drained.
    body_handle: Option<Id>,
    status: u16,
    body: Vec<u8>,
}

/// A stream whose detail response has been parsed and that is waiting for skip-time lookups.
struct ResolveJob {
    request_id: Id,
    target: resolve::PlayTarget,
    via_url: bool,
    /// Title query for AniList (`vod_sub`, falling back to `vod_name`).
    title: String,
    vod_name: String,
    /// Original title used as the stable cache key even while trying aliases.
    primary_title: String,
    fallback_titles: Vec<String>,
    url: String,
    playlist: Vec<PlaylistEntry>,
    /// AniSkip / TheIntroDB requests still in flight.
    lookups: usize,
    aniskip: Vec<skip::SkipSpan>,
    introdb: Vec<skip::SkipSpan>,
    /// A lookup failed or timed out; the result should not be cached as definitive.
    degraded: bool,
}

/// Skip data for the stream whose `ResolveStream` was just emitted, waiting for the
/// host's `MediaOpened` to confirm it is actually the playing item.
struct PendingSkip {
    request_id: Id,
    via_url: bool,
    /// Expected `iris-plugin://` snapshot URI for playlist-entry playback.
    expected_uri: Option<String>,
    spans: Vec<skip::SkipSpan>,
}

/// Auto-skip state for the media generation the host confirmed via `MediaOpened`.
struct ActiveSkip {
    media: Id,
    seek: Id,
    cursor: skip::SkipCursor,
}

#[derive(Default)]
pub struct GirigiriPlugin {
    pending: BTreeMap<Id, Pending>,
    jobs: BTreeMap<u64, ResolveJob>,
    next_job: u64,
    /// AniList title lookup results keyed by the exact search title.
    /// `Some(ids)` is a hit; `None` is a definitive clean no-match for the primary title.
    ids_cache: BTreeMap<String, Option<skip::AniListIds>>,
    /// Monotonic deadline; use a bounded lookup-count fallback if clock is unavailable.
    anilist_cooldown_until: Option<u64>,
    anilist_cooldown: u8,
    /// Final merged skip spans keyed by `(vod_id, source_index, episode_index)`.
    skip_cache: BTreeMap<(String, usize, usize), Vec<skip::SkipSpan>>,
    caps: Caps,
    manual_skip: bool,
    pending_skip: Option<PendingSkip>,
    active_skip: Option<ActiveSkip>,
    /// Buffered only for the current host event; never accumulate across events.
    debug_logs: Vec<HostCommand>,
}

/// GiriGiri sometimes concatenates several aliases in vod_sub. Slash-separated
/// entries are treated as distinct aliases; Japanese-script entries are tried
/// first because they are usually the canonical AniList title.
fn title_fallbacks(sub: &str, name: &str) -> Vec<String> {
    fn has_kana(text: &str) -> bool {
        text.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c))
    }
    let mut titles: Vec<String> = Vec::new();
    let mut add = |candidate: &str| {
        let candidate = candidate.trim();
        if !candidate.is_empty() && candidate != sub.trim()
            && !titles.iter().any(|s| s.eq_ignore_ascii_case(candidate))
        {
            titles.push(candidate.to_string());
        }
    };

    for source in [sub, name] {
        // Slash is used by GiriGiri to join localized and original-language
        // aliases. Search kana-bearing segments before translated segments.
        let mut segments: Vec<&str> = source.split(['/', '／']).map(str::trim)
            .filter(|part| !part.is_empty()).collect();
        segments.sort_by_key(|part| if has_kana(part) { 0 } else { 1 });

        for segment in segments {
            // A comma can be part of an English title. Preserve the complete
            // prefix before a comma that introduces a CJK alias.
            for (i, c) in segment.char_indices() {
                if c == ',' || c == '，' {
                    let tail = segment[i + c.len_utf8()..].trim_start();
                    let next_alias = tail.split([',', '，', '|', '｜', '\n', '\r']).next().unwrap_or("");
                    if next_alias.chars().any(|ch| ('\u{3400}'..='\u{9fff}').contains(&ch)) {
                        add(&segment[..i]);
                        break;
                    }
                }
            }
            for part in segment.split([',', '，', '|', '｜', '\n', '\r']) {
                add(part);
                // A localized title may be followed by the original Japanese
                // title without a slash. Prefer the complete Japanese suffix
                // over splitting individual kanji or words inside the title.
                for (i, c) in part.char_indices() {
                    if !c.is_whitespace() { continue; }
                    let prefix = part[..i].trim();
                    let suffix = part[i..].trim();
                    if !prefix.is_empty()
                        && prefix.chars().any(|ch| ('\u{3400}'..='\u{9fff}').contains(&ch))
                        && has_kana(suffix)
                        && suffix.chars().filter(|ch| ch.is_alphanumeric()).count() >= 8
                    {
                        add(suffix);
                        break;
                    }
                }
                // Split Latin/CJK boundaries, not Japanese kana/kanji boundaries.
                let mut runs = Vec::new();
                let mut start = 0;
                let mut last = 0u8;
                let mut mixed = false;
                for (i, c) in part.char_indices() {
                    let kind = if c.is_ascii_alphabetic() { 1 }
                        else if ('\u{3400}'..='\u{9fff}').contains(&c) { 2 }
                        else { 0 };
                    if kind == 0 { continue; }
                    if last != 0 && kind != last {
                        runs.push(part[start..i].trim());
                        start = i;
                        mixed = true;
                    }
                    last = kind;
                }
                if mixed {
                    runs.push(part[start..].trim());
                    for run in runs { add(run); }
                }
            }
        }
    }
    // Keep the full localized name as the final fallback, after its aliases.
    let name = name.trim();
    if !name.is_empty() && name != sub.trim() {
        titles.retain(|s| !s.eq_ignore_ascii_case(name));
        titles.push(name.to_string());
    }
    titles
}

impl GirigiriPlugin {
    // Emit short, bounded diagnostics in production builds. Unit tests keep
    // the host command stream deterministic and assert playback commands only.
    #[cfg(not(test))]
    fn debug(&mut self, message: impl Into<String>) {
        if self.debug_logs.len() >= MAX_LOGS_PER_EVENT {
            return;
        }
        let message = message.into();
        let mut end = message.len().min(MAX_LOG_BYTES);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        self.debug_logs.push(iris_plugin_sdk::ui::log(
            iris_plugin_sdk::api::v2::wire::LogLevel::Info,
            format!("[GiriGiri Skip] {}", &message[..end]),
        ));
    }

    #[cfg(test)]
    fn debug(&mut self, _message: impl Into<String>) {}

    fn begin(
        &mut self,
        host: &mut impl Host,
        request_id: Id,
        target: resolve::PlayTarget,
        via_url: bool,
        is_open_command: bool,
    ) -> Vec<HostCommand> {
        if is_open_command {
            return vec![toast(
                "在 Iris 按 Ctrl+U（macOS 为 ⌘U），粘贴 GiriGiri 播放页链接后回车即可解析播放；直接粘贴链接到 Iris 也会自动识别。",
            )];
        }
        if self.pending.len() >= MAX_PENDING {
            return vec![source_error(
                request_id,
                "已有多个 GiriGiri 链接正在解析，请稍候再试".to_string(),
                SourceErrorKind::Network,
                None,
            )];
        }
        self.debug(format!("resolve vod_id={} source={} episode={}", target.vod_id, target.source_index, target.episode_index + 1));
        let url = format!("{}?vod_id={}", DETAIL_ENDPOINT, target.vod_id);
        let headers = vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("Referer".to_string(), REFERER.to_string()),
        ];
        let task = Task::HttpStart {
            method: "GET".to_string(),
            url,
            headers,
            body_handle: None,
            stream_body: false,
            follow_redirects: true,
            timeout_ms: Some(20_000),
            origin_grant: None,
        };
        match host.submit(&task) {
            Ok(op) => {
                self.pending.insert(
                    op,
                    Pending {
                        purpose: FetchPurpose::Detail {
                            request_id,
                            target,
                            via_url,
                        },
                        body_handle: None,
                        status: 0,
                        body: Vec::new(),
                    },
                );
                Vec::new()
            }
            Err(code) => vec![source_error(
                request_id,
                format!("无法请求 GiriGiri 接口：{code:?}"),
                SourceErrorKind::Network,
                None,
            )],
        }
    }

    fn fail(request_id: Id, kind: SourceErrorKind, message: String) -> Vec<HostCommand> {
        vec![source_error(request_id, message, kind, None)]
    }

    fn on_http_response(
        &mut self,
        host: &mut impl Host,
        op: Id,
        stream_handle: Id,
        status: u16,
    ) -> Result<Vec<HostCommand>, ErrorCode> {
        let Some(job) = self.pending.get_mut(&op) else {
            host.close(stream_handle);
            return Ok(Vec::new());
        };
        job.status = status;
        job.body_handle = Some(stream_handle);
        match host.submit(&Task::HttpRead {
            handle: stream_handle,
            len: 128 * 1024,
        }) {
            Ok(read_op) => {
                if let Some(job) = self.pending.remove(&op) {
                    self.pending.insert(read_op, job);
                }
                Ok(Vec::new())
            }
            Err(code) => {
                host.close(stream_handle);
                let Some(job) = self.pending.remove(&op) else {
                    return Ok(Vec::new());
                };
                Ok(self.on_fetch_failed(
                    host,
                    job.purpose,
                    format!("读取 GiriGiri 接口响应失败：{code:?}"),
                ))
            }
        }
    }

    fn on_http_body(
        &mut self,
        host: &mut impl Host,
        op: Id,
        result: Value,
    ) -> Result<Vec<HostCommand>, ErrorCode> {
        let Some(job) = self.pending.get_mut(&op) else {
            return Ok(Vec::new());
        };
        let read = match completed::<ReadResult>(result) {
            Ok(read) => read,
            Err(code) => {
                let Some(job) = self.pending.remove(&op) else {
                    return Ok(Vec::new());
                };
                if let Some(handle) = job.body_handle {
                    host.close(handle);
                }
                return Ok(self.on_fetch_failed(
                    host,
                    job.purpose,
                    format!("读取 GiriGiri 接口响应失败：{code:?}"),
                ));
            }
        };
        let chunk = match host.take_blob(read.blob) {
            Ok(chunk) => chunk,
            Err(code) => {
                let Some(job) = self.pending.remove(&op) else {
                    return Ok(Vec::new());
                };
                if let Some(handle) = job.body_handle {
                    host.close(handle);
                }
                return Ok(self.on_fetch_failed(
                    host,
                    job.purpose,
                    format!("读取 GiriGiri 接口响应失败：{code:?}"),
                ));
            }
        };
        if job.body.len() + chunk.len() > MAX_BODY_BYTES {
            let Some(job) = self.pending.remove(&op) else {
                return Ok(Vec::new());
            };
            if let Some(handle) = job.body_handle {
                host.close(handle);
            }
            return Ok(self.on_fetch_failed(
                host,
                job.purpose,
                "GiriGiri 接口响应过大，已放弃".to_string(),
            ));
        }
        job.body.extend_from_slice(&chunk);
        if !read.eof {
            let Some(handle) = job.body_handle else {
                return Ok(Vec::new());
            };
            match host.submit(&Task::HttpRead {
                handle,
                len: 128 * 1024,
            }) {
                Ok(next_op) => {
                    if let Some(job) = self.pending.remove(&op) {
                        self.pending.insert(next_op, job);
                    }
                }
                Err(code) => {
                    let Some(job) = self.pending.remove(&op) else {
                        return Ok(Vec::new());
                    };
                    if let Some(handle) = job.body_handle {
                        host.close(handle);
                    }
                    return Ok(self.on_fetch_failed(
                        host,
                        job.purpose,
                        format!("读取 GiriGiri 接口响应失败：{code:?}"),
                    ));
                }
            }
            return Ok(Vec::new());
        }
        let Some(job) = self.pending.remove(&op) else {
            return Ok(Vec::new());
        };
        if let Some(handle) = job.body_handle {
            host.close(handle);
        }
        Ok(self.finish_fetch(host, job.purpose, job.status, job.body))
    }

    /// Route a completed body to the detail parser or one of the skip lookups.
    fn finish_fetch(
        &mut self,
        host: &mut impl Host,
        purpose: FetchPurpose,
        status: u16,
        body: Vec<u8>,
    ) -> Vec<HostCommand> {
        match purpose {
            FetchPurpose::Detail {
                request_id,
                target,
                via_url,
            } => self.handle_detail_body(host, request_id, target, via_url, status, &body),
            FetchPurpose::AniList { job } => {
                let parsed = if status == 200 {
                    iris_plugin_sdk::serde_json::from_slice::<Value>(&body).ok()
                } else {
                    None
                };
                let ids = match (&parsed, self.jobs.get(&job)) {
                    (Some(parsed), Some(job_ref)) => skip::pick_anilist_ids_with_hint(
                        parsed,
                        &job_ref.title,
                        job_ref.target.episode_index + 1,
                        &job_ref.vod_name,
                    ),
                    _ => None,
                };
                let candidate_titles: Vec<String> = parsed.as_ref()
                    .and_then(|v| v.pointer("/data/Page/media"))
                    .and_then(Value::as_array)
                    .map(|items| items.iter().take(5).map(|item| {
                        let title = item.get("title").unwrap_or(&Value::Null);
                        let native = title.get("native").and_then(Value::as_str).unwrap_or("-");
                        let romaji = title.get("romaji").and_then(Value::as_str).unwrap_or("-");
                        let english = title.get("english").and_then(Value::as_str).unwrap_or("-");
                        let mal = item.get("idMal").and_then(Value::as_u64);
                        format!("id={:?}/mal={mal:?} n={native:?} r={romaji:?} e={english:?}",
                            item.get("id").and_then(Value::as_u64))
                    }).collect())
                    .unwrap_or_default();
                let candidates = parsed.as_ref()
                    .and_then(|v| v.pointer("/data/Page/media"))
                    .and_then(Value::as_array).map(Vec::len);
                let graphql_error = parsed.as_ref().is_some_and(|v| v.get("errors").is_some());
                self.debug(format!("job={job} AniList HTTP {status} candidates={candidates:?} graphql_error={graphql_error} ids={ids:?} titles={candidate_titles:?}"));
                // Only cache a clean 200 response without GraphQL errors; transport
                // failures and malformed bodies are retried next time.
                let clean = parsed.as_ref().is_some_and(|value| {
                    value.get("errors").is_none()
                        && value.pointer("/data/Page/media").and_then(Value::as_array).is_some()
                });
                self.finish_anilist(host, job, ids, clean)
            }
            FetchPurpose::AniSkip { job } => {
                self.debug(format!("job={job} AniSkip HTTP {status}"));
                let spans = if status == 200 {
                    match iris_plugin_sdk::serde_json::from_slice::<Value>(&body) {
                        Ok(value) => skip::extract_aniskip_ranges(&value),
                        Err(_) => {
                            self.mark_degraded(job);
                            Vec::new()
                        }
                    }
                } else {
                    // 404 ("no skip times") is a definitive empty answer; anything else is not.
                    if status != 404 {
                        self.mark_degraded(job);
                    }
                    Vec::new()
                };
                self.finish_lookup(job, SkipSource::AniSkip, spans)
            }
            FetchPurpose::IntroDb { job } => {
                self.debug(format!("job={job} TheIntroDB HTTP {status}"));
                let spans = if status == 200 {
                    match iris_plugin_sdk::serde_json::from_slice::<Value>(&body) {
                        Ok(value) => skip::extract_introdb_ranges(&value),
                        Err(_) => {
                            self.mark_degraded(job);
                            Vec::new()
                        }
                    }
                } else {
                    if status != 404 {
                        self.mark_degraded(job);
                    }
                    Vec::new()
                };
                self.finish_lookup(job, SkipSource::IntroDb, spans)
            }
        }
    }

    /// A failed HTTP operation: detail failures become a `SourceError`, while skip
    /// lookups degrade gracefully so playback still starts without skip marks.
    fn on_fetch_failed(
        &mut self,
        host: &mut impl Host,
        purpose: FetchPurpose,
        message: String,
    ) -> Vec<HostCommand> {
        self.debug(format!("fetch failed: {message}"));
        match purpose {
            FetchPurpose::Detail { request_id, .. } => {
                Self::fail(request_id, SourceErrorKind::Network, message)
            }
            FetchPurpose::AniList { job } => self.finish_anilist(host, job, None, false),
            FetchPurpose::AniSkip { job } => {
                self.mark_degraded(job);
                self.finish_lookup(job, SkipSource::AniSkip, Vec::new())
            }
            FetchPurpose::IntroDb { job } => {
                self.mark_degraded(job);
                self.finish_lookup(job, SkipSource::IntroDb, Vec::new())
            }
        }
    }

    fn mark_degraded(&mut self, job_id: u64) {
        if let Some(job) = self.jobs.get_mut(&job_id) {
            job.degraded = true;
        }
    }

    fn handle_detail_body(
        &mut self,
        host: &mut impl Host,
        request_id: Id,
        target: resolve::PlayTarget,
        via_url: bool,
        status: u16,
        body: &[u8],
    ) -> Vec<HostCommand> {
        if status != 200 {
            return Self::fail(
                request_id,
                SourceErrorKind::Network,
                format!("GiriGiri 接口返回 HTTP {status}"),
            );
        }
        let text = String::from_utf8_lossy(body);
        let parsed: Value = match iris_plugin_sdk::serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                return Self::fail(
                    request_id,
                    SourceErrorKind::Network,
                    "GiriGiri 接口返回的不是有效 JSON（站点可能改版或当前网络被拦截）".to_string(),
                );
            }
        };
        if parsed.get("code").and_then(Value::as_i64) != Some(1) {
            let msg = parsed
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("接口返回失败");
            return Self::fail(
                request_id,
                SourceErrorKind::NotFound,
                format!("解析失败（vod_id={}）：{msg}", target.vod_id),
            );
        }
        let info = parsed.get("info").unwrap_or(&Value::Null);
        let url = match resolve::extract_stream_url(info, target.source_index, target.episode_index)
        {
            Ok(url) => url,
            Err(message) => {
                let kind = if message.contains("超出范围") || message.contains("没有可播放") {
                    SourceErrorKind::NotFound
                } else {
                    SourceErrorKind::Config
                };
                return Self::fail(request_id, kind, message);
            }
        };
        let vod_name = info
            .get("vod_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("GiriGiri")
            .to_string();
        // `vod_sub` holds the original Japanese title; AniList matches it far better
        // than the localized `vod_name`.
        let title = info
            .get("vod_sub")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(vod_name.as_str())
            .to_string();
        self.debug(format!("detail vod_id={} vod_name={:?} vod_sub={:?} query={:?} episode={}", target.vod_id, vod_name, info.get("vod_sub"), title, target.episode_index + 1));
        let playlist = resolve::extract_playlist_entries(info, target.source_index, &target.vod_id);

        let cache_key = (
            target.vod_id.clone(),
            target.source_index,
            target.episode_index,
        );
        if let Some(spans) = self.skip_cache.get(&cache_key).cloned() {
            let job = ResolveJob {
                request_id,
                target,
                via_url,
                title: title.clone(),
                vod_name,
                primary_title: title.clone(),
                fallback_titles: Vec::new(),
                url,
                playlist,
                lookups: 0,
                aniskip: Vec::new(),
                introdb: Vec::new(),
                degraded: false,
            };
            self.debug(format!("skip cache hit vod_id={} spans={:?}", job.target.vod_id, spans));
            return self.emit_stream(job, spans);
        }

        self.next_job += 1;
        let job_id = self.next_job;
        let episode = target.episode_index + 1;
        self.jobs.insert(
            job_id,
            ResolveJob {
                request_id,
                target,
                via_url,
                title: title.clone(),
                primary_title: title.clone(),
                fallback_titles: title_fallbacks(&title, &vod_name),
                vod_name,
                url,
                playlist,
                lookups: 0,
                aniskip: Vec::new(),
                introdb: Vec::new(),
                degraded: false,
            },
        );
        self.begin_skip_lookup(host, job_id, &title, episode)
    }

    /// Start with an AniList title search unless the result is already cached.
    fn begin_skip_lookup(
        &mut self,
        host: &mut impl Host,
        job_id: u64,
        title: &str,
        episode: usize,
    ) -> Vec<HostCommand> {
        let title = title.trim().to_string();
        if title.is_empty() || episode == 0 {
            return self.complete_job(job_id);
        }
        let cache_key = self.jobs.get(&job_id).map(|job| format!("{}\0{}", job.vod_name, title)).unwrap_or_else(|| title.clone());
        if let Some(cached) = self.ids_cache.get(&cache_key).copied() {
            match cached {
                Some(ids) => {
                    self.debug(format!("AniList cache hit query={:?} ids={:?}", title, ids));
                    return self.start_providers(host, job_id, Some(ids), episode);
                }
                None => {
                    self.debug(format!("AniList negative cache hit query={:?}", title));
                    self.mark_degraded(job_id);
                    return self.complete_job(job_id);
                }
            }
        }
        if let Some(deadline) = self.anilist_cooldown_until {
            match host.clock(true) {
                Ok(now) if now.0 < deadline => {
                    self.debug(format!("AniList cooldown; skip query={:?} remaining_ms={}", title, deadline - now.0));
                    self.mark_degraded(job_id);
                    return self.complete_job(job_id);
                }
                Ok(_) => self.anilist_cooldown_until = None,
                Err(_) => {
                    self.anilist_cooldown_until = None;
                    self.anilist_cooldown = ANILIST_RATE_LIMIT_COOLDOWN;
                }
            }
        }
        if self.anilist_cooldown > 0 {
            self.anilist_cooldown -= 1;
            self.debug(format!("AniList cooldown; skip query={:?} remaining={}", title, self.anilist_cooldown));
            self.mark_degraded(job_id);
            return self.complete_job(job_id);
        }
        self.debug(format!("AniList search query={:?} episode={}", title, episode));
        let body = skip::anilist_query_body(&title);
        let Ok(bytes) = iris_plugin_sdk::serde_json::to_vec(&body) else {
            return self.complete_job(job_id);
        };
        let Ok(blob) = host.blob(&bytes) else {
            return self.complete_job(job_id);
        };
        let task = Task::HttpStart {
            method: "POST".to_string(),
            url: ANILIST_ENDPOINT.to_string(),
            headers: vec![
                ("Accept".to_string(), "application/json".to_string()),
                ("Content-Type".to_string(), "application/json".to_string()),
            ],
            body_handle: Some(blob),
            stream_body: false,
            follow_redirects: true,
            timeout_ms: Some(SKIP_TIMEOUT_MS),
            origin_grant: None,
        };
        let submitted = host.submit(&task);
        // The host copies the request body synchronously on submit, so the blob can go.
        host.close(blob);
        match submitted {
            Ok(op) => {
                self.pending.insert(
                    op,
                    Pending {
                        purpose: FetchPurpose::AniList { job: job_id },
                        body_handle: None,
                        status: 0,
                        body: Vec::new(),
                    },
                );
                Vec::new()
            }
            Err(_) => self.complete_job(job_id),
        }
    }

    fn finish_anilist(
        &mut self,
        host: &mut impl Host,
        job_id: u64,
        ids: Option<skip::AniListIds>,
        cache: bool,
    ) -> Vec<HostCommand> {
        let Some((title, primary_title, episode)) = self
            .jobs
            .get(&job_id)
            .map(|job| (job.title.clone(), job.primary_title.clone(), job.target.episode_index + 1))
        else {
            return Vec::new();
        };
        // Search each alias separately, then the localized title. Never retry
        // the same query; a failed transport must not be treated as a miss.
        if cache && ids.is_none() {
            let fallback = self.jobs.get_mut(&job_id)
                .and_then(|job| if job.fallback_titles.is_empty() {
                    None
                } else {
                    Some(job.fallback_titles.remove(0))
                });
            if let Some(fallback) = fallback {
                self.debug(format!("job={job_id} AniList fallback {:?} -> {:?}", title, fallback));
                if let Some(job) = self.jobs.get_mut(&job_id) {
                    job.title = fallback.clone();
                }
                return self.begin_skip_lookup(host, job_id, &fallback, episode);
            }
        }
        if cache && let Some(ids) = ids {
            // Cache both the matched alias and the original GiriGiri title so a
            // later episode does not repeat the same alias-search sequence.
            let vod_name = self.jobs.get(&job_id).map(|job| job.vod_name.clone()).unwrap_or_default();
            self.insert_anilist_cache(format!("{vod_name}\0{title}"), Some(ids));
            self.insert_anilist_cache(format!("{vod_name}\0{primary_title}"), Some(ids));
        } else if cache {
            // A clean, well-formed search with no match is a reusable negative
            // result. Store it only under the primary title, after all aliases
            // have been tried; transient HTTP failures are never cached.
            // A clean empty search may reflect an unindexed alias. Retry on
            // a later episode rather than pinning a miss for the session.
            self.mark_degraded(job_id);
        } else {
            self.mark_degraded(job_id);
        }
        self.start_providers(host, job_id, ids, episode)
    }

    fn insert_anilist_cache(&mut self, title: String, ids: Option<skip::AniListIds>) {
        if !self.ids_cache.contains_key(&title)
            && self.ids_cache.len() >= MAX_ANILIST_CACHE_ENTRIES
        {
            // BTreeMap has no insertion-order eviction; remove a deterministic
            // oldest-by-key entry to keep memory bounded without extra machinery.
            if let Some(key) = self.ids_cache.keys().next().cloned() {
                self.ids_cache.remove(&key);
            }
        }
        self.ids_cache.insert(title, ids);
    }

    /// Launch AniSkip and TheIntroDB in parallel. Either may be unavailable; a job
    /// with zero submissions completes immediately without skip ranges.
    fn start_providers(
        &mut self,
        host: &mut impl Host,
        job_id: u64,
        ids: Option<skip::AniListIds>,
        episode: usize,
    ) -> Vec<HostCommand> {
        let mut lookups = 0usize;
        self.debug(format!("job={job_id} providers ids={ids:?} episode={episode}"));
        if let Some(ids) = ids {
            if let Some(mal_id) = ids.mal_id
                && self.submit_get(
                    host,
                    skip::aniskip_url(mal_id, episode),
                    FetchPurpose::AniSkip { job: job_id },
                )
            {
                lookups += 1;
            }
            if let Some(url) = skip::introdb_url(&ids, episode)
                && self.submit_get(host, url, FetchPurpose::IntroDb { job: job_id })
            {
                lookups += 1;
            }
        }
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return Vec::new();
        };
        job.lookups = lookups;
        if lookups == 0 {
            self.complete_job(job_id)
        } else {
            Vec::new()
        }
    }

    fn submit_get(&mut self, host: &mut impl Host, url: String, purpose: FetchPurpose) -> bool {
        self.debug(format!("provider GET {url}"));
        let task = Task::HttpStart {
            method: "GET".to_string(),
            url,
            headers: vec![("Accept".to_string(), "application/json".to_string())],
            body_handle: None,
            stream_body: false,
            follow_redirects: true,
            timeout_ms: Some(SKIP_TIMEOUT_MS),
            origin_grant: None,
        };
        match host.submit(&task) {
            Ok(op) => {
                self.pending.insert(
                    op,
                    Pending {
                        purpose,
                        body_handle: None,
                        status: 0,
                        body: Vec::new(),
                    },
                );
                true
            }
            Err(_) => false,
        }
    }

    fn finish_lookup(
        &mut self,
        job_id: u64,
        source: SkipSource,
        spans: Vec<skip::SkipSpan>,
    ) -> Vec<HostCommand> {
        let ready = match self.jobs.get_mut(&job_id) {
            Some(job) => {
                match source {
                    SkipSource::AniSkip => job.aniskip = spans,
                    SkipSource::IntroDb => job.introdb = spans,
                }
                job.lookups = job.lookups.saturating_sub(1);
                job.lookups == 0
            }
            None => return Vec::new(),
        };
        if ready {
            self.complete_job(job_id)
        } else {
            Vec::new()
        }
    }

    fn complete_job(&mut self, job_id: u64) -> Vec<HostCommand> {
        let Some(job) = self.jobs.remove(&job_id) else {
            return Vec::new();
        };
        let spans = skip::merge_ranges(job.aniskip.clone(), job.introdb.clone());
        self.debug(format!("complete vod_id={} episode={} aniskip={:?} introdb={:?} merged={:?} degraded={}", job.target.vod_id, job.target.episode_index + 1, job.aniskip, job.introdb, spans, job.degraded));
        // Empty provider results can be temporary or incomplete. Do not pin
        // them for the lifetime of the plugin; later resolves may have data.
        if !job.degraded && !spans.is_empty() {
            self.skip_cache.insert(
                (
                    job.target.vod_id.clone(),
                    job.target.source_index,
                    job.target.episode_index,
                ),
                spans.clone(),
            );
        }
        self.emit_stream(job, spans)
    }

    fn emit_stream(&mut self, job: ResolveJob, spans: Vec<skip::SkipSpan>) -> Vec<HostCommand> {
        let episode = job.target.episode_index + 1;
        let title = format!("{} · 第 {:02} 集", job.vod_name, episode);
        let entry_id = resolve::playlist_entry_id(
            &job.target.vod_id,
            job.target.source_index,
            job.target.episode_index,
        );
        let media = ResolvedMedia {
            stream: StreamSpec {
                source_id: Some("girigiri".to_string()),
                entry_id: Some(entry_id.clone()),
                title: Some(title),
                kind: None,
                is_live: false,
                source: StreamSource::DirectHttp {
                    primary: RemoteResource {
                        url: job.url,
                        headers: Vec::new(),
                        origin_grant: None,
                    },
                    fallback_urls: Vec::new(),
                    identity: None,
                },
                variants: Vec::new(),
                active_variant: None,
                audio_tracks: Vec::new(),
                subtitles: Vec::new(),
            },
            playlist: job.playlist,
            start_position_secs: None,
            chapters: Vec::new(),
            heat: Vec::new(),
            skip: skip::to_skip_ranges(&spans),
        };
        // A new stream invalidates any skip cursor from the previous one. Bind the new
        // data only when the host announces this exact item via `MediaOpened`.
        self.active_skip = None;
        self.pending_skip = if spans.is_empty() {
            None
        } else {
            let expected_uri = if job.via_url {
                None
            } else {
                Some(format!(
                    "iris-plugin://girigiri.player/girigiri/{}",
                    entry_id.replace(':', "%3A")
                ))
            };
            Some(PendingSkip {
                request_id: job.request_id,
                via_url: job.via_url,
                expected_uri,
                spans,
            })
        };
        vec![HostCommand::ResolveStream {
            request_id: job.request_id,
            media: Box::new(media),
        }]
    }

    fn on_media_opened(&mut self, generation: Generation, snapshot: PlaybackSnapshot) {
        if snapshot.kind != Some(MediaKind::Video) {
            self.pending_skip = None;
            self.active_skip = None;
            return;
        }
        if let Some(pending) = self.pending_skip.take() {
            let matches = match (&snapshot.uri, &pending.expected_uri) {
                (Some(uri), Some(expected)) => uri == expected,
                (None, None) => true,
                // A URL-resolved stream plays with a private identity, so the host hides its URI.
                (None, Some(_)) => pending.via_url,
                _ => false,
            };
            if matches {
                self.active_skip = if pending.spans.is_empty() {
                    None
                } else {
                    Some(ActiveSkip {
                        media: generation.media,
                        seek: generation.seek,
                        cursor: skip::SkipCursor::new(pending.spans),
                    })
                };
                return;
            }
        }
        // Some other media opened: never apply stale GiriGiri skip data to it.
        self.active_skip = None;
    }

    fn on_tick(
        &mut self,
        generation: Generation,
        position: f64,
        duration: f64,
        paused: bool,
    ) -> Vec<HostCommand> {
        if paused || self.manual_skip || !self.caps.control_playback || !self.caps.read_state {
            return Vec::new();
        }
        let Some(active) = self.active_skip.as_mut() else {
            return Vec::new();
        };
        if active.media != generation.media {
            return Vec::new();
        }
        if active.seek != generation.seek {
            active.seek = generation.seek;
            active.cursor.reset();
        }
        let Some(decision) = active.cursor.tick(position, duration) else {
            return Vec::new();
        };
        let mut commands = Vec::with_capacity(2);
        commands.push(HostCommand::SeekAbsolute {
            seconds: decision.target_secs,
        });
        if self.caps.notifications {
            commands.push(show_osd(format!("已跳过 {}", decision.label)));
        }
        commands
    }

    fn cancel_request(&mut self, host: &mut impl Host, request_id: Id) {
        let job_ids: Vec<u64> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.request_id == request_id)
            .map(|(id, _)| *id)
            .collect();
        for job_id in &job_ids {
            self.jobs.remove(job_id);
        }
        let ops: Vec<Id> = self
            .pending
            .iter()
            .filter(|(_, pending)| match &pending.purpose {
                FetchPurpose::Detail {
                    request_id: req, ..
                } => *req == request_id,
                FetchPurpose::AniList { job }
                | FetchPurpose::AniSkip { job }
                | FetchPurpose::IntroDb { job } => job_ids.contains(job),
            })
            .map(|(op, _)| *op)
            .collect();
        for op in ops {
            if let Some(job) = self.pending.remove(&op)
                && let Some(handle) = job.body_handle
            {
                host.close(handle);
            }
        }
        if self
            .pending_skip
            .as_ref()
            .is_some_and(|pending| pending.request_id == request_id)
        {
            self.pending_skip = None;
        }
    }

    /// Host events scoped to a window arrive wrapped in `HostEvent::Window`
    /// (`ResolveUrl`, task `Completed`, …); `Command` and `Shutdown` arrive unwrapped.
    pub fn on_event<H: Host>(
        &mut self,
        host: &mut H,
        event: HostEvent<Value>,
    ) -> Result<Vec<HostCommand>, ErrorCode> {
        self.debug_logs.clear();
        let mut commands = self.handle_event(host, event)?;
        commands.append(&mut self.debug_logs);
        Ok(commands)
    }

    fn toolbar(&self) -> HostCommand {
        use iris_plugin_sdk::ui::{set_toolbar, ToolbarButtonBuilder};
        let enabled = !self.manual_skip;
        set_toolbar(vec![
            ToolbarButtonBuilder::new("auto_skip", "OP/ED", "toggle_auto_skip")
                .icon("skip-forward")
                .tooltip(if enabled { "OP/ED 自动跳过：开启，点击关闭" } else { "OP/ED 自动跳过：关闭，点击开启" })
                .active(enabled)
                .accent(enabled)
                .build(),
        ])
    }

    fn handle_event<H: Host>(&mut self, host: &mut H, event: HostEvent<Value>) -> Result<Vec<HostCommand>, ErrorCode> {
        match event {
            HostEvent::Window { body, .. } => self.handle_event(host, *body),
            HostEvent::Init { capabilities, .. } => {
                self.caps = Caps {
                    control_playback: capabilities.contains(&Capability::ControlPlayback),
                    read_state: capabilities.contains(&Capability::ReadState),
                    notifications: capabilities.contains(&Capability::Notifications),
                };
                Ok(vec![self.toolbar()])
            }
            HostEvent::SourceResolve {
                request_id,
                source_id,
                entry_id,
                ..
            } => {
                if source_id != "girigiri" {
                    return Ok(Self::fail(
                        request_id,
                        SourceErrorKind::Config,
                        format!("不支持的 GiriGiri 播放源：{source_id}"),
                    ));
                }
                match resolve::parse_playlist_entry_id(&entry_id) {
                    Some(target) => Ok(self.begin(host, request_id, target, false, false)),
                    None => Ok(Self::fail(
                        request_id,
                        SourceErrorKind::Config,
                        format!("无效的 GiriGiri 剧集条目：{entry_id}"),
                    )),
                }
            }
            HostEvent::ResolveUrl { request_id, url } => match resolve::parse_play_url(&url) {
                Some(target) => Ok(self.begin(host, request_id, target, true, false)),
                None => Ok(Self::fail(
                    request_id,
                    SourceErrorKind::Config,
                    format!(
                        "不是可识别的 GiriGiri 播放页链接：{url}（应形如 https://ani.girigirilove.com/play/<id>?sourceIndex=0&episodeIndex=7）"
                    ),
                )),
            },
            HostEvent::Command { id, .. } | HostEvent::Action { id, .. } if id == "toggle_auto_skip" => {
                self.manual_skip = !self.manual_skip;
                if !self.manual_skip {
                    if let Some(active) = self.active_skip.as_mut() {
                        active.cursor.reset();
                    }
                }
                Ok(vec![self.toolbar(), toast(if self.manual_skip {
                    "OP/ED 自动跳过：关闭（保留时间轴标记，可手动点击跳过）"
                } else {
                    "OP/ED 自动跳过：开启"
                })])
            }
            HostEvent::Command { id, .. } if id == "open" => {
                Ok(self.begin(host, Id(0), resolve::PlayTarget {
                    vod_id: String::new(),
                    source_index: 0,
                    episode_index: 0,
                }, true, true))
            }
            HostEvent::MediaOpened {
                generation,
                snapshot,
            } => {
                self.on_media_opened(generation, snapshot);
                Ok(Vec::new())
            }
            HostEvent::Tick {
                generation,
                position,
                duration,
                paused,
            } => Ok(self.on_tick(generation, position, duration, paused)),
            HostEvent::MediaClosed { .. } | HostEvent::WindowClosed { .. } => {
                self.pending_skip = None;
                self.active_skip = None;
                Ok(Vec::new())
            }
            HostEvent::RequestCancelled { request_id } => {
                self.cancel_request(host, request_id);
                Ok(Vec::new())
            }
            HostEvent::Completed {
                operation_id,
                result,
                ..
            } => {
                let Some(job) = self.pending.get(&operation_id) else {
                    return Ok(Vec::new());
                };
                if job.body_handle.is_some() {
                    return self.on_http_body(host, operation_id, result);
                }
                match completed::<HttpResult>(result) {
                    Ok(HttpResult::Response {
                        stream_handle,
                        status,
                        headers,
                        ..
                    }) => {
                        if status == 429 && matches!(self.pending.get(&operation_id).map(|p| &p.purpose), Some(FetchPurpose::AniList { .. })) {
                            // Retry-After delta-seconds is optional. Do not retry
                            // synchronously or hold up playback while waiting.
                            let delay_ms = headers.iter()
                                .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
                                .and_then(|(_, value)| value.trim().parse::<u64>().ok())
                                .map(|seconds| seconds.saturating_mul(1000).clamp(1000, 86_400_000))
                                .unwrap_or(ANILIST_COOLDOWN_MS);
                            if let Ok(now) = host.clock(true) {
                                let deadline = now.0.saturating_add(delay_ms);
                                self.anilist_cooldown_until = Some(self.anilist_cooldown_until.unwrap_or(0).max(deadline));
                                self.anilist_cooldown = 0;
                                self.debug(format!("AniList rate limited; cooldown={}ms", delay_ms));
                            } else {
                                self.anilist_cooldown = ANILIST_RATE_LIMIT_COOLDOWN;
                                self.debug(format!("AniList rate limited; fallback cooldown={} lookups", self.anilist_cooldown));
                            }
                        }
                        self.on_http_response(host, operation_id, stream_handle, status)
                    },
                    Ok(HttpResult::Upload { stream_handle, .. }) => {
                        host.close(stream_handle);
                        if let Some(job) = self.pending.remove(&operation_id) {
                            Ok(self.on_fetch_failed(
                                host,
                                job.purpose,
                                "提交 GiriGiri 请求失败".to_string(),
                            ))
                        } else {
                            Ok(Vec::new())
                        }
                    }
                    Err(code) => {
                        if let Some(job) = self.pending.remove(&operation_id) {
                            Ok(self.on_fetch_failed(
                                host,
                                job.purpose,
                                format!(
                                    "请求 GiriGiri 接口失败：{code:?}（请确认插件已获授网络权限）"
                                ),
                            ))
                        } else {
                            Ok(Vec::new())
                        }
                    }
                }
            }
            HostEvent::Shutdown => {
                self.pending.clear();
                self.jobs.clear();
                self.ids_cache.clear();
                self.skip_cache.clear();
                self.pending_skip = None;
                self.active_skip = None;
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }
}

iris_plugin_sdk::export_typed_plugin!(GirigiriPlugin, |plugin, event| {
    let mut host = iris_plugin_sdk::client::WasmHost;
    plugin.on_event(&mut host, event)
});

#[cfg(test)]
mod tests {
    use super::*;
    use iris_plugin_sdk::{
        api::v2::{
            Generation, Role,
            task_result::HttpResult,
        },
        serde_json::to_value,
        testing::{MockHost, completed_ok, scoped_event},
    };

    const DETAIL_JSON: &str = r#"{"code":1,"msg":"获取成功","info":{"vod_id":27221,"vod_name":"测试番剧","vod_play_from":"cht$$$chs","vod_play_url":"01$https://akua.girigirilove.com/a/01/playlist.m3u8#02$https://akua.girigirilove.com/a/02/playlist.m3u8#03$https://akua.girigirilove.com/a/03/playlist.m3u8#04$https://akua.girigirilove.com/a/04/playlist.m3u8#05$https://akua.girigirilove.com/a/05/playlist.m3u8#06$https://akua.girigirilove.com/a/06/playlist.m3u8#07$https://akua.girigirilove.com/a/07/playlist.m3u8#08$https://akua.girigirilove.com/a/08/playlist.m3u8#$$$01$https://akua.girigirilove.com/b/01/playlist.m3u8#"}}"#;

    #[test]
    fn mixed_title_fallbacks_include_english_and_chinese() {
        let titles = title_fallbacks("沉默的魔女", "Silent Witch 沉默魔女的秘密");
        assert!(titles.iter().any(|s| s == "Silent Witch"));
        assert!(titles.iter().any(|s| s == "沉默魔女的秘密"));
        assert_eq!(titles.iter().filter(|s| s.as_str() == "Silent Witch").count(), 1);
    }

    #[test]
    fn japanese_slash_alias_is_tried_before_localized_titles() {
        let titles = title_fallbacks(
            "世界最强的魔女，就此开始 / 世界最强魔女，始动世界最强魔女，始动 〜在只有我能看到『攻略网站』的世界自由过活〜 / 世界最強の魔女、始めました ～私だけ『攻略サイト』を見れる世界で自由に生きます～",
            "世界最强魔女，始动",
        );
        assert!(titles.first().is_some_and(|title| title.contains("世界最強の魔女")));
        assert!(titles.iter().any(|title| title == "世界最强魔女"));
        assert!(titles.iter().any(|title| title == "世界最强魔女，始动"));
    }

    const DETAIL_JSON_SKIP: &str = r#"{"code":1,"msg":"获取成功","info":{"vod_id":27221,"vod_name":"测试番剧","vod_sub":"どうも、好きな人に惚れ薬を依頼された魔女です。","vod_play_from":"cht","vod_play_url":"01$https://akua.girigirilove.com/a/01/playlist.m3u8#02$https://akua.girigirilove.com/a/02/playlist.m3u8"}}"#;

    const ANILIST_HIT: &str = r#"{"data":{"Page":{"media":[{"id":207191,"idMal":63409,"episodes":12,"format":"TV","title":{"native":"どうも、好きな人に惚れ薬を依頼された魔女です。","romaji":"Doumo, Suki na Hito ni Horegusuri wo Irai Sareta Majo desu.","english":null}}]}}}"#;

    const ANISKIP_OP_ONLY: &str = r#"{"found":true,"results":[{"interval":{"startTime":248.999,"endTime":337.212},"skipType":"op","skipId":"op","episodeLength":1420.109}]}"#;

    const ANISKIP_BOTH: &str = r#"{"found":true,"results":[{"interval":{"startTime":248.999,"endTime":337.212},"skipType":"op","skipId":"op","episodeLength":1420.109},{"interval":{"startTime":1330.372,"endTime":1419.67},"skipType":"ed","skipId":"ed","episodeLength":1420.109}]}"#;

    const INTRODB_BODY: &str = r#"{"intro":[{"start_ms":247628,"end_ms":337011}],"credits":[{"start_ms":1330057,"end_ms":null}]}"#;

    fn resolve(url: &str) -> HostEvent<Value> {
        HostEvent::ResolveUrl {
            request_id: Id(9),
            url: url.to_string(),
        }
    }

    fn init_with(capabilities: &[Capability]) -> HostEvent<Value> {
        HostEvent::Init {
            protocol: 2,
            abi: 2,
            api_version: "0.0.3".into(),
            host_version: "0.0.43".into(),
            role: Role::Control,
            generation: Generation::default(),
            capabilities: capabilities.iter().copied().collect(),
            snapshot: None,
        }
    }

    /// Answer the current HTTP operation with headers plus one complete body chunk,
    /// returning the commands produced when the body finishes.
    fn drive_response(
        plugin: &mut GirigiriPlugin,
        host: &mut MockHost,
        tasks: &mut Vec<Task>,
        op: Id,
        status: u16,
        body: &str,
    ) -> Vec<HostCommand> {
        let response = HttpResult::Response {
            stream_handle: Id(900),
            status,
            url: "https://example.invalid/".to_string(),
            headers: Vec::new(),
            written: None,
        };
        let cmds = plugin
            .on_event(
                host,
                scoped_event(
                    1,
                    Generation::default(),
                    completed_ok(op, to_value(&response).unwrap()),
                ),
            )
            .unwrap();
        assert!(cmds.is_empty());
        let (read_op, read_task) = host.pop();
        tasks.push(read_task.clone());
        assert!(matches!(read_task, Task::HttpRead { handle, .. } if handle == Id(900)));
        let blob = host.blob(body.as_bytes()).unwrap();
        let read = ReadResult {
            eof: true,
            text: Some(true),
            blob,
        };
        plugin
            .on_event(
                host,
                scoped_event(
                    1,
                    Generation::default(),
                    completed_ok(read_op, to_value(&read).unwrap()),
                ),
            )
            .unwrap()
    }

    /// Drive the AniList search with no matching entry so the skip lookup ends
    /// immediately; returns the final commands (normally the `ResolveStream`).
    fn finish_without_skip(
        plugin: &mut GirigiriPlugin,
        host: &mut MockHost,
        tasks: &mut Vec<Task>,
        detail_op: Id,
        detail_body: &str,
    ) -> Vec<HostCommand> {
        let cmds = drive_response(plugin, host, tasks, detail_op, 200, detail_body);
        if !cmds.is_empty() {
            return cmds;
        }
        let (al_op, al_task) = host.pop();
        tasks.push(al_task.clone());
        match &al_task {
            Task::HttpStart {
                url,
                method,
                body_handle,
                ..
            } => {
                assert_eq!(method, "POST");
                assert_eq!(url, ANILIST_ENDPOINT);
                assert!(body_handle.is_some());
                assert!(host.blobs.is_empty(), "request body blob must be closed after submit");
            }
            other => panic!("unexpected AniList task: {other:?}"),
        }
        drive_response(
            plugin,
            host,
            tasks,
            al_op,
            200,
            r#"{"data":{"Page":{"media":[]}}}"#,
        )
    }

    /// Drive a full resolve through AniSkip (both OP and ED) with TheIntroDB also
    /// answering, returning the final commands.
    fn finish_with_skip(
        plugin: &mut GirigiriPlugin,
        host: &mut MockHost,
        tasks: &mut Vec<Task>,
        detail_op: Id,
        detail_body: &str,
    ) -> Vec<HostCommand> {
        let cmds = drive_response(plugin, host, tasks, detail_op, 200, detail_body);
        assert!(cmds.is_empty());
        let (al_op, al_task) = host.pop();
        tasks.push(al_task.clone());
        assert!(matches!(&al_task, Task::HttpStart { url, method, .. } if method == "POST" && url == ANILIST_ENDPOINT));
        let cmds = drive_response(plugin, host, tasks, al_op, 200, ANILIST_HIT);
        assert!(cmds.is_empty(), "must wait for skip providers");
        let (ani_op, ani_task) = host.pop();
        let (intro_op, intro_task) = host.pop();
        tasks.push(ani_task.clone());
        tasks.push(intro_task.clone());
        assert!(matches!(&ani_task, Task::HttpStart { url, method, .. } if method == "GET" && url.starts_with("https://api.aniskip.com/v2/skip-times/63409/1?")));
        assert!(matches!(&intro_task, Task::HttpStart { url, method, .. } if method == "GET" && url == "https://api.theintrodb.org/v4/media?mal_id=63409&episode=1"));
        let cmds = drive_response(plugin, host, tasks, intro_op, 200, INTRODB_BODY);
        assert!(cmds.is_empty());
        drive_response(plugin, host, tasks, ani_op, 200, ANISKIP_BOTH)
    }

    /// Drive the plugin through a full HTTP round trip (detail → AniList), returning the
    /// commands produced once the body finishes. This mirrors the real host:
    /// HttpStart → Completed(Response) → HttpRead → Completed(ReadResult) → ResolveStream.
    fn resolve_with_body(url: &str, body: &str) -> (Vec<HostCommand>, Vec<Task>) {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let mut tasks = Vec::new();
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(1, Generation::default(), resolve(url)),
            )
            .unwrap();
        assert!(cmds.is_empty(), "no synchronous answer expected");
        let (start_op, start_task) = host.pop();
        tasks.push(start_task.clone());
        match &start_task {
            Task::HttpStart { url, method, .. } => {
                assert_eq!(method, "GET");
                assert!(url.starts_with(DETAIL_ENDPOINT), "{url}");
            }
            other => panic!("unexpected task: {other:?}"),
        }
        let cmds = finish_without_skip(&mut plugin, &mut host, &mut tasks, start_op, body);
        (cmds, tasks)
    }

    #[test]
    fn resolves_the_user_example_to_episode_8_of_source_0() {
        let (cmds, tasks) = resolve_with_body(
            "https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=7",
            DETAIL_JSON,
        );
        assert_eq!(tasks.len(), 4);
        match cmds.as_slice() {
            [HostCommand::ResolveStream { request_id, media }] => {
                assert_eq!(*request_id, Id(9), "must answer the host's request id");
                let title = media.stream.title.as_deref().unwrap();
                assert!(title.contains("第 08 集"), "{title}");
                match &media.stream.source {
                    StreamSource::DirectHttp { primary, .. } => assert_eq!(
                        primary.url,
                        "https://akua.girigirilove.com/a/08/playlist.m3u8"
                    ),
                    other => panic!("unexpected source: {other:?}"),
                }
                assert_eq!(media.playlist.len(), 8);
                assert_eq!(media.playlist[7].entry_id, "27221:0:7");
                assert_eq!(media.playlist[7].title, "08");
                assert!(media.skip.is_empty(), "empty AniList match must add no skip ranges");
            }
            other => panic!("expected a single ResolveStream, got {other:?}"),
        }
    }

    #[test]
    fn resolves_second_source_from_the_same_payload() {
        let (cmds, _) = resolve_with_body(
            "https://ani.girigirilove.com/play/27221?sourceIndex=1&episodeIndex=0",
            DETAIL_JSON,
        );
        match cmds.as_slice() {
            [HostCommand::ResolveStream { media, .. }] => {
                match &media.stream.source {
                    StreamSource::DirectHttp { primary, .. } => assert_eq!(
                        primary.url,
                        "https://akua.girigirilove.com/b/01/playlist.m3u8"
                    ),
                    other => panic!("unexpected source: {other:?}"),
                }
            }
            other => panic!("expected ResolveStream, got {other:?}"),
        }
    }

    #[test]
    fn out_of_range_episode_is_a_source_error_not_a_stream() {
        let (cmds, _) = resolve_with_body(
            "https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=99",
            DETAIL_JSON,
        );
        match cmds.as_slice() {
            [HostCommand::SourceError { request_id, message, .. }] => {
                assert_eq!(*request_id, Id(9));
                assert!(message.contains("超出范围"), "{message}");
            }
            other => panic!("expected SourceError, got {other:?}"),
        }
    }

    #[test]
    fn api_failure_maps_to_source_error() {
        let (cmds, _) = resolve_with_body(
            "https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=0",
            r#"{"code":0,"msg":"数据不存在"}"#,
        );
        match cmds.as_slice() {
            [HostCommand::SourceError { request_id, message, .. }] => {
                assert_eq!(*request_id, Id(9));
                assert!(message.contains("数据不存在"), "{message}");
            }
            other => panic!("expected SourceError, got {other:?}"),
        }
    }

    #[test]
    fn fetches_skip_times_from_aniskip_with_theintrodb_ed_fallback() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let mut tasks = Vec::new();
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    resolve("https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=0"),
                ),
            )
            .unwrap();
        let (detail_op, _) = host.pop();
        // Detail body → AniList search.
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, detail_op, 200, DETAIL_JSON_SKIP);
        assert!(cmds.is_empty());
        let (al_op, al_task) = host.pop();
        tasks.push(al_task.clone());
        assert!(matches!(&al_task, Task::HttpStart { url, method, body_handle: Some(_), .. } if method == "POST" && url == ANILIST_ENDPOINT));
        // AniList hit → AniSkip and TheIntroDB are requested in parallel.
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, al_op, 200, ANILIST_HIT);
        assert!(cmds.is_empty());
        let (ani_op, ani_task) = host.pop();
        let (intro_op, intro_task) = host.pop();
        assert!(matches!(&ani_task, Task::HttpStart { url, method, .. } if method == "GET" && url.starts_with("https://api.aniskip.com/v2/skip-times/63409/1?")));
        assert!(matches!(&intro_task, Task::HttpStart { url, method, .. } if method == "GET" && url == "https://api.theintrodb.org/v4/media?mal_id=63409&episode=1"));
        // TheIntroDB answers first: no stream yet while AniSkip is pending.
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, intro_op, 200, INTRODB_BODY);
        assert!(cmds.is_empty());
        // AniSkip supplies OP only, so ED comes from TheIntroDB's open-ended credits.
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, ani_op, 200, ANISKIP_OP_ONLY);
        match cmds.as_slice() {
            [HostCommand::ResolveStream { request_id, media }] => {
                assert_eq!(*request_id, Id(9));
                assert_eq!(media.skip.len(), 2);
                assert_eq!(media.skip[0].label, "OP");
                assert_eq!((media.skip[0].start_ms.0, media.skip[0].end_ms.0), (248_999, 337_212));
                assert_eq!(media.skip[1].label, "ED");
                assert_eq!(
                    (media.skip[1].start_ms.0, media.skip[1].end_ms.0),
                    (1_330_057, super::skip::OPEN_END_MS)
                );
            }
            other => panic!("expected ResolveStream, got {other:?}"),
        }
    }

    #[test]
    fn skip_lookup_failure_still_resolves_the_stream() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let mut tasks = Vec::new();
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    resolve("https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=0"),
                ),
            )
            .unwrap();
        let (detail_op, _) = host.pop();
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, detail_op, 200, DETAIL_JSON_SKIP);
        assert!(cmds.is_empty());
        let (al_op, _) = host.pop();
        // AniList HTTP error → fall back to no skip ranges and emit ResolveStream.
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, al_op, 500, "error");
        match cmds.as_slice() {
            [HostCommand::ResolveStream { request_id, media }] => {
                assert_eq!(*request_id, Id(9));
                assert!(media.skip.is_empty());
                assert!(plugin.pending.is_empty());
                assert!(plugin.jobs.is_empty());
            }
            other => panic!("expected ResolveStream, got {other:?}"),
        }
    }

    #[test]
    fn anilist_cache_stores_hits_and_clean_misses_with_a_hard_limit() {
        let mut plugin = GirigiriPlugin::default();
        let ids = skip::AniListIds { anilist_id: Some(123), mal_id: Some(456) };
        plugin.insert_anilist_cache("known hit".into(), Some(ids));
        plugin.insert_anilist_cache("known miss".into(), None);
        assert_eq!(plugin.ids_cache.get("known hit"), Some(&Some(ids)));
        assert_eq!(plugin.ids_cache.get("known miss"), Some(&None));

        for index in 0..(MAX_ANILIST_CACHE_ENTRIES + 8) {
            plugin.insert_anilist_cache(format!("title-{index:03}"), None);
        }
        assert!(plugin.ids_cache.len() <= MAX_ANILIST_CACHE_ENTRIES);
    }

    #[test]
    fn anilist_429_activates_a_bounded_lookup_cooldown_without_failing_playback() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let mut tasks = Vec::new();
        plugin.on_event(
            &mut host,
            scoped_event(1, Generation::default(), resolve(
                "https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=0"
            )),
        ).unwrap();
        let (detail_op, _) = host.pop();
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, detail_op, 200, DETAIL_JSON_SKIP);
        assert!(cmds.is_empty());
        let (al_op, _) = host.pop();
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, al_op, 429, "rate limited");
        assert!(matches!(cmds.as_slice(), [HostCommand::ResolveStream { media, .. }] if media.skip.is_empty()));
        assert!(plugin.anilist_cooldown_until.is_some() || plugin.anilist_cooldown == ANILIST_RATE_LIMIT_COOLDOWN);
        assert!(plugin.pending.is_empty());
        assert!(plugin.jobs.is_empty());
    }

    #[test]
    fn opened_stream_auto_skips_each_range_once_and_never_while_paused() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let mut tasks = Vec::new();
        // Grant auto-skip capabilities before any playback event.
        plugin
            .on_event(
                &mut host,
                init_with(&[
                    Capability::ControlPlayback,
                    Capability::ReadState,
                    Capability::Notifications,
                ]),
            )
            .unwrap();
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    resolve("https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=0"),
                ),
            )
            .unwrap();
        let (detail_op, _) = host.pop();
        let cmds = finish_with_skip(&mut plugin, &mut host, &mut tasks, detail_op, DETAIL_JSON_SKIP);
        assert!(matches!(cmds.as_slice(), [HostCommand::ResolveStream { .. }]));
        assert!(plugin.pending_skip.is_some());

        let generation = Generation {
            media: Id(7),
            seek: Id(0),
            context: Id(0),
        };
        let mut snapshot = PlaybackSnapshot::default();
        snapshot.kind = Some(MediaKind::Video);
        // ResolveUrl playback uses a private identity, so the host hides the URI.
        snapshot.uri = None;
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::MediaOpened {
                        generation,
                        snapshot,
                    },
                ),
            )
            .unwrap();
        assert!(plugin.active_skip.is_some());

        // Paused ticks never seek.
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::Tick {
                        generation,
                        position: 250.0,
                        duration: 1420.0,
                        paused: true,
                    },
                ),
            )
            .unwrap();
        assert!(cmds.is_empty());

        // Inside OP → seek to the end of OP and show OSD.
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::Tick {
                        generation,
                        position: 260.0,
                        duration: 1420.0,
                        paused: false,
                    },
                ),
            )
            .unwrap();
        assert_eq!(cmds.len(), 2);
        match &cmds[0] {
            HostCommand::SeekAbsolute { seconds } => assert!((*seconds - 337.212).abs() < 1e-6),
            other => panic!("expected SeekAbsolute, got {other:?}"),
        }
        assert!(matches!(&cmds[1], HostCommand::ShowOsd { message } if message.contains("OP")));

        // The same range is skipped only once (rewatching the OP is not interrupted).
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::Tick {
                        generation,
                        position: 260.0,
                        duration: 1420.0,
                        paused: false,
                    },
                ),
            )
            .unwrap();
        assert!(cmds.is_empty());

        // Inside ED (AniSkip gives an explicit end, 1419.67) → seek there.
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::Tick {
                        generation,
                        position: 1_340.0,
                        duration: 1420.0,
                        paused: false,
                    },
                ),
            )
            .unwrap();
        assert!(matches!(
            cmds.as_slice(),
            [HostCommand::SeekAbsolute { seconds }, HostCommand::ShowOsd { .. }]
                if (*seconds - 1419.67).abs() < 1e-6
        ));
    }

    #[test]
    fn without_control_playback_skip_markers_remain_but_ticks_never_seek() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let mut tasks = Vec::new();
        // Only ReadState: timeline markers come from ResolvedMedia.skip, but auto-seek is off.
        plugin.on_event(&mut host, init_with(&[Capability::ReadState])).unwrap();
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    resolve("https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=0"),
                ),
            )
            .unwrap();
        let (detail_op, _) = host.pop();
        let cmds = finish_with_skip(&mut plugin, &mut host, &mut tasks, detail_op, DETAIL_JSON_SKIP);
        match cmds.as_slice() {
            [HostCommand::ResolveStream { media, .. }] => assert_eq!(media.skip.len(), 2),
            other => panic!("expected ResolveStream, got {other:?}"),
        }
        let generation = Generation {
            media: Id(7),
            seek: Id(0),
            context: Id(0),
        };
        let mut snapshot = PlaybackSnapshot::default();
        snapshot.kind = Some(MediaKind::Video);
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::MediaOpened {
                        generation,
                        snapshot,
                    },
                ),
            )
            .unwrap();
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::Tick {
                        generation,
                        position: 260.0,
                        duration: 1420.0,
                        paused: false,
                    },
                ),
            )
            .unwrap();
        assert!(cmds.is_empty());
    }

    #[test]
    fn binds_pending_skip_only_to_the_expected_playlist_entry() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        plugin.caps = Caps {
            control_playback: true,
            read_state: true,
            notifications: false,
        };
        let generation = Generation {
            media: Id(3),
            ..Generation::default()
        };
        let spans = vec![skip::SkipSpan {
            kind: skip::SkipType::Op,
            start_ms: 60_000,
            end_ms: 120_000,
        }];
        let pending = || PendingSkip {
            request_id: Id(9),
            via_url: false,
            expected_uri: Some("iris-plugin://girigiri.player/girigiri/27221%3A0%3A7".into()),
            spans: spans.clone(),
        };

        // Another episode opening must not inherit the skip cursor.
        plugin.pending_skip = Some(pending());
        let mut snapshot = PlaybackSnapshot::default();
        snapshot.kind = Some(MediaKind::Video);
        snapshot.uri = Some("iris-plugin://girigiri.player/girigiri/27221%3A0%3A8".into());
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::MediaOpened {
                        generation,
                        snapshot: snapshot.clone(),
                    },
                ),
            )
            .unwrap();
        assert!(plugin.active_skip.is_none());
        assert!(plugin.pending_skip.is_none());

        // The expected episode binds and seeks on Tick.
        plugin.pending_skip = Some(pending());
        snapshot.uri = Some("iris-plugin://girigiri.player/girigiri/27221%3A0%3A7".into());
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::MediaOpened {
                        generation,
                        snapshot,
                    },
                ),
            )
            .unwrap();
        assert!(plugin.active_skip.is_some());
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    generation,
                    HostEvent::Tick {
                        generation,
                        position: 61.0,
                        duration: 1420.0,
                        paused: false,
                    },
                ),
            )
            .unwrap();
        // Notifications were not granted, so only the seek is emitted.
        assert!(matches!(
            cmds.as_slice(),
            [HostCommand::SeekAbsolute { seconds }] if (*seconds - 120.0).abs() < 1e-6
        ));
    }

    #[test]
    fn open_command_only_toasts_and_submits_nothing() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        // Command events are delivered unwrapped.
        let cmds = plugin
            .on_event(
                &mut host,
                HostEvent::Command {
                    id: "open".into(),
                    snapshot: None,
                },
            )
            .unwrap();
        match cmds.as_slice() {
            [HostCommand::ShowToast { message }] => assert!(message.contains("Ctrl+U"), "{message}"),
            other => panic!("expected one toast, got {other:?}"),
        }
        assert!(host.pop_task().is_none());
    }

    #[test]
    fn source_resolve_fetches_the_episode_encoded_in_playlist_entry_id() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    HostEvent::SourceResolve {
                        request_id: Id(9),
                        source_id: "girigiri".into(),
                        folder_id: None,
                        entry_id: "27221:1:7".into(),
                        variant: None,
                    },
                ),
            )
            .unwrap();
        assert!(cmds.is_empty());
        let (_, task) = host.pop();
        match task {
            Task::HttpStart { url, method, .. } => {
                assert_eq!(method, "GET");
                assert_eq!(url, format!("{DETAIL_ENDPOINT}?vod_id=27221"));
            }
            other => panic!("expected HttpStart, got {other:?}"),
        }
    }

    #[test]
    fn non_gi_play_link_is_rejected_synchronously() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let cmds = plugin
            .on_event(
                &mut host,
                HostEvent::ResolveUrl {
                    request_id: Id(9),
                    url: "https://ani.girigirilove.com/detail/27221".into(),
                },
            )
            .unwrap();
        assert!(matches!(cmds.as_slice(), [HostCommand::SourceError { .. }]));
        assert!(host.pop_task().is_none());
    }

    #[test]
    fn cancel_drops_the_pending_request_and_closes_the_body_handle() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    resolve("https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=7"),
                ),
            )
            .unwrap();
        let (start_op, _) = host.pop();
        let response = HttpResult::Response {
            stream_handle: Id(50),
            status: 200,
            url: DETAIL_ENDPOINT.to_string(),
            headers: Vec::new(),
            written: None,
        };
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    completed_ok(start_op, to_value(&response).unwrap()),
                ),
            )
            .unwrap();
        let (_, _) = host.pop();
        let cmds = plugin
            .on_event(
                &mut host,
                HostEvent::RequestCancelled { request_id: Id(9) },
            )
            .unwrap();
        assert!(cmds.is_empty());
        assert!(host.closed.contains(&Id(50)), "body handle should be closed on cancel");
        assert!(plugin.pending.is_empty());
    }

    #[test]
    fn cancel_during_skip_lookup_clears_jobs_and_emits_nothing() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        let mut tasks = Vec::new();
        plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    resolve("https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=0"),
                ),
            )
            .unwrap();
        let (detail_op, _) = host.pop();
        let cmds = drive_response(&mut plugin, &mut host, &mut tasks, detail_op, 200, DETAIL_JSON_SKIP);
        assert!(cmds.is_empty());
        let (al_op, _) = host.pop();
        assert!(!plugin.pending.is_empty());
        let cmds = plugin
            .on_event(&mut host, HostEvent::RequestCancelled { request_id: Id(9) })
            .unwrap();
        assert!(cmds.is_empty());
        assert!(plugin.pending.is_empty());
        assert!(plugin.jobs.is_empty());
        // A late completion for the cancelled operation is ignored.
        let cmds = plugin
            .on_event(&mut host, completed_ok(al_op, to_value(&HttpResult::Response {
                stream_handle: Id(901),
                status: 200,
                url: ANILIST_ENDPOINT.to_string(),
                headers: Vec::new(),
                written: None,
            }).unwrap()))
            .unwrap();
        assert!(cmds.is_empty());
    }
    #[test]
    fn multilingual_aliases_are_separate_and_deduplicated() {
        let titles = super::title_fallbacks(
            "Bastard!! Heavy Metal, Dark Fantasy,BASTARD！！暗黑破坏神 BASTARD!! ―暗黒の破壊神―",
            "BASTARD！！暗黑破坏神",
        );
        assert_eq!(titles[0], "Bastard!! Heavy Metal, Dark Fantasy");
        assert_eq!(titles[1], "Bastard!! Heavy Metal");
        assert_eq!(titles[2], "Dark Fantasy");
        assert_eq!(titles.last().unwrap(), "BASTARD！！暗黑破坏神");
        assert!(super::title_fallbacks("Title", "Title").is_empty());
    }

    #[test]
    fn toolbar_action_toggles_auto_skip() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        for expected_manual in [true, false] {
            let cmds = plugin.on_event(&mut host, HostEvent::Action {
                id: "toggle_auto_skip".into(),
                value: None,
                snapshot: None,
            }).unwrap();
            assert_eq!(plugin.manual_skip, expected_manual);
            assert!(matches!(&cmds[0], HostCommand::SetToolbar { buttons }
                if buttons.len() == 1 && buttons[0].active == !expected_manual
                    && buttons[0].accent == !expected_manual));
        }
    }

    #[test]
    fn toggle_preserves_markers_and_rearms_after_seek() {
        let mut plugin = GirigiriPlugin::default();
        let mut host = MockHost::default();
        plugin.caps = Caps { control_playback: true, read_state: true, notifications: false };
        let generation = Generation { media: Id(7), ..Generation::default() };
        plugin.active_skip = Some(ActiveSkip {
            media: generation.media,
            seek: generation.seek,
            cursor: skip::SkipCursor::new(vec![skip::SkipSpan {
                kind: skip::SkipType::Op, start_ms: 60_000, end_ms: 120_000,
            }]),
        });
        plugin.on_event(&mut host, HostEvent::Command {
            id: "toggle_auto_skip".into(), snapshot: None,
        }).unwrap();
        assert!(plugin.manual_skip);
        assert!(plugin.on_tick(generation, 65.0, 1000.0, false).is_empty());
        assert!(plugin.active_skip.is_some());
        plugin.on_event(&mut host, HostEvent::Command {
            id: "toggle_auto_skip".into(), snapshot: None,
        }).unwrap();
        assert!(!plugin.manual_skip);
        assert!(matches!(plugin.on_tick(generation, 65.0, 1000.0, false).as_slice(),
            [HostCommand::SeekAbsolute { seconds }] if *seconds == 120.0));
        assert!(plugin.on_tick(generation, 66.0, 1000.0, false).is_empty());
        let mut seeked = generation;
        seeked.seek = Id(1);
        assert!(matches!(plugin.on_tick(seeked, 70.0, 1000.0, false).as_slice(),
            [HostCommand::SeekAbsolute { seconds }] if *seconds == 120.0));
    }

}
