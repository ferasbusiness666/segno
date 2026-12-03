//! Lyrics, kept on disk. A `.lrc` file next to a song always wins. Otherwise three places are
//! asked at once, and the most trusted answer is kept:
//!
//! 1. YouTube Music: timed lyrics made for the official song, so they fit it exactly.
//! 2. LRCLIB (free, no account): timed by the people who use it.
//! 3. NetEase: a huge library with songs the others don't have (Arabic songs too).
//!
//! Timed lyrics always beat plain ones. A place that stops answering (YouTube Music is blocked
//! in some countries) is left alone for a while, so it doesn't slow every song down.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::store::LockExt;
use crate::{net, store};

/// How long "nothing found" is remembered before asking again.
const MISS_DAYS: u64 = 7;
/// Saved lyrics not touched for this long are deleted.
const KEEP_DAYS: u64 = 120;
/// A cut of the song more than this many seconds longer or shorter would drift out of sync.
const MAX_DRIFT: f32 = 4.0;
/// Most requests one song may cost (LRCLIB allows about 90 a minute).
const MAX_REQUESTS: usize = 8;
/// Written into "not found" marks. Raised when the matching gets better, so songs an older
/// version couldn't find are asked about again.
const MATCHER: &str = "2";
/// The first line of `.lrc` files Segno writes.
const SEGNO_TAG: &str = "[re:Segno]";
/// LRCLIB goes looking for songs it doesn't have in the background; a song not found the
/// first time is asked about once more this much later.
const FOLLOW_UP: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Lyrics {
    /// (start second, line), sorted by time. An empty line is a pause (or a gap between
    /// verses in plain lyrics).
    pub lines: Vec<(f32, String)>,
    /// Timed to the song. Plain lyrics have every line at 0.
    pub synced: bool,
}

impl Lyrics {
    /// The line being sung at `t` seconds (None before the first one, and for plain lyrics).
    pub fn line_at(&self, t: f32) -> Option<usize> {
        if !self.synced {
            return None;
        }
        self.lines.partition_point(|(s, _)| *s <= t).checked_sub(1)
    }

    /// When the line after `idx` starts (None after the last one, and for plain lyrics).
    pub fn next_start(&self, idx: Option<usize>) -> Option<f32> {
        if !self.synced {
            return None;
        }
        self.lines.get(idx.map_or(0, |i| i + 1)).map(|(s, _)| *s)
    }

    /// Plain lyrics: one line per line, a single gap between verses.
    pub fn plain(text: &str) -> Lyrics {
        let mut lines: Vec<(f32, String)> = Vec::new();
        for raw in text.lines() {
            let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            if !line.is_empty() || lines.last().is_some_and(|l| !l.1.is_empty()) {
                lines.push((0.0, line));
            }
        }
        while lines.last().is_some_and(|l| l.1.is_empty()) {
            lines.pop();
        }
        Lyrics { lines, synced: false }
    }

    /// Back to LRC text, to keep on disk. The `[re:Segno]` tag marks files Segno wrote, so it
    /// knows it may replace them ("Wrong lyrics?") and never touches anyone else's.
    fn to_lrc(&self) -> String {
        let lines: String = self
            .lines
            .iter()
            .map(|(t, w)| {
                let cs = (t * 100.0).round() as u64;
                format!("[{:02}:{:02}.{:02}]{w}\n", cs / 6000, cs % 6000 / 100, cs % 100)
            })
            .collect();
        format!("{SEGNO_TAG}\n{lines}")
    }

    /// The same lyrics `by` seconds later (earlier when negative). Lines never go before 0.
    pub fn shifted(&self, by: f32) -> Lyrics {
        Lyrics { lines: self.lines.iter().map(|(t, w)| ((t + by).max(0.0), w.clone())).collect(), synced: self.synced }
    }

    /// Tells lyrics apart by their words alone (timed or not), for "Wrong lyrics?".
    pub fn words_key(&self) -> u64 {
        let words: Vec<String> = self.lines.iter().filter(|(_, w)| !w.is_empty()).map(|(_, w)| w.to_lowercase()).collect();
        store::hash_bytes(words.join("\n").as_bytes())
    }
}

/// What's known about the lyrics of the song playing.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Loading,
    Found(Arc<Lyrics>),
    /// No lyrics for this song.
    Missing,
    /// Couldn't ask. `busy`: LRCLIB said so (it often does); otherwise no connection.
    /// Not remembered, so it's asked again.
    Failed { busy: bool },
}

/// A song to find lyrics for.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub id: u64,
    /// The file, for a `.lrc` beside it (None for songs playing online).
    pub song: Option<PathBuf>,
    /// For a song playing from a video site: the video's own title and channel, which say
    /// more than the names cleaned from them. Otherwise the song's title and artist tags.
    pub title: String,
    pub artist: String,
    pub from_video: bool,
    /// The YouTube video the audio is from, when it's known (songs from YouTube, played or
    /// downloaded): YouTube Music knows which song it is.
    pub video: Option<String>,
    pub duration: f32,
    /// Ask again even if it wasn't found last time ("Try again").
    pub force: bool,
    /// Keep timed lyrics as a `.lrc` file next to the song, too.
    pub beside: bool,
    /// "Wrong lyrics?": forget what was found (its words' key) and look for something else.
    pub avoid: Option<u64>,
    /// Read ahead for a song coming up: only when the worker has nothing else to do, nothing
    /// is sent back, and a song not found isn't remembered as missing.
    pub ahead: bool,
}

/// Start the lyrics worker. Songs are looked up one at a time and only the newest waiting one
/// counts, so skipping through songs doesn't flood the site. `reply` gets each answer.
pub fn worker(reply: impl Fn(u64, State) + Send + 'static) -> Sender<Query> {
    let (tx, rx) = channel::<Query>();
    let spawned = std::thread::Builder::new().name("lyrics".into()).spawn(move || {
        tidy();
        run(rx, reply, lookup, FOLLOW_UP);
    });
    if spawned.is_err() {
        eprintln!("lyrics: couldn't start the worker thread");
    }
    tx
}

/// One step of looking a song up.
#[derive(Debug)]
enum Step {
    Done(State),
    /// Not found, but worth asking once more later.
    NotYet,
}

fn lookup(q: &Query, last_try: bool) -> Step {
    if q.avoid.is_some() {
        forget(q);
    }
    if let Some(state) = saved(q) {
        return Step::Done(state);
    }
    let last_try = (last_try || q.force) && !q.ahead;
    match from_site(q, last_try) {
        State::Missing if !last_try => Step::NotYet,
        state => Step::Done(state),
    }
}

/// The worker's loop. A song LRCLIB didn't have is asked about once more `follow_up` later
/// (LRCLIB goes looking for it in the background), and only then remembered as missing.
/// Meanwhile the panel keeps showing "Looking…". A newer song drops the follow-up. Songs to read
/// ahead wait until there's nothing else to do; only the newest one is kept.
fn run(rx: std::sync::mpsc::Receiver<Query>, reply: impl Fn(u64, State), look: impl Fn(&Query, bool) -> Step, follow_up: Duration) {
    let mut again: Option<(Query, Instant)> = None;
    let mut ahead: Option<Query> = None;
    loop {
        // Wait for something to do: not at all when there's a song to read ahead.
        let first = if ahead.is_some() {
            match rx.try_recv() {
                Ok(q) => Some(q),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        } else if let Some((_, at)) = &again {
            match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(q) => Some(q),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(q) => Some(q),
                Err(_) => return,
            }
        };
        let mut now: Option<Query> = None;
        for q in first.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
            if q.ahead {
                ahead = Some(q);
            } else {
                now = Some(q);
            }
        }
        if let Some(q) = now {
            again = None;
            match look(&q, false) {
                Step::Done(state) => reply(q.id, state),
                Step::NotYet => again = Some((q, Instant::now() + follow_up)),
            }
        } else if let Some((q, _)) = again.take_if(|(_, at)| *at <= Instant::now()) {
            if let Step::Done(state) = look(&q, true) {
                reply(q.id, state);
            }
        } else if let Some(q) = ahead.take() {
            let _ = look(&q, false);
        }
    }
}

// -------------------------------------------------------------------------------------------
// LRC

/// Parse LRC text: `[01:23.45] words`. Several stamps may share a line, tags such as
/// `[ar:…]` are skipped, `[offset:±ms]` is honoured and word stamps (`<00:01.20>`) dropped.
pub fn parse_lrc(text: &str) -> Lyrics {
    let mut offset = 0.0f32;
    let mut lines: Vec<(f32, String)> = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim_start_matches('\u{feff}').trim();
        let mut stamps: Vec<f32> = Vec::new();
        while let Some(r) = rest.strip_prefix('[') {
            let Some(end) = r.find(']') else { break };
            let tag = &r[..end];
            if let Some(t) = parse_stamp(tag) {
                stamps.push(t);
            } else if let Some(v) = tag.strip_prefix("offset:") {
                offset = v.trim().parse::<f32>().unwrap_or(0.0) / 1000.0;
            } else if !tag.contains(':') {
                // "[Chorus]" and the like are part of the words.
                break;
            }
            rest = r[end + 1..].trim_start();
        }
        if stamps.is_empty() {
            continue;
        }
        let words = strip_word_stamps(rest);
        for s in stamps {
            lines.push(((s - offset).max(0.0), words.clone()));
        }
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    // A pause right at the start or end adds nothing.
    let first = lines.iter().position(|l| !l.1.is_empty()).unwrap_or(lines.len());
    lines.drain(..first);
    while lines.last().is_some_and(|l| l.1.is_empty()) {
        lines.pop();
    }
    Lyrics { lines, synced: true }
}

