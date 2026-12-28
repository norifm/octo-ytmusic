//! The API of a Tidal hifi-api instance, as octo-fiesta's Tidal provider asks it
//! (`Services/Tidal/TidalHifiApi.cs`) and reads it (`Models/Tidal/TidalApiResponses.cs`), answered from
//! YouTube Music; and the Bridge API beside it (bridge.rs).

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use innertube_music as yt;
use serde::Serialize;
use serde_json::json;

use crate::covers::{self, Covers};
use crate::deezer::{better_date, AlbumFacts, Deezer, SongFacts};
use crate::ids::{Ids, Kind};
use crate::youtube::{Failure, Kept, YouTube, COUNTED};

mod bridge;

/// octo-fiesta announces a song whose quality is lossy as AAC (`TidalQuality.ExpectedFormat`).
const AUDIO_QUALITY: &str = "HIGH";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Preview { Songs, Albums, Artists, Playlists }

#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    SearchPreview(Preview, String),
    SearchSongs(String),
    SearchAlbums(String),
    SearchArtists(String),
    SearchPlaylists(String),
    Info(i64),
    Track(i64),
    Album(i64),
    Artist(i64),
    ArtistAlbums(i64),
    Playlist(i64),
    Audio(i64),
    /// A cover at `resources.tidal.com/images/<cover>/<px>x<px>.jpg`, for a test that sends that host here,
    /// and every cover the Bridge API names.
    Image { cover: String, px: u32 },
    /// A route of the Bridge API (see bridge.rs).
    Bridge(bridge::Route),
}

/// What starts a search for a quick preview from YouTube Music's suggestions, which nori's search shows
/// while the whole search is asked.
const PREVIEW: &str = "nori-preview:";

fn route(path: &str, query: &str) -> Option<Route> {
    let params: HashMap<String, String> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let text = |key: &str| params.get(key).cloned();
    if let Some(bridge) = bridge::route(path, &params) {
        return Some(Route::Bridge(bridge));
    }
    // octo-fiesta forwards the query to each category, dropping extra parameters.
    let search = |key, kind, regular: fn(String) -> Route| text(key).map(|q| match q.strip_prefix(PREVIEW) {
        Some(query) => Route::SearchPreview(kind, query.to_string()),
        None => regular(q),
    });
    let number = |key: &str| params.get(key).and_then(|v| v.parse().ok());
    if let Some(rest) = path.strip_prefix("/images/") {
        let (cover, file) = rest.rsplit_once('/')?;
        let px = file.strip_suffix(".jpg")?.split_once('x')?.0.parse().ok()?;
        return Some(Route::Image { cover: cover.to_string(), px });
    }
    if let Some(n) = path.strip_prefix("/audio/") {
        return n.parse().ok().map(Route::Audio);
    }
    match path.trim_end_matches('/') {
        "/search" => search("s", Preview::Songs, Route::SearchSongs)
            .or_else(|| search("al", Preview::Albums, Route::SearchAlbums))
            .or_else(|| search("a", Preview::Artists, Route::SearchArtists))
            .or_else(|| search("p", Preview::Playlists, Route::SearchPlaylists)),
        "/info" => number("id").map(Route::Info),
        "/track" => number("id").map(Route::Track),
        "/album" => number("id").map(Route::Album),
        "/artist" => number("id").map(Route::Artist).or_else(|| number("f").map(Route::ArtistAlbums)),
        "/playlist" => number("id").map(Route::Playlist),
        _ => None,
    }
}

