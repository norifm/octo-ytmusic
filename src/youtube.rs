//! YouTube Music through innertube-music, as a visitor or as the account signed in on the account page
//! (account.rs), with its answers kept a while: octo-fiesta asks the same search three times (songs,
//! albums, artists) and the same album or artist several times.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hash;
use std::io::{self, Read};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use innertube_music as yt;

/// Stock octo-fiesta forwards search text but has no route for a provider's Home or library.
const HOME: &str = "ytmusic:home";
/// The signed-in account's library: liked songs, saved albums and playlists, subscribed artists.
const LIBRARY: &str = "ytmusic:library";

/// Whether `query` (a [`key`]) names one of the provider's own pages rather than a search.
fn special(query: &str) -> bool {
    matches!(query, HOME | LIBRARY)
}

pub fn client(country: &str) -> Result<yt::InnerTube, &'static str> {
    let country = country.trim();
    if country.is_empty() || country.eq_ignore_ascii_case("auto") {
        Ok(yt::InnerTube::default())
    } else if country.len() == 2 && country.bytes().all(|b| b.is_ascii_alphabetic()) {
        Ok(yt::InnerTube::with_country(&country.to_ascii_uppercase()))
    } else {
        Err("YTMUSIC_COUNTRY must be a two-letter country code such as JP, auto, or empty")
    }
}

/// Keep each item's first appearance across the shelves, in YouTube's order within each category.
fn home_results(shelves: Vec<yt::Shelf>) -> yt::SearchResults {
    use crate::ids::Kind;
    let mut found = yt::SearchResults::default();
    let mut seen = HashSet::new();
    for item in shelves.into_iter().flat_map(|s| s.items) {
        match item {
            yt::Item::Song(s) if seen.insert((Kind::Song, s.video_id.clone())) => found.songs.push(s),
            yt::Item::Album(a) if seen.insert((Kind::Album, a.id.clone())) => found.albums.push(a),
            yt::Item::Artist(a) if seen.insert((Kind::Artist, a.id.clone())) => found.artists.push(a),
            yt::Item::Playlist(p) if seen.insert((Kind::Playlist, p.id.clone())) => found.playlists.push(p),
            _ => {}
        }
    }
    found
}

/// How long an answer is reused.
pub(crate) const KEEP: Duration = Duration::from_secs(600);

/// How many answers a [`Kept`] holds before those past their time are let go.
const PRUNE_AT: usize = 256;

/// How long a failure is not waited for again.
const FAILED_KEPT: Duration = Duration::from_secs(60);

/// Why YouTube gave nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// No such song, album or artist.
    NotFound(String),
    /// YouTube will not play it (age-restricted, unavailable here, …).
    Refused(String),
    /// YouTube could not be asked, or answered something unexpected.
    Upstream(String),
}

impl<E: std::fmt::Display> From<yt::Error<E>> for Failure {
    fn from(e: yt::Error<E>) -> Failure {
        match e {
            yt::Error::Status(404) => Failure::NotFound("YouTube answered 404".into()),
            yt::Error::Unplayable(reason) => Failure::Refused(reason),
            yt::Error::Transport(e) => Failure::Upstream(e.to_string()),
            yt::Error::Status(status) => Failure::Upstream(format!("YouTube answered {status}")),
            yt::Error::Parse(reason) => Failure::Upstream(format!("unexpected answer: {reason}")),
            yt::Error::SignedOut | yt::Error::Refused | yt::Error::Unchanged(_) => Failure::Upstream("YouTube refused the account's session".into()),
        }
    }
}

/// The audio octo-fiesta downloads: YouTube's AAC in MP4 (itag 140).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audio {
    pub url: String,
    pub length: u64,
    /// What it came from, for [`YouTube::other_audio`].
    pub stream: yt::Stream,
}

/// The AAC in MP4 of a stream: 128 kbps (itag 140), else the richest one whose length YouTube gives.
/// innertube-music picks Opus in WebM to play, which octo-fiesta's Tidal provider would save as `.mp3`;
/// the same answer lists the AAC beside it.
pub fn aac(stream: &yt::Stream) -> Option<Audio> {
    let sized = || stream.formats.iter().filter(|f| f.mime.starts_with("audio/mp4") && f.length.is_some());
    let format = sized().find(|f| f.itag == 140).or_else(|| sized().max_by_key(|f| f.bit_rate))?;
    Some(Audio { url: format.url.clone(), length: format.length?, stream: stream.clone() })
}

/// Whether `s` has its length and, unless it is a video, its album.
fn complete(s: &yt::Song) -> bool {
    s.duration > 0 && (s.video || s.album.is_some())
}


/// The search `query` stands for: YouTube finds the same whatever its case and spacing.
pub(crate) fn key(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Whether each request to YouTube is logged with its time (`TRACE=1`).
fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("TRACE").is_ok_and(|v| v == "1"))
}

/// What a request asks, for the trace: its address without the query, and what it browses or searches.
fn traced(r: &yt::Request) -> String {
    let path = r.url.split('?').next().unwrap_or_default();
    let body: serde_json::Value = r.body.as_deref().and_then(|b| serde_json::from_str(b).ok()).unwrap_or_default();
    let what = ["browseId", "query", "input", "videoId"].iter().find_map(|k| body[*k].as_str()).unwrap_or_default();
    format!("{path} {what}")
}

/// How often kept connections are asked over, to stay open ([`Wire::keep_warm`]).
const WARM_EVERY: Duration = Duration::from_secs(100);

/// One key's answer and when it came.
type Entry<V> = Arc<OnceLock<(Instant, Result<V, Failure>)>>;

/// Callers already waiting on a request share its result, including a failure.
/// A later request can try again immediately.
pub struct Kept<K, V, const MAX: usize = { usize::MAX }>(Mutex<HashMap<K, Entry<V>>>);

impl<K, V, const MAX: usize> Default for Kept<K, V, MAX> {
    fn default() -> Self {
        Kept(Mutex::new(HashMap::new()))
    }
}

impl<K: Eq + Hash + Clone, V: Clone, const MAX: usize> Kept<K, V, MAX> {
    pub fn new() -> Self {
        Kept(Mutex::new(HashMap::new()))
    }

    pub fn ready(&self, key: &K) -> Option<V> {
        self.ready_with(key, V::clone)
    }

    /// Lets `key`'s answer go: the next caller asks anew. One being asked still reaches its waiters.
    pub fn forget(&self, key: &K) {
        self.0.lock().unwrap().remove(key);
    }

    pub(crate) fn ready_or_running(&self, key: &K) -> bool {
        self.0.lock().unwrap().get(key).is_some_and(|slot| {
            slot.get().is_none_or(|(at, result)| result.is_ok() && at.elapsed() < KEEP)
        })
    }

    fn ready_with<T>(&self, key: &K, take: impl FnOnce(&V) -> T) -> Option<T> {
        self.settled_with(key, take).flatten()
    }

