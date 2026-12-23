//! Iris plugin `girigiri.player`.
//!
//! Turns a GiriGiri anime play-page link into a real HLS stream and hands it to Iris:
//!   1. The host matches the link against `url_patterns` below and sends `HostEvent::ResolveUrl`.
//!   2. The plugin asks GiriGiri's own `Vod/get_detail` endpoint for the VOD, then reads the
//!      requested source (`sourceIndex`) and episode (`episodeIndex`, 0-based) from it.
//!   3. The resolved m3u8 URL is answered with `HostCommand::ResolveStream`, so Iris plays it
//!      with its bundled mpv.
//!
//! The host only accepts a `ResolveStream` answer against the `request_id` it issued with a
//! `ResolveUrl` request, so links are opened through Iris's own URL entry (`Ctrl+U` on Windows).

mod resolve;

use iris_plugin_sdk::{
    api::{
        SourceErrorKind,
        v2::{
            ErrorCode, HostCommand, HostEvent, Id,
            source::ResolvedMedia,
            stream::{RemoteResource, StreamSource, StreamSpec},
            task::Task,
            task_result::{HttpResult, ReadResult},
        },
    },
    client::{Host, completed},
    serde_json::Value,
    source::source_error,
    ui::toast,
};
use std::collections::BTreeMap;

/// Public detail API used by the GiriGiri web player itself.
const DETAIL_ENDPOINT: &str = "https://m3u8.girigirilove.com/api.php/vod/get_detail";
/// Sent with API calls so requests look like the website's own front end.
const REFERER: &str = "https://ani.girigirilove.com/";
/// Guard against an unexpectedly huge API response; details are a few KiB in practice.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Max simultaneous outstanding resolutions; one user opens one link at a time.
const MAX_PENDING: usize = 4;

/// A URL resolution in flight.
struct Pending {
    request_id: Id,
    target: resolve::PlayTarget,
    /// HTTP handle of the response body while it is being drained.
    body_handle: Option<Id>,
    status: u16,
    body: Vec<u8>,
}

#[derive(Default)]
pub struct GirigiriPlugin {
    pending: BTreeMap<Id, Pending>,
}