/// What a request is answered with.
pub enum Answer<'a> {
    Json(u16, String),
    /// A JPEG cover.
    Image(Vec<u8>),
    Audio { length: u64, body: Box<dyn Read + Send + 'a> },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtistRef {
    id: i64,
    name: String,
    picture: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumRef {
    id: i64,
    title: String,
    cover: Option<String>,
    number_of_tracks: usize,
    release_date: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upc: Option<String>,
    artist: Option<ArtistRef>,
    artists: Vec<ArtistRef>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Track {
    id: i64,
    title: String,
    duration: u32,
    track_number: u32,
    volume_number: u32,
    audio_quality: &'static str,
    explicit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bpm: Option<u32>,
    artist: Option<ArtistRef>,
    artists: Vec<ArtistRef>,
    album: Option<AlbumRef>,
}

/// A playlist as hifi-api lists it; its `uuid` is this server's number for it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistRef {
    uuid: String,
    title: String,
    number_of_tracks: usize,
    duration: u32,
    image: Option<String>,
    square_image: Option<String>,
    creator: Creator,
}

#[derive(Debug, Clone, Serialize)]
struct Creator {
    id: i64,
    name: Option<String>,
}

pub struct Api<H> {
    youtube: Arc<YouTube<H>>,
    /// How long a search's albums and playlists wait for their song counts once its songs are found.
    pub count_wait: Duration,
    /// Where ISRCs, BPMs and release days are looked up; None to look up nothing.
    deezer: Option<Arc<Deezer<H>>>,
    ids: Ids,
    /// Songs whose stream is refused, to try a provider failure.
    failing: HashSet<String>,
    /// Serialized once, including all tracks. Keep only a few large pages.
    playlists: Kept<i64, Arc<String>, 4>,
    /// Each song as last listed, for `/info`.
    listed: Mutex<HashMap<i64, Track>>,
    /// Covers kept and fetched ahead.
    covers: Covers,
    /// Each song's thumbnail as last listed, to put in its file.
    thumbnails: Mutex<HashMap<i64, String>>,
    /// The Bridge API's search pages and playlists.
    bridge: bridge::State,
}

/// What names an artist's picture by the artist, looked up once it is fetched.
const ARTIST_PICTURE: &str = "artist:";

/// The size octo-fiesta fetches an artist's picture at (`750x750.jpg`).
const ARTIST_PX: u32 = 750;

/// How long a search's songs wait for the lengths and albums their rows lack: one more request.
const SONGS_WAIT: Duration = Duration::from_secs(3);

/// What an album number stands for when it is a video's own release: this, then the video's id.
const VIDEO: &str = "video:";

/// The release type of a video's own release.
const VIDEO_RELEASE: &str = "YouTube";

pub const COUNT_WAIT: Duration = Duration::ZERO;

/// How long a search typed out is (in characters) before YouTube's suggestion for it is searched ahead.
const GUESSED_FROM: usize = 3;

impl<H: crate::youtube::Ranges + Send + Sync + 'static> Api<H>
where
    H::Error: std::fmt::Display,
{
    pub fn new(youtube: Arc<YouTube<H>>, deezer: Option<Deezer<H>>, covers: Covers, ids: Ids, failing: HashSet<String>) -> Self {
        Api { youtube, count_wait: COUNT_WAIT, deezer: deezer.map(Arc::new), covers, ids, failing, playlists: Kept::new(), listed: Mutex::new(HashMap::new()), thumbnails: Mutex::new(HashMap::new()), bridge: bridge::State::default() }
    }

    /// The answer to `path?query`; `host` is the address octo-fiesta reached this server at.
    pub fn answer(&self, path: &str, query: &str, host: &str) -> Answer<'_> {
        let Some(route) = route(path, query) else {
            return failure(Failure::NotFound(format!("no route {path}")));
        };
        match self.routed(route, host) {
            Ok(answer) => answer,
            Err(e) => failure(e),
        }
    }

    /// Prepare one likely completion and the leading album's credits alongside the search.
    pub fn after(&self, path: &str, query: &str) {
        if let Some(Route::Bridge(bridge::Route::Search(search))) = route(path, query) {
            return self.bridge_after(&search);
        }
        if let Some(Route::SearchSongs(q)) = route(path, query) {
            if q.chars().count() >= GUESSED_FROM {
                self.youtube.guess(&q);
            }
            return;
        }
        let (Some(Route::SearchAlbums(q)), Some(deezer)) = (route(path, query), &self.deezer) else { return };
        let Ok(found) = self.youtube.search_first(&q) else { return };
        if let Some(album) = found.albums.first() {
            deezer.list_album(album);
            let _ = Self::album(&self.youtube, deezer, &album.id, None);
        }
    }

    /// Stock octo-fiesta asks for the album after /info to get the release credits.
    /// Load its metadata alongside the song lookup. Only /audio opens a stream.
    fn prepare_album(&self, album: &AlbumRef) {
        let Some(deezer) = &self.deezer else { return };
        let Some(id) = self.ids.youtube(Kind::Album, album.id) else { return };
        if !id.starts_with("MPREb_") || deezer.albums.ready_or_running(&id) {
            return;
        }
        let (youtube, deezer) = (Arc::clone(&self.youtube), Arc::clone(deezer));
        let artist = album.artist.as_ref().map(|a| a.name.clone()).unwrap_or_default();
        let title = album.title.clone();
        std::thread::spawn(move || {
            let _ = Self::album(&youtube, &deezer, &id, Some((&artist, &title)));
        });
    }

    /// The search, song details and album page share one lookup per release.
    fn album(youtube: &YouTube<H>, deezer: &Deezer<H>, id: &String, hint: Option<(&str, &str)>) -> Result<(yt::AlbumPage, Option<AlbumFacts>), Failure> {
        let mut loaded = None;
        let facts = deezer.albums.get_or(id, || {
            let started = deezer.start_album(id, hint);
            let page = loaded.insert(youtube.album(id)?);
            let count = page.songs.iter().filter(|s| downloadable(s)).count();
            Ok(deezer.album_facts(&page.album, count, started))
        })?;
        let page = match loaded {
            Some(page) => page,
            None => youtube.album(id)?,
        };
        Ok((page, facts))
    }

    /// Collect counts as their pages finish. With no wait, an in-flight page
    /// already has a worker and needs no second one waiting on its lock.
    fn when_ready<V: Clone, T>(&self, ids: &[String], pages: &Kept<String, V>, take: impl Fn(&V) -> T, open: fn(&YouTube<H>, &str)) -> Vec<Option<T>> {
        let started = Instant::now();
        let (done, finished) = std::sync::mpsc::channel();
        let mut results = Vec::with_capacity(ids.len());
        for (index, id) in ids.iter().enumerate() {
            let ready = pages.settled_with(id, &take);
            if ready.is_none() && !(self.count_wait.is_zero() && pages.ready_or_running(id)) {
                let (me, id, done) = (Arc::clone(&self.youtube), id.clone(), done.clone());
                std::thread::spawn(move || {
                    open(&me, &id);
                    let _ = done.send(index);
                });
            }
            results.push(ready.flatten());
        }
        drop(done);
        while let Some(left) = self.count_wait.checked_sub(started.elapsed()) {
            let Ok(index) = finished.recv_timeout(left) else { break };
            results[index] = pages.settled_with(&ids[index], &take).flatten();
        }
        results
    }

    /// Stock octo-fiesta asks each category in parallel. Give song artwork
    /// the first connections while the remaining lengths arrive.
    fn search_first(&self, query: &str) -> Result<yt::SearchResults, Failure> {
        let first = self.youtube.search_first(query)?;
        self.covers.warm_rows(first.songs.iter().filter(|s| downloadable(s)).filter_map(|s| s.thumbnail.as_deref()), 6);
        Ok(first)
    }

    fn routed(&self, route: Route, host: &str) -> Result<Answer<'_>, Failure> {
        let data = |v: serde_json::Value| Ok(Answer::Json(200, json!({ "version": "2.0", "data": v }).to_string()));
        match route {
            Route::Bridge(route) => self.bridge(route, host),
            Route::SearchPreview(kind, q) => {
                let found = self.youtube.preview(&q);
                match kind {
                    Preview::Songs => {
                        self.covers.warm_rows(found.songs.iter().filter_map(|s| s.thumbnail.as_deref()), 3);
                        data(listing(found.songs.iter().filter(|s| downloadable(s)).map(|s| self.track(s, None)).collect()))
                    }
                    Preview::Albums => {
                        self.covers.warm_rows(found.albums.iter().filter_map(|a| a.thumbnail.as_deref()), 1);
                        data(json!({ "albums": listing(found.albums.iter().map(|a| self.album_ref(a, 0)).collect()) }))
                    }
                    Preview::Artists => data(self.search_artists(&found.artists)),
                    Preview::Playlists => data(json!({ "playlists": listing(Vec::<PlaylistRef>::new()) })),
                }
            }
            Route::SearchSongs(q) => {
                let first = self.search_first(&q)?;
                let songs: Vec<Track> = self.youtube.search_songs(&q, first, SONGS_WAIT).songs.iter().filter(|s| downloadable(s)).map(|s| self.track(s, None)).collect();
                data(json!(listing(songs)))
            }
            Route::SearchAlbums(q) => {
                // Search cards don't count an album's songs; its page does, opened ahead (and kept for
                // when it is opened).
                let found = self.search_first(&q)?.albums;
                data(json!({ "albums": listing(self.counted_albums(&found)) }))
            }
            Route::SearchArtists(q) => {
                // An artist whose picture the search has not come with yet is given one looked up when
                // it is shown.
                let found = self.search_first(&q)?.artists;
                data(self.search_artists(&found))
            }
            Route::SearchPlaylists(q) => {
                // Search cards don't count a playlist's songs; each one's header does, opened ahead.
                let found = self.search_first(&q)?.playlists;
                let playlists: Vec<PlaylistRef> = self.headed_playlists(&found).iter().map(|p| self.playlist_ref(p, None)).collect();
                data(json!({ "playlists": listing(playlists) }))
            }
            Route::Playlist(n) => {
                #[derive(Serialize)]
                struct Item {
                    r#type: &'static str,
                    item: Track,
                }
                #[derive(Serialize)]
                struct Page {
                    version: &'static str,
                    playlist: PlaylistRef,
                    items: Vec<Item>,
                }
                let body = self.playlists.get_or(&n, || {
                    let (playlist, tracks) = self.playlist_items(n)?;
                    let items = tracks.into_iter().map(|item| Item { r#type: "track", item }).collect();
                    serde_json::to_string(&Page { version: "2.0", playlist, items }).map(Arc::new).map_err(|e| Failure::Upstream(e.to_string()))
                })?;
                Ok(Answer::Json(200, (*body).clone()))
            }
            Route::Info(n) => data(json!(self.info(n)?)),
            Route::Track(n) => {
                let video = self.youtube_id(Kind::Song, n)?;
                if self.failing.contains(&video) {
                    return Err(Failure::Upstream(format!("{video} fails on purpose (FAIL_VIDEOS)")));
                }
                if let Some(base) = self.thumbnails.lock().unwrap().get(&n) {
                    self.covers.warm(covers::url(base, covers::LARGE));
                }
                data(json!({
                    "trackId": n,
                    "assetPresentation": "FULL",
                    "audioQuality": AUDIO_QUALITY,
                    "manifestMimeType": "application/vnd.tidal.bts",
                    "manifest": manifest(&format!("http://{host}/audio/{n}")),
                }))
            }
            Route::Album(n) => {
                let (album, tracks) = self.album_items(n)?;
                let mut v = json!(album);
                v["items"] = json!(tracks.into_iter().map(|item| json!({ "type": "track", "item": item })).collect::<Vec<_>>());
                data(v)
            }
            Route::Artist(n) => {
                let a = self.youtube.artist_summary(&self.youtube_id(Kind::Artist, n)?)?;
                let cover = a.thumbnail.as_deref().map(|t| json!({ "id": n, "name": a.name, "750": yt::thumbnail_url(t, 750) }));
                Ok(Answer::Json(200, json!({ "version": "2.0", "artist": self.artist_ref(&a.id, &a.name, a.thumbnail.as_deref()), "cover": cover }).to_string()))
            }
            Route::ArtistAlbums(n) => {
                let (_, albums) = self.artist_albums(n)?;
                Ok(Answer::Json(200, json!({ "version": "2.0", "albums": listing(albums) }).to_string()))
            }
            Route::Audio(n) => self.audio(n),
            Route::Image { cover, px } => {
                let mut base = unhex(&cover).ok_or_else(|| Failure::NotFound(format!("no cover {cover}")))?;
                if let Some(artist) = base.strip_prefix(ARTIST_PICTURE) {
                    base = self.youtube.artist_header(artist)?.thumbnail.ok_or_else(|| Failure::NotFound(format!("no picture of {artist}")))?;
                }
                let image = self.image(&base, px).ok_or_else(|| Failure::NotFound(format!("no image for cover {cover}")))?;
                Ok(Answer::Image(image.to_vec()))
            }
        }
    }

    /// Song `n` as `/info` gives it: as last listed, else looked up, with what Deezer knows of it.
    fn info(&self, n: i64) -> Result<Track, Failure> {
        let known = self.listed.lock().unwrap().get(&n).cloned();
        let mut track = match known {
            Some(t) => t,
            None => self.track(&self.youtube.song(&self.youtube_id(Kind::Song, n)?)?, None),
        };
        if let Some(album) = &track.album {
            self.prepare_album(album);
        }
        let album = track.album.as_ref().map(|a| a.title.clone());
        if let Some(facts) = self.deezer.as_ref().and_then(|d| d.song(&artist_name(&track), &track.title, album.as_deref(), track.duration)) {
            if let Some(a) = track.album.as_mut() {
                a.release_date = better_date(a.release_date.as_deref(), facts.release_date.as_deref());
            }
            enrich(&mut track, &facts);
        }
        Ok(track)
    }

    /// Album `n` and its songs, with what Deezer knows of them; a video's own release holds the video.
    fn album_items(&self, n: i64) -> Result<(AlbumRef, Vec<Track>), Failure> {
        let id = self.youtube_id(Kind::Album, n)?;
        if let Some(video) = id.strip_prefix(VIDEO) {
            let listed = self.listed.lock().unwrap().get(&self.ids.number(Kind::Song, video)).cloned();
            if let Some(track) = listed.filter(|t| t.album.as_ref().is_some_and(|a| a.id == n)) {
                return Ok((track.album.clone().expect("filtered on its album"), vec![track]));
            }
            let mut song = self.youtube.song(video)?;
            // A video of an artist's own channel is the artist's.
            if let Some(channel) = song.artists.first().map(|a| yt::Artist { id: a.id.clone(), name: a.name.clone(), thumbnail: None }) {
                if let Some(artist) = self.youtube.artist_of(&channel.id) {
                    yt::link::credit(std::slice::from_mut(&mut song), &channel, &artist);
                }
            }
            let album = self.video_release(&song, &self.artists(&song.artists));
            let track = self.track(&song, Some(&album));
            return Ok((album, vec![track]));
        }
        let (page, facts) = match &self.deezer {
            Some(deezer) => Self::album(&self.youtube, deezer, &id, None)?,
            None => (self.youtube.album(&id)?, None),
        };
        let songs: Vec<&yt::Song> = page.songs.iter().filter(|s| downloadable(s)).collect();
        if let Some(base) = &page.album.thumbnail {
            self.covers.warm(covers::url(base, covers::DISPLAY));
        }
        let mut album = self.album_ref(&page.album, songs.len());
        if let Some(f) = &facts {
            album.upc = f.upc.clone();
            album.release_date = better_date(album.release_date.as_deref(), f.release_date.as_deref());
        }
        let tracks = songs.iter().enumerate().map(|(i, s)| {
            let mut track = self.track(s, Some(&album));
            if let Some(f) = facts.as_ref().and_then(|f| f.song(i, &s.title, s.duration)) {
                enrich(&mut track, f);
            }
            track
        }).collect();
        Ok((album, tracks))
    }

    /// Playlist `n` and all its songs.
    fn playlist_items(&self, n: i64) -> Result<(PlaylistRef, Vec<Track>), Failure> {
        let page = self.youtube.playlist(&self.youtube_id(Kind::Playlist, n)?)?;
        let songs: Vec<_> = page.songs.iter().filter(|s| downloadable(s)).collect();
        self.covers.warm_rows(songs.iter().filter_map(|s| s.thumbnail.as_deref()), 6);
        let playlist = self.playlist_ref(&page.playlist, Some(&songs));
        let tracks = songs.into_iter().map(|s| self.track(s, None)).collect();
        Ok((playlist, tracks))
    }

    /// Artist `n`'s page and releases, its videos (or its own channel's) as one-song releases after them.
    fn artist_albums(&self, n: i64) -> Result<(yt::ArtistPage, Vec<AlbumRef>), Failure> {
        let (page, channel) = self.youtube.artist(&self.youtube_id(Kind::Artist, n)?)?;
        if let Some(deezer) = &self.deezer {
            for album in &page.albums {
                deezer.list_album(album);
            }
        }
        self.covers.warm_rows(page.albums.iter().filter_map(|a| a.thumbnail.as_deref()), 6);
        let mut albums: Vec<AlbumRef> = page.albums.iter().map(|a| self.album_ref(a, 0)).collect();
        albums.extend(self.video_releases(&page, channel.as_ref()));
        Ok((page, albums))
    }

    /// A search's albums, the first [`COUNTED`] counted from their pages, opened ahead (and kept for
    /// when they are opened): search cards don't count an album's songs.
    fn counted_albums(&self, found: &[yt::Album]) -> Vec<AlbumRef> {
        self.covers.warm_rows(found.iter().filter_map(|a| a.thumbnail.as_deref()), 2);
        let ids: Vec<String> = found.iter().take(COUNTED).map(|a| a.id.clone()).collect();
        let counts = self.when_ready(&ids, &self.youtube.albums,
            |p| p.songs.iter().filter(|s| downloadable(s)).count(), |me, id| { me.album(id).ok(); });
        found.iter().enumerate().map(|(i, a)| self.album_ref(a, counts.get(i).copied().flatten().unwrap_or(0))).collect()
    }

    /// A search's playlists, the first [`COUNTED`] with the song count and author of their headers, opened
    /// ahead: search cards don't count a playlist's songs.
    fn headed_playlists(&self, found: &[yt::Playlist]) -> Vec<yt::Playlist> {
        self.covers.warm_rows(found.iter().filter_map(|a| a.thumbnail.as_deref()), 1);
        let ids: Vec<String> = found.iter().take(COUNTED).map(|p| p.id.clone()).collect();
        let headers = self.when_ready(&ids, &self.youtube.playlist_headers, Clone::clone, |me, id| {
            me.playlist_header(id).ok();
        });
        headers.into_iter().zip(found).map(|(header, p)| {
            yt::Playlist { song_count: header.as_ref().and_then(|h| h.song_count).or(p.song_count), author: p.author.clone().or_else(|| header?.author), ..p.clone() }
        }).chain(found.iter().skip(COUNTED).cloned()).collect()
    }

    /// Song `n`'s audio, AAC in MP4 with its cover inside, as one file of known length.
    fn audio(&self, n: i64) -> Result<Answer<'_>, Failure> {
        if let Some((length, body)) = self.youtube.replay(n) {
            return Ok(Answer::Audio { length, body: Box::new(body) });
        }
        let video = self.youtube_id(Kind::Song, n)?;
        let thumbnail = self.thumbnails.lock().unwrap().get(&n).cloned();
        // On a cold start the metadata reply also supplies the visitor ID for the player.
        let thumbnail = thumbnail.or_else(|| self.youtube.song(&video).ok()?.thumbnail);
        let (length, rest, first, cover) = std::thread::scope(|scope| {
            let picture = thumbnail.as_deref().map(|t| scope.spawn(move || self.image(t, covers::LARGE)));
            let audio = self.youtube.audio(&video)?;
            let (length, stream) = (audio.length, audio.stream.clone());
            let mut rest = self.youtube.parts(audio);
            let (length, rest, first) = match crate::mp4::movie_header(&mut rest, length) {
                Ok(first) => (length, rest, first),
                // YouTube may refuse a URL it gave (its player changed): resolved once more.
                Err(e) => {
                    eprintln!("{video}: {e}, asked for again");
                    let audio = self.youtube.other_audio(&video, stream)?;
                    let length = audio.length;
                    let mut rest = self.youtube.parts(audio);
                    let first = crate::mp4::movie_header(&mut rest, length).map_err(|e| Failure::Upstream(e.to_string()))?;
                    (length, rest, first)
                }
            };
            let cover = picture.and_then(|job| job.join().ok().flatten());
            Ok::<_, Failure>((length, rest, first, cover))
        })?;
        let from = first.len() as u64;
        let first = cover.and_then(|image| crate::mp4::with_cover(&first, &image)).unwrap_or(first);
        let length = length - from + first.len() as u64;
        Ok(Answer::Audio { length, body: self.youtube.remember(n, length, Cursor::new(first).chain(rest)) })
    }

    fn image(&self, thumbnail: &str, px: u32) -> Option<Arc<Vec<u8>>> {
        let url = covers::url(thumbnail, px);
        self.covers.get_or_fetch(&url, || self.youtube.image(&url))
    }

    fn youtube_id(&self, kind: Kind, number: i64) -> Result<String, Failure> {
        self.ids.youtube(kind, number).ok_or_else(|| Failure::NotFound(format!("no {kind:?} {number}")))
    }

    fn search_artists(&self, found: &[yt::Artist]) -> serde_json::Value {
        if let Some(base) = found.first().and_then(|a| a.thumbnail.as_deref()) {
            self.covers.warm(covers::url(base, ARTIST_PX));
        }
        let artists: Vec<_> = found.iter().map(|a| self.search_artist(a)).collect();
        json!({ "artists": listing(artists) })
    }

    fn search_artist(&self, a: &yt::Artist) -> ArtistRef {
        ArtistRef {
            picture: Some(a.thumbnail.as_deref().map_or_else(|| hex(&format!("{ARTIST_PICTURE}{}", a.id)), hex)),
            ..self.artist_ref(&a.id, &a.name, None)
        }
    }

    fn artist_ref(&self, id: &str, name: &str, thumbnail: Option<&str>) -> ArtistRef {
        ArtistRef { id: self.ids.number(Kind::Artist, id), name: name.to_string(), picture: thumbnail.map(hex) }
    }

    fn artists(&self, links: &[yt::ArtistLink]) -> Vec<ArtistRef> {
        links.iter().map(|a| self.artist_ref(&a.id, &a.name, None)).collect()
    }

    /// Playlist `p`, counted from `songs` once they are known, else from its header.
    fn playlist_ref(&self, p: &yt::Playlist, songs: Option<&[&yt::Song]>) -> PlaylistRef {
        let image = p.thumbnail.as_deref().map(hex);
        PlaylistRef {
            uuid: self.ids.number(Kind::Playlist, &p.id).to_string(),
            title: p.title.clone(),
            number_of_tracks: songs.map_or(p.song_count.unwrap_or(0) as usize, <[_]>::len),
            duration: songs.map_or(0, |s| s.iter().map(|s| s.duration).sum()),
            square_image: image.clone(),
            image,
            creator: Creator { id: 0, name: p.author.clone() },
        }
    }

    /// Song `s`, which no album lists (a video, an upload), as its own one-song release of type
    /// [`VIDEO_RELEASE`]: the only way a Tidal track carries a cover.
    fn video_release(&self, s: &yt::Song, artists: &[ArtistRef]) -> AlbumRef {
        AlbumRef {
            id: self.ids.number(Kind::Album, &format!("{VIDEO}{}", s.video_id)),
            title: s.title.clone(),
            cover: s.thumbnail.as_deref().map(hex),
            number_of_tracks: 1,
            release_date: (s.year > 0).then(|| s.year.to_string()),
            kind: Some(VIDEO_RELEASE.to_string()),
            upc: None,
            artist: artists.first().cloned(),
            artists: artists.to_vec(),
        }
    }

    /// The videos of `page` (a channel's, or those of its artist's own channel, credited to the
    /// artist) as one-song releases.
    fn video_releases(&self, page: &yt::ArtistPage, channel: Option<&yt::ArtistPage>) -> Vec<AlbumRef> {
        // An artist's own top songs may be its music videos, already among its releases.
        let songs = match channel {
            Some(c) => &c.top_songs,
            None if page.albums.is_empty() => &page.top_songs,
            None => return Vec::new(),
        };
        songs.iter().filter(|s| s.album.is_none() && downloadable(s)).map(|s| self.video_release(s, &self.artists(&s.artists))).collect()
    }

    fn album_ref(&self, a: &yt::Album, tracks: usize) -> AlbumRef {
        let artists = self.artists(&a.artists);
        AlbumRef {
            id: self.ids.number(Kind::Album, &a.id),
            title: a.title.clone(),
            cover: a.thumbnail.as_deref().map(hex),
            number_of_tracks: tracks,
            release_date: (a.year > 0).then(|| a.year.to_string()),
            kind: a.release_type.as_ref().map(|t| t.to_uppercase()),
            upc: None,
            artist: artists.first().cloned(),
            artists,
        }
    }

    /// Song `s` as a track, on `album` when it was listed on its page; remembered for `/info`.
    fn track(&self, s: &yt::Song, album: Option<&AlbumRef>) -> Track {
        let artists = self.artists(&s.artists);
        let album = album.cloned().or_else(|| {
            let Some(link) = s.album.as_ref() else { return Some(self.video_release(s, &artists)) };
            Some(AlbumRef {
                id: self.ids.number(Kind::Album, &link.id),
                title: link.name.clone(),
                cover: s.thumbnail.as_deref().map(hex),
                number_of_tracks: 0,
                release_date: (s.year > 0).then(|| s.year.to_string()),
                kind: None,
                upc: None,
                artist: artists.first().cloned(),
                artists: artists.clone(),
            })
        });
        let track = Track {
            id: self.ids.number(Kind::Song, &s.video_id),
            title: s.title.clone(),
            duration: s.duration,
            track_number: s.track,
            volume_number: 1,
            audio_quality: AUDIO_QUALITY,
            explicit: s.explicit,
            isrc: None,
            bpm: None,
            artist: artists.first().cloned(),
            artists,
            album,
        };
        let thumbnail = s.thumbnail.clone().or_else(|| unhex(track.album.as_ref()?.cover.as_deref()?));
        if let Some(t) = thumbnail {
            self.thumbnails.lock().unwrap().insert(track.id, t);
        }
        self.listed.lock().unwrap().insert(track.id, track.clone());
        track
    }
}