    /// Background counts skip recent failures. Explicit requests can still retry.
    pub fn settled_with<T>(&self, key: &K, take: impl FnOnce(&V) -> T) -> Option<Option<T>> {
        let slot = Arc::clone(self.0.lock().unwrap().get(key)?);
        match slot.get()? {
            (at, Ok(v)) if at.elapsed() < KEEP => Some(Some(take(v))),
            (at, Err(_)) if at.elapsed() < FAILED_KEPT => Some(None),
            _ => None,
        }
    }

    pub fn get_or(&self, key: &K, ask: impl FnOnce() -> Result<V, Failure>) -> Result<V, Failure> {
        let slot = {
            let mut map = self.0.lock().unwrap();
            if map.len() >= PRUNE_AT && !map.contains_key(key) {
                map.retain(|_, slot| slot.get().is_none_or(|(at, result)| {
                    at.elapsed() < if result.is_ok() { KEEP } else { FAILED_KEPT }
                }));
            }
            if map.len() >= MAX && !map.contains_key(key) {
                let oldest = map.iter().filter(|(_, s)| Arc::strong_count(s) == 1)
                    .min_by_key(|(_, s)| s.get().map(|(at, _)| *at)).map(|(k, _)| k.clone());
                let Some(k) = oldest else {
                    drop(map);
                    return ask();
                };
                map.remove(&k);
            }
            let slot = map.entry(key.clone()).or_default();
            if slot.get().is_some_and(|(at, result)| result.is_err() || at.elapsed() >= KEEP) {
                *slot = Arc::default();
            }
            Arc::clone(slot)
        };
        slot.get_or_init(|| {
            let answer = ask();
            (Instant::now(), answer)
        }).1.clone()
    }
}

/// How many of a search's albums, and of its playlists, are opened ahead for their song counts.
pub const COUNTED: usize = 10;

/// A search's first part ([`yt::InnerTube::search_listing`]): albums and playlists final.
#[derive(Default)]
struct Firsts {
    found: Mutex<HashMap<String, (Instant, yt::SearchResults)>>,
    came: Condvar,
}

/// A song to resolve, on the player's thread: its id, the stream whose URL was refused, and who waits.
type Asked = (String, Option<yt::Stream>, mpsc::Sender<Result<yt::Stream, Failure>>);

/// Resolves songs in turn on a thread of its own, where YouTube's player script stays loaded: a visitor's
/// audio, or the signed-in account's when YouTube refuses the visitor. Ends with the `YouTube` it asks for.
fn play<H: yt::Http + Send + Sync + 'static>(youtube: Weak<YouTube<H>>, songs: mpsc::Receiver<Asked>)
where
    H::Error: std::fmt::Display,
{
    let mut player = yt::Premium::aac();
    for (video, refused, answer) in songs {
        let Some(youtube) = youtube.upgrade() else { return };
        let (tube, http) = (&youtube.tube, &youtube.http);
        let stream = match refused {
            None => run(player.player(tube, http, &video)),
            Some(refused) => run(player.fallback(tube, http, &video, refused)),
        };
        let _ = answer.send(stream.map_err(Failure::from));
    }
}

pub struct YouTube<H> {
    pub(crate) http: H,
    pub(crate) tube: yt::InnerTube,
    searches: Kept<String, yt::SearchResults>,
    suggestions: Kept<String, yt::Suggestions, 64>,
    previews: Kept<String, Option<yt::SearchResults>, 64>,
    firsts: Firsts,
    pub(crate) albums: Kept<String, yt::AlbumPage>,
    artists: Kept<String, (yt::ArtistPage, Option<yt::ArtistPage>)>,
    artist_headers: Kept<String, yt::Artist>,
    replay: Mutex<Option<Replay>>,
    pub(crate) playlist_headers: Kept<String, yt::Playlist>,
    owners: Kept<String, Option<yt::Artist>>,
    player: Mutex<mpsc::Sender<Asked>>,
}

