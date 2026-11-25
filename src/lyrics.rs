//! Synced lyrics from LRCLIB (https://lrclib.net), cached on disk per track.
//! Only the knob shows them; nothing here is stored in the repo.

use crate::lrc::{self, Lrc};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub enum Found {
    Synced(Lrc),
    /// LRCLIB answered, but has no synced lyrics for this track (cached too)
    None,
}

pub struct MelodiaSheet {
    pub path: PathBuf,
    pub lyrics: Lrc,
}

/// The cache is keyed by service IDs. Match TTML metadata against the Windows session.
pub fn melodia_cached(dir: &Path, key: &TrackKey) -> Result<MelodiaSheet, String> {
    const MAX_SHEET: u64 = 512 * 1024;
    let entries = std::fs::read_dir(dir).map_err(|e| format!("cache unavailable ({e})"))?;
    let mut reason = SheetMiss::NoTtml;
    let mut best: Option<(usize, MelodiaSheet)> = None;
    let title = normalize_metadata(&key.title);
    let artist = normalize_metadata(&key.artist);
    for entry in entries {
        let Ok(entry) = entry else { reason = reason.max(SheetMiss::Unreadable); continue };
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ttml")) {
            continue;
        }
        let mut text = String::new();
        let parsed = (|| {
            if !entry.file_type().map_err(|_| SheetMiss::Unreadable)?.is_file() {
                return Err(SheetMiss::NoTtml);
            }
            std::fs::File::open(&path).map_err(|_| SheetMiss::Unreadable)?
                .take(MAX_SHEET + 1).read_to_string(&mut text).map_err(|_| SheetMiss::Unreadable)?;
            if text.len() as u64 > MAX_SHEET { return Err(SheetMiss::Unreadable); }
            parse_melodia(&text, &title, &artist, key.dur_s)
        })();
        match parsed {
            Ok(lyrics) => {
                let count = lyrics.translations.iter().flatten().count();
                if best.as_ref().is_none_or(|(n, old)| count > *n || (count == *n && path < old.path)) {
                    best = Some((count, MelodiaSheet { path, lyrics }));
                }
            }
            Err(miss) => reason = reason.max(miss),
        }
    }
    best.map(|(_, sheet)| sheet).ok_or_else(|| reason.describe().into())
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SheetMiss { NoTtml, Unreadable, InvalidXml, Title, Artist, NoTimedLines, Duration }

impl SheetMiss {
    fn describe(self) -> &'static str {
        match self {
            Self::NoTtml => "cache has no TTML files",
            Self::Unreadable => "TTML files unreadable or too large",
            Self::InvalidXml => "invalid TTML XML",
            Self::Title => "no TTML title matches",
            Self::Artist => "TTML title matches but artist credits differ",
            Self::NoTimedLines => "matching TTML has no timed originals",
            Self::Duration => "matching TTML extends past the track duration",
        }
    }
}