/// `track` with what Deezer knows of it.
fn enrich(track: &mut Track, facts: &SongFacts) {
    track.isrc = facts.isrc.clone().or(track.isrc.take());
    track.bpm = facts.bpm.or(track.bpm);
    track.explicit |= facts.explicit;
    track.volume_number = facts.disc.unwrap_or(track.volume_number);
}

/// The name of `track`'s first artist, as Deezer would name it.
fn artist_name(track: &Track) -> String {
    track.artist.as_ref().map(|a| a.name.clone()).unwrap_or_default()
}

/// Whether `s` can be downloaded as a file: a live stream never ends.
fn downloadable(s: &yt::Song) -> bool {
    !s.live
}

/// A page of a search, all on one.
fn listing<T: Serialize>(items: Vec<T>) -> serde_json::Value {
    json!({ "limit": items.len(), "offset": 0, "totalNumberOfItems": items.len(), "items": items })
}

/// A Tidal "BTS" manifest naming one file of AAC in MP4, base64 as the API sends it.
fn manifest(url: &str) -> String {
    let m = json!({ "mimeType": "audio/mp4", "codecs": "mp4a.40.2", "encryptionType": "NONE", "urls": [url] });
    base64::engine::general_purpose::STANDARD.encode(m.to_string())
}

/// A thumbnail URL as a cover id. octo-fiesta turns a cover id into
/// `https://resources.tidal.com/images/<id, dashes as slashes>/<size>.jpg`; hex has no dashes.
fn hex(url: &str) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    let mut id = String::with_capacity(url.len() * 2);
    for b in url.bytes() {
        id.push(DIGITS[usize::from(b >> 4)] as char);
        id.push(DIGITS[usize::from(b & 15)] as char);
    }
    id
}