impl<H: yt::Http + Send + Sync + 'static> YouTube<H>
where
    H::Error: std::fmt::Display,
{
    #[cfg(test)]
    pub fn new(http: H) -> Arc<Self> {
        Self::with_client(http, yt::InnerTube::default())
    }

    pub fn with_client(http: H, tube: yt::InnerTube) -> Arc<Self> {
        let (searches, firsts) = (Kept::new(), Firsts::default());
        let (player, songs) = mpsc::channel();
        let player = Mutex::new(player);
        let youtube = Arc::new(YouTube { http, tube, searches, suggestions: Kept::new(), previews: Kept::new(), firsts, albums: Kept::new(), artists: Kept::new(), artist_headers: Kept::new(), replay: Mutex::default(), playlist_headers: Kept::new(), owners: Kept::new(), player });
        let weak = Arc::downgrade(&youtube);
        std::thread::spawn(move || play(weak, songs));
        youtube
    }

    /// Everything `query` finds. Once the first requests answer, the first [`COUNTED`] albums and
    /// playlists are opened, each on a thread of its own, while the rest is asked for.
    pub fn search(self: &Arc<Self>, query: &str) -> Result<yt::SearchResults, Failure> {
        self.searched_for(query, true)
    }

    fn suggestions(&self, query: &String) -> Result<yt::Suggestions, Failure> {
        self.suggestions.get_or(query, || Ok(run(self.tube.search_suggestions(&self.http, query))?))
    }

    /// Stock octo-fiesta asks each category separately. Share one suggestion request.
    pub fn preview(self: &Arc<Self>, query: &str) -> yt::SearchResults {
        let q = key(query);
        if special(&q) {
            return yt::SearchResults::default();
        }
        self.previews.get_or(&q, || {
            let found = run(self.tube.search_preview(&self.http, self.suggestions(&q)?));
            // Share the overview with the full search while it checks artist credits.
            if let Some(id) = found.as_ref().and_then(|p| p.preview_artist(&q)) {
                let (me, id) = (Arc::clone(self), id.to_string());
                std::thread::spawn(move || me.artist_summary(&id));
            }
            Ok(found)
        }).ok().flatten().unwrap_or_default()
    }

    /// Searches YouTube Music's first suggestion for `typed` (the search being typed) ahead when
    /// it extends the query: once it is typed out, it is found at once. Its albums and playlists are
    /// not opened (they are once it is asked for): most guesses never are, and a search's pages are
    /// most of its work.
    pub fn guess(self: &Arc<Self>, typed: &str) {
        let q = key(typed);
        if special(&q) || self.searches.ready_with(&q, |_| ()).is_some() {
            return;
        }
        let Ok(suggested) = self.suggestions(&q) else { return };
        if let Some(guess) = suggested.queries.first().map(|g| key(g)).filter(|g| g.len() > q.len() && g.starts_with(&q)) {
            let _ = self.searched_for(&guess, false);
        }
    }

    fn searched_for(self: &Arc<Self>, query: &str, ahead: bool) -> Result<yt::SearchResults, Failure> {
        let query = key(query);
        let result = self.searches.get_or(&query, || {
            match query.as_str() {
                HOME => return Ok(home_results(run(self.tube.home(&self.http))?)),
                LIBRARY => return self.library(),
                _ => {}
            }
            Ok(run(self.tube.search_listing(&self.http, &query, |first| self.first_found(&query, first, ahead)))?)
        });
        // Publish the completed search before waking callers waiting for song lengths.
        let _guard = self.firsts.found.lock().unwrap();
        self.firsts.came.notify_all();
        result
    }

    /// `query`'s search as soon as its first requests answer: albums and playlists final, some songs
    /// without their lengths and some artists without their pictures.
    pub fn search_first(self: &Arc<Self>, query: &str) -> Result<yt::SearchResults, Failure> {
        let query = &key(query);
        if special(query) {
            return self.search(query);
        }
        if let Some(found) = self.searches.ready(query) {
            return Ok(found);
        }
        if let Some((_, first)) = self.firsts.found.lock().unwrap().get(query).filter(|(at, _)| at.elapsed() < KEEP) {
            return Ok(first.clone());
        }
        let (me, q) = (Arc::clone(self), query.to_string());
        let whole = std::thread::spawn(move || me.search(&q));
        let mut found = self.firsts.found.lock().unwrap();
        loop {
            if let Some((_, first)) = found.get(query).filter(|(at, _)| at.elapsed() < KEEP) {
                return Ok(first.clone());
            }
            if whole.is_finished() {
                drop(found);
                return whole.join().unwrap_or_else(|_| Err(Failure::Upstream("the search failed".into())));
            }
            found = self.firsts.came.wait_timeout(found, Duration::from_millis(50)).unwrap().0;
        }
    }

    /// `query`'s songs, each with its length and, unless it is a video, its album: the search's first
    /// part when it has them all; else the whole search, waited for up to `wait`, past which the first
    /// part without the songs that lack them. A song sent without either is kept that way by whoever
    /// asked: shown as 0:00 and without a cover.
    pub fn search_songs(&self, query: &str, mut first: yt::SearchResults, wait: Duration) -> yt::SearchResults {
        if first.songs.iter().all(complete) {
            return first;
        }
        let until = Instant::now() + wait;
        let key = key(query);
        let mut found = self.firsts.found.lock().unwrap();
        loop {
            if let Some(whole) = self.searches.ready(&key) {
                return whole;
            }
            let now = Instant::now();
            if now >= until {
                first.songs.retain(complete);
                return first;
            }
            found = self.firsts.came.wait_timeout(found, (until - now).min(Duration::from_millis(20))).unwrap().0;
        }
    }

    fn first_found(self: &Arc<Self>, query: &str, first: &yt::SearchResults, ahead: bool) {
        for a in first.albums.iter().take(COUNTED).filter(|_| ahead) {
            let (me, id) = (Arc::clone(self), a.id.clone());
            std::thread::spawn(move || me.album(&id));
        }
        for p in first.playlists.iter().take(COUNTED).filter(|_| ahead) {
            let (me, id) = (Arc::clone(self), p.id.clone());
            std::thread::spawn(move || me.playlist_header(&id));
        }
        let mut found = self.firsts.found.lock().unwrap();
        found.retain(|_, (at, _)| at.elapsed() < KEEP);
        found.insert(query.to_string(), (Instant::now(), first.clone()));
        self.firsts.came.notify_all();
    }


    /// The account's library, its four lists asked side by side; empty signed out.
    fn library(&self) -> Result<yt::SearchResults, Failure> {
        if self.tube.cookies().is_none() {
            return Ok(yt::SearchResults::default());
        }
        let lost = |list| Failure::Upstream(format!("the library's {list} were not read"));
        std::thread::scope(|scope| {
            let songs = scope.spawn(|| Ok::<_, Failure>(run(self.tube.library_songs(&self.http))?));
            let albums = scope.spawn(|| Ok::<_, Failure>(run(self.tube.library_albums(&self.http))?));
            let artists = scope.spawn(|| Ok::<_, Failure>(run(self.tube.library_artists(&self.http))?));
            let playlists = run(self.tube.library_playlists(&self.http))?;
            Ok(yt::SearchResults {
                songs: songs.join().map_err(|_| lost("songs"))??,
                albums: albums.join().map_err(|_| lost("albums"))??,
                artists: artists.join().map_err(|_| lost("artists"))??,
                playlists,
                ..Default::default()
            })
        })
    }

    /// Lets the account's own pages go (Home and the library) once another account, or none, browses.
    pub fn forget_account_pages(&self) {
        self.searches.forget(&HOME.to_string());
        self.searches.forget(&LIBRARY.to_string());
    }

    pub fn album(&self, id: &str) -> Result<yt::AlbumPage, Failure> {
        self.albums.get_or(&id.to_string(), || Ok(run(self.tube.album(&self.http, id))?))
    }

    pub fn artist_header(&self, id: &str) -> Result<yt::Artist, Failure> {
        self.artist_headers.get_or(&id.to_string(), || Ok(run(self.tube.artist_header(&self.http, id))?))
    }

    /// Stock octo-fiesta asks for the artist and then their albums in separate requests.
    pub fn artist_summary(&self, id: &str) -> Result<yt::Artist, Failure> {
        let key = id.to_string();
        if let Some(artist) = self.artists.ready_with(&key, |p| p.0.artist.clone()) {
            return Ok(artist);
        }
        self.artist_headers.get_or(&key, || Ok(run(self.tube.artist_summary(&self.http, id))?))
    }

    pub fn artist(&self, id: &str) -> Result<(yt::ArtistPage, Option<yt::ArtistPage>), Failure> {
        self.artists.get_or(&id.to_string(), || Ok(run(self.tube.artist_releases(&self.http, id))?))
    }

    /// The artist whose own channel channel `id` is ([`yt::link`]).
    pub fn artist_of(&self, id: &str) -> Option<yt::Artist> {
        self.owners.get_or(&id.to_string(), || {
            let (channel, _) = self.artist(id)?;
            Ok(run(self.tube.artist_of(&self.http, &channel))?)
        }).ok().flatten()
    }

    /// Playlist `id` (`VL...`) with all its songs.
    pub fn playlist(&self, id: &str) -> Result<yt::PlaylistPage, Failure> {
        Ok(run(self.tube.playlist(&self.http, id))?)
    }

    /// Playlist `id` as its page's header shows it (its song count): one request.
    pub fn playlist_header(&self, id: &str) -> Result<yt::Playlist, Failure> {
        self.playlist_headers.get_or(&id.to_string(), || Ok(run(self.tube.playlist_header(&self.http, id))?))
    }

    /// The radio YouTube Music plays after `video`.
    pub fn radio(&self, video: &str) -> Result<Vec<yt::Song>, Failure> {
        Ok(run(self.tube.radio(&self.http, video))?)
    }

    pub fn song(&self, video: &str) -> Result<yt::Song, Failure> {
        run(self.tube.song(&self.http, video))?.ok_or_else(|| Failure::NotFound(format!("no song {video}")))
    }

    /// Where `video`'s AAC is, asked anew each time: its URL expires.
    pub fn audio(&self, video: &str) -> Result<Audio, Failure> {
        self.resolved(video, None)
    }

    /// `video`'s AAC again, after the URL of `refused` gave nothing.
    pub fn other_audio(&self, video: &str, refused: yt::Stream) -> Result<Audio, Failure> {
        self.resolved(video, Some(refused))
    }

    fn resolved(&self, video: &str, refused: Option<yt::Stream>) -> Result<Audio, Failure> {
        let stopped = || Failure::Upstream("the player stopped".into());
        let (answer, resolved) = mpsc::channel();
        self.player.lock().unwrap().send((video.to_string(), refused, answer)).map_err(|_| stopped())?;
        let stream = resolved.recv().map_err(|_| stopped())??;
        aac(&stream).ok_or_else(|| Failure::Refused(format!("no AAC audio for {video}")))
    }

    /// Only complete, validated ranges can be replayed. A player URL is never kept.
    pub fn replay(&self, id: i64) -> Option<(u64, impl Read + Send + 'static)> {
        let recent = self.replay.lock().unwrap();
        let file = recent.as_ref().filter(|r| r.id == id && r.at.elapsed() < Duration::from_secs(120))?;
        Some((file.bytes.0.len() as u64, io::Cursor::new(file.bytes.clone())))
    }

    /// The reader stays open while the first bytes are tagged.
    pub fn parts(&self, audio: Audio) -> impl Read + Send + '_
    where
        H: Ranges,
    {
        Parts { http: &self.http, audio, next: 0, part: (Box::new(io::empty()) as Box<dyn Read + Send>).take(0) }
    }

    /// Keep one small, complete file. A short read or a canceled download never replaces it.
    pub fn remember<'a>(&'a self, id: i64, length: u64, body: impl Read + Send + 'a) -> Box<dyn Read + Send + 'a> {
        if length > yt::PART {
            return Box::new(body);
        }
        Box::new(Recording { id, cache: &self.replay, length: length as usize, bytes: Vec::with_capacity(length as usize), body })
    }

    /// The image at `url`, None when it does not come.
    pub fn image(&self, url: &str) -> Option<Vec<u8>> {
        image(&self.http, url)
    }
}

