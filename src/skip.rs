//! Pure OP/ED skip helpers: AniList id lookup, AniSkip / TheIntroDB parsing,
//! range merging and the per-playback auto-skip cursor. No host calls here.

use iris_plugin_sdk::{
    api::v2::{WireU64, enhance::SkipRange},
    serde_json::Value,
};

/// Iris rejects `SkipRange.end_ms` beyond seven days. Open-ended credits
/// (TheIntroDB sends `end_ms: null`) use this limit and are clamped to the
/// real media duration at playback time.
pub const OPEN_END_MS: u64 = 7 * 24 * 60 * 60 * 1000;

const MAX_SKIP_RANGES: usize = 64;
const ANISKIP_URL_PREFIX: &str = "https://api.aniskip.com/v2/skip-times/";
const INTRODB_URL_PREFIX: &str = "https://api.theintrodb.org/v4/media?";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipType {
    Op,
    Ed,
}

impl SkipType {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Op => "OP",
            Self::Ed => "ED",
        }
    }
}

/// One non-overlapping skip interval. `start_ms`/`end_ms` are milliseconds
/// from the start of the episode; `OPEN_END_MS` means "until media end".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkipSpan {
    pub kind: SkipType,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Anime ids resolved from a title search. Either id can be missing on AniList.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AniListIds {
    pub anilist_id: Option<u64>,
    pub mal_id: Option<u64>,
}

/// GraphQL request body for AniList's public search endpoint.
pub fn anilist_query_body(search: &str) -> Value {
    iris_plugin_sdk::serde_json::json!({
        "query": "query ($search: String) { Page(perPage: 5) { media(search: $search, type: ANIME) { id idMal episodes format title { native romaji english } synonyms } } }",
        "variables": { "search": search }
    })
}

/// AniSkip's public skip-times endpoint (episode is 1-based).
pub fn aniskip_url(mal_id: u64, episode: usize) -> String {
    format!(
        "{ANISKIP_URL_PREFIX}{mal_id}/{episode}?types=op&types=ed&types=mixed-op&types=mixed-ed&episodeLength=0"
    )
}

/// TheIntroDB v4 media endpoint. Prefers MAL id, then AniList id.
pub fn introdb_url(ids: &AniListIds, episode: usize) -> Option<String> {
    if let Some(mal_id) = ids.mal_id {
        Some(format!(
            "{INTRODB_URL_PREFIX}mal_id={mal_id}&episode={episode}"
        ))
    } else {
        ids.anilist_id.map(|anilist_id| {
            format!("{INTRODB_URL_PREFIX}anilist_id={anilist_id}&episode={episode}")
        })
    }
}

/// Pick an AniList entry only when its title has a sufficiently strong
/// relation to the query. Short substring matches are rejected to avoid
/// confusing similarly named shows or season entries.
pub fn pick_anilist_ids(body: &Value, query: &str, episode: usize) -> Option<AniListIds> {
    pick_anilist_ids_with_hint(body, query, episode, "")
}

/// Only explicit season labels are used as hints; an unnumbered title is
/// never assumed to mean season one.
fn season_hint(text: &str) -> Option<u32> {
    let s = text.to_lowercase();
    let chars: Vec<char> = s.chars().collect();
    for i in 0..chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            let mut end = i;
            while end < chars.len() && chars[end].is_ascii_digit() { end += 1; }
            let before: String = chars[..start].iter().collect();
            let after: String = chars[end..].iter().collect();
            let b = before.trim_end();
            let a = after.trim_start();
            if b.ends_with("第") && (a.starts_with('季') || a.starts_with('期') || a.starts_with('部'))
                || b.ends_with("season") || b.ends_with("第")
                || a.starts_with("nd season") || a.starts_with("rd season")
                || a.starts_with("st season") || a.starts_with("th season")
            {
                if let Ok(n) = chars[start..end].iter().collect::<String>().parse::<u32>()
                    && (1..=99).contains(&n) { return Some(n); }
            }
        }
    }
    for (label, n) in [("第二季",2),("第三季",3),("第四季",4),("第五季",5),
        ("第一季",1),("第二期",2),("第三期",3),("第四期",4)] {
        if s.contains(label) { return Some(n); }
    }
    None
}

