//! Pure parsing helpers: GiriGiri play-page URL → (vodId, sourceIndex, episodeIndex)
//! and detail-API JSON → real m3u8 URL. No host calls, fully unit-testable.

use iris_plugin_sdk::serde_json::Value;

/// A parsed GiriGiri play page such as
/// `https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=7`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayTarget {
    /// VOD id from `/play/<id>`.
    pub vod_id: String,
    /// 0-based index into `vod_play_from` / `vod_play_url`.
    pub source_index: usize,
    /// 0-based episode index inside the source; `0` means the first episode.
    pub episode_index: usize,
}

/// Parse a GiriGiri play page URL. Query values are 0-based; missing ones default to 0
/// (matching the site's own search validator). Query ordering does not matter.
pub fn parse_play_url(input: &str) -> Option<PlayTarget> {
    let url = input.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, path_and_more) = rest.split_once('/')?;
    let host = host.to_ascii_lowercase();
    if host != "ani.girigirilove.com" && !host.ends_with(".girigirilove.com") {
        return None;
    }
    let (path, query) = match path_and_more.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_more, None),
    };
    let path = path.split('#').next().unwrap_or("");
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    if segments.next()? != "play" {
        return None;
    }
    let raw_id = segments.next()?;
    if raw_id.is_empty() || !raw_id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut source_index = 0usize;
    let mut episode_index = 0usize;
    if let Some(query) = query {
        for pair in query.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            match k {
                "sourceIndex" => source_index = v.parse().ok()?,
                "episodeIndex" => episode_index = v.parse().ok()?,
                _ => {}
            }
        }
    }
    Some(PlayTarget {
        vod_id: raw_id.to_string(),
        source_index,
        episode_index,
    })
}

/// Extract the real m3u8 URL from the `Vod/get_detail` response.
///
/// * `vod_play_url` is a `$$$`-separated list of sources; each source is `#`-separated
///   episodes; each episode is `"<label>$<url>"` (an optional trailing `#` is ignored).
/// * `vod_play_from` names the sources (`cht`, `chs`, …) and is only used for fallbacks.
pub fn extract_stream_url(
    info: &Value,
    source_index: usize,
    episode_index: usize,
) -> Result<String, String> {
    let from = info
        .get("vod_play_from")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw = info
        .get("vod_play_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "接口返回缺少 vod_play_url（站点可能改版了）".to_string())?;
    let sources: Vec<&str> = raw.split("$$$").collect();
    let source = sources.get(source_index).copied().ok_or_else(|| {
        format!(
            "播放源下标 sourceIndex={source_index} 超出范围（该番剧共 {} 个源）",
            sources.len()
        )
    })?;
    let episodes: Vec<&str> = source.split('#').filter(|e| !e.is_empty()).collect();
    if episodes.is_empty() {
        return Err(format!("播放源 {source_index} 没有可播放的剧集"));
    }
    let episode = episodes.get(episode_index).copied().ok_or_else(|| {
        let name = source_name(from, source_index);
        format!(
            "第 {source_index} 源（{name}）只有 {} 集，episodeIndex={episode_index} 超出范围",
            episodes.len()
        )
    })?;
    let url = episode.rsplit('$').next().unwrap_or("").trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!("第 {episode_index} 集不是有效播放地址：{episode}"));
    }
    // The site only lets `*.girigirilove.com` streams through; the host also needs that host
    // declared in the manifest, so fail with a clear message instead of an opaque playback error.
    if !url.contains(".girigirilove.com/") {
        return Err(format!(
            "播放地址不在 girigirilove.com 域名下，插件网络声明未覆盖：{url}"
        ));
    }
    Ok(url.to_string())
}

/// Best-effort source display name, e.g. `cht`, used in error messages only.
pub fn source_name(from: &str, source_index: usize) -> String {
    from.split("$$$")
        .nth(source_index)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("未知")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_example_link() {
        let t = parse_play_url(
            "https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=7",
        )
        .unwrap();
        assert_eq!(t.vod_id, "27221");
        assert_eq!(t.source_index, 0);
        assert_eq!(t.episode_index, 7);
    }

    #[test]
    fn parses_query_in_any_order_and_defaults_to_zero() {
        let t = parse_play_url(
            "https://ani.girigirilove.com/play/27221?episodeIndex=11&sourceIndex=1",
        )
        .unwrap();
        assert_eq!((t.source_index, t.episode_index), (1, 11));

        let t = parse_play_url("https://ani.girigirilove.com/play/123/").unwrap();
        assert_eq!((t.vod_id.as_str(), t.source_index, t.episode_index), ("123", 0, 0));
    }

    #[test]
    fn rejects_unrelated_urls() {
        assert!(parse_play_url("https://example.com/play/27221").is_none());
        assert!(parse_play_url("https://ani.girigirilove.com/detail/27221").is_none());
        assert!(parse_play_url("https://ani.girigirilove.com/play/abc").is_none());
        assert!(parse_play_url("ftp://ani.girigirilove.com/play/1").is_none());
        assert!(parse_play_url("not a url").is_none());
    }

    fn detail() -> Value {
        iris_plugin_sdk::serde_json::json!({
            "vod_id": 27221,
            "vod_play_from": "cht$$$chs",
            "vod_play_url": "01$https://akua.girigirilove.com/a/01/playlist.m3u8#02$https://akua.girigirilove.com/a/02/playlist.m3u8#$$$01$https://akua.girigirilove.com/b/01/playlist.m3u8#"
        })
    }

    #[test]
    fn extracts_the_real_stream_for_the_requested_episode() {
        let url = extract_stream_url(&detail(), 0, 1).unwrap();
        assert_eq!(url, "https://akua.girigirilove.com/a/02/playlist.m3u8");
        let url = extract_stream_url(&detail(), 1, 0).unwrap();
        assert_eq!(url, "https://akua.girigirilove.com/b/01/playlist.m3u8");
    }

    #[test]
    fn reports_out_of_range_episode_with_source_name() {
        let err = extract_stream_url(&detail(), 0, 7).unwrap_err();
        assert!(err.contains("cht"), "{err}");
        assert!(err.contains("2 集"), "{err}");
        assert!(extract_stream_url(&detail(), 5, 0).is_err());
    }

    #[test]
    fn rejects_non_site_streams_and_missing_fields() {
        let bad = iris_plugin_sdk::serde_json::json!({
            "vod_play_from": "cht",
            "vod_play_url": "01$https://evil.example.com/a.m3u8",
        });
        assert!(extract_stream_url(&bad, 0, 0).is_err());
        assert!(extract_stream_url(&iris_plugin_sdk::serde_json::json!({}), 0, 0).is_err());
    }
}