/// The image at `url` through `http`, square (see [`covers::square`]); None when it does not come. A
/// video's still comes at 1280 by 720 where YouTube has it (`hq720.jpg`), whichever size was listed.
pub fn image<H: yt::Http>(http: &H, url: &str) -> Option<Vec<u8>> {
    let fetch = |url: String| {
        let answer = run(http.send(yt::Request { url, ..yt::Request::default() })).ok()?;
        (answer.status == 200 && !answer.body.is_empty()).then_some(answer.body)
    };
    let still = url.strip_prefix("https://i.ytimg.com/vi/").and_then(|rest| rest.split_once('/')).map(|(video, _)| format!("https://i.ytimg.com/vi/{video}/hq720.jpg"));
    let image = still.filter(|s| s != url).and_then(fetch).or_else(|| fetch(url.to_string()))?;
    Some(crate::covers::square(image))
}

/// Each replay reads the shared file with its own cursor.
#[derive(Clone)]
struct FileBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for FileBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

struct Replay {
    id: i64,
    at: Instant,
    bytes: FileBytes,
}

struct Recording<'a, R> {
    id: i64,
    cache: &'a Mutex<Option<Replay>>,
    length: usize,
    bytes: Vec<u8>,
    body: R,
}

impl<R: Read> Read for Recording<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.body.read(buf)?;
        self.bytes.extend_from_slice(&buf[..n]);
        if n > 0 && self.bytes.len() == self.length {
            let bytes = FileBytes(Arc::new(std::mem::take(&mut self.bytes)));
            *self.cache.lock().unwrap() = Some(Replay { id: self.id, at: Instant::now(), bytes });
        }
        Ok(n)
    }
}

/// Audio ranges are streamed, unlike the metadata responses read by InnerTube.
pub trait Ranges: yt::Http {
    fn range(&self, url: &str, first: u64, last: u64) -> io::Result<Box<dyn Read + Send>>;
}

impl Ranges for Wire {
    fn range(&self, url: &str, first: u64, last: u64) -> io::Result<Box<dyn Read + Send>> {
        let start = Instant::now();
        let response = self.0.get(url).header("Range", format!("bytes={first}-{last}")).call().map_err(io::Error::other)?;
        let status = response.status().as_u16();
        let size = response.headers().get("content-length").and_then(|h| h.to_str().ok()).and_then(|s| s.parse::<u64>().ok());
        let range = response.headers().get("content-range").and_then(|h| h.to_str().ok());
        if tracing() {
            eprintln!("trace audio bytes {first}-{last} headers {} ms {status}", start.elapsed().as_millis());
        }
        if status != 206 || size.is_some_and(|n| n != last - first + 1) || range.is_some_and(|r| !r.starts_with(&format!("bytes {first}-{last}/"))) {
            return Err(io::Error::other(format!("YouTube answered {status} with length {size:?} for bytes {first}-{last}")));
        }
        Ok(Box::new(response.into_body().into_reader()))
    }
}

/// Keep each range under YouTube's throttling threshold. A typical track needs just one.
struct Parts<'a, H> {
    http: &'a H,
    audio: Audio,
    next: u64,
    part: io::Take<Box<dyn Read + Send>>,
}

impl<H: Ranges> Read for Parts<'_, H> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.next == self.audio.length {
            return Ok(0);
        }
        if self.part.limit() == 0 {
            let size = yt::PART.min(self.audio.length - self.next);
            self.part = self.http.range(&self.audio.url, self.next, self.next + size - 1)?.take(size);
        }
        let n = self.part.read(buf)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short YouTube audio range"));
        }
        self.next += n as u64;
        Ok(n)
    }
}

/// Wakes the thread that runs a future.
struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs `f` to its end on this thread, sleeping while it waits.
pub fn run<T>(f: impl Future<Output = T>) -> T {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(&waker)) {
            return v;
        }
        std::thread::park();
    }
}

/// ureq, each request on a thread of its own: innertube-music asks some side by side (an album's
/// tracks that YouTube lists as videos are each searched), and octo-fiesta gives an instance five
/// seconds.
#[derive(Clone)]
pub struct Wire(ureq::Agent);

