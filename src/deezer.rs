//! What YouTube Music does not tell a visitor, looked up on Deezer's public API (no account): a song's
//! ISRC (which octo-fiesta's MusicBrainz lookup starts from), BPM and explicit flag, an album's UPC,
//! release date and discs. Only for what octo-fiesta reads before a download (a song's details, an
//! album page), not for searches. Best effort: a song Deezer does not have, or a slow answer, leaves it
//! as YouTube gave it.

use innertube_music as yt;
use serde_json::Value;

use crate::youtube::{run, Kept};

const API: &str = "https://api.deezer.com";

/// How far a song's length on Deezer may be from YouTube's, in seconds: the same recording differs by
/// a few seconds of silence.
const SLACK: i64 = 7;

/// What Deezer adds to a song.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SongFacts {
    pub isrc: Option<String>,
    pub bpm: Option<u32>,
    pub explicit: bool,
    /// `YYYY-MM-DD`.
    pub release_date: Option<String>,
    pub disc: Option<u32>,
}

/// What Deezer adds to an album: its date and UPC, and its songs in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumFacts {
    pub upc: Option<String>,
    pub release_date: Option<String>,
    pub songs: Vec<(String, u32, SongFacts)>,
}

/// The search started from a release card. The album page must confirm the query.
pub struct AlbumSearch<'a> {
    path: String,
    answer: Box<dyn FnOnce() -> Option<Value> + 'a>,
}

fn album_artist(album: &yt::Album) -> &str {
    album.artists.first().map_or(album.artist.as_str(), |a| &a.name)
}

fn album_path(artist: &str, title: &str) -> String {
    format!("/search/album?q={}&limit=15", query(&[("artist", artist), ("album", title)]))
}

pub struct Deezer<H> {
    listed: Kept<String, String, 512>,
    pub(crate) http: H,
    songs: Kept<String, Option<SongFacts>>,
    albums: Kept<String, Option<AlbumFacts>>,
}

impl<H: yt::Http + Sync> Deezer<H>
where
    H::Error: std::fmt::Display,
{
    pub fn new(http: H) -> Self {
        Deezer { http, listed: Kept::new(), songs: Kept::new(), albums: Kept::new() }
    }

    /// Song `title` by `artist`, `seconds` long, on `album` if Deezer has it there.
    pub fn song(&self, artist: &str, title: &str, album: Option<&str>, seconds: u32) -> Option<SongFacts> {
        let key = format!("{artist}\t{title}\t{}\t{seconds}", album.unwrap_or(""));
        self.songs.get_or(&key, || Ok(self.find_song(artist, title, album, seconds))).ok().flatten()
    }

    pub fn list_album(&self, album: &yt::Album) {
        let artist = album_artist(album);
        if !artist.is_empty() && !album.title.is_empty() {
            let _ = self.listed.get_or(&album.id, || Ok(album_path(artist, &album.title)));
        }
    }

    pub fn start_album(&self, id: &String) -> Option<AlbumSearch<'_>> {
        let path = self.listed.ready(id)?;
        Some(AlbumSearch { answer: Box::new(self.request(&path)), path })
    }

    pub fn album_facts(&self, album: &yt::Album, count: usize, started: Option<AlbumSearch<'_>>) -> Option<AlbumFacts> {
        self.album(album_artist(album), &album.title, count, started)
    }

    /// Album `title` by `artist` with `count` songs.
    fn album(&self, artist: &str, title: &str, count: usize, started: Option<AlbumSearch<'_>>) -> Option<AlbumFacts> {
        let key = format!("{artist}\t{title}\t{count}");
        self.albums.get_or(&key, || Ok(self.find_album(artist, title, count, started))).ok().flatten()
    }

    fn find_song(&self, artist: &str, title: &str, album: Option<&str>, seconds: u32) -> Option<SongFacts> {
        let found = self.get(&format!("/search?q={}&limit=15", query(&[("artist", artist), ("track", title)])))?;
        let id = found.get("data")?.as_array()?.iter()
            .filter(|t| same(str_at(t, "/artist/name"), artist))
            .filter_map(|t| Some((t, (t.get("duration")?.as_i64()? - i64::from(seconds)).abs())))
            .filter(|(_, off)| *off <= SLACK)
            // On the same album first, then the closest length.
            .min_by_key(|(t, off)| (album.is_none_or(|a| !same(str_at(t, "/album/title"), a)), *off))?
            .0.get("id")?.as_i64()?;
        let track = self.get(&format!("/track/{id}"))?;
        Some(SongFacts { release_date: track.get("release_date").and_then(Value::as_str).map(String::from), ..song_facts(&track) })
    }

    fn find_album(&self, artist: &str, title: &str, count: usize, started: Option<AlbumSearch<'_>>) -> Option<AlbumFacts> {
        let path = album_path(artist, title);
        let found = match started {
            Some(search) if search.path.eq_ignore_ascii_case(&path) => (search.answer)()?,
            _ => self.get(&path)?,
        };
        let id = found.get("data")?.as_array()?.iter()
            .filter(|a| same(str_at(a, "/artist/name"), artist) && same(str_at(a, "/title"), title))
            .min_by_key(|a| a.get("nb_tracks").and_then(Value::as_u64).map_or(u64::MAX, |n| n.abs_diff(count as u64)))?
            .get("id")?.as_i64()?;
        let album = self.request(&format!("/album/{id}"));
        let tracks = self.request(&format!("/album/{id}/tracks?limit=300"));
        let (album, tracks) = (album()?, tracks()?);
        let songs = tracks.get("data")?.as_array()?.iter()
            .filter_map(|t| Some((t.get("title")?.as_str()?.to_string(), t.get("duration")?.as_u64()? as u32, song_facts(t))))
            .collect();
        let text = |k: &str| album.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(String::from);
        Some(AlbumFacts { upc: text("upc"), release_date: text("release_date"), songs })
    }

    fn get(&self, path: &str) -> Option<Value> {
        self.request(path)()
    }

    /// Wire starts the request on send. Read its reply when the other requests are out.
    fn request(&self, path: &str) -> impl FnOnce() -> Option<Value> + '_ {
        let pending = self.http.send(yt::Request { url: format!("{API}{path}"), ..yt::Request::default() });
        move || {
            let answer = run(pending).ok()?;
            let v: Value = serde_json::from_slice(&answer.body).ok().filter(|_| answer.status == 200)?;
            // Deezer also returns quota errors as HTTP 200.
            v.get("error").is_none().then_some(v)
        }
    }
}