pub fn pick_anilist_ids_with_hint(body: &Value, query: &str, episode: usize, hint: &str) -> Option<AniListIds> {
    let media = body
        .get("data")?
        .get("Page")?
        .get("media")?
        .as_array()?;
    let query_norm = normalize_title(query);
    if query_norm.is_empty() || episode == 0 {
        return None;
    }

    let mut best: Option<(i32, AniListIds)> = None;
    let mut ambiguous = false;
    for item in media {
        let Some(anilist_id) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let mal_id = item.get("idMal").and_then(Value::as_u64).filter(|&id| id > 0);
        let mut title_score = 0i32;

        if let Some(title) = item.get("title") {
            for key in ["native", "romaji", "english"] {
                if let Some(text) = title.get(key).and_then(Value::as_str) {
                    title_score = title_score.max(title_match_score(&query_norm, &normalize_title(text)));
                }
            }
        }
        if let Some(synonyms) = item.get("synonyms").and_then(Value::as_array) {
            for synonym in synonyms.iter().filter_map(Value::as_str) {
                title_score = title_score.max(title_match_score(&query_norm, &normalize_title(synonym)));
            }
        }
        if title_score == 0 {
            continue;
        }

        let mut score = title_score;
        // The site may put the season only in its localized title while
        // several AniList entries share the same native search title.
        // Prefer an explicitly matching season, never a guessed season.
        if let Some(wanted) = season_hint(hint) {
            let candidate_season = item.get("title").and_then(|titles| {
                ["native", "romaji", "english"].iter()
                    .filter_map(|key| titles.get(*key).and_then(Value::as_str))
                    .find_map(season_hint)
            });
            if let Some(actual) = candidate_season {
                if actual != wanted { continue; }
                score += 100;
            }
        }
        if mal_id.is_some() { score += 20; } else { score -= 5; }
        if let Some(episodes) = item.get("episodes").and_then(Value::as_u64) {
            if episodes >= episode as u64 { score += 10; } else { score -= 30; }
        }
        if let Some(format) = item.get("format").and_then(Value::as_str)
            && matches!(format, "TV" | "TV_SHORT" | "OVA" | "ONA")
        {
            score += 5;
        }

        let ids = AniListIds { anilist_id: Some(anilist_id), mal_id };
        match best {
            None => {
                best = Some((score, ids));
                ambiguous = false;
            }
            Some((best_score, _)) if score > best_score => {
                best = Some((score, ids));
                ambiguous = false;
            }
            Some((best_score, best_ids)) if score == best_score && best_ids != ids => {
                ambiguous = true;
            }
            _ => {}
        }
    }
    if ambiguous { None } else { best.map(|(_, ids)| ids) }
}

/// Exact title/synonym matches are preferred. Also accept a sufficiently
/// distinctive query when it is the beginning of an official title: AniList
/// often returns "Silent Witch: ..." for the commonly used title "Silent Witch".
/// Other partial matches still need to represent most of the shorter title.
fn title_match_score(query: &str, candidate: &str) -> i32 {
    if query.is_empty() || candidate.is_empty() {
        return 0;
    }
    if query == candidate {
        return 120;
    }

    // Prefix matching is one-way and uses Unicode character counts rather
    // than UTF-8 byte lengths, so the threshold behaves consistently across
    // Latin, kana and CJK titles.
    let query_len = query.chars().count();
    let candidate_len = candidate.chars().count();
    if query_len >= 8 && candidate.starts_with(query) {
        return 80;
    }

    // Keep non-prefix containment conservative: the shorter normalized title
    // must account for at least 65% of the longer one.
    let shorter = query_len.min(candidate_len);
    let longer = query_len.max(candidate_len);
    if shorter >= 8
        && shorter * 100 >= longer * 65
        && (query.contains(candidate) || candidate.contains(query))
    {
        return 60;
    }
    0
}