fn normalize_metadata(value: &str) -> String {
    icu_normalizer::ComposingNormalizer::new_nfkc().normalize(value)
        .replace('〜', "~").to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn role<'a>(node: roxmltree::Node<'a, '_>) -> Option<&'a str> {
    node.attributes().find(|attr| attr.name() == "role").map(|attr| attr.value())
}

fn parse_melodia(text: &str, title: &str, artist: &str, dur_s: u32) -> Result<Lrc, SheetMiss> {
    let doc = roxmltree::Document::parse(text).map_err(|_| SheetMiss::InvalidXml)?;
    let metadata = |name| doc.descendants().filter_map(move |n| {
        (n.has_tag_name("meta") && n.attribute("key") == Some(name))
            .then(|| n.attribute("value")).flatten()
            .map(normalize_metadata).filter(|value| !value.is_empty())
    });
    if !metadata("musicName").any(|name| name == title) { return Err(SheetMiss::Title); }
    if !matches_melodia_artists(metadata("artists").collect(), artist) { return Err(SheetMiss::Artist); }
    let mut lines = Vec::new();
    for p in doc.descendants().filter(|n| n.has_tag_name("p")) {
        let Some(ms) = p.attribute("begin").and_then(ttml_stamp) else { continue };
        let text: String = p.descendants().filter(|n| {
            n.is_text() && !n.ancestors().take_while(|a| *a != p).any(|a| {
                matches!(role(a), Some("x-bg" | "x-translation" | "x-roman" | "x-romanization"))
            })
        }).filter_map(|n| n.text()).collect();
        let text = text.trim();
        if !text.is_empty() {
            let translated: Vec<_> = p.descendants().filter(|n| {
                role(*n) == Some("x-translation") && !n.ancestors().skip(1).take_while(|a| *a != p)
                    .any(|a| matches!(role(a), Some("x-bg" | "x-translation")))
            }).map(|n| n.descendants().filter(|child| child.is_text()).filter_map(|child| child.text()).collect::<String>())
                .collect();
            let translated = translated.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
            lines.push(((ms, text.to_owned()), (!translated.is_empty()).then_some(translated)));
        }
    }
    lines.sort_by_key(|(line, _)| line.0);
    let Some(last) = lines.last() else { return Err(SheetMiss::NoTimedLines) };
    if dur_s != 0 && last.0.0 / 1000 > dur_s.saturating_add(3) { return Err(SheetMiss::Duration); }
    let (lines, translations) = lines.into_iter().unzip();
    Ok(Lrc { lines, translations })
}

fn artist_credits(value: &str) -> impl Iterator<Item = &str> {
    value.split([',', '、', ';']).flat_map(|credit| credit.split(" / "))
        .map(str::trim).filter(|credit| !credit.is_empty())
}

// SMTC and AMLL can put the same credits in one string or in separate metadata tags.
fn matches_melodia_artists(cached: Vec<String>, artist: &str) -> bool {
    let mut credits: Vec<_> = artist_credits(artist).collect();
    let mut cached: Vec<_> = cached.iter().flat_map(|credit| artist_credits(credit)).collect();
    credits.sort_unstable();
    cached.sort_unstable();
    !credits.is_empty() && cached == credits
}

fn ttml_stamp(value: &str) -> Option<u32> {
    // TTML can have an hour field, while AMLL also uses LRC-style and bare-second times.
    if let Some((first, rest)) = value.split_once(':') {
        if let Some((minutes, _)) = rest.split_once(':') {
            if minutes.parse::<u32>().ok()? >= 60 { return None; }
            return first.parse::<u32>().ok()?.checked_mul(3_600_000)?.checked_add(lrc::stamp(rest)?);
        }
        return lrc::stamp(value);
    }
    let value = value.strip_suffix('s').unwrap_or(value);
    if !value.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return None;
    }
    let seconds: f64 = value.parse().ok()?;
    let ms = (seconds * 1000.0).round();
    (ms <= u32::MAX as f64).then_some(ms as u32)
}

fn cache_file(dir: &Path, title: &str, artist: &str, dur_s: u32) -> PathBuf {
    // FNV-1a: stable across runs and Rust versions, unlike DefaultHasher
    let mut h: u64 = 0xcbf29ce484222325;
    for b in format!("{title}\u{1}{artist}\u{1}{dur_s}").bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    dir.join(format!("{h:016x}.lrc"))
}

/// Lyrics for a track: from the cache in `cache_dir`, else from LRCLIB. `Err` = couldn't ask (offline, timeout),
/// which isn't cached so it's tried again next time the track plays.
pub fn get(cache_dir: &Path, title: &str, artist: &str, dur_s: u32) -> Result<Found, String> {
    if artist.trim().is_empty() {
        return Ok(Found::None);
    }
    let file = cache_file(cache_dir, title, artist, dur_s);
    if let Ok(text) = std::fs::read_to_string(&file) {
        return Ok(lrc::parse(&text).map(Found::Synced).unwrap_or(Found::None));
    }
    let synced = fetch(title, artist, dur_s)?;
    let _ = std::fs::create_dir_all(cache_dir);
    let _ = std::fs::write(&file, synced.as_deref().unwrap_or(""));
    Ok(synced.and_then(|t| lrc::parse(&t)).map(Found::Synced).unwrap_or(Found::None))
}