impl GirigiriPlugin {
    fn begin(
        &mut self,
        host: &mut impl Host,
        request_id: Id,
        target: resolve::PlayTarget,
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
                        request_id,
                        target,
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
                Ok(Self::fail(
                    job.request_id,
                    SourceErrorKind::Network,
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
                return Ok(Self::fail(
                    job.request_id,
                    SourceErrorKind::Network,
                    format!("读取 GiriGiri 接口响应失败：{code:?}"),
                ));
            }
        };
        let chunk = host.take_blob(read.blob)?;
        if job.body.len() + chunk.len() > MAX_BODY_BYTES {
            let Some(job) = self.pending.remove(&op) else {
                return Ok(Vec::new());
            };
            if let Some(handle) = job.body_handle {
                host.close(handle);
            }
            return Ok(Self::fail(
                job.request_id,
                SourceErrorKind::Network,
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
                    return Ok(Self::fail(
                        job.request_id,
                        SourceErrorKind::Network,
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
        if job.status != 200 {
            return Ok(Self::fail(
                job.request_id,
                SourceErrorKind::Network,
                format!("GiriGiri 接口返回 HTTP {}", job.status),
            ));
        }
        let text = String::from_utf8_lossy(&job.body);
        let parsed: Value = match iris_plugin_sdk::serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                return Ok(Self::fail(
                    job.request_id,
                    SourceErrorKind::Network,
                    "GiriGiri 接口返回的不是有效 JSON（站点可能改版或当前网络被拦截）".to_string(),
                ));
            }
        };
        if parsed.get("code").and_then(Value::as_i64) != Some(1) {
            let msg = parsed
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("接口返回失败");
            return Ok(Self::fail(
                job.request_id,
                SourceErrorKind::NotFound,
                format!("解析失败（vod_id={}）：{msg}", job.target.vod_id),
            ));
        }
        let info = parsed.get("info").unwrap_or(&Value::Null);
        match resolve::extract_stream_url(info, job.target.source_index, job.target.episode_index) {
            Ok(url) => {
                let vod_name = info
                    .get("vod_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("GiriGiri");
                let episode = job.target.episode_index + 1;
                let title = format!("{vod_name} · 第 {episode:02} 集");
                let media = ResolvedMedia {
                    stream: StreamSpec {
                        source_id: Some("girigiri".to_string()),
                        entry_id: Some(resolve::playlist_entry_id(
                            &job.target.vod_id,
                            job.target.source_index,
                            job.target.episode_index,
                        )),
                        title: Some(title),
                        kind: None,
                        is_live: false,
                        source: StreamSource::DirectHttp {
                            primary: RemoteResource {
                                url,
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
                    playlist: resolve::extract_playlist_entries(
                        info,
                        job.target.source_index,
                        &job.target.vod_id,
                    ),
                    start_position_secs: None,
                    chapters: Vec::new(),
                    heat: Vec::new(),
                    skip: Vec::new(),
                };
                Ok(vec![HostCommand::ResolveStream {
                    request_id: job.request_id,
                    media: Box::new(media),
                }])
            }
            Err(message) => {
                let kind = if message.contains("超出范围") || message.contains("没有可播放") {
                    SourceErrorKind::NotFound
                } else {
                    SourceErrorKind::Config
                };
                Ok(Self::fail(job.request_id, kind, message))
            }
        }
    }

    /// Host events scoped to a window arrive wrapped in `HostEvent::Window`
    /// (`ResolveUrl`, task `Completed`, …); `Command` and `Shutdown` arrive unwrapped.
    pub fn on_event<H: Host>(
        &mut self,
        host: &mut H,
        event: HostEvent<Value>,
    ) -> Result<Vec<HostCommand>, ErrorCode> {
        match event {
            HostEvent::Window { body, .. } => self.on_event(host, *body),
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
                    Some(target) => Ok(self.begin(host, request_id, target, false)),
                    None => Ok(Self::fail(
                        request_id,
                        SourceErrorKind::Config,
                        format!("无效的 GiriGiri 剧集条目：{entry_id}"),
                    )),
                }
            }
            HostEvent::ResolveUrl { request_id, url } => match resolve::parse_play_url(&url) {
                Some(target) => Ok(self.begin(host, request_id, target, false)),
                None => Ok(Self::fail(
                    request_id,
                    SourceErrorKind::Config,
                    format!(
                        "不是可识别的 GiriGiri 播放页链接：{url}（应形如 https://ani.girigirilove.com/play/<id>?sourceIndex=0&episodeIndex=7）"
                    ),
                )),
            },
            HostEvent::Command { id, .. } if id == "open" => {
                Ok(self.begin(host, Id(0), resolve::PlayTarget {
                    vod_id: String::new(),
                    source_index: 0,
                    episode_index: 0,
                }, true))
            }
            HostEvent::RequestCancelled { request_id } => {
                if let Some((op, _)) = self
                    .pending
                    .iter()
                    .find(|(_, pending)| pending.request_id == request_id)
                {
                    let op = *op;
                    if let Some(job) = self.pending.remove(&op) {
                        if let Some(handle) = job.body_handle {
                            host.close(handle);
                        }
                    }
                }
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
                        ..
                    }) => self.on_http_response(host, operation_id, stream_handle, status),
                    Ok(HttpResult::Upload { stream_handle, .. }) => {
                        host.close(stream_handle);
                        if let Some(job) = self.pending.remove(&operation_id) {
                            Ok(Self::fail(
                                job.request_id,
                                SourceErrorKind::Network,
                                "提交 GiriGiri 请求失败".to_string(),
                            ))
                        } else {
                            Ok(Vec::new())
                        }
                    }
                    Err(code) => {
                        if let Some(job) = self.pending.remove(&operation_id) {
                            Ok(Self::fail(
                                job.request_id,
                                SourceErrorKind::Network,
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
            Generation,
            task_result::HttpResult,
        },
        serde_json::to_value,
        testing::{MockHost, completed_ok, scoped_event},
    };

    const DETAIL_JSON: &str = r#"{"code":1,"msg":"获取成功","info":{"vod_id":27221,"vod_name":"测试番剧","vod_play_from":"cht$$$chs","vod_play_url":"01$https://akua.girigirilove.com/a/01/playlist.m3u8#02$https://akua.girigirilove.com/a/02/playlist.m3u8#03$https://akua.girigirilove.com/a/03/playlist.m3u8#04$https://akua.girigirilove.com/a/04/playlist.m3u8#05$https://akua.girigirilove.com/a/05/playlist.m3u8#06$https://akua.girigirilove.com/a/06/playlist.m3u8#07$https://akua.girigirilove.com/a/07/playlist.m3u8#08$https://akua.girigirilove.com/a/08/playlist.m3u8#$$$01$https://akua.girigirilove.com/b/01/playlist.m3u8#"}}"#;

    fn resolve(url: &str) -> HostEvent<Value> {
        HostEvent::ResolveUrl {
            request_id: Id(9),
            url: url.to_string(),
        }
    }

    /// Drive the plugin through a full HTTP round trip, returning the commands produced
    /// when the body finishes. This mirrors the real host: HttpStart → Completed(Response)
    /// → HttpRead → Completed(ReadResult) → ResolveStream.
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
        let response = HttpResult::Response {
            stream_handle: Id(50),
            status: 200,
            url: DETAIL_ENDPOINT.to_string(),
            headers: Vec::new(),
            written: None,
        };
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    completed_ok(start_op, to_value(&response).unwrap()),
                ),
            )
            .unwrap();
        assert!(cmds.is_empty());
        let (read_op, read_task) = host.pop();
        tasks.push(read_task.clone());
        assert!(matches!(read_task, Task::HttpRead { handle, .. } if handle == Id(50)));
        let blob = host.blob(body.as_bytes()).unwrap();
        let read = ReadResult {
            eof: true,
            text: Some(true),
            blob,
        };
        let cmds = plugin
            .on_event(
                &mut host,
                scoped_event(
                    1,
                    Generation::default(),
                    completed_ok(read_op, to_value(&read).unwrap()),
                ),
            )
            .unwrap();
        assert!(host.closed.contains(&Id(50)), "response body handle must be closed");
        (cmds, tasks)
    }

    #[test]
    fn resolves_the_user_example_to_episode_8_of_source_0() {
        let (cmds, tasks) = resolve_with_body(
            "https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=7",
            DETAIL_JSON,
        );
        assert_eq!(tasks.len(), 2);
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
}