/// Case- and punctuation-insensitive title comparison key.
fn normalize_title(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Parse an AniSkip v2 response. Unknown skip types (recap, …) are ignored.
pub fn extract_aniskip_ranges(body: &Value) -> Vec<SkipSpan> {
    let Some(results) = body.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in results {
        let kind = match item.get("skipType").and_then(Value::as_str) {
            Some("op" | "mixed-op") => SkipType::Op,
            Some("ed" | "mixed-ed") => SkipType::Ed,
            _ => continue,
        };
        let Some(interval) = item.get("interval") else {
            continue;
        };
        let Some(start_ms) = interval.get("startTime").and_then(Value::as_f64).and_then(secs_to_ms) else {
            continue;
        };
        let Some(end_ms) = interval.get("endTime").and_then(Value::as_f64).and_then(secs_to_ms) else {
            continue;
        };
        if let Some(span) = validated_span(kind, start_ms, end_ms) {
            out.push(span);
        }
    }
    out
}

/// Parse a TheIntroDB v4 `/media` response: only `intro` (OP) and `credits`
/// (ED) are used. `credits[].end_ms == null` means "until the media ends".
pub fn extract_introdb_ranges(body: &Value) -> Vec<SkipSpan> {
    let mut out = Vec::new();
    for (key, kind, allow_open) in [("intro", SkipType::Op, false), ("credits", SkipType::Ed, true)] {
        let Some(items) = body.get(key).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            // TheIntroDB v4 uses null to mean that an intro starts at the
            // beginning of the media. Credits may also have a null end (handled below).
            let start_ms = match item.get("start_ms") {
                Some(Value::Null) | None if kind == SkipType::Op => 0,
                Some(value) => match value.as_u64() {
                    Some(value) => value,
                    None => continue,
                },
                None => continue,
            };
            let end_ms = match item.get("end_ms") {
                Some(value) if value.is_u64() => value.as_u64().unwrap_or(0),
                None | Some(Value::Null) if allow_open => OPEN_END_MS,
                _ => continue,
            };
            if let Some(span) = validated_span(kind, start_ms, end_ms) {
                out.push(span);
            }
        }
    }
    out
}

fn secs_to_ms(seconds: f64) -> Option<u64> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    let ms = (seconds * 1000.0).round();
    if !ms.is_finite() || ms < 0.0 || ms > OPEN_END_MS as f64 {
        return None;
    }
    Some(ms as u64)
}

fn validated_span(kind: SkipType, start_ms: u64, end_ms: u64) -> Option<SkipSpan> {
    let end_ms = end_ms.min(OPEN_END_MS);
    if start_ms >= OPEN_END_MS || end_ms <= start_ms {
        return None;
    }
    // Real OP/ED blocks are several seconds; tiny noisy entries are ignored.
    if end_ms - start_ms < 1000 {
        return None;
    }
    Some(SkipSpan {
        kind,
        start_ms,
        end_ms,
    })
}

/// Merge both providers with "AniSkip first, TheIntroDB fallback" **per type**:
/// if AniSkip has OP, TheIntroDB intros are ignored; if AniSkip lacks ED,
/// TheIntroDB credits fill it in. The result is sorted, non-overlapping and
/// bounded to what Iris accepts for `ResolvedMedia.skip`.
pub fn merge_ranges(aniskip: Vec<SkipSpan>, introdb: Vec<SkipSpan>) -> Vec<SkipSpan> {
    let pick = |kind: SkipType| -> Vec<SkipSpan> {
        let primary: Vec<SkipSpan> = aniskip
            .iter()
            .filter(|span| span.kind == kind)
            .copied()
            .collect();
        if !primary.is_empty() {
            primary
        } else {
            introdb
                .iter()
                .filter(|span| span.kind == kind)
                .copied()
                .collect()
        }
    };
    let mut spans = pick(SkipType::Op);
    spans.extend(pick(SkipType::Ed));
    normalize_ranges(spans)
}