fn parse_stamp(tag: &str) -> Option<f32> {
    let (m, s) = tag.split_once(':')?;
    let digits = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
    if m.len() > 3 || !digits(m) {
        return None;
    }
    let (whole, frac) = s.split_once('.').unwrap_or((s, "0"));
    if !digits(whole) || !digits(frac) {
        return None;
    }
    Some(m.parse::<f32>().ok()? * 60.0 + s.parse::<f32>().ok()?)
}

fn strip_word_stamps(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('<') {
        let after = &rest[i + 1..];
        match after.find('>') {
            Some(j) if parse_stamp(&after[..j]).is_some() => {
                out.push_str(&rest[..i]);
                rest = &after[j + 1..];
            }
            _ => {
                out.push_str(&rest[..=i]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Break `text` into rows no wider than `max_w`, between words (`width` measures a piece of
/// text). A word too long for a row on its own (or a line with no spaces, as in Chinese or
/// Japanese) is broken between letters.
pub fn wrap_words(text: &str, max_w: f32, width: impl Fn(&str) -> f32) -> Vec<String> {
    let space = width(" ");
    let mut rows: Vec<String> = Vec::new();
    let (mut cur, mut cur_w) = (String::new(), 0.0f32);
    for word in text.split_whitespace() {
        let w = width(word);
        if !cur.is_empty() && cur_w + space + w > max_w {
            rows.push(std::mem::take(&mut cur));
            cur_w = 0.0;
        }
        if w > max_w {
            // On its own rows, a piece at a time.
            if !cur.is_empty() {
                rows.push(std::mem::take(&mut cur));
            }
            let mut piece = String::new();
            for ch in word.chars() {
                piece.push(ch);
                if piece.chars().count() > 1 && width(&piece) > max_w {
                    piece.pop();
                    rows.push(std::mem::replace(&mut piece, ch.to_string()));
                }
            }
            cur_w = width(&piece);
            cur = piece;
            continue;
        }
        if !cur.is_empty() {
            cur.push(' ');
            cur_w += space;
        }
        cur.push_str(word);
        cur_w += w;
    }
    if !cur.is_empty() || rows.is_empty() {
        rows.push(cur);
    }
    rows
}

// -------------------------------------------------------------------------------------------
// Names: video titles are messy, LRCLIB wants the plain song and artist

/// Speed edits: their lyrics are the original's, stretched.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Speed {
    Slower,
    Faster,
}

fn speed_of(title: &str) -> Option<Speed> {
    let t = title.to_lowercase();
    if t.contains("slowed") || t.contains("daycore") {
        Some(Speed::Slower)
    } else if t.contains("sped up") || t.contains("speed up") || t.contains("nightcore") {
        Some(Speed::Faster)
    } else {
        None
    }
}

/// Words that mark a version of a song rather than its name.
fn is_version(part: &str) -> bool {
    let t = part.to_lowercase();
    speed_of(&t).is_some() || t.contains("reverb") || t.contains("remaster") || t.contains("bass boost") || t.split_whitespace().any(|w| w == "8d")
}

/// "01 Song", "1. Song", "03 - Song" (titles taken from file names) → "Song". "7 Rings" and
/// "22" stay as they are.
fn strip_track_number(title: &str) -> &str {
    let t = title.trim_start();
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 3 {
        return t;
    }
    let rest = &t[digits..];
    let after = if digits == 2 && t.starts_with('0') && rest.starts_with(' ') {
        rest
    } else if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(" - ")).or_else(|| rest.strip_prefix('_')) {
        r
    } else {
        return t;
    };
    let after = after.trim_start_matches([' ', '-', '.', '_']);
    if after.is_empty() {
        t
    } else {
        after
    }
}

/// "Song (Official Video) [Remastered 2011]" → "Song". Speed edits ("(Slowed)") stay: they
/// have lyrics of their own on LRCLIB.
fn clean_title(title: &str) -> String {
    let t = crate::ytdlp::remove_junk(strip_track_number(title));
    strip_versions(&t, |p| p.to_lowercase().contains("remaster"))
}

/// The song's name without any version marks: "addiction (Slowed + Reverb)" → "addiction".
fn without_version(title: &str) -> String {
    strip_versions(title, is_version)
}

/// Drop brackets and " - …" endings that `drop` picks out.
fn strip_versions(title: &str, drop: impl Fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(title.len());
    let mut open: Option<(char, char)> = None;
    let mut group = String::new();
    for ch in title.chars() {
        match open {
            None if ch == '(' || ch == '[' => open = Some((ch, if ch == '(' { ')' } else { ']' })),
            None => out.push(ch),
            Some((o, c)) if ch == c => {
                if !drop(&group) {
                    out.push(o);
                    out.push_str(&group);
                    out.push(c);
                }
                group.clear();
                open = None;
            }
            Some(_) => group.push(ch),
        }
    }
    if let Some((o, _)) = open {
        // A bracket that never closed.
        if !drop(&group) {
            out.push(o);
            out.push_str(&group);
        }
    }
    let mut out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((a, b)) = out.rsplit_once(" - ") {
        if drop(b) {
            out.truncate(a.len());
        }
    }
    out
}

/// "Artist - Topic", "ArtistVEVO" → the artist.
fn clean_artist(artist: &str) -> String {
    let a = artist.trim();
    let a = a.strip_suffix(" - Topic").unwrap_or(a);
    let cut = a.len().saturating_sub(4);
    match a.get(cut..) {
        Some(end) if cut > 0 && end.eq_ignore_ascii_case("vevo") => a[..cut].trim().to_string(),
        _ => a.to_string(),
    }
}

/// What goes between two artists' names: "A x B", "A, B", "A feat. B", "A و B" (Arabic "and").
const ARTIST_SEPS: [&str; 13] = [" x ", " × ", ", ", "; ", " & ", " feat. ", " feat ", " ft. ", " ft ", " featuring ", " vs. ", " / ", " و "];

fn sep_at(b: &[u8], i: usize) -> bool {
    ARTIST_SEPS.iter().any(|s| b.len() - i >= s.len() && b[i..i + s.len()].eq_ignore_ascii_case(s.as_bytes()))
}

/// The first of several artists ("MARWAN PABLO x LEGE-CY" → "MARWAN PABLO").
fn primary_artist(a: &str) -> &str {
    let b = a.as_bytes();
    let cut = (0..b.len()).find(|&i| sep_at(b, i)).unwrap_or(b.len());
    a[..cut].trim()
}

/// "Song feat. X" → "Song".
fn without_guests(s: &str) -> &str {
    const FEAT: [&str; 5] = [" feat. ", " feat ", " ft. ", " ft ", " featuring "];
    let b = s.as_bytes();
    let cut = (0..b.len())
        .find(|&i| FEAT.iter().any(|f| b.len() - i >= f.len() && b[i..i + f.len()].eq_ignore_ascii_case(f.as_bytes())))
        .unwrap_or(b.len());
    s[..cut].trim()
}

/// The bare name of a song: "Mamushi (feat. Yuki Chiba)" → "Mamushi", "Song - Radio Edit" →
/// "Song".
fn bare_name(song: &str) -> String {
    let s = song.split(['(', '[']).next().unwrap_or("");
    let s = s.split(" - ").next().unwrap_or("");
    without_guests(s).trim().to_string()
}

/// Looks like a list of artists rather than a song's name.
fn looks_like_artists(s: &str) -> bool {
    let b = s.as_bytes();
    (0..b.len()).any(|i| sep_at(b, i))
}

/// Lowercase letters and digits only: "Lege-Cy" and "LEGE CY" are the same name.
fn key(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Two names for the same artist ("HatemBas" and "HATEM BAS", or one of several).
pub(crate) fn same_artist(found: &str, ours: &str) -> bool {
    let (f, o) = (key(found), key(primary_artist(ours)));
    let f1 = key(primary_artist(found));
    !o.is_empty() && !f1.is_empty() && (f.contains(&o) || o.contains(&f1))
}

/// Two names for the same song, whatever the version or guests: "addiction - Slowed",
/// "addiction (feat. X)" and "Addiction" all match.
pub(crate) fn same_song(found: &str, ours: &str) -> bool {
    let base = |s: &str| {
        let s = without_version(s);
        let s = s.split(['(', '[']).next().unwrap_or("");
        let s = s.split(" - ").next().unwrap_or("");
        key(without_guests(s))
    };
    let (f, o) = (base(found), base(ours));
    !o.is_empty() && f == o
}

/// "Artist - Song" (or "Song - Artist"): the two sides.
fn split_dash(s: &str) -> Option<(&str, &str)> {
    let (a, b) = [" - ", " – ", " — "].iter().find_map(|d| s.split_once(d))?;
    let (a, b) = (a.trim(), b.trim());
    (!a.is_empty() && !b.is_empty()).then_some((a, b))
}

/// The (song, artist) pairs worth asking about, best guess first.
///
/// Video titles come in every shape: "Artist - Song", "Song - Artist" (common in Arabic),
/// "Artist x Artist - Song | the same in Arabic". Each half of a "|" title is tried, the side
/// with several names in it ("A x B", "A و B") is taken as the artist, and the other way round
/// is tried after.
fn name_pairs(title: &str, artist: &str, from_video: bool) -> Vec<(String, String)> {
    let title = clean_title(title);
    let artist = clean_artist(artist);
    let title = title.replace(" ｜ ", " | ");
    let halves: Vec<&str> = title.split(" | ").map(str::trim).filter(|h| !h.is_empty()).collect();
    let artist_like = |s: &str| looks_like_artists(s) || (!artist.is_empty() && key(s) == key(&artist));
    let (mut first, mut then) = (Vec::new(), Vec::new());
    for h in &halves {
        let (p, q) = match split_dash(h) {
            // "Artist - Song" unless the right side is the one that looks like artists.
            Some((l, r)) => {
                if artist_like(r) && !artist_like(l) {
                    (l, r)
                } else {
                    (r, l)
                }
            }
            None if halves.len() > 1 && !artist.is_empty() => {
                if artist_like(h) {
                    (artist.as_str(), *h)
                } else {
                    (*h, artist.as_str())
                }
            }
            None => continue,
        };
        first.push((p.to_string(), q.to_string()));
        then.push((q.to_string(), p.to_string()));
    }
    let given = (title.to_string(), artist.clone());
    // A video's channel is often not the artist, and a "|" title is never one song name; a
    // song's own tags are usually right.
    let trust_given = !from_video && !artist.is_empty() && halves.len() == 1 && first.iter().all(|(s, a)| key(s) != key(&artist) && key(a) != key(&artist));
    let ordered = if trust_given {
        std::iter::once(given).chain(first).chain(then).collect::<Vec<_>>()
    } else {
        first.into_iter().chain(std::iter::once(given)).chain(then).collect()
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for (s, a) in ordered {
        let s = s.trim_matches(|c: char| c == '-' || c == '|' || c.is_whitespace()).to_string();
        if s.is_empty() || out.iter().any(|(s2, a2)| key(s2) == key(&s) && key(a2) == key(&a)) {
            continue;
        }
        out.push((s, a));
    }
    out
}

// -------------------------------------------------------------------------------------------
// LRCLIB (https://lrclib.net/docs)

#[derive(Deserialize, Debug, Default)]
struct Entry {
    #[serde(default, rename = "trackName")]
    track: String,
    #[serde(default, rename = "artistName")]
    artist: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default, rename = "syncedLyrics")]
    synced: Option<String>,
    #[serde(default, rename = "plainLyrics")]
    plain: Option<String>,
}

impl Entry {
    fn synced(&self) -> Option<&str> {
        self.synced.as_deref().filter(|s| !s.trim().is_empty())
    }

    fn plain(&self) -> Option<&str> {
        self.plain.as_deref().filter(|s| !s.trim().is_empty())
    }

    /// The words' keys of its timed and plain lyrics.
    fn words_keys(&self) -> Vec<u64> {
        let mut k: Vec<u64> = self.synced().map(|s| parse_lrc(s).words_key()).into_iter().collect();
        k.extend(self.plain().map(|p| Lyrics::plain(p).words_key()));
        k
    }

    /// How far its length is from `dur` (unknown lengths count as a near miss).
    fn off(&self, dur: f32) -> f32 {
        match self.duration {
            Some(d) if dur > 0.0 => (d as f32 - dur).abs(),
            _ => MAX_DRIFT / 2.0,
        }
    }
}

/// Why asking stopped part way.
enum Fail {
    /// The site said it's busy, twice: stop asking for now.
    Busy,
    /// No connection, twice.
    Offline(String),
}


/// One request. LRCLIB is often busy (503): that gets up to three more tries, waiting what
/// it asks for and longer each time, plus a little randomness so clients don't all come back
/// at once. A dropped connection gets one more try.
fn ask(url: &str) -> Result<Option<String>, Fail> {
    const BUSY_TRIES: u32 = 4;
    let mut tries = 0u32;
    loop {
        tries += 1;
        let wait = match net::get_api(url) {
            Ok(net::Answer::Text(t)) => return Ok(Some(t)),
            Ok(net::Answer::NotFound) => return Ok(None),
            // A server error on one query; the next one may well work.
            Ok(net::Answer::Broken(status)) => {
                eprintln!("lyrics: {status} from {url}");
                return Ok(None);
            }
            Ok(net::Answer::Busy(d)) if tries < BUSY_TRIES => d.max(Duration::from_secs(1 << (tries - 1))),
            Ok(net::Answer::Busy(_)) => return Err(Fail::Busy),
            Err(_) if tries < 2 => Duration::from_secs(1),
            Err(e) => return Err(Fail::Offline(e)),
        };
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        std::thread::sleep(wait.mul_f32(1.0 + (nanos % 300) as f32 / 1000.0));
    }
}

fn enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// The lyrics picked from what LRCLIB sent back.
#[derive(Debug, PartialEq)]
enum Pick {
    /// Timed to this song.
    Synced(String),
    /// The original's timing, stretched by this much for a slowed or sped-up version.
    Stretched(String, f32),
    Plain(String),
}

/// Pick the best lyrics among `entries` for a song of `dur` seconds (0: unknown) that goes
/// by any of `pairs`.
///
/// Timed lyrics of the same length win. A slowed or sped-up song takes the original's timing,
/// stretched to its length (taken from the length most entries agree on). Otherwise plain
/// lyrics of the closest length, but only when the artist matched too: a song name alone
/// ("Addiction") is shared by too many songs.
fn choose(entries: &[Entry], pairs: &[(String, String)], dur: f32, speed: Option<Speed>, avoid: Option<u64>) -> Option<Pick> {
    let fits = |e: &&Entry| {
        !e.instrumental
            && !avoid.is_some_and(|k| e.words_keys().contains(&k))
            && pairs.iter().any(|(s, a)| same_song(&e.track, s) && (a.is_empty() || same_artist(&e.artist, a)))
    };
    let artist_known = |e: &&Entry| pairs.iter().any(|(s, a)| !a.is_empty() && same_song(&e.track, s) && same_artist(&e.artist, a));
    let ok: Vec<&Entry> = entries.iter().filter(fits).collect();

    let synced = ok
        .iter()
        .filter_map(|e| Some((e.off(dur), e.synced()?)))
        .filter(|(off, _)| *off <= MAX_DRIFT)
        .min_by(|a, b| a.0.total_cmp(&b.0));
    if let Some((_, text)) = synced {
        return Some(Pick::Synced(text.to_string()));
    }

    if let (Some(speed), true) = (speed, dur > 0.0) {
        // The original's length: the one most entries agree on.
        let originals: Vec<(u32, &str)> = ok
            .iter()
            .filter(|e| speed_of(&e.track).is_none())
            .filter_map(|e| Some((e.duration? as u32, e.synced()?)))
            .collect();
        let mut best: Option<(usize, u32, &str)> = None;
        for &(d, text) in &originals {
            let n = originals.iter().filter(|(d2, _)| d2.abs_diff(d) <= 1).count();
            if best.is_none_or(|(bn, _, _)| n > bn) {
                best = Some((n, d, text));
            }
        }
        if let Some((_, d, text)) = best.filter(|b| b.1 > 0) {
            let ratio = dur / d as f32;
            let fits = match speed {
                Speed::Slower => (1.02..=1.6).contains(&ratio),
                Speed::Faster => (0.6..=0.98).contains(&ratio),
            };
            if fits {
                return Some(Pick::Stretched(text.to_string(), ratio));
            }
        }
    }

    ok.iter()
        .filter(|e| artist_known(e))
        .filter_map(|e| {
            let text = match (e.plain(), e.synced()) {
                (Some(p), _) => p.to_string(),
                (None, Some(s)) => parse_lrc(s).lines.into_iter().map(|(_, w)| w).collect::<Vec<_>>().join("\n"),
                _ => return None,
            };
            Some((e.off(dur), text))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, text)| Pick::Plain(text))
}

/// Ask LRCLIB, most likely names first, and stop at the first timed match. A failed request
/// only counts as an error if nothing was found at all.
fn from_lrclib(q: &Query) -> Result<Option<Lyrics>, Fail> {
    let pairs = name_pairs(&q.title, &q.artist, q.from_video);
    let Some((song, artist)) = pairs.first().cloned() else { return Ok(None) };
    let dur = q.duration;
    let speed = speed_of(&q.title);

    // Exact asks first: LRCLIB matches the names itself, and a length within 2 seconds, so
    // what it sends back is trusted. Each name is tried as it is and bare ("Song" for
    // "Song (feat. X)", only the first artist).
    let mut exact: Vec<(String, String)> = Vec::new();
    for (s, a) in pairs.iter().take(2).filter(|(_, a)| !a.is_empty()) {
        for v in [(s.clone(), a.clone()), (bare_name(s), primary_artist(a).to_string())] {
            if !v.0.is_empty() && !exact.iter().any(|e| key(&e.0) == key(&v.0) && key(&e.1) == key(&v.1)) {
                exact.push(v);
            }
        }
    }
    exact.truncate(3);
    let mut urls: Vec<(String, bool)> = exact
        .iter()
        .map(|(s, a)| {
            let mut u = format!("https://lrclib.net/api/get?track_name={}&artist_name={}", enc(s), enc(a));
            if (1.0..=3600.0).contains(&dur) {
                u.push_str(&format!("&duration={}", dur.round() as u32));
            }
            (u, false)
        })
        .collect();
    // Then searches: forgiving about the song's name, and only the first artist.
    let first_search = urls.len();
    for (s, a) in &pairs {
        let a = primary_artist(a);
        let mut u = format!("https://lrclib.net/api/search?track_name={}", enc(s));
        if !a.is_empty() {
            u.push_str(&format!("&artist_name={}", enc(a)));
        }
        urls.push((u, true));
    }
    // A slowed or sped-up song: the original too, to stretch its timing.
    if speed.is_some() {
        let base = without_version(&song);
        if !base.is_empty() && base != song {
            let a = primary_artist(&artist);
            urls.insert((first_search + 1).min(urls.len()), (format!("https://lrclib.net/api/search?track_name={}&artist_name={}", enc(&base), enc(a)), true));
        }
    }

    let mut entries: Vec<Entry> = Vec::new();
    // Plain lyrics from an exact ask, if timed ones never turn up.
    let mut exact_plain: Option<String> = None;
    let mut error = None;
    for (k, (url, list)) in urls.into_iter().take(MAX_REQUESTS).enumerate() {
        // LRCLIB asks for a short pause between requests.
        if k > 0 {
            std::thread::sleep(Duration::from_millis(250));
        }
        match ask(&url) {
            Ok(Some(body)) if list => entries.extend(serde_json::from_str::<Vec<Entry>>(&body).unwrap_or_default()),
            Ok(Some(body)) => {
                let wanted = |e: &Entry| !e.instrumental && !q.avoid.is_some_and(|k| e.words_keys().contains(&k));
                if let Some(e) = serde_json::from_str::<Entry>(&body).ok().filter(wanted) {
                    if let Some(text) = e.synced().filter(|_| e.off(dur) <= MAX_DRIFT) {
                        return Ok(Some(parse_lrc(text)));
                    }
                    exact_plain = exact_plain.or_else(|| e.plain().map(String::from));
                    entries.push(e);
                }
            }
            Ok(None) => {}
            Err(f) => {
                // Still busy or offline after several tries: stop for now.
                error = Some(f);
                break;
            }
        }
        if let Some(Pick::Synced(text)) = choose(&entries, &pairs, dur, None, q.avoid) {
            return Ok(Some(parse_lrc(&text)));
        }
    }
    let found = match choose(&entries, &pairs, dur, speed, q.avoid) {
        Some(Pick::Synced(text)) => Some(parse_lrc(&text)),
        Some(Pick::Stretched(text, ratio)) => {
            let mut l = parse_lrc(&text);
            for line in &mut l.lines {
                line.0 *= ratio;
            }
            Some(l)
        }
        // Plain lyrics: the exact match's first.
        Some(Pick::Plain(text)) => Some(Lyrics::plain(exact_plain.as_deref().unwrap_or(&text))),
        None => exact_plain.map(|t| Lyrics::plain(&t)),
    };
    match (found, error) {
        (Some(l), _) if !l.lines.is_empty() => Ok(Some(l)),
        (_, Some(e)) => Err(e),
        _ => Ok(None),
    }
}

// -------------------------------------------------------------------------------------------
// Disk

fn dir() -> PathBuf {
    let d = store::cache_dir().join("lyrics");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn cache_name(title: &str, artist: &str, dur: f32) -> String {
    let id = format!("{}\n{}\n{}", key(&clean_title(title)), key(&clean_artist(artist)), dur.round() as i64);
    format!("{:016x}", store::hash_bytes(id.as_bytes()))
}

fn younger_than(p: &Path, days: u64) -> bool {
    p.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < Duration::from_secs(days * 86400))
}

fn kept(l: Lyrics) -> Option<Arc<Lyrics>> {
    (!l.lines.is_empty()).then(|| Arc::new(l))
}

/// The `.lrc` next to a song, if there is one.
fn sidecar(song: &Path) -> Option<Arc<Lyrics>> {
    let path = song.with_extension("lrc");
    let bytes = std::fs::read(&path).ok()?;
    kept(sidecar_lyrics(&path, &bytes))
}

// Keep a timing adjustment with the particular local file it came from.
fn timing_file(path: &Path) -> PathBuf {
    let id = store::hash_bytes(path.as_os_str().as_encoded_bytes());
    dir().join(format!("sidecar-{id:016x}.json"))
}

fn sidecar_lyrics(path: &Path, bytes: &[u8]) -> Lyrics {
    if let Some((source, lyrics)) = store::load_json::<(u64, Lyrics)>(&timing_file(path)) {
        if source == store::hash_bytes(bytes) {
            return lyrics;
        }
    }
    let (text, _, _) = encoding_rs::UTF_8.decode(bytes);
    parse_lrc(&text)
}

struct Files {
    timed: PathBuf,
    plain: PathBuf,
    miss: PathBuf,
}

fn files(q: &Query) -> Files {
    let name = cache_name(&q.title, &q.artist, q.duration);
    let d = dir();
    Files { timed: d.join(format!("{name}.lrc")), plain: d.join(format!("{name}.txt")), miss: d.join(format!("{name}.none")) }
}

/// What's known without asking: a `.lrc` file beside the song, lyrics saved earlier, or
/// that it wasn't found lately (unless `force`).
fn saved(q: &Query) -> Option<State> {
    if let Some(l) = q.song.as_deref().and_then(sidecar) {
        return Some(State::Found(l));
    }
    let f = files(q);
    let found = std::fs::read_to_string(&f.timed)
        .ok()
        .and_then(|t| kept(parse_lrc(&t)))
        .or_else(|| std::fs::read_to_string(&f.plain).ok().and_then(|t| kept(Lyrics::plain(&t))));
    if let Some(l) = found {
        keep_beside(q, &l);
        return Some(State::Found(l));
    }
    let missed = younger_than(&f.miss, MISS_DAYS) && std::fs::read_to_string(&f.miss).is_ok_and(|m| m.trim() == MATCHER);
    (!q.force && missed).then_some(State::Missing)
}

/// Keep lyrics whose timing was moved ("Earlier" / "Later"): Segno's own copy, and the `.lrc`
/// beside the song unless it's someone else's file. Return whether the change was saved.
pub fn keep_timing(q: &Query, previous: &Lyrics, l: &Lyrics) -> bool {
    if !l.synced {
        return false;
    }
    let text = l.to_lrc();
    let save_cache = || std::fs::write(files(q).timed, &text).is_ok();
    let Some(song) = &q.song else { return save_cache() };
    let path = song.with_extension("lrc");
    match std::fs::read(&path) {
        Ok(bytes) => {
            let current = sidecar_lyrics(&path, &bytes);
            if current.lines.is_empty() {
                return save_cache();
            }
            // Segno writes LRC timestamps in hundredths of a second.
            if current != *previous && current.to_lrc() != previous.to_lrc() {
                return false;
            }
            if q.beside && bytes.starts_with(SEGNO_TAG.as_bytes()) && write_sidecar(&path, &text, Some(&bytes)).is_ok() {
                let _ = std::fs::remove_file(timing_file(&path));
                save_cache();
                return true;
            }
            store::try_save_json(&timing_file(&path), &(store::hash_bytes(&bytes), l)).is_ok()
        }
        Err(e) if q.beside && e.kind() == std::io::ErrorKind::NotFound => {
            match write_sidecar(&path, &text, None) {
                Ok(()) => {
                    save_cache();
                    true
                }
                Err(e) => e.kind() != std::io::ErrorKind::AlreadyExists && save_cache(),
            }
        }
        Err(_) => save_cache(),
    }
}

/// Publish complete lyrics in one step. Only replace the Segno file we read.
fn write_sidecar(path: &Path, text: &str, existing: Option<&[u8]>) -> std::io::Result<()> {
    use std::io::{ErrorKind, Write};
    let mut builder = tempfile::Builder::new();
    builder.prefix(".segno-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut tmp = builder.tempfile_in(path.parent().unwrap_or(Path::new(".")))?;
    tmp.write_all(text.as_bytes())?;
    if let Some(original) = existing {
        let permissions = std::fs::metadata(path)?.permissions();
        if permissions.readonly() || std::fs::read(path)? != original {
            return Err(ErrorKind::PermissionDenied.into());
        }
        tmp.as_file().set_permissions(permissions)?;
        tmp.persist(path)?;
    } else {
        tmp.persist_noclobber(path)?;
    }
    Ok(())
}

/// Drop what's saved for a song: Segno's own copies, and a `.lrc` beside the song only if
/// Segno wrote it.
fn forget(q: &Query) {
    let f = files(q);
    for p in [&f.timed, &f.plain, &f.miss] {
        let _ = std::fs::remove_file(p);
    }
    if let Some(lrc) = q.song.as_deref().map(|s| s.with_extension("lrc")) {
        let _ = std::fs::remove_file(timing_file(&lrc));
        if std::fs::read_to_string(&lrc).is_ok_and(|t| t.starts_with(SEGNO_TAG)) {
            let _ = std::fs::remove_file(lrc);
        }
    }
}

/// Timed lyrics also go next to the song as a `.lrc` file (same name), so they stay with the
/// music, work offline and show in other players too. A file already there is never replaced.
fn keep_beside(q: &Query, l: &Lyrics) {
    let Some(song) = q.song.as_deref().filter(|_| q.beside && l.synced) else { return };
    let path = song.with_extension("lrc");
    if !path.exists() {
        let _ = write_sidecar(&path, &l.to_lrc(), None);
    }
}

/// Ask every place and keep the answer on disk. "Not found" is only remembered on the
/// `last_try`, and only when every place answered. Blocks on the network, so it runs on the worker.
fn from_site(q: &Query, last_try: bool) -> State {
    let f = files(q);
    let (found, heard) = ask_all(q);
    match found {
        Some((_, l)) => {
            keep_beside(q, &l);
            let _ = if l.synced {
                std::fs::write(&f.timed, l.to_lrc())
            } else {
                std::fs::write(&f.plain, l.lines.iter().map(|(_, w)| w.as_str()).collect::<Vec<_>>().join("\n"))
            };
            let _ = std::fs::remove_file(&f.miss);
            State::Found(Arc::new(l))
        }
        // Nobody answered, or LRCLIB was busy: not "not found", so it's asked again.
        None if heard.answered == 0 || heard.busy => State::Failed { busy: heard.busy },
        None => {
            if last_try && heard.complete {
                let _ = std::fs::write(&f.miss, MATCHER);
            }
            State::Missing
        }
    }
}

// -------------------------------------------------------------------------------------------
// Asking every place at once

/// The places asked, most trusted first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    YtMusic,
    Lrclib,
    NetEase,
}

const SOURCES: [Source; 3] = [Source::YtMusic, Source::Lrclib, Source::NetEase];
/// A place that didn't answer, while another did, is left alone this long.
const REST: Duration = Duration::from_secs(30 * 60);
/// Once timed lyrics are in hand, a more trusted place still asking gets this much longer.
const BETTER_WAIT: Duration = Duration::from_secs(8);
/// Most time one song's lookup takes; then the best so far.
const ALL_WAIT: Duration = Duration::from_secs(30);
/// A YouTube Music song this much longer or shorter isn't the same cut: its timing won't fit.
const YTM_DRIFT: f32 = 2.0;

static RESTING: std::sync::Mutex<[Option<Instant>; 3]> = std::sync::Mutex::new([None; 3]);

/// What one place said.
#[derive(Debug)]
enum Said {
    Found(Lyrics),
    Nothing,
    /// Couldn't ask it. `busy`: it said so (LRCLIB often does).
    Failed { busy: bool },
}

/// How a lookup went, besides what was found.
#[derive(Debug, Default, PartialEq)]
struct Heard {
    /// Places that answered (found something or not).
    answered: usize,
    /// Every place answered, apart from ones left alone for not answering lately.
    complete: bool,
    /// LRCLIB said it's busy.
    busy: bool,
}

/// How much lyrics from the place at `i` (in `SOURCES`) are trusted: lower is better. Timed
/// lyrics from anywhere beat plain ones.
fn rank(i: usize, l: &Lyrics) -> usize {
    if l.synced { i } else { SOURCES.len() + i }
}

/// Which answer to keep, once nothing still being asked could beat it. None: keep waiting.
/// Some(None): nothing was found. `asking`: the places asked.
fn settle(said: &[Option<Said>], asking: &[bool], avoid: Option<u64>) -> Option<Option<usize>> {
    let best = said
        .iter()
        .enumerate()
        .filter_map(|(i, s)| match s {
            Some(Said::Found(l)) if !l.lines.is_empty() && avoid != Some(l.words_key()) => Some((rank(i, l), i)),
            _ => None,
        })
        .min();
    // The best a place still being asked could do: timed lyrics.
    let waiting = (0..said.len()).filter(|&i| asking[i] && said[i].is_none()).min();
    match (best, waiting) {
        (_, None) => Some(best.map(|b| b.1)),
        (Some((r, i)), Some(w)) if r < w => Some(Some(i)),
        _ => None,
    }
}

fn resting(i: usize) -> bool {
    RESTING.lk()[i].is_some_and(|until| Instant::now() < until)
}

/// Ask every place that isn't resting, each on its own thread, and keep the most trusted
/// answer.
fn ask_all(q: &Query) -> (Option<(Source, Lyrics)>, Heard) {
    let (tx, rx) = channel::<(usize, Said)>();
    let mut asking = [false; 3];
    for (i, src) in SOURCES.into_iter().enumerate() {
        if resting(i) {
            continue;
        }
        asking[i] = true;
        let (q, tx) = (q.clone(), tx.clone());
        let spawned = std::thread::Builder::new().name("lyrics-source".into()).spawn(move || {
            let said = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask_source(src, &q))).unwrap_or(Said::Failed { busy: false });
            let _ = tx.send((i, said));
        });
        if spawned.is_err() {
            asking[i] = false;
        }
    }
    drop(tx);
    let mut said: [Option<Said>; 3] = [None, None, None];
    let start = Instant::now();
    let mut deadline = start + ALL_WAIT;
    let pick = loop {
        if let Some(pick) = settle(&said, &asking, q.avoid) {
            break pick;
        }
        let now = Instant::now();
        match rx.recv_timeout(deadline.saturating_duration_since(now)) {
            Ok((i, s)) => {
                if matches!(&s, Said::Found(l) if l.synced) {
                    deadline = deadline.min(Instant::now() + BETTER_WAIT);
                }
                said[i] = Some(s);
            }
            // Out of time, or every place is done: the best so far.
            Err(_) => {
                let done: Vec<bool> = (0..3).map(|i| asking[i] && said[i].is_some()).collect();
                break settle(&said, &done, q.avoid).flatten();
            }
        }
    };
    let answered = said.iter().filter(|s| matches!(s, Some(Said::Found(_) | Said::Nothing))).count();
    let heard = Heard {
        answered,
        complete: (0..3).all(|i| !asking[i] || matches!(said[i], Some(Said::Found(_) | Said::Nothing))),
        busy: matches!(said[1], Some(Said::Failed { busy: true })),
    };
    // A place that failed while another answered is the problem, not the connection: leave it
    // alone for a while. A busy LRCLIB gets asked again (it usually clears up quickly).
    if answered > 0 {
        let mut rest = RESTING.lk();
        for (i, s) in said.iter().enumerate() {
            if matches!(s, Some(Said::Failed { busy: false })) {
                eprintln!("lyrics: {:?} didn't answer; leaving it alone for a while", SOURCES[i]);
                rest[i] = Some(Instant::now() + REST);
            }
        }
    }
    let found = pick.and_then(|i| match said[i].take() {
        Some(Said::Found(l)) => Some((SOURCES[i], l)),
        _ => None,
    });
    (found, heard)
}

fn ask_source(src: Source, q: &Query) -> Said {
    let said = match src {
        Source::YtMusic => from_ytmusic(q).map_err(|e| (e, false)),
        Source::Lrclib => from_lrclib(q).map_err(|f| match f {
            Fail::Busy => ("busy".to_string(), true),
            Fail::Offline(e) => (e, false),
        }),
        Source::NetEase => from_netease(q).map_err(|e| (e, false)),
    };
    match said {
        Ok(Some(l)) if !l.lines.is_empty() => Said::Found(l),
        Ok(_) => Said::Nothing,
        Err((e, busy)) => {
            eprintln!("lyrics: {src:?}: {e}");
            Said::Failed { busy }
        }
    }
}

/// Timed lines from YouTube Music, tidied like any `.lrc` (pauses kept, none at the edges).
fn from_lines(lines: Vec<(f32, String)>) -> Lyrics {
    let lines = lines
        .into_iter()
        .map(|(t, w)| (t, if w.chars().all(|c| matches!(c, '♪' | '♫' | '♬') || c.is_whitespace()) { String::new() } else { w }))
        .collect();
    parse_lrc(&Lyrics { lines, synced: true }.to_lrc())
}

fn from_words(w: crate::ytmusic::Words, fits: bool) -> Lyrics {
    match w {
        crate::ytmusic::Words::Timed(lines) if fits => from_lines(lines),
        // Timed for another cut of the song: the words are still right.
        crate::ytmusic::Words::Timed(lines) => Lyrics::plain(&lines.into_iter().map(|(_, w)| w).collect::<Vec<_>>().join("\n")),
        crate::ytmusic::Words::Plain(text) => Lyrics::plain(&text),
    }
}

/// YouTube Music. The video the song plays from, when known: if it's the official song, its own
/// lyrics. If it's a music video, its song (found by YouTube Music's clean names for it), whose
/// timing only counts when it's the same length. Without a video, the song found by name.
fn from_ytmusic(q: &Query) -> Result<Option<Lyrics>, String> {
    use crate::ytmusic as ytm;
    let dur = q.duration;
    let fits = |d: f32| dur <= 0.0 || d <= 0.0 || (d - dur).abs() <= YTM_DRIFT;
    // A music video's own words, if its song has none: never timed.
    let mut video_words: Option<String> = None;
    let names = match q.video.as_deref() {
        Some(id) => {
            let t = ytm::track(id)?;
            if t.song {
                let Some(b) = &t.lyrics else { return Ok(None) };
                return Ok(ytm::lyrics(b)?.map(|w| from_words(w, fits(t.duration))));
            }
            video_words = t.lyrics.clone();
            (t.title, t.artist)
        }
        None => match name_pairs(&q.title, &q.artist, q.from_video).into_iter().next() {
            Some(p) => p,
            None => return Ok(None),
        },
    };
    let (song, artist) = names;
    let words = format!("{song} {}", primary_artist(&artist)).trim().to_string();
    let found = if words.is_empty() { Vec::new() } else { ytm::search_songs(&words)? };
    let twin = found.iter().find(|s| same_song(&s.title, &song) && (artist.is_empty() || same_artist(&s.artist, &artist)) && fits(s.duration));
    if let Some(s) = twin {
        let t = ytm::track(&s.id)?;
        if let Some(b) = &t.lyrics {
            if let Some(w) = ytm::lyrics(b)? {
                return Ok(Some(from_words(w, fits(t.duration.max(s.duration)))));
            }
        }
    }
    match video_words {
        Some(b) => Ok(ytm::lyrics(&b)?.map(|w| from_words(w, false))),
        None => Ok(None),
    }
}

/// NetEase: the song by name and about the same length, and only its timed lyrics (the rest of
/// what it has, the other places have too).
fn from_netease(q: &Query) -> Result<Option<Lyrics>, String> {
    let Some((song, artist)) = name_pairs(&q.title, &q.artist, q.from_video).into_iter().next() else { return Ok(None) };
    let dur = q.duration;
    let found = crate::netease::search(format!("{song} {}", primary_artist(&artist)).trim())?;
    let twin = found.iter().find(|s| {
        same_song(&s.title, &song) && (artist.is_empty() || same_artist(&s.artist, &artist)) && (dur <= 0.0 || (s.duration - dur).abs() <= MAX_DRIFT)
    });
    let Some(s) = twin else { return Ok(None) };
    let Some(lrc) = crate::netease::lyrics(s.id)? else { return Ok(None) };
    let l = parse_lrc(&lrc);
    // "纯音乐，请欣赏" (an instrumental) and other one-liners aren't lyrics.
    let lines = l.lines.iter().filter(|(_, w)| !w.is_empty()).count();
    let timed = l.lines.iter().any(|(t, _)| *t > 0.0);
    Ok((l.synced && timed && lines > 2).then_some(l))
}

/// Delete saved lyrics nobody has needed for months, so the folder doesn't grow forever.
fn tidy() {
    let Ok(rd) = std::fs::read_dir(dir()) else { return };
    for e in rd.flatten() {
        if !younger_than(&e.path(), KEEP_DAYS) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stamps_tags_and_repeats() {
        let l = parse_lrc("\u{feff}[ar:Someone]\n[ti:Song]\n[00:01.50]Hello\n[00:10.00][00:30.25]Chorus line\n[01:05]Last\n[01:09.123]\n");
        assert!(l.synced);
        assert_eq!(
            l.lines,
            vec![(1.5, "Hello".into()), (10.0, "Chorus line".into()), (30.25, "Chorus line".into()), (65.0, "Last".into())]
        );
    }

    #[test]
    fn keeps_pauses_but_not_at_the_edges() {
        let l = parse_lrc("[00:00.00]\n[00:05.00]One\n[00:09.00]\n[00:12.00]Two\n[00:20.00]\n");
        assert_eq!(l.lines, vec![(5.0, "One".into()), (9.0, String::new()), (12.0, "Two".into())]);
    }

    #[test]
    fn offset_and_word_stamps() {
        let l = parse_lrc("[offset:500]\n[00:02.00]<00:02.00>Hel<00:02.40>lo <3 you\n");
        assert_eq!(l.lines, vec![(1.5, "Hello <3 you".into())]);
    }

    #[test]
    fn not_lyrics() {
        assert!(parse_lrc("Just some words\nwith no times").lines.is_empty());
        assert!(parse_lrc("[verse]\nwords").lines.is_empty());
        assert!(parse_lrc("[00:1.2.3]bad\n[:10]bad\n[00:.5]bad").lines.is_empty());
        assert_eq!(parse_lrc("[00:04.00][Chorus] la").lines, vec![(4.0, "[Chorus] la".into())]);
    }

    #[test]
    fn plain_lyrics() {
        let l = Lyrics::plain("\n\nFirst  line\nSecond\n\n\n\nThird\n\n");
        assert!(!l.synced);
        let words: Vec<&str> = l.lines.iter().map(|(_, w)| w.as_str()).collect();
        assert_eq!(words, vec!["First line", "Second", "", "Third"]);
        assert_eq!(l.line_at(50.0), None);
        assert_eq!(l.next_start(None), None);
    }

    #[test]
    fn saves_as_lrc_and_back() {
        let l = Lyrics { lines: vec![(59.996, "a".into()), (61.5, "b".into()), (600.0, String::new()), (601.0, "c".into())], synced: true };
        assert_eq!(l.to_lrc(), "[re:Segno]\n[01:00.00]a\n[01:01.50]b\n[10:00.00]\n[10:01.00]c\n");
        assert_eq!(parse_lrc(&l.to_lrc()).lines.len(), 4);
    }

    #[test]
    fn finds_the_line_being_sung() {
        let l = parse_lrc("[00:05.00]a\n[00:10.00]b\n[00:15.00]c");
        assert_eq!(l.line_at(0.0), None);
        assert_eq!(l.line_at(5.0), Some(0));
        assert_eq!(l.line_at(12.0), Some(1));
        assert_eq!(l.line_at(99.0), Some(2));
        assert_eq!(l.next_start(None), Some(5.0));
        assert_eq!(l.next_start(Some(1)), Some(15.0));
        assert_eq!(l.next_start(Some(2)), None);
    }

    #[test]
    fn wraps_between_words() {
        // Every letter 1 wide, a space 1 wide.
        let w = |s: &str| s.chars().count() as f32;
        assert_eq!(wrap_words("one two three four", 9.0, w), vec!["one two", "three", "four"]);
        assert_eq!(wrap_words("short", 9.0, w), vec!["short"]);
        assert_eq!(wrap_words("", 9.0, w), vec![""]);
        // Too long for a row: broken between letters, then carries on.
        assert_eq!(wrap_words("ab 一二三四五六七 cd", 4.0, w), vec!["ab", "一二三四", "五六七", "cd"]);
    }

    #[test]
    fn cleans_names() {
        assert_eq!(clean_title("Blinding Lights (Official Video) [HD]"), "Blinding Lights");
        assert_eq!(clean_title("Song (feat. Someone)"), "Song (feat. Someone)");
        assert_eq!(clean_title("Total Eclipse (Eclipse Remix)"), "Total Eclipse (Eclipse Remix)");
        assert_eq!(clean_title("Song - 2011 Remaster"), "Song");
        assert_eq!(clean_title("addiction (Slowed)"), "addiction (Slowed)");
        assert_eq!(without_version("addiction (Slowed + Reverb)"), "addiction");
        assert_eq!(without_version("addiction - Sped Up"), "addiction");
        assert_eq!(clean_artist("The Weeknd - Topic"), "The Weeknd");
        assert_eq!(clean_artist("AdeleVEVO"), "Adele");
        assert_eq!(clean_artist("VEVO"), "VEVO");
        assert_eq!(primary_artist("MARWAN PABLO x LEGE-CY x HATEM BAS"), "MARWAN PABLO");
        assert_eq!(primary_artist("مروان بابلو و ليجي-سي"), "مروان بابلو");
        assert_eq!(primary_artist("Calvin Harris, Dua Lipa"), "Calvin Harris");
        assert_eq!(primary_artist("Xavier"), "Xavier");
        assert_eq!(speed_of("Song (Slowed + Reverb)"), Some(Speed::Slower));
        assert_eq!(speed_of("Song - sped up"), Some(Speed::Faster));
        assert_eq!(speed_of("Song (Live)"), None);
    }

    #[test]
    fn matches_names_loosely() {
        assert!(same_artist("Marwan Pablo, Lege-Cy, HatemBas", "MARWAN PABLO x LEGE-CY x HATEM BAS"));
        assert!(same_artist("Simon & Garfunkel", "Simon & Garfunkel"));
        assert!(!same_artist("Kanye West", "LONOWN"));
        assert!(same_song("addiction - Slowed", "addiction (Slowed)"));
        assert!(same_song("Shoft Kalam", "SHOFT KALAM"));
        assert!(same_song("Song (feat. X)", "Song"));
        assert!(!same_song("Addictions", "Addiction"));
    }

    #[test]
    fn video_titles_become_song_and_artist() {
        let p = |t: &str, a: &str, v: bool| name_pairs(t, a, v);
        // A "|" title in two languages, song first in both halves.
        let pairs = p("SHOFT KALAM - MARWAN PABLO x LEGE-CY x HATEM BAS | شفت كلام - مروان بابلو و ليجي-سي و حاتم بس", "Marwan Pablo", true);
        assert_eq!(pairs[0], ("SHOFT KALAM".into(), "MARWAN PABLO x LEGE-CY x HATEM BAS".into()));
        assert_eq!(pairs[1], ("شفت كلام".into(), "مروان بابلو و ليجي-سي و حاتم بس".into()));
        // The same song saved with the names mixed up: "SHOFT KALAM" ended up as the artist.
        let pairs = p("MARWAN PABLO x LEGE-CY x HATEM BAS | شفت كلام - مروان بابلو و ليجي-سي و حاتم بس", "SHOFT KALAM", false);
        assert_eq!(pairs[0], ("SHOFT KALAM".into(), "MARWAN PABLO x LEGE-CY x HATEM BAS".into()));
        // A repost channel: the title has the real names.
        let pairs = p("LONOWN - addiction (Official Video)", "Trap Nation", true);
        assert_eq!(pairs[0], ("addiction".into(), "LONOWN".into()));
        // A song with good tags is asked about as it is first.
        let pairs = p("Mr. Brightside - Live", "The Killers", false);
        assert_eq!(pairs[0], ("Mr. Brightside - Live".into(), "The Killers".into()));
        // No dash, no "|": just the title and artist.
        assert_eq!(p("Shape of You", "Ed Sheeran", false), vec![("Shape of You".to_string(), "Ed Sheeran".to_string())]);
    }

    fn entry(track: &str, artist: &str, dur: f64, synced: Option<&str>, plain: Option<&str>) -> Entry {
        Entry { track: track.into(), artist: artist.into(), duration: Some(dur), instrumental: false, synced: synced.map(String::from), plain: plain.map(String::from) }
    }

    #[test]
    fn picks_the_right_lyrics() {
        let pairs = vec![("Shoft Kalam".to_string(), "Marwan Pablo".to_string())];
        let list = vec![
            entry("Shoft Kalam", "Marwan Pablo", 210.0, None, Some("plain")),
            entry("Shoft Kalam", "Marwan Pablo, Lege-Cy, HatemBas", 209.0, Some("[00:01.00]timed"), None),
            entry("Shoft Kalam", "Someone Else", 210.0, Some("[00:01.00]wrong artist"), None),
        ];
        assert_eq!(choose(&list, &pairs, 210.0, None, None), Some(Pick::Synced("[00:01.00]timed".into())));
        // Another cut of the song: timing would drift, so plain lyrics instead.
        assert_eq!(choose(&list, &pairs, 260.0, None, None), Some(Pick::Plain("plain".into())));
        // A different song with the same name doesn't count.
        let other = vec![entry("Addiction", "Kanye West", 264.0, Some("[00:01.00]no"), Some("no"))];
        let pairs = vec![("addiction".to_string(), "LONOWN".to_string())];
        assert_eq!(choose(&other, &pairs, 264.0, None, None), None);
    }

    #[test]
    fn wrong_lyrics_are_skipped() {
        let pairs = vec![("Song".to_string(), "Artist".to_string())];
        let list = vec![entry("Song", "Artist", 200.0, Some("[00:01.00]Wrong words"), None), entry("Song", "Artist", 201.0, Some("[00:01.00]Right words"), None)];
        let wrong = parse_lrc("[00:05.00]wrong WORDS").words_key();
        assert_eq!(choose(&list, &pairs, 200.0, None, None), Some(Pick::Synced("[00:01.00]Wrong words".into())));
        assert_eq!(choose(&list, &pairs, 200.0, None, Some(wrong)), Some(Pick::Synced("[00:01.00]Right words".into())));
    }

    #[test]
    fn stretches_the_original_for_a_slowed_version() {
        let pairs = vec![("addiction (Slowed)".to_string(), "LONOWN".to_string())];
        let list = vec![
            entry("addiction", "LONOWN", 209.0, Some("[00:10.00]a"), None),
            entry("addiction", "LONOWN", 209.0, Some("[00:10.00]a"), None),
            entry("addiction", "LONOWN", 355.0, Some("[00:10.00]extended"), None),
        ];
        match choose(&list, &pairs, 251.0, Some(Speed::Slower), None) {
            Some(Pick::Stretched(text, r)) => {
                assert_eq!(text, "[00:10.00]a");
                assert!((r - 251.0 / 209.0).abs() < 1e-4);
            }
            other => panic!("{other:?}"),
        }
        // Timed lyrics made for the slowed version itself come first.
        let mut with_own = list;
        with_own.push(entry("addiction - Slowed", "LONOWN", 250.0, Some("[00:12.00]own"), None));
        assert_eq!(choose(&with_own, &pairs, 251.0, Some(Speed::Slower), None), Some(Pick::Synced("[00:12.00]own".into())));
    }

    #[test]
    fn track_numbers_from_file_names() {
        assert_eq!(strip_track_number("01 Coastline"), "Coastline");
        assert_eq!(strip_track_number("1. Song"), "Song");
        assert_eq!(strip_track_number("03 - Song"), "Song");
        assert_eq!(strip_track_number("12_Song"), "Song");
        assert_eq!(strip_track_number("7 Rings"), "7 Rings");
        assert_eq!(strip_track_number("22"), "22");
        assert_eq!(strip_track_number("1979"), "1979");
        assert_eq!(strip_track_number("99 Problems"), "99 Problems");
        assert_eq!(bare_name("Mamushi (feat. Yuki Chiba)"), "Mamushi");
        assert_eq!(bare_name("Song - Radio Edit"), "Song");
        assert_eq!(bare_name("Song feat. X"), "Song");
    }

    #[test]
    fn timed_lyrics_go_next_to_the_song_once() {
        let dir = std::env::temp_dir().join(format!("segno-beside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut q = query(1, false);
        q.song = Some(dir.join("a.mp3"));
        q.beside = true;
        keep_beside(&q, &Lyrics::plain("not timed"));
        assert!(!dir.join("a.lrc").exists());
        keep_beside(&q, &parse_lrc("[00:01.00]one"));
        assert_eq!(std::fs::read_to_string(dir.join("a.lrc")).unwrap(), "[re:Segno]\n[00:01.00]one\n");
        // Never replaces a file that's there.
        keep_beside(&q, &parse_lrc("[00:02.00]two"));
        assert_eq!(std::fs::read_to_string(dir.join("a.lrc")).unwrap(), "[re:Segno]\n[00:01.00]one\n");
        // "Wrong lyrics?" removes Segno's own file, never someone else's.
        forget(&q);
        assert!(!dir.join("a.lrc").exists());
        std::fs::write(dir.join("a.lrc"), "[00:01.00]mine").unwrap();
        forget(&q);
        assert!(dir.join("a.lrc").exists());
        q.beside = false;
        std::fs::remove_file(dir.join("a.lrc")).unwrap();
        keep_beside(&q, &parse_lrc("[00:01.00]one"));
        assert!(!dir.join("a.lrc").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encodes_for_urls() {
        assert_eq!(enc("Beyoncé & Jay-Z"), "Beyonc%C3%A9%20%26%20Jay-Z");
    }

    #[test]
    fn cache_names_ignore_video_talk() {
        assert_eq!(cache_name("Song (Official Video)", "ArtistVEVO", 200.2), cache_name("song", "artist", 199.8));
        assert_ne!(cache_name("Song", "Artist", 200.0), cache_name("Song", "Artist", 230.0));
    }

    fn query(id: u64, force: bool) -> Query {
        Query { id, song: None, title: "t".into(), artist: "a".into(), from_video: false, video: None, duration: 100.0, force, beside: false, avoid: None, ahead: false }
    }

    /// Runs the worker loop with a pretend LRCLIB that finds every song on the second ask.
    fn worker_with_fake_site() -> (Sender<Query>, std::sync::mpsc::Receiver<(u64, String)>, Arc<std::sync::Mutex<Vec<(u64, bool)>>>) {
        let (tx, rx) = channel::<Query>();
        let (out_tx, out_rx) = channel();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&asked);
        std::thread::spawn(move || {
            let look = move |q: &Query, last_try: bool| {
                let mut a = log.lock().unwrap();
                let before = a.iter().filter(|(id, _)| *id == q.id).count();
                a.push((q.id, last_try || q.force));
                if before > 0 {
                    Step::Done(State::Found(Arc::new(Lyrics::plain("found"))))
                } else if last_try || q.force {
                    Step::Done(State::Missing)
                } else {
                    Step::NotYet
                }
            };
            run(rx, move |id, st| { let _ = out_tx.send((id, format!("{st:?}").chars().take(5).collect())); }, look, Duration::from_millis(60));
        });
        (tx, out_rx, asked)
    }

    #[test]
    fn asks_again_a_little_later() {
        let (tx, out, asked) = worker_with_fake_site();
        tx.send(query(1, false)).unwrap();
        // Nothing yet: it waits and asks again, then answers.
        assert!(out.recv_timeout(Duration::from_millis(30)).is_err());
        assert_eq!(out.recv_timeout(Duration::from_secs(2)).unwrap(), (1, "Found".into()));
        assert_eq!(*asked.lock().unwrap(), vec![(1, false), (1, true)]);
    }

    #[test]
    fn a_new_song_drops_the_follow_up() {
        let (tx, out, asked) = worker_with_fake_site();
        tx.send(query(1, false)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        tx.send(query(2, true)).unwrap();
        // "Try again" (force) on song 2 is its last try: no waiting.
        assert_eq!(out.recv_timeout(Duration::from_secs(2)).unwrap(), (2, "Missi".into()));
        assert!(out.recv_timeout(Duration::from_millis(150)).is_err());
        assert_eq!(*asked.lock().unwrap(), vec![(1, false), (2, true)]);
    }

    #[test]
    fn reads_ahead_quietly() {
        let (tx, out, asked) = worker_with_fake_site();
        let mut ahead = query(7, false);
        ahead.ahead = true;
        tx.send(ahead).unwrap();
        // Looked up once: no answer sent back, no asking again later.
        assert!(out.recv_timeout(Duration::from_millis(200)).is_err());
        assert_eq!(*asked.lock().unwrap(), vec![(7, false)]);
        // The song playing still gets its answer.
        tx.send(query(1, true)).unwrap();
        assert_eq!(out.recv_timeout(Duration::from_secs(2)).unwrap(), (1, "Missi".into()));
    }

    #[test]
    fn timing_moves_and_stays_in_order() {
        let l = parse_lrc("[00:00.30]a\n[00:01.00]b\n[00:05.00]c");
        let later = l.shifted(0.5);
        assert_eq!(later.lines.iter().map(|x| x.0).collect::<Vec<_>>(), vec![0.8, 1.5, 5.5]);
        let earlier = l.shifted(-0.5);
        assert_eq!(earlier.lines.iter().map(|x| x.0).collect::<Vec<_>>(), vec![0.0, 0.5, 4.5]);
        assert!(earlier.synced);
    }

    #[test]
    fn utf16_sidecar_lyrics_keep_their_text_and_timing() {
        let dir = std::env::temp_dir().join(format!("segno-utf16-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let song = dir.join("song.mp3");
        let path = song.with_extension("lrc");
        let mut q = query(1, false);
        q.song = Some(song.clone());
        q.title = format!("utf16-sidecar-{}", std::process::id());

        let text = "[00:01.25]أول سطر\r\n[00:03.50]ثاني سطر 🎵\r\n";
        let expected = parse_lrc(text);
        for (bom, little_endian) in [([0xff, 0xfe], true), ([0xfe, 0xff], false)] {
            let mut bytes = bom.to_vec();
            for unit in text.encode_utf16() {
                bytes.extend(if little_endian { unit.to_le_bytes() } else { unit.to_be_bytes() });
            }
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(*sidecar(&song).unwrap(), expected);
            q.beside = little_endian;
            let moved = expected.shifted(0.5);
            // A failed save leaves the current timing available for a retry.
            let blocked = timing_file(&path).with_extension("tmp");
            std::fs::create_dir(&blocked).unwrap();
            assert!(!keep_timing(&q, &expected, &moved));
            assert_eq!(*sidecar(&song).unwrap(), expected);
            std::fs::remove_dir(blocked).unwrap();
            assert!(keep_timing(&q, &expected, &moved));
            let Some(State::Found(reloaded)) = saved(&q) else { panic!("missing lyrics") };
            assert_eq!(*reloaded, moved);
            let twice = moved.shifted(0.5);
            assert!(keep_timing(&q, &moved, &twice));
            assert_eq!(*sidecar(&song).unwrap(), twice);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);

            let other_song = dir.join("other.mp3");
            std::fs::write(other_song.with_extension("lrc"), &bytes).unwrap();
            assert_eq!(*sidecar(&other_song).unwrap(), expected);
            std::fs::write(&path, "[00:09.00]edited").unwrap();
            let cache = files(&q).timed;
            std::fs::write(&cache, expected.to_lrc()).unwrap();
            assert!(!keep_timing(&q, &twice, &moved));
            assert_eq!(std::fs::read_to_string(cache).unwrap(), expected.to_lrc());
            assert_eq!(*sidecar(&song).unwrap(), parse_lrc("[00:09.00]edited"));
            std::fs::write(&path, &bytes).unwrap();
            forget(&q);
            assert_eq!(*sidecar(&song).unwrap(), expected);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn timing_uses_the_cache_when_the_sidecar_has_no_lyrics() {
        let dir = tempfile::tempdir().unwrap();
        let song = dir.path().join("track.mp3");
        let path = song.with_extension("lrc");
        let mut q = query(1, false);
        q.song = Some(song);
        q.title = format!("sidecar-cache-{}", std::process::id());
        let original = parse_lrc("[00:01.00]hello");
        let moved = original.shifted(0.5);

        std::fs::write(&path, "").unwrap();
        std::fs::write(files(&q).timed, original.to_lrc()).unwrap();
        assert!(keep_timing(&q, &original, &moved));
        let Some(State::Found(reloaded)) = saved(&q) else { panic!("missing cached lyrics") };
        assert_eq!(*reloaded, moved);
        assert_eq!(std::fs::read(&path).unwrap(), b"");

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(keep_timing(&q, &moved, &original));
        let Some(State::Found(reloaded)) = saved(&q) else { panic!("missing cached lyrics") };
        assert_eq!(*reloaded, original);

        std::fs::remove_dir(&path).unwrap();
        q.beside = true;
        assert!(keep_timing(&q, &original, &moved));
        assert_eq!(write_sidecar(&path, "other lyrics", None).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert!(write_sidecar(&path, "other lyrics", Some(b"stale contents")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), moved.to_lrc());
        assert!(keep_timing(&q, &moved, &original));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original.to_lrc());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        std::fs::remove_file(&path).unwrap();
        q.beside = false;
        let Some(State::Found(reloaded)) = saved(&q) else { panic!("missing adjusted cache") };
        assert_eq!(*reloaded, original);
        forget(&q);
    }

    #[test]
    fn sidecar_beats_everything() {
        let dir = std::env::temp_dir().join(format!("segno-lrc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.b.lrc"), "[00:01.00]mine").unwrap();
        let q = Query {
            id: 1,
            song: Some(dir.join("a.b.mp3")),
            title: "x".into(),
            artist: "y".into(),
            from_video: false,
            video: None,
            duration: 100.0,
            force: false,
            beside: true,
            avoid: None,
            ahead: false,
        };
        match saved(&q) {
            Some(State::Found(l)) => assert_eq!(l.lines, vec![(1.0, "mine".into())]),
            s => panic!("{s:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn timed(w: &str) -> Lyrics {
        Lyrics { lines: vec![(1.0, w.into())], synced: true }
    }

    fn plain(w: &str) -> Lyrics {
        Lyrics { lines: vec![(0.0, w.into())], synced: false }
    }

    #[test]
    fn the_most_trusted_answer_wins_without_waiting_for_worse() {
        let all = [true, true, true];
        // YouTube Music's timed lyrics: nothing could beat them, so no waiting for the others.
        assert_eq!(settle(&[Some(Said::Found(timed("a"))), None, None], &all, None), Some(Some(0)));
        // LRCLIB's timed lyrics: YouTube Music could still have better ones, NetEase couldn't.
        assert_eq!(settle(&[None, Some(Said::Found(timed("b"))), None], &all, None), None);
        assert_eq!(settle(&[Some(Said::Nothing), Some(Said::Found(timed("b"))), None], &all, None), Some(Some(1)));
        // Timed lyrics from anywhere beat plain ones from YouTube Music.
        let said = [Some(Said::Found(plain("a"))), Some(Said::Failed { busy: true }), Some(Said::Found(timed("c")))];
        assert_eq!(settle(&said, &all, None), Some(Some(2)));
        // Plain lyrics wait for everyone, since anyone might have timed ones.
        assert_eq!(settle(&[Some(Said::Found(plain("a"))), None, Some(Said::Nothing)], &all, None), None);
        // A place resting isn't waited for.
        assert_eq!(settle(&[None, Some(Said::Found(timed("b"))), None], &[false, true, true], None), Some(Some(1)));
        // "Wrong lyrics?": those words are passed over.
        let wrong = timed("a").words_key();
        assert_eq!(settle(&[Some(Said::Found(timed("a"))), Some(Said::Found(timed("b"))), Some(Said::Nothing)], &all, Some(wrong)), Some(Some(1)));
        assert_eq!(settle(&[Some(Said::Nothing), Some(Said::Nothing), Some(Said::Nothing)], &all, None), Some(None));
    }

    #[test]
    fn youtube_music_lines_are_tidied() {
        let l = from_lines(vec![(0.0, "♪".into()), (1.11, "First".into()), (4.0, "♪".into()), (6.5, "Second".into()), (9.0, " ♪ ".into())]);
        assert!(l.synced);
        assert_eq!(l.lines, vec![(1.11, "First".into()), (4.0, String::new()), (6.5, "Second".into())]);
        // Timed for another cut: kept as words only.
        let w = from_words(crate::ytmusic::Words::Timed(vec![(1.0, "One".into()), (2.0, "Two".into())]), false);
        assert!(!w.synced);
        assert_eq!(w.lines.len(), 2);
    }

    /// The shared list of hard songs (tests/data/tricky-songs.json, also used by the Android
    /// app), asked for real. Needs the internet, so it runs on GitHub ("Lyrics live check"):
    /// `cargo test --release -- --ignored --nocapture live_`.
    #[test]
    #[ignore]
    fn live_tricky_songs() {
        #[derive(Deserialize)]
        struct Case {
            title: String,
            artist: String,
            duration: f32,
            #[serde(default)]
            video: Option<String>,
            #[serde(default)]
            from_video: bool,
            expect: String,
        }
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/tricky-songs.json");
        let cases: Vec<Case> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut wrong = Vec::new();
        for c in cases {
            let q = Query { title: c.title.clone(), artist: c.artist.clone(), from_video: c.from_video, video: c.video.clone(), duration: c.duration, ..Default::default() };
            let at = Instant::now();
            let (found, heard) = ask_all(&q);
            let got = match &found {
                Some((src, l)) => {
                    let first = l.lines.iter().find(|(_, w)| !w.is_empty()).map_or(String::new(), |(t, w)| format!("{t:.2}s \"{w}\""));
                    format!("{} from {src:?}, {} lines, first {first}", if l.synced { "timed" } else { "plain" }, l.lines.len())
                }
                None => "nothing".into(),
            };
            println!("{} – {}\n    {got}  ({:.1}s, {heard:?})", c.artist, c.title, at.elapsed().as_secs_f32());
            let ok = match c.expect.as_str() {
                "timed" => found.as_ref().is_some_and(|(_, l)| l.synced),
                "words" => found.is_some(),
                "none" => found.is_none(),
                _ => true,
            };
            if !ok {
                wrong.push(format!("{} – {}: wanted {}, got {got}", c.artist, c.title, c.expect));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