impl Wire {
    pub fn new() -> Self {
        Wire::with(ureq::Agent::config_builder().timeout_connect(Some(Duration::from_secs(10))).timeout_recv_body(Some(Duration::from_secs(30))))
    }

    /// A wire that gives up on a request after `limit` in all.
    pub fn quick(limit: Duration) -> Self {
        Wire::with(ureq::Agent::config_builder().timeout_global(Some(limit)))
    }

    fn with(config: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>) -> Self {
        let config = config
            // An error status is an answer: innertube-music reads it.
            .http_status_as_error(false)
            // A search opens a score of pages at once: their connections kept, the next one's skip
            // the TLS handshakes.
            .max_idle_connections(64)
            .max_idle_connections_per_host(32)
            // A connection is kept warm ([`Wire::keep_warm`]) between searches minutes apart.
            .max_idle_age(Duration::from_secs(150))
            .build();
        Wire(config.into())
    }

    /// Keeps `each` connections to each of `hosts` open, opening them now and asking over them every
    /// [`WARM_EVERY`]: a search's requests then skip the name lookup and the TLS handshake (about 0.2
    /// s on a server far from YouTube).
    pub fn keep_warm(&self, hosts: &'static [(&'static str, usize)]) {
        let wire = self.clone();
        std::thread::spawn(move || loop {
            std::thread::scope(|scope| {
                for &(host, each) in hosts {
                    for _ in 0..each {
                        let wire = &wire;
                        scope.spawn(move || wire.fetch(yt::Request { url: format!("https://{host}/generate_204"), ..yt::Request::default() }));
                    }
                }
            });
            std::thread::sleep(WARM_EVERY);
        });
    }

    /// `r`'s answer; a request failing at once, on a kept connection the far end closed, is sent once more.
    fn fetch(&self, r: yt::Request) -> Result<yt::Response, String> {
        let started = Instant::now();
        let traced = tracing().then(|| traced(&r));
        let answer = match self.fetch_once(r.clone()) {
            Err(e) if started.elapsed() < Duration::from_secs(1) => {
                if let Some(what) = &traced {
                    eprintln!("trace {what} failed in {} ms ({e}), sent again", started.elapsed().as_millis());
                }
                self.fetch_once(r)
            }
            answer => answer,
        };
        if let Some(what) = traced {
            let outcome = answer.as_ref().map_or_else(|e| e.clone(), |a| format!("{} {} B", a.status, a.body.len()));
            eprintln!("trace {what} {} ms {outcome}", started.elapsed().as_millis());
        }
        answer
    }

    fn fetch_once(&self, r: yt::Request) -> Result<yt::Response, String> {
        let answer = match &r.body {
            Some(body) => {
                let mut call = self.0.post(&r.url);
                for (name, value) in &r.headers {
                    call = call.header(name, value);
                }
                call.content_type("application/json").send(body.as_bytes())
            }
            None => {
                let mut call = self.0.get(&r.url);
                for (name, value) in &r.headers {
                    call = call.header(name, value);
                }
                call.call()
            }
        }
        .map_err(|e| e.to_string())?;
        let status = answer.status().as_u16();
        // A signed-in session's cookies rotate through them (innertube-music keeps them).
        let set_cookies = answer.headers().get_all("set-cookie").iter().filter_map(|v| v.to_str().ok()).map(String::from).collect();
        // No size limit: an audio part is 10 MiB, ureq's default limit.
        let body = answer.into_body().with_config().limit(u64::MAX).read_to_vec().map_err(|e| e.to_string())?;
        Ok(yt::Response { status, body, set_cookies })
    }
}

/// A request's answer once its thread has it, and who to wake then.
type Slot = Arc<Mutex<(Option<Result<yt::Response, String>>, Option<Waker>)>>;

impl yt::Http for Wire {
    type Error = String;