impl AlbumFacts {
    /// The facts of the album's `n`th song (from 0) titled `title`, `seconds` long: the song at that
    /// place when its length agrees, else the one of that title.
    pub fn song(&self, n: usize, title: &str, seconds: u32) -> Option<&SongFacts> {
        let close = |s: &&(String, u32, SongFacts)| i64::from(s.1).abs_diff(i64::from(seconds)) <= SLACK as u64;
        self.songs.get(n).filter(close).or_else(|| self.songs.iter().filter(close).find(|s| same(Some(&s.0), title))).map(|s| &s.2)
    }
}

fn song_facts(t: &Value) -> SongFacts {
    SongFacts {
        isrc: t.get("isrc").and_then(Value::as_str).filter(|v| !v.is_empty()).map(String::from),
        bpm: t.get("bpm").and_then(Value::as_f64).filter(|b| *b > 0.0).map(|b| b.round() as u32),
        explicit: t.get("explicit_lyrics").and_then(Value::as_bool).unwrap_or(false),
        release_date: None,
        disc: t.get("disk_number").and_then(Value::as_u64).filter(|d| *d > 0).map(|d| d as u32),
    }
}

/// Deezer's advanced search, `artist:"…" track:"…"`, encoded for a URL.
fn query(fields: &[(&str, &str)]) -> String {
    let q: Vec<String> = fields.iter().map(|(k, v)| format!("{k}:\"{}\"", v.replace('"', ""))).collect();
    form_urlencoded::byte_serialize(q.join(" ").as_bytes()).collect()
}

fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer)?.as_str()
}

/// The same name, ignoring case, spacing and punctuation.
fn same(a: Option<&str>, b: &str) -> bool {
    let key = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    a.is_some_and(|a| key(a) == key(b))
}