fn normalize_ranges(mut spans: Vec<SkipSpan>) -> Vec<SkipSpan> {
    let mut valid = Vec::new();
    for span in spans.drain(..) {
        if let Some(span) = validated_span(span.kind, span.start_ms, span.end_ms) {
            valid.push(span);
        }
    }
    valid.sort_by_key(|span| (span.start_ms, span.end_ms));
    let mut out: Vec<SkipSpan> = Vec::new();
    for mut span in valid {
        if let Some(previous) = out.last() {
            if span.start_ms < previous.end_ms {
                if span.end_ms <= previous.end_ms {
                    continue;
                }
                span.start_ms = previous.end_ms;
            }
        }
        if span.start_ms < span.end_ms {
            if out.len() >= MAX_SKIP_RANGES {
                break;
            }
            out.push(span);
        }
    }
    out
}

/// Convert spans into the Iris wire type for `ResolvedMedia.skip`.
pub fn to_skip_ranges(spans: &[SkipSpan]) -> Vec<SkipRange> {
    spans
        .iter()
        .map(|span| SkipRange {
            start_ms: WireU64(span.start_ms),
            end_ms: WireU64(span.end_ms),
            label: span.kind.label().to_string(),
        })
        .collect()
}

/// What the host should do for one `Tick`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkipDecision {
    pub target_secs: f64,
    pub label: &'static str,
}

/// Per-playback auto-skip cursor. Each range is skipped at most once, so a
/// user who later seeks back to rewatch the OP/ED is not pushed out again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkipCursor {
    ranges: Vec<SkipSpan>,
    done: Vec<bool>,
}

impl SkipCursor {
    pub fn new(ranges: Vec<SkipSpan>) -> Self {
        let done = vec![false; ranges.len()];
        Self { ranges, done }
    }

    /// Rearm after a seek so a user can enter a skipped interval again.
    pub fn reset(&mut self) {
        self.done.fill(false);
    }