fn unhex(cover: &str) -> Option<String> {
    let bytes: Option<Vec<u8>> = (0..cover.len()).step_by(2).map(|i| u8::from_str_radix(cover.get(i..i + 2)?, 16).ok()).collect();
    String::from_utf8(bytes?).ok()
}

/// The status hifi-api answers for `e`, with its `detail` body. octo-fiesta takes a 404 as the
/// answer and any other error as a broken instance.
fn failure<'a>(e: Failure) -> Answer<'a> {
    let (status, detail) = match e {
        Failure::NotFound(d) => (404, d),
        Failure::Refused(d) => (403, d),
        Failure::Upstream(d) => (502, d),
    };
    Answer::Json(status, json!({ "detail": detail }).to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::ids::tests::scratch;
    use crate::youtube::tests::{fixture, Fake};

    pub(super) fn api(name: &str, answers: Vec<(u16, Vec<u8>)>) -> Api<Fake> {
        Api::new(YouTube::new(Fake::new(answers)), None, Covers::new(), Ids::open(scratch(name)).unwrap(), HashSet::from(["failing".to_string()]))
    }

    /// An API whose YouTube answers searches and the pages opened ahead of them by what they ask
    /// ([`Fake::routed`]), and anything else with `rest` in turn.
    pub(super) fn routed_api(name: &str, rest: Vec<(u16, Vec<u8>)>) -> Api<Fake> {
        Api::new(YouTube::new(Fake::routed(rest)), None, Covers::new(), Ids::open(scratch(name)).unwrap(), HashSet::new())
    }

    pub(super) fn json(answer: Answer<'_>) -> (u16, Value) {
        match answer {
            Answer::Json(status, body) => (status, serde_json::from_str(&body).unwrap()),
            _ => panic!("not JSON"),
        }
    }

    pub(super) fn ok<H: crate::youtube::Ranges + Send + Sync + 'static>(api: &Api<H>, path: &str, query: &str) -> Value
    where
        H::Error: std::fmt::Display,
    {
        let (status, v) = json(api.answer(path, query, "fixture:8090"));
        assert_eq!(status, 200, "{path}?{query}: {v}");
        v
    }

    #[test]
    fn search_prioritizes_distinct_song_covers_even_when_albums_arrive_first() {
        let mut api = routed_api("display-covers", Vec::new());
        let (send, received) = std::sync::mpsc::channel();
        api.covers = Covers::ahead(1, Arc::new(move |url| {
            let _ = send.send(url.to_string());
            Some(vec![1])
        }));
        // Stock octo-fiesta can ask for albums before songs.
        ok(&api, "/search/", "al=daft%20punk");
        let found = ok(&api, "/search/", "s=daft%20punk");
        let mut seen = HashSet::new();
        let wanted = found["data"]["items"].as_array().unwrap().iter().filter_map(|s| unhex(s["album"]["cover"].as_str()?))
            .filter(|t| seen.insert(t.clone())).take(6).collect::<Vec<_>>();
        assert!(wanted.len() > 1);
        for base in &wanted {
            assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), covers::url(base, 640));
        }
    }

    #[test]
    fn a_video_is_its_own_release_with_its_thumbnail_as_cover() {
        let api = routed_api("video-release", Vec::new());
        let found = ok(&api, "/search/", "s=daft%20punk%20fresh");
        let items = found["data"]["items"].as_array().unwrap();
        let video = items.iter().find(|t| t["title"] == "Daft Punk — Fresh (Extended)").unwrap();
        let album = &video["album"];
        assert_eq!(album["type"], VIDEO_RELEASE);
        assert_eq!(album["numberOfTracks"], 1);
        assert_eq!(album["title"], video["title"]);
        assert!(album["cover"].is_string(), "a cover");
        let opened = ok(&api, "/album/", &format!("id={}", album["id"]));
        assert_eq!(opened["data"]["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(opened["data"]["items"][0]["item"]["id"], video["id"]);
        assert_eq!(opened["data"]["cover"], album["cover"]);
    }

    /// A search finding an artist and the channel of the same name whose videos are its (a release's
    /// title in one) lists the artist alone.
    #[test]
    fn a_search_lists_an_artist_without_its_channel_and_her_page_its_videos() {
        const ARTIST: &str = "UCDRpiXyw9PHsm_YS0wOqRcQ";
        const CHANNEL: &str = "UCaUbhZHASlYW9TlrKt1rLYg";
        const VIDEO: &str = "Jutes - Kill or be Killed (MAPHRA Vocal Cover)";
        let edit = |name: &str, at: &[(&str, &str)]| {
            let mut v: Value = serde_json::from_slice(&fixture(name)).unwrap();
            for (pointer, text) in at {
                *v.pointer_mut(pointer).unwrap() = json!(text);
            }
            // The fixtures' channel under the id the search fixtures give MAPHRA.
            v.to_string().replace("UCRv7T0DoP6Ndf469wcGiQNg", CHANNEL).into_bytes()
        };
        let shelf = "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents";
        let artist = edit("artist", &[("/header/musicImmersiveHeaderRenderer/title/runs/0/text", "Maphra"), (&format!("{shelf}/1/musicCarouselShelfRenderer/contents/0/musicTwoRowItemRenderer/title/runs/0/text"), "Kill or be Killed")]);
        let opened = |title: &str| {
            let channel = edit("artist_channel", &[("/header/musicVisualHeaderRenderer/title/runs/0/text", "MAPHRA"), (&format!("{shelf}/0/musicCarouselShelfRenderer/contents/0/musicTwoRowItemRenderer/title/runs/0/text"), title)]);
            let videos = edit("artist_channel_videos", &[(&format!("{shelf}/0/gridRenderer/items/0/musicTwoRowItemRenderer/title/runs/0/text"), title)]);
            let more: Value = serde_json::from_slice(&channel).unwrap();
            let more = more.pointer(&format!("{shelf}/0/musicCarouselShelfRenderer/header/musicCarouselShelfBasicHeaderRenderer/moreContentButton/buttonRenderer/navigationEndpoint/browseEndpoint")).unwrap();
            let all_videos = format!("{} {}", more["browseId"].as_str().unwrap(), more["params"].as_str().unwrap());
            let fake = Fake::routed(Vec::new()).searching("search_typo");
            fake.pages.lock().unwrap().extend([(ARTIST.to_string(), artist.clone()), (CHANNEL.to_string(), channel), (all_videos, videos)]);
            let api = Api::new(YouTube::new(fake), None, Covers::new(), Ids::open(scratch("search-linked")).unwrap(), HashSet::new());
            let artists = ok(&api, "/search/", "a=mahpra")["data"]["artists"]["items"].clone();
            let names: Vec<String> = artists.as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap().to_string()).collect();
            let n = api.ids.number(Kind::Artist, ARTIST);
            let albums = ok(&api, "/artist/", &format!("f={n}&skip_tracks=true"))["albums"]["items"].clone();
            let video = albums.as_array().unwrap().iter().find(|a| a["title"] == title).map(|a| a["artist"]["name"].clone());
            (names, video)
        };
        let (names, video) = opened(VIDEO);
        assert!(names.contains(&"Maphra".to_string()) && !names.contains(&"MAPHRA".to_string()), "{names:?}");
        assert_eq!(video, Some(json!("Maphra")), "her channel's video is hers, on her page");
        let (names, video) = opened("Something else");
        assert!(names.contains(&"Maphra".to_string()) && names.contains(&"MAPHRA".to_string()), "a channel only named alike stays: {names:?}");
        assert_eq!(video, None, "and its videos are not hers");
    }

    #[test]
    fn routes() {
        let table = [
            ("/search/", "s=daft%20punk", Some(Route::SearchSongs("daft punk".into()))),
            ("/search/", "al=a+b", Some(Route::SearchAlbums("a b".into()))),
            ("/search/", "a=x", Some(Route::SearchArtists("x".into()))),
            ("/search/", "p=x", Some(Route::SearchPlaylists("x".into()))),
            ("/info/", "id=-7", Some(Route::Info(-7))),
            ("/track/", "id=7&quality=LOSSLESS", Some(Route::Track(7))),
            ("/album/", "id=7", Some(Route::Album(7))),
            ("/artist/", "id=7", Some(Route::Artist(7))),
            ("/artist/", "f=7&skip_tracks=true", Some(Route::ArtistAlbums(7))),
            ("/audio/7", "", Some(Route::Audio(7))),
            ("/images/6869/640x640.jpg", "", Some(Route::Image { cover: "6869".into(), px: 640 })),
            ("/info/", "id=song", None),
            ("/search/", "", None),
            ("/playlist/", "id=7", Some(Route::Playlist(7))),
            ("/playlist/", "id=x", None),
        ];
        for (path, query, want) in table {
            assert_eq!(route(path, query), want, "{path}?{query}");
        }
    }

    #[test]
    fn home_is_one_feed_across_search_categories() {
        let api = routed_api("home", vec![(200, fixture("home")), (200, fixture("home_more"))]);
        let search = |q| ok(&api, "/search/", q)["data"].clone();
        assert!(search("s=nori-preview%3Aytmusic%3Ahome")["items"].as_array().unwrap().is_empty());
        api.after("/search/", "s=ytmusic%3Ahome");
        let songs = search("s=YTMUSIC%3AHome");
        assert_eq!(songs["items"][0]["duration"], 238);
        assert_eq!(songs["totalNumberOfItems"], 3);
        assert!(!search("p=ytmusic%3Ahome")["playlists"]["items"].as_array().unwrap().is_empty());
        assert!(!search("al=ytmusic%3Ahome")["albums"]["items"].as_array().unwrap().is_empty());
        assert_eq!(search("a=ytmusic%3Ahome")["artists"]["totalNumberOfItems"], 0);
        let asked = api.youtube.http.asked.lock().unwrap();
        assert_eq!(asked.iter().filter(|r| r.url.contains("get_queue")).count(), 1);
        assert_eq!(asked.iter().filter(|r| r.body.as_deref().is_some_and(|b| b.contains("FEmusic_home"))).count(), 1);
        assert!(asked.iter().all(|r| !r.url.contains("/v1/search") && !r.url.contains("get_search_suggestions") && !r.url.contains("/player")));
    }

    #[test]
    fn stock_searches_share_a_preview_across_categories() {
        let api = routed_api("stock-preview", Vec::new());
        let search = |kind| ok(&api, "/search/", &format!("{kind}=nori-preview%3Apink+flo"))["data"].clone();
        assert_eq!(search("a")["artists"]["items"][0]["name"], "PINK FLOYD");
        assert!(!search("al")["albums"]["items"].as_array().unwrap().is_empty());
        assert!(search("s")["items"].as_array().unwrap().is_empty());
        assert!(search("p")["playlists"]["items"].as_array().unwrap().is_empty());
        api.after("/search/", "s=nori-preview%3Apink+flo");
        assert_eq!(api.youtube.http.searches(), 0, "previews ask for suggestions only");
        let songs = ok(&api, "/search/", "s=pink+flo");
        assert!(!songs["data"]["items"].as_array().unwrap().is_empty());
        assert_eq!(api.youtube.http.searches_for("pink flo"), 4);
        let asked = api.youtube.http.asked.lock().unwrap();
        assert_eq!(asked.iter().filter(|r| r.url.contains("get_search_suggestions")).count(), 1);
        assert!(asked.iter().all(|r| !r.body.as_deref().unwrap_or_default().contains("nori-preview")));
    }

    /// A searched song's details, its stream, its album's cover: each by the numbers the search gave.
    #[test]
    fn a_searched_song_is_found_again_by_its_number() {
        let api = routed_api("search", vec![(200, b"JPEG".to_vec())]);
        let found = ok(&api, "/search/", "s=daft%20punk");
        let items = found["data"]["items"].as_array().unwrap();
        let first = &items[0];
        assert_eq!(found["data"]["totalNumberOfItems"], items.len());
        assert_eq!(first["title"], "Fragments of Time (feat. Todd Edwards)");
        assert_eq!(first["artist"]["name"], "Daft Punk");
        assert_eq!(first["audioQuality"], "HIGH");

        let id = first["id"].as_i64().unwrap();
        let video = api.ids.youtube(Kind::Song, id).unwrap();
        let searched = api.youtube.search("daft punk").unwrap();
        assert_eq!(video, searched.songs[0].video_id);
        assert_eq!(ok(&api, "/info/", &format!("id={id}"))["data"], *first, "details as listed, asking nothing");

        let manifest = &ok(&api, "/track/", &format!("id={id}&quality=HI_RES_LOSSLESS"))["data"];
        assert_eq!(manifest["manifestMimeType"], "application/vnd.tidal.bts");
        let decoded: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(manifest["manifest"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(decoded["mimeType"], "audio/mp4");
        assert_eq!(decoded["urls"], json!([format!("http://fixture:8090/audio/{id}")]));

        let album = items.iter().find(|t| !t["album"].is_null()).unwrap();
        let cover = album["album"]["cover"].as_str().unwrap();
        let Answer::Image(image) = api.answer(&format!("/images/{cover}/640x640.jpg"), "", "resources.tidal.com") else { panic!("no image") };
        assert_eq!(image, b"JPEG");
        let song = searched.songs.iter().find(|s| api.ids.number(Kind::Song, &s.video_id) == album["id"].as_i64().unwrap()).unwrap();
        let asked = api.youtube.http.asked.lock().unwrap().iter().rev().find(|r| !r.url.contains("/youtubei/")).unwrap().url.clone();
        assert_eq!(asked, covers::url(song.thumbnail.as_deref().unwrap(), 640));
        let Answer::Image(again) = api.answer(&format!("/images/{cover}/640x640.jpg"), "", "resources.tidal.com") else { panic!("no image") };
        assert_eq!(again, b"JPEG", "kept: no answer was left to fetch it again");
    }

    #[test]
    fn song_details_start_the_album_without_requesting_audio() {
        let (send, receive) = std::sync::mpsc::channel();
        let mut http = Fake::routed(vec![]);
        http.notice = Some(send);
        let api = Api::new(YouTube::new(http), Some(Deezer::new(Fake::default())), Covers::new(),
            Ids::open(scratch("info-album")).unwrap(), HashSet::new());
        let song = yt::Song {
            video_id: "song".into(), title: "Contact".into(), duration: 381,
            album: Some(yt::AlbumLink { id: "MPREb_K8qWMWVqXGi".into(), name: "Random Access Memories".into() }),
            artists: vec![yt::ArtistLink { id: "UCdaft".into(), name: "Daft Punk".into() }],
            ..Default::default()
        };
        let track = api.track(&song, None);
        let info = ok(&api, "/info/", &format!("id={}", track.id));
        assert_eq!(info["data"]["title"], "Contact");
        let asked = receive.recv_timeout(Duration::from_secs(2)).expect("the album should already be loading");
        assert!(asked.contains("/browse?"));
        let album = ok(&api, "/album/", &format!("id={}", info["data"]["album"]["id"]));
        assert_eq!(album["data"]["title"], "Random Access Memories");
        assert_eq!(api.youtube.http.asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn search_looks_up_only_the_first_album_on_deezer() {
        let mut api = routed_api("search-deezer", Vec::new());
        // Deezer that never answers: each lookup is one request, and its None is kept.
        api.deezer = Some(Arc::new(Deezer::new(Fake::new(Vec::new()))));
        let items = ok(&api, "/search/", "al=daft")["data"]["albums"]["items"].clone();
        let asked = || api.deezer.as_ref().unwrap().http.asked.lock().unwrap().len();
        assert_eq!(asked(), 0, "not while the search is answered");
        api.after("/search/", "al=daft");
        assert_eq!(asked(), 1);
        for i in 0..2 {
            let item = &items[i];
            ok(&api, "/album/", &format!("id={}", item["id"]));
            assert_eq!(asked(), i + 1, "the first album is ready and the second loads on demand");
        }
    }

    #[test]
    fn albums_and_artists_of_a_search() {
        let mut api = routed_api("search-kinds", Vec::new());
        // Counts waited for, as COUNT_WAIT_MS asks.
        api.count_wait = Duration::from_secs(5);
        let albums = ok(&api, "/search/", "al=daft%20punk");
        assert_eq!(albums["data"]["albums"]["items"][0]["title"], "Random Access Memories");
        let album_page = YouTube::new(Fake::new(vec![(200, fixture("album"))])).album("x").unwrap();
        assert!(albums["data"]["albums"]["items"].as_array().unwrap().iter().all(|a| a["numberOfTracks"] == album_page.songs.len()), "counted from its page");
        let artists = ok(&api, "/search/", "a=daft%20punk");
        assert_eq!(artists["data"]["artists"]["items"][0]["name"], "Daft Punk");
        let playlists = &ok(&api, "/search/", "p=daft%20punk")["data"]["playlists"]["items"];
        let searched = api.youtube.search("daft punk").unwrap().playlists;
        assert_eq!(playlists.as_array().unwrap().len(), searched.len());
        assert!(!searched.is_empty(), "the fixture's search has playlists");
        for (listed, p) in playlists.as_array().unwrap().iter().zip(&searched) {
            assert_eq!(listed["title"], p.title.as_str());
            assert_eq!(listed["numberOfTracks"], 150, "counted from its header");
            let n: i64 = listed["uuid"].as_str().unwrap().parse().unwrap();
            assert_eq!(api.ids.youtube(Kind::Playlist, n).as_deref(), Some(p.id.as_str()));
        }
    }

    #[test]
    fn a_playlist_lists_its_songs() {
        let api = api("playlist", vec![(200, fixture("playlist")), (200, fixture("playlist_more"))]);
        let n = api.ids.number(Kind::Playlist, "VLOLAK5uy_lNVBcjNtiCwq-n95uoxJ-Gd4vsfMkyZNs");
        let v = ok(&api, "/playlist/", &format!("id={n}"));
        assert_eq!(ok(&api, "/playlist/", &format!("id={n}")), v);
        let items = v["items"].as_array().unwrap();
        assert_eq!(v["playlist"]["uuid"], n.to_string());
        assert_eq!(v["playlist"]["title"], "Top songs");
        assert_eq!(v["playlist"]["numberOfTracks"], items.len());
        assert!(!items.is_empty());
        assert_eq!(items[0]["type"], "track");
        assert_eq!(items[0]["item"]["title"], "Instant Crush (feat. Julian Casablancas)");
        assert_eq!(items[0]["item"]["album"]["title"], "Random Access Memories");
        let id = items[0]["item"]["id"].as_i64().unwrap();
        assert_eq!(ok(&api, "/info/", &format!("id={id}"))["data"], items[0]["item"], "its songs are known by number");
    }

    #[test]
    fn an_album_lists_its_tracks_on_it() {
        let api = api("album", vec![(200, fixture("album"))]);
        let n = api.ids.number(Kind::Album, "MPREb_K8qWMWVqXGi");
        let album = &ok(&api, "/album/", &format!("id={n}"))["data"];
        let items = album["items"].as_array().unwrap();
        assert_eq!(album["title"], "Random Access Memories");
        assert_eq!(album["id"], n);
        assert_eq!(album["numberOfTracks"], items.len());
        assert_eq!(album["releaseDate"], "2013");
        assert_eq!(items[0]["type"], "track");
        assert_eq!(items[0]["item"]["title"], "Give Life Back to Music");
        assert_eq!(items[0]["item"]["trackNumber"], 1);
        assert!(items.iter().all(|i| i["item"]["album"]["id"] == n));
    }

    #[test]
    fn an_artist_picture_does_not_open_the_video_catalog() {
        let api = api("artist-header", vec![(200, fixture("artist_channel"))]);
        let n = api.ids.number(Kind::Artist, "UCchannel");
        for _ in 0..2 {
            let artist = ok(&api, "/artist/", &format!("id={n}"));
            assert!(artist["cover"]["750"].is_string());
        }
        assert_eq!(api.youtube.http.asked.lock().unwrap().len(), 1);
    }

    #[test]
    fn opening_an_artist_uses_one_overview_and_no_top_song_lookup() {
        let api = api("artist-pair", vec![(200, fixture("artist"))]);
        let id = "UCRr1xG_2WIDs18a6cIiCxeA";
        let n = api.ids.number(Kind::Artist, id);
        let artist = ok(&api, "/artist/", &format!("id={n}"));
        let albums = ok(&api, "/artist/", &format!("f={n}&skip_tracks=true"));
        assert_eq!(artist["artist"]["name"], "Daft Punk");
        assert!(!albums["albums"]["items"].as_array().unwrap().is_empty());
        let asked = api.youtube.http.asked.lock().unwrap();
        assert_eq!(asked.iter().filter(|r| r.body.as_ref().is_some_and(|b| b.contains(&format!("\"{id}\"")))).count(), 1);
        assert!(asked.iter().all(|r| !r.url.contains("/music/get_queue")));
    }

    #[test]
    fn an_artist_and_its_albums() {
        let api = api("artist", vec![(200, fixture("artist"))]);
        let (page, _) = api.youtube.artist("UC_kRDKYrUlrbtrSiyu5Tflg").unwrap();
        let n = api.ids.number(Kind::Artist, &page.artist.id);
        let artist = ok(&api, "/artist/", &format!("id={n}"));
        assert_eq!(artist["artist"]["name"], page.artist.name.as_str());
        assert_eq!(artist["cover"]["750"], yt::thumbnail_url(page.artist.thumbnail.as_deref().unwrap(), 750));
        let albums = ok(&api, "/artist/", &format!("f={n}&skip_tracks=true"));
        let titles: Vec<&str> = albums["albums"]["items"].as_array().unwrap().iter().map(|a| a["title"].as_str().unwrap()).collect();
        assert_eq!(titles, page.albums.iter().map(|a| a.title.as_str()).collect::<Vec<_>>());
        assert!(!titles.is_empty());
    }

    #[test]
    fn playback_can_start_as_soon_as_the_movie_header_arrives() {
        let header = b"\0\0\0\x08ftyp\0\0\0\x10moov\0\0\0\x08mvex";
        let api = api("short-head", vec![(200, fixture("player")), (206, header.to_vec())]);
        let n = api.ids.number(Kind::Song, "x");
        let base = "https://lh3.googleusercontent.com/cover";
        api.thumbnails.lock().unwrap().insert(n, base.into());
        api.covers.keep(&covers::url(base, covers::LARGE), vec![0xff, 0xd8, 0xff]);
        let Answer::Audio { mut body, .. } = api.answer(&format!("/audio/{n}"), "", "fixture:8090") else { panic!("waiting for media") };
        let mut start = [0; 24];
        body.read_exact(&mut start).unwrap();
        assert_eq!(&start[12..], b"moov\0\0\0\x08mvex");
        assert!(u32::from_be_bytes(start[8..12].try_into().unwrap()) > 16);
    }

    #[test]
    fn playback_reuses_the_large_cover_and_sends_the_first_range() {
        let data = vec![7; 64 * 1024];
        let mut first = vec![0; data.len()];
        let api = api("warm", vec![(200, fixture("player")), (206, data)]);
        let n = api.ids.number(Kind::Song, "x");
        let base = "https://lh3.googleusercontent.com/cover";
        api.thumbnails.lock().unwrap().insert(n, base.into());
        api.covers.keep(&covers::url(base, covers::LARGE), vec![0xff, 0xd8, 0xff]);
        let Answer::Audio { mut body, .. } = api.answer(&format!("/audio/{n}"), "", "fixture:8090") else { panic!("no audio") };
        // This head has no MP4 boxes. Even when tagging fails, no byte needs a second fetch.
        body.read_exact(&mut first).unwrap();
        assert!(first.iter().all(|&b| b == 7));
        assert_eq!(api.youtube.http.asked.lock().unwrap().len(), 2);
    }

    /// YouTube refuses a URL it gave: the song is resolved once more.
    #[test]
    fn a_refused_url_is_resolved_again() {
        let api = api("refused", vec![(200, fixture("player")), (403, Vec::new()), (200, fixture("player")), (206, vec![7; 64 * 1024])]);
        let n = api.ids.number(Kind::Song, "x");
        let base = "https://lh3.googleusercontent.com/cover";
        api.thumbnails.lock().unwrap().insert(n, base.into());
        api.covers.keep(&covers::url(base, covers::LARGE), vec![0xff, 0xd8, 0xff]);
        let Answer::Audio { mut body, .. } = api.answer(&format!("/audio/{n}"), "", "fixture:8090") else { panic!("no audio") };
        let mut start = [0; 16];
        body.read_exact(&mut start).unwrap();
        assert_eq!(start, [7; 16]);
        assert_eq!(api.youtube.http.asked.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_stream_is_the_whole_aac_file() {
        let length = YouTube::new(Fake::new(vec![(200, fixture("player"))])).audio("x").unwrap().length;
        let split = 64 * 1024;
        let mut data = vec![7; split];
        data.resize(length as usize, 8);
        let api = routed_api("audio", vec![(200, fixture("player")), (206, data)]);
        let n = api.ids.number(Kind::Song, "hHZ4ej144rc");
        let Answer::Audio { length: told, mut body } = api.answer(&format!("/audio/{n}"), "", "fixture:8090") else { panic!("no audio") };
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        assert_eq!((told, bytes.len() as u64), (length, length));
        assert_eq!(&bytes[split - 1..=split], &[7, 8]);
        let Answer::Audio { length: again, mut body } = api.answer(&format!("/audio/{n}"), "", "fixture:8090") else { panic!("no replay") };
        let mut replay = Vec::new();
        body.read_to_end(&mut replay).unwrap();
        assert_eq!((again, replay), (told, bytes));
        let asked = api.youtube.http.asked.lock().unwrap();
        assert_eq!(asked.iter().find_map(|r| r.header("Range")), Some(format!("bytes=0-{}", length - 1).as_str()));
        assert!(asked[0].url.contains("/music/get_queue"), "the metadata response supplies the visitor before playback");
        assert!(asked[1].url.contains("/player"));
        assert_eq!(asked.len(), 3);
    }

    #[test]
    fn failures_answer_hifi_apis_statuses() {
        let api = api("failures", vec![(200, fixture("queue")), (200, fixture("unplayable"))]);
        let failing = api.ids.number(Kind::Song, "failing");
        let unplayable = api.ids.number(Kind::Song, "hHZ4ej144rc");
        let table = [
            ("/info/", "id=1".to_string(), 404),
            ("/album/", format!("id={failing}"), 404),
            ("/nowhere/", String::new(), 404),
            ("/track/", format!("id={failing}"), 502),
            (&*format!("/audio/{unplayable}"), String::new(), 403),
        ];
        for (path, query, status) in table {
            let (got, body) = json(api.answer(path, &query, "fixture:8090"));
            assert_eq!(got, status, "{path}?{query}: {body}");
            assert!(body["detail"].is_string());
        }
    }
}