/// The day Deezer gives, when YouTube gave only its year (or nothing) and they agree on the year.
pub fn better_date(youtube: Option<&str>, deezer: Option<&str>) -> Option<String> {
    match (youtube, deezer) {
        (Some(y), Some(d)) if y.len() == 4 && d.starts_with(y) => Some(d.to_string()),
        (None, Some(d)) => Some(d.to_string()),
        (y, _) => y.map(String::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::youtube::tests::Fake;

    fn answers(bodies: &[&str]) -> Fake {
        Fake::new(bodies.iter().map(|b| (200, b.as_bytes().to_vec())).collect())
    }

    #[test]
    fn a_song_is_the_one_on_its_album_of_about_its_length() {
        let search = r#"{"data":[
            {"id":1,"duration":248,"artist":{"name":"Daft Punk"},"album":{"title":"Get Lucky"}},
            {"id":2,"duration":369,"artist":{"name":"Daft Punk"},"album":{"title":"Random Access Memories (10th Anniversary Edition)"}},
            {"id":3,"duration":367,"artist":{"name":"Daft Punk"},"album":{"title":"Random Access Memories"}},
            {"id":4,"duration":370,"artist":{"name":"Karaoke Band"},"album":{"title":"Random Access Memories"}}]}"#;
        let track = r#"{"id":3,"isrc":"USQX91300108","bpm":116.1,"explicit_lyrics":false,"release_date":"2013-05-20","disk_number":1}"#;
        let deezer = Deezer::new(answers(&[search, track]));
        let facts = deezer.song("Daft Punk", "Get Lucky", Some("Random Access Memories"), 370).unwrap();
        assert_eq!(facts, SongFacts { isrc: Some("USQX91300108".into()), bpm: Some(116), explicit: false, release_date: Some("2013-05-20".into()), disc: Some(1) });
        let asked: Vec<String> = deezer.http.asked.lock().unwrap().iter().map(|r| r.url.clone()).collect();
        assert_eq!(asked[1], "https://api.deezer.com/track/3");
        assert!(asked[0].starts_with("https://api.deezer.com/search?q=artist%3A%22Daft+Punk%22+track%3A%22Get+Lucky%22"), "{}", asked[0]);
        assert_eq!(deezer.song("Daft Punk", "Get Lucky", Some("Random Access Memories"), 370), Some(facts), "kept, nothing more asked");
    }

    #[test]
    fn no_song_of_about_its_length_is_none() {
        let deezer = Deezer::new(answers(&[r#"{"data":[{"id":1,"duration":200,"artist":{"name":"A"},"album":{"title":"X"}}]}"#]));
        assert_eq!(deezer.song("A", "T", None, 300), None);
        let deezer = Deezer::new(answers(&[r#"{"error":{"type":"Exception","message":"Quota limit exceeded","code":4}}"#]));
        assert_eq!(deezer.song("A", "T", None, 300), None);
    }

    #[test]
    fn album_page_confirms_the_release_card() {
        for title in ["B", "b", "Another edition"] {
            let search = r#"{"data":[{"id":8,"title":"B","artist":{"name":"A"}}]}"#;
            let mut replies = vec![search, "{}", r#"{"data":[]}"#];
            if title == "Another edition" {
                replies.insert(0, r#"{"data":[]}"#);
            }
            let deezer = Deezer::new(answers(&replies));
            let card = yt::Album { id: "MPREb_1".into(), artist: "A".into(), title: title.into(), ..Default::default() };
            deezer.list_album(&card);
            assert!(deezer.http.asked.lock().unwrap().is_empty());
            let started = deezer.start_album(&card.id);
            assert_eq!(deezer.http.asked.lock().unwrap().len(), 1);
            assert!(deezer.album("A", "B", 1, started).is_some());
            assert_eq!(deezer.http.asked.lock().unwrap().len(), replies.len());
        }
    }

    #[test]
    fn album_and_disc_numbers_start_together() {
        struct Together(Fake);
        impl yt::Http for Together {
            type Error = String;

            fn send(&self, request: yt::Request) -> impl std::future::Future<Output = Result<yt::Response, String>> + Send {
                let album = request.url.ends_with("/album/8");
                let response = self.0.send(request);
                async move {
                    if album {
                        assert_eq!(self.0.asked.lock().unwrap().len(), 3, "the tracks must already be in flight");
                    }
                    response.await
                }
            }
        }
        let search = r#"{"data":[{"id":8,"title":"B","artist":{"name":"A"}}]}"#;
        let deezer = Deezer::new(Together(answers(&[search, "{}", r#"{"data":[]}"#])));
        assert!(deezer.album("A", "B", 1, None).is_some());
    }

    #[test]
    fn an_album_by_its_title_and_count_with_its_songs() {
        let search = r#"{"data":[
            {"id":9,"title":"Random Access Memories (10th Anniversary Edition)","nb_tracks":22,"artist":{"name":"Daft Punk"}},
            {"id":8,"title":"Random Access Memories","nb_tracks":13,"artist":{"name":"Daft Punk"}}]}"#;
        let album = r#"{"id":8,"upc":"886443927087","release_date":"2013-05-17"}"#;
        let tracks = r#"{"data":[
            {"title":"Give Life Back to Music","duration":274,"isrc":"USQX91300101","explicit_lyrics":false,"disk_number":1},
            {"title":"The Game of Love","duration":321,"isrc":"USQX91300102","explicit_lyrics":true,"disk_number":1}]}"#;
        let deezer = Deezer::new(answers(&[search, album, tracks]));
        let facts = deezer.album("Daft Punk", "Random Access Memories", 13, None).unwrap();
        assert_eq!((facts.upc.as_deref(), facts.release_date.as_deref()), (Some("886443927087"), Some("2013-05-17")));
        assert_eq!(facts.song(0, "Give Life Back to Music", 275).and_then(|s| s.isrc.as_deref()), Some("USQX91300101"));
        assert_eq!(facts.song(0, "The Game of Love", 322).map(|s| s.explicit), Some(true), "out of place: found by title");
        assert_eq!(facts.song(5, "Contact", 381), None);
    }

    #[test]
    fn a_day_replaces_only_its_year() {
        assert_eq!(better_date(Some("2013"), Some("2013-05-17")).as_deref(), Some("2013-05-17"));
        assert_eq!(better_date(Some("2013"), Some("2023-05-12")).as_deref(), Some("2013"), "another edition");
        assert_eq!(better_date(None, Some("2013-05-17")).as_deref(), Some("2013-05-17"));
        assert_eq!(better_date(Some("2013"), None).as_deref(), Some("2013"));
    }
}