    pub fn tick(&mut self, position: f64, duration: f64) -> Option<SkipDecision> {
        if self.ranges.is_empty()
            || !position.is_finite()
            || position < 0.0
            || !duration.is_finite()
            || duration <= 0.0
        {
            return None;
        }
        for index in 0..self.ranges.len() {
            if self.done[index] {
                continue;
            }
            let span = self.ranges[index];
            let start = span.start_ms as f64 / 1000.0;
            let open_end = span.end_ms >= OPEN_END_MS;
            let end = if open_end {
                duration
            } else {
                (span.end_ms as f64 / 1000.0).min(duration)
            };
            if start >= duration || end <= start {
                self.done[index] = true;
                continue;
            }
            if position >= end {
                self.done[index] = true;
                continue;
            }
            if position >= start {
                self.done[index] = true;
                if end > position {
                    return Some(SkipDecision {
                        target_secs: end,
                        label: span.kind.label(),
                    });
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iris_plugin_sdk::serde_json::json;

    #[test]
    fn explicit_season_hint_disambiguates_shared_titles() {
        let body = json!({"data":{"Page":{"media":[
            {"id":1,"idMal":11,"episodes":12,"format":"TV","title":{"native":"同名作品","english":"Example Season 1"}},
            {"id":2,"idMal":22,"episodes":12,"format":"TV","title":{"native":"同名作品","english":"Example Season 2"}}
        ]}}});
        assert!(pick_anilist_ids(&body, "同名作品", 1).is_none());
        assert_eq!(pick_anilist_ids_with_hint(&body, "同名作品", 1, "同名作品第二季").unwrap().mal_id, Some(22));
        assert_eq!(pick_anilist_ids_with_hint(&body, "同名作品", 1, "同名作品第一季").unwrap().mal_id, Some(11));
    }

    const ANISKIP_OP_ONLY: &str = r#"{"found":true,"results":[{"interval":{"startTime":248.999,"endTime":337.212},"skipType":"op","skipId":"op","episodeLength":1420.109}]}"#;
    const ANISKIP_BOTH: &str = r#"{"found":true,"results":[{"interval":{"startTime":248.999,"endTime":337.212},"skipType":"op","skipId":"op","episodeLength":1420.109},{"interval":{"startTime":1330.372,"endTime":1419.67},"skipType":"ed","skipId":"ed","episodeLength":1420.109}]}"#;
    const INTRODB: &str = r#"{"tvdb_id":81797,"type":"tv","season":1,"episode":1,"intro":[{"start_ms":8883,"end_ms":114386}],"recap":[{"start_ms":0,"end_ms":0}],"credits":[{"start_ms":1375572,"end_ms":null}],"preview":[{"start_ms":1459000,"end_ms":1500000}]}"#;

    fn parse(raw: &str) -> Value {
        iris_plugin_sdk::serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn rejects_short_substring_matches_and_ambiguous_equal_candidates() {
        let short = json!({"data":{"Page":{"media":[
            {"id":1,"idMal":2,"episodes":12,"format":"TV",
             "title":{"native":"世界最强魔女始动","romaji":null,"english":null},"synonyms":[]}
        ]}}});
        assert!(pick_anilist_ids(&short, "始动", 1).is_none());

        let ambiguous = json!({"data":{"Page":{"media":[
            {"id":10,"idMal":100,"episodes":12,"format":"TV",
             "title":{"native":"同名作品","romaji":null,"english":null},"synonyms":[]},
            {"id":11,"idMal":101,"episodes":12,"format":"TV",
             "title":{"native":"同名作品","romaji":null,"english":null},"synonyms":[]}
        ]}}});
        assert!(pick_anilist_ids(&ambiguous, "同名作品", 1).is_none());
    }

    #[test]
    fn title_matching_uses_conservative_general_prefix_rules() {
        // A sufficiently long normalized query may match the beginning of a
        // longer official title.
        assert_eq!(title_match_score("alphaarchive", "alphaarchiveextendededition"), 80);

        // Short prefixes and reverse-prefix matches are not distinctive enough.
        assert_eq!(title_match_score("archive", "archiveextendededition"), 0);
        assert_eq!(title_match_score("extendededition", "edition"), 0);
        assert_eq!(title_match_score("alphaarchiveextendededition", "alphaarchive"), 0);

        // Exact matches remain strongest; non-prefix containment keeps its
        // separate 65% length requirement.
        assert_eq!(title_match_score("alphaarchive", "alphaarchive"), 120);
        assert_eq!(title_match_score("longseriesname", "seriesname"), 60);
        assert_eq!(title_match_score("seriesname", "unrelatedtitle"), 0);
    }

    #[test]
    fn accepts_exact_localized_anilist_synonym_but_rejects_unrelated_results() {
        let item = json!({"id":148109,"idMal":51706,"episodes":12,"format":"TV",
            "title":{"native":"勇者が死んだ！","romaji":"Yuusha ga Shinda!","english":"The Legendary Hero is Dead!"},"synonyms":["勇者死了！"]});
        let body = json!({"data":{"Page":{"media":[item.clone()]}}});
        assert_eq!(pick_anilist_ids(&body, "勇者死了！", 7),
            Some(AniListIds { anilist_id: Some(148109), mal_id: Some(51706) }));
        assert!(pick_anilist_ids(&body, "完全无关的动画", 7).is_none());
    }

    #[test]
    fn extracts_aniskip_op_and_ed_ranges() {
        let spans = extract_aniskip_ranges(&parse(ANISKIP_BOTH));
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].kind, SkipType::Op);
        assert_eq!((spans[0].start_ms, spans[0].end_ms), (248_999, 337_212));
        assert_eq!(spans[1].kind, SkipType::Ed);
        assert_eq!((spans[1].start_ms, spans[1].end_ms), (1_330_372, 1_419_670));

        let unknown = json!({"results":[{"interval":{"startTime":1.0,"endTime":20.0},"skipType":"recap"}]});
        assert!(extract_aniskip_ranges(&unknown).is_empty());
        assert!(extract_aniskip_ranges(&json!({"found":false,"results":[]})).is_empty());
    }

    #[test]
    fn treats_null_intro_start_as_the_beginning_of_the_media() {
        let body = json!({"intro":[{"start_ms":null,"end_ms":90_000}]});
        let spans = extract_introdb_ranges(&body);
        assert_eq!(spans.len(), 1);
        assert_eq!((spans[0].start_ms, spans[0].end_ms), (0, 90_000));
    }

    #[test]
    fn extracts_intro_and_open_ended_credits_from_theintrodb() {
        let spans = extract_introdb_ranges(&parse(INTRODB));
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].kind, SkipType::Op);
        assert_eq!((spans[0].start_ms, spans[0].end_ms), (8_883, 114_386));
        assert_eq!(spans[1].kind, SkipType::Ed);
        assert_eq!((spans[1].start_ms, spans[1].end_ms), (1_375_572, OPEN_END_MS));
    }

    #[test]
    fn merges_per_type_preferring_aniskip_and_falling_back_to_theintrodb() {
        let aniskip = extract_aniskip_ranges(&parse(ANISKIP_OP_ONLY));
        let introdb = extract_introdb_ranges(&parse(INTRODB));
        let merged = merge_ranges(aniskip.clone(), introdb.clone());
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].kind, SkipType::Op);
        assert_eq!((merged[0].start_ms, merged[0].end_ms), (248_999, 337_212));
        assert_eq!(merged[1].kind, SkipType::Ed);
        assert_eq!((merged[1].start_ms, merged[1].end_ms), (1_375_572, OPEN_END_MS));