/// The synced LRC text, or None if LRCLIB has none
fn fetch(title: &str, artist: &str, dur_s: u32) -> Result<Option<String>, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .user_agent(concat!("Detent/", env!("CARGO_PKG_VERSION")))
        .build();
    let synced = |v: &serde_json::Value| v["syncedLyrics"].as_str().filter(|s| !s.trim().is_empty()).map(String::from);

    // Exact match first (title, artist, duration within 2 s)
    let mut req = agent.get("https://lrclib.net/api/get").query("track_name", title).query("artist_name", artist);
    if dur_s > 0 {
        req = req.query("duration", &dur_s.to_string());
    }
    match req.call() {
        Ok(r) => {
            let v: serde_json::Value = r.into_json().map_err(|e| e.to_string())?;
            if let Some(s) = synced(&v) {
                return Ok(Some(s));
            }
        }
        Err(ureq::Error::Status(404, _)) => {}
        Err(e) => return Err(e.to_string()),
    }

    // Then search, preferring a result whose duration is close
    let r = agent
        .get("https://lrclib.net/api/search")
        .query("track_name", title)
        .query("artist_name", artist)
        .call()
        .map_err(|e| e.to_string())?;
    let list: Vec<serde_json::Value> = r.into_json().map_err(|e| e.to_string())?;
    let close = |v: &serde_json::Value| dur_s == 0 || (v["duration"].as_f64().unwrap_or(0.0) - dur_s as f64).abs() <= 3.0;
    Ok(list.iter().filter(|v| close(v)).find_map(synced))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_fixture(xml: &str, key: &TrackKey) -> Result<Lrc, SheetMiss> {
        parse_melodia(xml, &normalize_metadata(&key.title), &normalize_metadata(&key.artist), key.dur_s)
    }

    #[test]
    fn reads_melodia_original_lines_for_matching_track() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:amll="urn:amll" xmlns:ttm="urn:ttm">
          <head><metadata><amll:meta key="musicName" value="夜空"/>
            <amll:meta key="artists" value="星のバンド"/></metadata></head>
          <body><div><p begin="00:04.100"><span begin="00:04.100">星が</span><span>降る</span>
          <span ttm:role="x-translation">星星落下</span><span ttm:role="x-bg">(echo)</span></p></div></body>
        </tt>"#;
        let mut key = TrackKey { title: " 夜空 ".into(), artist: "星のバンド".into(), dur_s: 200 };
        let lyrics = parse_fixture(xml, &key).unwrap();
        assert_eq!(lyrics.lines, vec![(4100, "星が降る".into())]);
        assert_eq!(lyrics.translations, vec![Some("星星落下".into())]);
        let now = std::time::Instant::now();
        let mut tracker = Tracker::default();
        let generation = tracker.track(Some(key.clone()), now).fetch.unwrap();
        tracker.install(generation, Ok(Some(lyrics)), now);
        assert!(matches!(tracker.line(4100, false), Some(crate::protocol::Msg::Lyrics { cur, .. }) if cur == "星が降る"));
        assert!(matches!(tracker.line(4100, true), Some(crate::protocol::Msg::LyricsTranslated { cur, translation, .. }) if cur == "星が降る" && translation == "星星落下"));
        assert!(tracker.line(4100, true).is_none());
        assert!(tracker.line(4100, false).is_some());
        key.artist = "Another artist".into();
        assert!(parse_fixture(xml, &key).is_err());
    }

    #[test]
    fn reads_bare_second_timestamps_from_amll() {
        assert_eq!(ttml_stamp("15.385"), Some(15_385));
        assert_eq!(ttml_stamp("22.676s"), Some(22_676));
        assert_eq!(ttml_stamp("00:18.855"), Some(18_855));
        assert_eq!(ttml_stamp("00:00:04.100"), Some(4_100));
        assert_eq!(ttml_stamp("01:01:04.100"), Some(3_664_100));
        assert_eq!(ttml_stamp("00:60:00.001"), None);
        assert_eq!(ttml_stamp("-1.5"), None);
    }

    #[test]
    fn matches_separate_amll_credits_to_melodias_combined_artist() {
        let xml = r#"<tt xmlns:amll="urn:amll" xmlns:ttm="urn:ttm">
          <head><metadata><amll:meta key="musicName" value="夜空"/>
          <amll:meta key="artists" value="Singer A"/><amll:meta key="artists" value="歌手B"/>
          </metadata></head><body><div><p begin="4.100">星が降る
          <span ttm:role="x-translation">星星落下</span></p></div></body></tt>"#;
        let mut key = TrackKey { title: "夜空".into(), artist: "歌手Ｂ、Ｓｉｎｇｅｒ　Ａ".into(), dur_s: 200 };
        let lyrics = parse_fixture(xml, &key).unwrap();
        assert_eq!(lyrics.translations, vec![Some("星星落下".into())]);
        key.artist = "Singer A, Singer C".into();
        assert!(parse_fixture(xml, &key).is_err());
        key.artist = "Singer A".into();
        assert!(parse_fixture(xml, &key).is_err());
    }

    #[test]
    fn cache_prefers_translated_sheet_and_reports_artist_mismatches() {
        let dir = std::env::temp_dir().join(format!("detent-melodia-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("a.ttml");
        let translated = dir.join("b.TTML");
        let xml = r#"<tt xmlns:amll="urn:amll" xmlns:ttm="urn:ttm"><head><metadata>
            <amll:meta key="musicName" value="迷星叫〜ライブ"/>
            <amll:meta key="artists" value="MyGO!!!!!, Guest"/>
            </metadata></head><body><div><p begin="0.1"><span ttm:role="x-vocal">歌</span>{}</p></div></body></tt>"#;
        std::fs::write(&plain, xml.replace("{}", "")).unwrap();
        std::fs::write(&translated, xml.replace("{}", r#"<span ttm:role="x-vocal">
            <span ttm:role="x-translation">歌曲</span></span>"#)).unwrap();
        let mut key = TrackKey { title: "迷星叫～ﾗｲﾌﾞ".into(), artist: "Guest，ＭｙＧＯ！！！！！".into(), dur_s: 200 };
        let found = melodia_cached(&dir, &key).unwrap();
        assert_eq!(found.path, translated);
        assert_eq!(found.lyrics.lines, [(100, "歌".into())]);
        assert_eq!(found.lyrics.translations, [Some("歌曲".into())]);
        key.artist = "Another artist".into();
        assert_eq!(melodia_cached(&dir, &key).err().as_deref(), Some("TTML title matches but artist credits differ"));
    }

    #[test]
    fn delayed_melodia_sheet_upgrades_originals_without_clearing_them_on_a_miss() {
        let key = TrackKey { title: "夜空".into(), artist: "Singer".into(), dur_s: 200 };
        let now = std::time::Instant::now();
        let mut tracker = Tracker::default();
        let initial = tracker.track(Some(key), now).fetch.unwrap();
        tracker.install(initial, Ok(lrc::parse("[00:01.00]星が降る")), now);
        assert!(tracker.recheck_melodia(now).is_none());

        let first_check = now + MELODIA_RECHECK_AFTER;
        let pending = tracker.recheck_melodia(first_check).unwrap();
        assert!(tracker.recheck_melodia(first_check).is_none());
        tracker.install_melodia(pending, None, first_check);
        assert!(matches!(tracker.line(1100, true), Some(crate::protocol::Msg::Lyrics { .. })));

        let second_check = first_check + MELODIA_RECHECK_AFTER;
        let pending = tracker.recheck_melodia(second_check).unwrap();
        let local = lrc::parse("[00:01.00]星").unwrap();
        tracker.install_melodia(pending, Some(local), second_check);
        assert!(matches!(tracker.line(1100, true), Some(crate::protocol::Msg::Lyrics { cur, .. }) if cur == "星"));
        let third_check = second_check + MELODIA_RECHECK_AFTER;
        let pending = tracker.recheck_melodia(third_check).unwrap();
        let mut translated = lrc::parse("[00:01.00]星が降る").unwrap();
        translated.translations = vec![Some("星星落下".into())];
        tracker.install_melodia(initial, Some(translated.clone()), third_check);
        assert!(tracker.line(1100, true).is_none());
        tracker.install_melodia(pending, Some(translated), third_check);
        assert!(matches!(tracker.line(1100, true), Some(crate::protocol::Msg::LyricsTranslated { .. })));
        assert!(tracker.recheck_melodia(third_check + MELODIA_RECHECK_AFTER).is_none());
    }

    #[test]
    fn cache_hit_skips_network_and_caches_none() {
        let dir = std::env::temp_dir().join(format!("detent-lyrics-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(cache_file(&dir, "Glass Garden", "The Placeholders", 200), "[00:01.00]paper moons\n").unwrap();
        std::fs::write(cache_file(&dir, "Night Ferry", "Mono Lake", 238), "").unwrap();
        assert!(matches!(get(&dir, "Glass Garden", "The Placeholders", 200), Ok(Found::Synced(_))));
        assert!(matches!(get(&dir, "Night Ferry", "Mono Lake", 238), Ok(Found::None)));
        assert_ne!(cache_file(&dir, "a", "b", 1), cache_file(&dir, "a", "b", 2));
    }
}

/// Which track lyrics belong to. Same track = same title and artist, and durations within 3 s
/// (live and studio versions differ in length); an unknown duration (0) matches any.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackKey {
    pub title: String,
    pub artist: String,
    pub dur_s: u32,
}

impl TrackKey {
    fn same(&self, o: &TrackKey) -> bool {
        self.title == o.title && self.artist == o.artist && (self.dur_s == 0 || o.dur_s == 0 || self.dur_s.abs_diff(o.dur_s) <= 3)
    }
}

/// What `Tracker::track` asks the caller to do
#[derive(Debug, PartialEq)]
pub struct TrackChange {
    /// A different track: clear the knob's lyrics now
    pub new_track: bool,
    /// Start a fetch with this generation (pass it back to `install`)
    pub fetch: Option<u64>,
}

/// The lyrics for whatever is playing, safe against fetches finishing after the track changed
#[derive(Default)]
pub struct Tracker {
    generation: u64,
    key: Option<TrackKey>,
    lrc: Option<Lrc>,
    failed_at: Option<std::time::Instant>,
    last_melodia_check: Option<std::time::Instant>,
    fetching: bool,
    last_line: Option<u32>,
}

/// How long to wait before asking LRCLIB again after a failed (not "no lyrics") lookup
pub const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(60);
const MELODIA_RECHECK_AFTER: Duration = Duration::from_secs(15);

fn has_translation(lrc: &Lrc) -> bool {
    lrc.translations.iter().any(Option::is_some)
}

impl Tracker {
    /// Call on every now-playing change (None = nothing playing)
    pub fn track(&mut self, key: Option<TrackKey>, now: std::time::Instant) -> TrackChange {
        let same = match (&self.key, &key) {
            (None, None) => return TrackChange { new_track: false, fetch: None },
            (Some(a), Some(b)) => a.same(b),
            _ => false,
        };
        if !same {
            self.generation += 1;
            self.lrc = None;
            self.failed_at = None;
            self.last_melodia_check = None;
            self.last_line = None;
            self.fetching = key.is_some();
            let fetch = key.is_some().then_some(self.generation);
            self.key = key;
            return TrackChange { new_track: true, fetch };
        }
        let key = key.unwrap();
        let old_dur = self.key.as_ref().map_or(0, |k| k.dur_s);
        if old_dur == 0 && key.dur_s > 0 {
            self.key = Some(key);
            // The first lookup had no duration to match on; try again with it
            if self.lrc.is_none() {
                self.generation += 1;
                self.fetching = true;
                self.failed_at = None;
                return TrackChange { new_track: false, fetch: Some(self.generation) };
            }
        }
        if self.lrc.is_none() && !self.fetching && self.failed_at.is_some_and(|t| now.duration_since(t) >= RETRY_AFTER) {
            self.generation += 1;
            self.fetching = true;
            self.failed_at = None;
            return TrackChange { new_track: false, fetch: Some(self.generation) };
        }
        TrackChange { new_track: false, fetch: None }
    }

    /// A fetch finished. Ignored (returns false) if it belongs to an older generation.
    /// `Err` = couldn't ask; retried after RETRY_AFTER.
    pub fn install(&mut self, generation: u64, found: Result<Option<Lrc>, ()>, now: std::time::Instant) -> bool {
        if generation != self.generation {
            return false;
        }
        self.fetching = false;
        self.last_melodia_check = Some(now);
        match found {
            Ok(l) => {
                self.lrc = l;
                self.failed_at = None;
                self.last_line = None;
            }
            Err(()) => self.failed_at = Some(now),
        }
        true
    }

    /// Melodia may cache its AMLL sheet after SMTC announced the track. Recheck only
    /// the local cache, and preserve a working original when the sheet is still absent.
    pub fn recheck_melodia(&mut self, now: std::time::Instant) -> Option<u64> {
        if self.fetching || self.key.is_none() || self.lrc.as_ref().is_some_and(has_translation) ||
            !self.last_melodia_check.is_some_and(|t| now.duration_since(t) >= MELODIA_RECHECK_AFTER)
        {
            return None;
        }
        self.generation += 1;
        self.fetching = true;
        Some(self.generation)
    }

    pub fn install_melodia(&mut self, generation: u64, sheet: Option<Lrc>, now: std::time::Instant) {
        if generation != self.generation {
            return;
        }
        self.fetching = false;
        self.last_melodia_check = Some(now);
        if let Some(lrc) = sheet.filter(|lrc| self.lrc.as_ref() != Some(lrc)) {
            self.lrc = Some(lrc);
            self.failed_at = None;
            self.last_line = None;
        }
    }

    /// The next timestamp strictly after the position, including across duplicate stamps.
    pub fn next_timestamp(&self, pos_ms: u32) -> Option<u32> {
        let lines = &self.lrc.as_ref()?.lines;
        lines.get(lines.partition_point(|line| line.0 <= pos_ms)).map(|line| line.0)
    }

    /// The lyric message for `pos_ms`, only when the line changed since the last call
    pub fn line(&mut self, pos_ms: u32, translated: bool) -> Option<crate::protocol::Msg> {
        let lrc = self.lrc.as_ref()?;
        let (id, prev, cur, next) = lrc.at(pos_ms)?;
        let translation = id.checked_sub(1)
            .and_then(|index| lrc.translations.get(index as usize))
            .and_then(Option::as_deref)
            .filter(|_| translated);
        // The receiver redraws on line identity changes, including a toggle on the same line.
        let id = if translation.is_some() { id | (1 << 31) } else { id };
        if self.last_line == Some(id) {
            return None;
        }
        self.last_line = Some(id);
        Some(match translation {
            Some(text) => crate::protocol::Msg::LyricsTranslated {
                line_id: id, prev: prev.into(), cur: cur.into(), next: next.into(), translation: text.into()
            },
            None => crate::protocol::Msg::Lyrics { line_id: id, prev: prev.into(), cur: cur.into(), next: next.into() },
        })
    }
}

pub(crate) fn legacy_translation(cur: &str, translation: &str) -> String {
    let original = utf8_prefix(cur, 60.max(94usize.saturating_sub(translation.len())).min(94));
    format!("{original}\n{}", utf8_prefix(translation, 94 - original.len()))
}

fn utf8_prefix(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) { end -= 1; }
    &text[..end]
}
#[cfg(test)]
mod tracker_tests {
    use super::*;
    use crate::protocol::Msg;
    use std::time::{Duration, Instant};

    fn key(t: &str, d: u32) -> Option<TrackKey> {
        Some(TrackKey { title: t.into(), artist: "Mono Lake".into(), dur_s: d })
    }
    fn lrc() -> Lrc {
        lrc::parse("[00:01.00]one\n[00:02.00]two\n").unwrap()
    }

    #[test]
    fn stale_fetch_cannot_install() {
        let mut t = Tracker::default();
        let now = Instant::now();
        let a = t.track(key("Night Ferry", 238), now).fetch.unwrap();
        let b = t.track(key("Slow Orbit", 200), now);
        assert!(b.new_track);
        assert!(!t.install(a, Ok(Some(lrc())), now));
        assert_eq!(t.line(1500, false), None);
        assert!(t.install(b.fetch.unwrap(), Ok(Some(lrc())), now));
        assert!(matches!(t.line(1500, false), Some(Msg::Lyrics { line_id: 1, .. })));
    }

    #[test]
    fn same_title_different_duration_is_new_track() {
        let mut t = Tracker::default();
        let now = Instant::now();
        t.track(key("Night Ferry", 238), now);
        let c = t.track(key("Night Ferry", 301), now);
        assert!(c.new_track && c.fetch.is_some());
        // within 3 s is the same track, nothing to do
        assert_eq!(t.track(key("Night Ferry", 302), now), TrackChange { new_track: false, fetch: None });
    }

    #[test]
    fn duration_known_later_refetches_without_clearing() {
        let mut t = Tracker::default();
        let now = Instant::now();
        let g = t.track(key("Night Ferry", 0), now).fetch.unwrap();
        t.install(g, Ok(None), now);
        let c = t.track(key("Night Ferry", 238), now);
        assert!(!c.new_track);
        assert!(c.fetch.is_some());
        // and only once
        assert_eq!(t.track(key("Night Ferry", 238), now).fetch, None);
    }

    #[test]
    fn failed_fetch_retried_later() {
        let mut t = Tracker::default();
        let now = Instant::now();
        let g = t.track(key("Night Ferry", 238), now).fetch.unwrap();
        assert!(t.install(g, Err(()), now));
        assert_eq!(t.track(key("Night Ferry", 238), now + Duration::from_secs(5)).fetch, None);
        let r = t.track(key("Night Ferry", 238), now + RETRY_AFTER + Duration::from_secs(1));
        assert!(!r.new_track && r.fetch.is_some());
        // "no lyrics" is final for this track
        t.install(r.fetch.unwrap(), Ok(None), now);
        assert_eq!(t.track(key("Night Ferry", 238), now + RETRY_AFTER * 3).fetch, None);
    }

    #[test]
    fn next_timestamp_follows_seeks_and_skips_duplicate_stamps() {
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let generation = tracker.track(key("Glass Garden", 200), now).fetch.unwrap();
        let sheet = crate::lrc::parse("[00:01.00]one\n[00:01.00]same time\n[00:03.00]three").unwrap();
        assert_eq!(tracker.next_timestamp(0), None);
        tracker.install(generation, Ok(Some(sheet)), now);
        assert_eq!(tracker.next_timestamp(999), Some(1000));
        assert_eq!(tracker.next_timestamp(1000), Some(3000));
        assert_eq!(tracker.next_timestamp(3000), None);
        assert_eq!(tracker.next_timestamp(0), Some(1000));
    }

    #[test]
    fn line_reported_once_per_change() {
        let mut t = Tracker::default();
        let now = Instant::now();
        let g = t.track(key("Glass Garden", 200), now).fetch.unwrap();
        t.install(g, Ok(Some(lrc())), now);
        assert!(matches!(t.line(1200, false), Some(Msg::Lyrics { line_id: 1, .. })));
        assert_eq!(t.line(1300, false), None);
        assert!(matches!(t.line(2100, false), Some(Msg::Lyrics { line_id: 2, .. })));
        // seek back
        assert!(matches!(t.line(1100, false), Some(Msg::Lyrics { line_id: 1, .. })));
        // nothing playing clears it
        assert!(t.track(None, now).new_track);
        assert_eq!(t.line(1100, false), None);
    }
}