    fn send(&self, r: yt::Request) -> impl Future<Output = Result<yt::Response, String>> + Send {
        let slot: Slot = Arc::default();
        let (wire, filled) = (self.clone(), Arc::clone(&slot));
        std::thread::spawn(move || {
            let answer = wire.fetch(r);
            let mut filled = filled.lock().unwrap();
            filled.0 = Some(answer);
            if let Some(waker) = filled.1.take() {
                waker.wake();
            }
        });
        std::future::poll_fn(move |cx| {
            let mut slot = slot.lock().unwrap();
            match slot.0.take() {
                Some(answer) => Poll::Ready(answer),
                None => {
                    slot.1 = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Answers each request with the next of `answers` and keeps what was asked; out of answers, a
    /// transport error. Routed, a search, a queue and an album's or playlist's page are answered by
    /// what they ask instead, from the fixtures of a search for "daft punk": what is opened ahead of a
    /// search goes out in no set order.
    #[derive(Default)]
    pub struct Fake {
        answers: Mutex<Vec<yt::Response>>,
        routed: bool,
        /// Routed, the pages answering a `browse` of these ids (`id` or `id params`), and the fixtures
        /// a search is answered from (`search_typo` for `search_typo_all`...) when not "daft punk"'s.
        pub pages: Mutex<std::collections::HashMap<String, Vec<u8>>>,
        searches: Option<&'static str>,
        /// Holds a routed queue's answer until it is sent a go.
        queue_held: Mutex<Option<Waker>>,
        pub asked: Mutex<Vec<yt::Request>>,
        pub notice: Option<std::sync::mpsc::Sender<String>>,
    }

    impl Fake {
        pub fn new(answers: Vec<(u16, Vec<u8>)>) -> Fake {
            let answers = answers.into_iter().rev().map(|(status, body)| yt::Response { status, body, set_cookies: Vec::new() }).collect();
            Fake { answers: Mutex::new(answers), ..Fake::default() }
        }

        /// A routed fake, answering anything else with `rest` in turn.
        pub fn routed(rest: Vec<(u16, Vec<u8>)>) -> Fake {
            Fake { routed: true, ..Fake::new(rest) }
        }

        /// This fake, its searches answered from the fixtures named `prefix`_all, _songs, _artists.
        pub fn searching(self, prefix: &'static str) -> Fake {
            Fake { searches: Some(prefix), ..self }
        }

        /// How many searches were asked for.
        pub fn searches(&self) -> usize {
            self.asked.lock().unwrap().iter().filter(|r| r.url.contains("/v1/search")).count()
        }

        /// How many searches were asked for `query` itself: its fixtures answer another, so the crate also
        /// looks for it in other words.
        pub fn searches_for(&self, query: &str) -> usize {
            let named = |r: &&yt::Request| r.body.as_deref().and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok()).is_some_and(|b| b["query"] == query);
            self.asked.lock().unwrap().iter().filter(|r| r.url.contains("/v1/search")).filter(named).count()
        }

        /// The answer a routed request gets, by its fixture's name or from [`Fake::pages`].
        fn route(&self, request: &yt::Request) -> Option<Vec<u8>> {
            let body: serde_json::Value = serde_json::from_str(request.body.as_deref()?).ok()?;
            let field = |name: &str| body[name].as_str().unwrap_or_default().to_string();
            let page = [format!("{} {}", field("browseId"), field("params")), field("browseId")].into_iter().find_map(|k| self.pages.lock().unwrap().get(&k).cloned());
            if page.is_some() {
                return page;
            }
            if request.url.contains("/v1/search") {
                // A next page, from [`Fake::pages`] by its token
                if let Some(page) = self.pages.lock().unwrap().get(&field("continuation")).filter(|_| !field("continuation").is_empty()) {
                    return Some(page.clone());
                }
                let kind = match field("params").as_str() {
                    "" => "all",
                    "EgWKAQIIAWoKEAkQBRAKEAMQBA==" => "songs",
                    "EgWKAQIYAWoKEAkQBRAKEAMQBA==" => "albums",
                    _ => "artists",
                };
                // A search's page replaced in [`Fake::pages`] (`search songs`...)
                if let Some(page) = self.pages.lock().unwrap().get(&format!("search {kind}")) {
                    return Some(page.clone());
                }
                return Some(match self.searches {
                    Some(_) if kind == "albums" => b"{}".to_vec(),
                    Some(prefix) => fixture(&format!("{prefix}_{kind}")),
                    None => fixture(&format!("search_{kind}")),
                });
            }
            if request.url.contains("/music/get_search_suggestions") {
                return Some(fixture("suggestions"));
            }
            if request.url.contains("/music/get_queue") {
                return Some(fixture("queue"));
            }
            let browsed = field("browseId");
            let name = (request.url.contains("/v1/browse") && browsed.starts_with("MPREb")).then_some("album").or_else(|| (request.url.contains("/v1/browse") && browsed.starts_with("VL")).then_some("playlist"));
            name.map(fixture)
        }
    }

    impl Ranges for Fake {
        fn range(&self, url: &str, first: u64, last: u64) -> io::Result<Box<dyn Read + Send>> {
            let request = yt::Request { url: url.into(), headers: vec![("Range".into(), format!("bytes={first}-{last}"))], body: None };
            let answer = run(yt::Http::send(self, request)).map_err(io::Error::other)?;
            if answer.status != 206 {
                return Err(io::Error::other(answer.status.to_string()));
            }
            Ok(Box::new(io::Cursor::new(answer.body)))
        }
    }

    impl yt::Http for Fake {
        type Error = String;

        fn send(&self, request: yt::Request) -> impl Future<Output = Result<yt::Response, String>> + Send {
            if let Some(notice) = &self.notice {
                let _ = notice.send(request.url.clone());
            }
            let routed = if self.routed { self.route(&request) } else { None };
            let queue = routed.is_some() && request.url.contains("/music/get_queue");
            let routed = routed.map(|body| yt::Response { status: 200, body, set_cookies: Vec::new() });
            self.asked.lock().unwrap().push(request);
            let answer = routed.or_else(|| self.answers.lock().unwrap().pop()).ok_or_else(|| "no answer left".to_string());
            async move {
                if queue {
                    std::future::poll_fn(|cx| {
                        if let Some(waker) = &mut *self.queue_held.lock().unwrap() {
                            waker.clone_from(cx.waker());
                            return Poll::Pending;
                        }
                        Poll::Ready(())
                    }).await;
                }
                answer
            }
        }
    }

    /// A recorded YouTube answer from innertube-music's fixtures.
    pub fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/{name}.json", yt::FIXTURES)).unwrap()
    }

    #[test]
    fn one_song_only_asks_for_its_own_metadata() {
        let yt = YouTube::new(Fake::routed(Vec::new()));
        let song = yt.song("hHZ4ej144rc").unwrap();
        assert_eq!(song.album.unwrap().name, "Mimo najlepszych chęci");
        let asked = yt.http.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].url.contains("/music/get_queue?"));
    }

    /// Audio of `length` bytes.
    fn sized(length: u64) -> Audio {
        let format = yt::Format { itag: 140, url: "https://example.org/a".into(), mime: "audio/mp4".into(), bit_rate: 128, length: Some(length) };
        aac(&yt::Stream { format: format.clone(), formats: vec![format], expires_in: Duration::ZERO }).unwrap()
    }

    /// YouTube refuses a visitor some songs, and at times all: the signed-in account's AAC is taken then.
    #[test]
    fn a_song_refused_to_a_visitor_comes_through_the_account() {
        let own = br#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[
            {"itag":251,"url":"https://r.googlevideo.com/opus","mimeType":"audio/webm; codecs=\"opus\"","contentLength":"9"},
            {"itag":140,"url":"https://r.googlevideo.com/aac","mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","contentLength":"10"}]}}"#;
        let bot = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you’re not a bot"}}"#;
        for refused in [fixture("unplayable"), bot.into()] {
            let yt = YouTube::new(Fake::new(vec![(200, refused), (200, own.to_vec())]));
            yt.tube.set_visitor(Some("known".into()));
            yt.tube.set_cookies(Some(yt::Cookies::parse("SAPISID=a; __Secure-1PSID=b; __Secure-3PSID=c; __Secure-3PAPISID=d; SID=e; LOGIN_INFO=f")));
            let audio = yt.audio("x").unwrap();
            assert_eq!((audio.url.as_str(), audio.length), ("https://r.googlevideo.com/aac", 10));
            let signed: Vec<_> = yt.http.asked.lock().unwrap().iter().map(|r| r.headers.iter().any(|(n, _)| n == "Cookie")).collect();
            assert_eq!(signed, [false, true]);
        }
    }

    #[test]
    fn audio_is_the_aac_beside_the_crate_s_pick() {
        let yt = YouTube::new(Fake::new(vec![(200, fixture("player"))]));
        let audio = yt.audio("x").unwrap();
        assert!(audio.url.contains("itag=140"), "{}", audio.url);
        assert!(audio.length > 1_000_000);

        let yt = YouTube::new(Fake::new(vec![(200, fixture("unplayable"))]));
        assert_eq!(yt.audio("x"), Err(Failure::Refused("This video is unavailable".into())));
    }

    #[test]
    fn without_itag_140_the_richest_sized_aac() {
        let format = |itag, mime: &str, bit_rate, length| yt::Format { itag, url: format!("u{itag}"), mime: mime.into(), bit_rate, length };
        let stream = |formats: Vec<yt::Format>| yt::Stream { format: formats[0].clone(), formats, expires_in: Duration::ZERO };
        let picked = aac(&stream(vec![format(251, "audio/webm; codecs=\"opus\"", 160_000, Some(9)), format(139, "audio/mp4", 48_000, Some(3)), format(141, "audio/mp4", 256_000, None)]));
        assert_eq!(picked.map(|a| (a.url, a.length)), Some(("u139".into(), 3)), "an AAC without a length cannot be ranged");
        assert_eq!(aac(&stream(vec![format(251, "audio/webm", 160_000, Some(9))])), None);
    }

    #[test]
    fn only_the_requested_audio_range_is_accepted() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/audio", server.server_addr());
        let wire = Wire::quick(Duration::from_secs(3));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for (status, range) in [(403, "bytes 0-2/6"), (206, "bytes 3-5/6"), (206, "bytes 0-2/6")] {
                    let request = server.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
                    let header = tiny_http::Header::from_bytes("Content-Range", range).unwrap();
                    request.respond(tiny_http::Response::from_data(vec![1, 2, 3]).with_header(header).with_status_code(status)).unwrap();
                }
            });
            assert!(wire.range(&url, 0, 2).is_err());
            assert!(wire.range(&url, 0, 2).is_err());
            let mut got = Vec::new();
            wire.range(&url, 0, 2).unwrap().read_to_end(&mut got).unwrap();
            assert_eq!(got, [1, 2, 3]);
        });
    }

    #[test]
    fn a_file_is_read_in_ranged_parts() {
        let length = yt::PART + 5;
        let first: Vec<u8> = (0..yt::PART).map(|i| i as u8).collect();
        let yt = YouTube::new(Fake::new(vec![(206, first.clone()), (206, vec![9; 5])]));
        let audio = sized(length);
        let mut all = Vec::new();
        yt.remember(1, audio.length, yt.parts(audio)).read_to_end(&mut all).unwrap();
        assert_eq!(all.len() as u64, length);
        assert!(yt.replay(1).is_none(), "multiple ranges exceed the budget");
        assert_eq!((&all[..first.len()], &all[first.len()..]), (&first[..], &[9u8; 5][..]));
        let ranges: Vec<String> = yt.http.asked.lock().unwrap().iter().map(|r| r.header("Range").unwrap().to_string()).collect();
        assert_eq!(ranges, [format!("bytes=0-{}", yt::PART - 1), format!("bytes={}-{}", yt::PART, yt::PART + 4)]);
    }

    #[test]
    fn replay_expires_and_never_crosses_tracks() {
        let yt = YouTube::new(Fake::new(vec![]));
        let mut reader = yt.remember(1, 3, io::Cursor::new([1, 2, 3]));
        reader.read_exact(&mut [0]).unwrap();
        assert!(yt.replay(1).is_none());
        reader.read_to_end(&mut vec![]).unwrap();
        assert!(yt.replay(2).is_none());
        let (size, mut read) = yt.replay(1).unwrap();
        let mut bytes = vec![];
        read.read_to_end(&mut bytes).unwrap();
        assert_eq!((size, bytes), (3, vec![1, 2, 3]));
        yt.replay.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(121);
        assert!(yt.replay(1).is_none());
    }

    #[test]
    fn a_short_part_is_an_error() {
        let yt = YouTube::new(Fake::new(vec![(206, vec![0; 3])]));
        let audio = sized(10);
        assert!(yt.remember(1, audio.length, yt.parts(audio)).read_to_end(&mut Vec::new()).is_err());
        assert!(yt.replay(1).is_none());
    }

    #[test]
    fn home_keeps_the_first_copy_of_each_item_in_shelf_order() {
        let fake = Fake::routed(vec![(200, fixture("home")), (200, fixture("home_more"))]);
        let shelves = run(yt::InnerTube::default().home(&fake)).unwrap();
        let once = home_results(shelves.clone());
        let mut repeated = shelves.clone();
        repeated.extend(shelves.into_iter().rev());
        assert_eq!(home_results(repeated), once);
        assert_eq!(once.songs.iter().map(|s| s.video_id.as_str()).collect::<Vec<_>>(), ["hHZ4ej144rc", "5F28ye50-Kc", "o_eLrGr6Sqs"]);
    }

    #[test]
    fn the_server_country_reaches_search_suggestions_and_both_home_pages() {
        for (setting, expected) in [("", None), ("AUTO", None), (" jp ", Some("JP"))] {
            let fake = Fake::routed(vec![(200, fixture("home")), (200, fixture("home_more"))]);
            let yt = YouTube::with_client(fake, client(setting).unwrap());
            yt.preview("pink flo");
            yt.searched_for("daft punk", false).unwrap();
            let home = yt.search(HOME).unwrap();
            assert_eq!(home.songs.len(), 3);
            let asked = yt.http.asked.lock().unwrap();
            let mut discovery = 0;
            for r in asked.iter() {
                let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
                let regional = r.url.contains("/v1/search") || r.url.contains("/get_search_suggestions")
                    || body["browseId"] == "FEmusic_home" || body.get("continuation").is_some();
                discovery += usize::from(regional);
                assert_eq!(body["context"]["client"]["gl"].as_str(), expected.filter(|_| regional));
            }
            assert_eq!(discovery, 7);
        }
        for bad in ["Japan", "J1", "🇯🇵", "us-en"] {
            assert!(client(bad).is_err());
        }
    }

    #[test]
    fn a_search_is_asked_once_for_songs_albums_and_artists() {
        let yt = YouTube::new(Fake::routed(Vec::new()));
        let first = yt.search("daft punk").unwrap();
        assert_eq!(yt.search("daft punk").unwrap(), first);
        assert_eq!(yt.http.searches(), 4, "the second from what was kept");
        assert!(!first.songs.is_empty());
    }

    #[test]
    fn a_search_s_albums_are_opened_while_its_lengths_are_asked() {
        let yt = YouTube::new(Fake { queue_held: Mutex::new(Some(Waker::noop().clone())), ..Fake::routed(Vec::new()) });
        let first = yt.search_first("daft punk").unwrap();
        assert!(!first.albums.is_empty() && !first.playlists.is_empty());
        let asked = yt.http.asked.lock().unwrap();
        assert!(asked[4].url.contains("/music/get_queue"), "song details start before background counts");
        drop(asked);
        let opened = |yt: &YouTube<Fake>| yt.albums.ready(&first.albums[0].id).is_some() && yt.playlist_headers.ready(&first.playlists[0].id).is_some();
        let until = Instant::now() + Duration::from_secs(5);
        while !opened(&yt) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(opened(&yt), "its first album and playlist opened ahead");
        assert!(yt.searches.ready(&key("daft punk")).is_none(), "while the lengths are still asked for");
        yt.http.queue_held.lock().unwrap().take().unwrap().wake();
        assert_eq!(yt.search("daft punk").unwrap().albums, first.albums);
    }

    #[test]
    fn a_search_s_songs_wait_for_their_lengths_and_albums() {
        let yt = YouTube::new(Fake { queue_held: Mutex::new(Some(Waker::noop().clone())), ..Fake::routed(Vec::new()) });
        let first = yt.search_first("daft punk").unwrap();
        assert!(!first.songs.iter().all(complete), "the fixture's first part lacks some");
        let soon = yt.search_songs("daft punk", first.clone(), Duration::from_millis(30));
        assert!(!soon.songs.is_empty() && soon.songs.iter().all(complete), "past the wait, only the songs that have them");
        yt.http.queue_held.lock().unwrap().take().unwrap().wake();
        let whole = yt.search_songs("daft punk", first.clone(), Duration::from_secs(5));
        assert_eq!(whole.songs.len(), first.songs.len(), "the whole search, every song");
    }

    /// A video's still is asked for at 1280 by 720 first, then as listed when YouTube has no such size;
    /// either way it comes square. Another image is asked for as it is.
    #[test]
    fn a_video_still_comes_at_its_largest_and_square() {
        let mut wide = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut wide).encode_image(&image::RgbImage::new(160, 90)).unwrap();
        let listed = "https://i.ytimg.com/vi/abc/hqdefault.jpg?sqp=x";
        let asked = |answers: Vec<(u16, Vec<u8>)>, url: &str| {
            let fake = Fake::new(answers);
            let square = image(&fake, url).map(|i| {
                let decoded = ::image::load_from_memory(&i).unwrap();
                decoded.width() == decoded.height()
            });
            let urls: Vec<String> = fake.asked.lock().unwrap().iter().map(|r| r.url.clone()).collect();
            (square, urls)
        };
        assert_eq!(asked(vec![(200, wide.clone())], listed), (Some(true), vec!["https://i.ytimg.com/vi/abc/hq720.jpg".to_string()]));
        assert_eq!(asked(vec![(404, Vec::new()), (200, wide.clone())], listed), (Some(true), vec!["https://i.ytimg.com/vi/abc/hq720.jpg".to_string(), listed.to_string()]));
        let cover = "https://lh3.googleusercontent.com/x=w640-h640-p-l80-rj";
        assert_eq!(asked(vec![(200, wide)], cover).1, [cover]);
    }

    #[test]
    fn search_ahead_and_previews_share_the_suggestions() {
        for preview_first in [true, false] {
            let yt = YouTube::new(Fake::routed(Vec::new()));
            if preview_first {
                yt.preview("pink flo");
            }
            yt.guess("Pink Flo");
            assert!(yt.searches.ready(&key("Pink Floyd")).is_some(), "a preview must not suppress completion");
            assert_eq!(yt.preview("pink flo").artists[0].name, "PINK FLOYD");
            let found = yt.search("pink floyd").unwrap();
            assert!(!found.songs.is_empty());
            assert_eq!(yt.http.searches_for("pink floyd"), 4, "the completion is the full search");
            assert_eq!(yt.http.asked.lock().unwrap().iter().filter(|r| r.url.contains("get_search_suggestions")).count(), 1);
        }
    }

    #[test]
    fn a_guess_must_extend_what_was_typed() {
        let yt = YouTube::new(Fake::routed(Vec::new()));
        yt.guess("maphra");
        assert_eq!(yt.http.searches(), 0, "an unrelated suggestion cannot complete the query");
    }

    #[test]
    fn what_is_being_typed_has_its_suggestion_searched_ahead() {
        let yt = YouTube::new(Fake::routed(Vec::new()));
        yt.guess("pink flo");
        assert!(yt.searches.ready(&key("Pink  Floyd")).is_some(), "found at once, whatever its case and spacing");
        assert_eq!(yt.http.searches_for("pink floyd"), 4);
        assert!(!yt.http.asked.lock().unwrap().iter().any(|r| r.url.contains("/v1/browse")), "its albums and playlists not opened");
        let sent = yt.http.asked.lock().unwrap().len();
        yt.guess("pink floyd");
        assert_eq!(yt.http.asked.lock().unwrap().len(), sent, "a kept search needs no suggestion");
        assert_eq!(yt.http.searches_for("pink floyd"), 4, "a suggestion already typed is not searched again");
    }

    #[test]
    fn askers_at_once_wait_for_one_search() {
        let yt = YouTube::new(Fake::routed(Vec::new()));
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| yt.search("daft punk").unwrap());
            }
        });
        assert_eq!(yt.http.searches(), 4, "one search asked");
    }

    #[test]
    fn concurrent_asks_share_a_failure_but_a_later_search_can_succeed() {
        let pages: Kept<&str, u8> = Kept::new();
        let failure = Failure::Upstream("unavailable".into());
        std::thread::scope(|scope| {
            let first = pages.get_or(&"song", || {
                for _ in 0..3 {
                    let pages = &pages;
                    let failure = &failure;
                    scope.spawn(move || assert_eq!(pages.get_or(&"song", || Ok(2)), Err(failure.clone())));
                }
                // One map entry, this caller and the three waiting categories.
                let start = Instant::now();
                while Arc::strong_count(&pages.0.lock().unwrap()["song"]) < 5 {
                    assert!(start.elapsed() < Duration::from_secs(3));
                    std::thread::yield_now();
                }
                Err(failure.clone())
            });
            assert_eq!(first, Err(failure.clone()));
        });
        assert_eq!(pages.settled_with(&"song", |v| *v), Some(None));
        assert_eq!(pages.get_or(&"song", || Ok(3)), Ok(3));
        assert_eq!(pages.ready(&"song"), Some(3));
    }

    #[test]
    fn large_pages_leave_room_for_newer_ones() {
        let pages: Kept<i64, u8, 1> = Kept::new();
        pages.get_or(&1, || Ok(1)).unwrap();
        pages.get_or(&2, || Ok(2)).unwrap();
        assert_eq!((pages.ready(&1), pages.ready(&2)), (None, Some(2)));
    }

    #[test]
    fn a_key_being_asked_holds_up_no_other() {
        use std::sync::mpsc::channel;
        let kept: Kept<&str, u8> = Kept::new();
        let ((started, has_started), (release, released), (quick, quick_answer)) = (channel(), channel::<()>(), channel());
        std::thread::scope(|s| {
            let kept = &kept;
            s.spawn(move || {
                kept.get_or(&"slow", || {
                    started.send(()).unwrap();
                    Ok(released.recv().map_or(0, |()| 1))
                })
            });
            has_started.recv().unwrap();
            s.spawn(move || quick.send(kept.get_or(&"quick", || Ok(2))).unwrap());
            let answered = quick_answer.recv_timeout(Duration::from_secs(5));
            release.send(()).unwrap();
            assert_eq!(answered, Ok(Ok(2)), "answered while the slow key was being asked");
        });
        assert_eq!(kept.get_or(&"slow", || Ok(9)), Ok(1), "kept");
    }

    #[test]
    fn a_request_on_its_own_thread_wakes_its_runner() {
        let answer = run(yt::Http::send(&Wire::new(), yt::Request { url: "http://127.0.0.1:9/".into(), ..yt::Request::default() }));
        assert!(answer.is_err(), "nothing listens on the discard port");
    }
}