        // When AniSkip already has both types, TheIntroDB is ignored.
        let both = extract_aniskip_ranges(&parse(ANISKIP_BOTH));
        let merged = merge_ranges(both, introdb);
        assert_eq!(merged.len(), 2);
        assert_eq!((merged[1].start_ms, merged[1].end_ms), (1_330_372, 1_419_670));
    }

    #[test]
    fn normalizes_overlaps_and_limits() {
        let merged = merge_ranges(
            vec![
                SkipSpan { kind: SkipType::Op, start_ms: 1_000, end_ms: 90_000 },
                SkipSpan { kind: SkipType::Ed, start_ms: 80_000, end_ms: 120_000 },
            ],
            Vec::new(),
        );
        assert_eq!(merged.len(), 2);
        assert_eq!((merged[0].start_ms, merged[0].end_ms), (1_000, 90_000));
        assert_eq!((merged[1].start_ms, merged[1].end_ms), (90_000, 120_000));

        let mut many = Vec::new();
        for i in 0..100u64 {
            many.push(SkipSpan { kind: SkipType::Op, start_ms: i * 10_000, end_ms: i * 10_000 + 5_000 });
        }
        let merged = merge_ranges(many, Vec::new());
        assert_eq!(merged.len(), MAX_SKIP_RANGES);
        for pair in merged.windows(2) {
            assert!(pair[0].end_ms <= pair[1].start_ms);
        }
    }

    #[test]
    fn converts_to_wire_skip_ranges() {
        let spans = vec![
            SkipSpan { kind: SkipType::Op, start_ms: 248_999, end_ms: 337_212 },
            SkipSpan { kind: SkipType::Ed, start_ms: 1_330_372, end_ms: OPEN_END_MS },
        ];
        let ranges = to_skip_ranges(&spans);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].start_ms.0, 248_999);
        assert_eq!(ranges[0].end_ms.0, 337_212);
        assert_eq!(ranges[0].label, "OP");
        assert_eq!(ranges[1].end_ms.0, OPEN_END_MS);
        assert_eq!(ranges[1].label, "ED");
    }

    #[test]
    fn picks_exact_anilist_entry_over_spinoffs_and_rejects_unrelated_titles() {
        let body = json!({"data":{"Page":{"media":[
            {"id":171099,"idMal":null,"episodes":1,"format":"MOVIE","title":{"native":"ぼっち・ざ・ろっく！ Re:Re:","romaji":"Bocchi the Rock! Re:Re:","english":"BOCCHI THE ROCK! Recap Part 2"}},
            {"id":130003,"idMal":47917,"episodes":12,"format":"TV","title":{"native":"ぼっち・ざ・ろっく！","romaji":"Bocchi the Rock!","english":"BOCCHI THE ROCK!"}},
            {"id":186712,"idMal":61006,"episodes":null,"format":"TV","title":{"native":"ぼっち・ざ・ろっく！ 2期","romaji":"Bocchi the Rock! 2nd Season","english":null}}
        ]}}});
        let ids = pick_anilist_ids(&body, "ぼっち・ざ・ろっく！", 1).unwrap();
        assert_eq!(ids.anilist_id, Some(130_003));
        assert_eq!(ids.mal_id, Some(47_917));
        // Romaji / English queries also work.
        assert_eq!(pick_anilist_ids(&body, "Bocchi the Rock!", 1).unwrap().mal_id, Some(47_917));

        let unrelated = json!({"data":{"Page":{"media":[
            {"id":1,"idMal":2,"episodes":12,"format":"TV","title":{"native":"Other","romaji":"Other","english":null}}
        ]}}});
        assert!(pick_anilist_ids(&unrelated, "ぼっち・ざ・ろっく！", 1).is_none());
        assert!(pick_anilist_ids(&json!({"errors":[{"message":"Not Found"}]}), "x", 1).is_none());
    }

    #[test]
    fn builds_provider_urls() {
        let ids = AniListIds { anilist_id: Some(207_191), mal_id: Some(63_409) };
        assert_eq!(introdb_url(&ids, 3).as_deref(), Some("https://api.theintrodb.org/v4/media?mal_id=63409&episode=3"));
        let only_anilist = AniListIds { anilist_id: Some(207_191), mal_id: None };
        assert_eq!(introdb_url(&only_anilist, 1).as_deref(), Some("https://api.theintrodb.org/v4/media?anilist_id=207191&episode=1"));
        assert_eq!(introdb_url(&AniListIds::default(), 1), None);
        let url = aniskip_url(63_409, 2);
        assert!(url.starts_with("https://api.aniskip.com/v2/skip-times/63409/2?"));
        assert!(url.contains("types=op") && url.contains("types=ed"));
        assert!(!url.contains("types%5B%5D"));
    }

    #[test]
    fn cursor_skips_each_range_once_and_clamps_open_end_to_duration() {
        let mut cursor = SkipCursor::new(vec![
            SkipSpan { kind: SkipType::Op, start_ms: 60_000, end_ms: 120_000 },
            SkipSpan { kind: SkipType::Ed, start_ms: 1_300_000, end_ms: OPEN_END_MS },
        ]);
        assert_eq!(cursor.tick(10.0, 1420.0), None);
        let decision = cursor.tick(61.0, 1420.0).unwrap();
        assert_eq!(decision.label, "OP");
        assert!((decision.target_secs - 120.0).abs() < 1e-9);
        assert_eq!(cursor.tick(61.0, 1420.0), None, "OP must only be skipped once");
        assert_eq!(cursor.tick(1_301.0, 1420.0).unwrap().target_secs, 1420.0);
        assert_eq!(cursor.tick(1_301.0, 1420.0), None);
        assert_eq!(cursor.tick(1_301.0, 0.0), None);

        // A known end is clamped to the real duration and an already finished
        // range is never skipped later.
        let mut cursor = SkipCursor::new(vec![SkipSpan {
            kind: SkipType::Op,
            start_ms: 60_000,
            end_ms: 120_000,
        }]);
        assert_eq!(cursor.tick(130.0, 100.0), None);
        assert_eq!(cursor.tick(61.0, 100.0), None);
        let mut cursor = SkipCursor::new(vec![SkipSpan {
            kind: SkipType::Op,
            start_ms: 60_000,
            end_ms: 120_000,
        }]);
        assert_eq!(cursor.tick(61.0, 100.0).unwrap().target_secs, 100.0);
    }
}
