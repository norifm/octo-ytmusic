//! The Bridge API, which octo-fiesta's Bridge provider asks (`MUSIC_SERVICE=Bridge`, its
//! `docs/bridge-provider.md`): JSON over GET, YouTube's own ids, durations in seconds, covers served by
//! this server's `/images` route. Answered from the same lookups as the hifi-api routes beside it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use innertube_music as yt;
use serde::Serialize;
use serde_json::json;

use super::{downloadable, unhex, AlbumRef, Answer, Api, ArtistRef, PlaylistRef, Track, ARTIST_PX, GUESSED_FROM, SONGS_WAIT, VIDEO_RELEASE};
use crate::covers;
use crate::ids::Kind;
use crate::youtube::{key, run, Failure, Kept, KEEP};

/// The most of one kind a search page holds: a client asking for more gets this many.
const MOST: usize = 100;

/// How many next pages one request reads at most on top of what it needs, a page holding about 20.
const SPARE_PAGES: usize = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Want {
    pub count: usize,
    pub offset: usize,
}

impl Want {
    /// How many of the kind the page needs listed.
    fn end(self) -> usize {
        self.offset + self.count
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    pub query: String,
    pub songs: Want,
    pub albums: Want,
    pub artists: Want,
    pub playlists: Want,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    About,
    Search(Search),
    Song(String),
    Album(String),
    Artist(String),
    Playlist(String),
    Audio(String),
    Radio(String, usize),
    Similar(String, usize),
}

/// The Bridge route of `path`, None for one of the hifi-api routes (whose search names its kind instead
/// of a `q`).
pub fn route(path: &str, params: &HashMap<String, String>) -> Option<Route> {
    let number = |key: &str, default: usize| params.get(key).and_then(|v| v.parse().ok()).unwrap_or(default);
    let want = |kind: &str| Want { count: number(kind, 20).min(MOST), offset: number(&format!("{}Offset", &kind[..kind.len() - 1]), 0) };
    let segments: Vec<String> = path.trim_matches('/').split('/').map(decode).collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    Some(match segments.as_slice() {
        [""] => Route::About,
        ["search"] => Route::Search(Search {
            query: params.get("q")?.clone(),
            songs: want("songs"),
            albums: want("albums"),
            artists: want("artists"),
            playlists: want("playlists"),
        }),
        ["songs", id] => Route::Song(id.to_string()),
        ["songs", id, "audio"] => Route::Audio(id.to_string()),
        ["songs", id, "radio"] => Route::Radio(id.to_string(), number("count", 25).min(MOST)),
        ["albums", id] => Route::Album(id.to_string()),
        ["artists", id] => Route::Artist(id.to_string()),
        ["artists", id, "similar"] => Route::Similar(id.to_string(), number("count", 20).min(MOST)),
        ["playlists", id] => Route::Playlist(id.to_string()),
        _ => return None,
    })
}

fn decode(segment: &str) -> String {
    form_urlencoded::parse(format!("x={}", segment.replace('+', "%2B")).as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default()
}

#[derive(Debug, Serialize)]
struct Named {
    id: String,
    name: String,
}

#[derive(Debug, Serialize)]
struct AlbumLink {
    id: String,
    title: String,
}

#[derive(Debug, Serialize)]
struct Song {
    id: String,
    title: String,
    artists: Vec<Named>,
    #[serde(skip_serializing_if = "Option::is_none")]
    album: Option<AlbumLink>,
    #[serde(skip_serializing_if = "Option::is_none")]
    track: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    year: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cover: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    isrc: Option<String>,
    explicit: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Album {
    id: String,
    title: String,
    artists: Vec<Named>,
    #[serde(skip_serializing_if = "Option::is_none")]
    year: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cover: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    song_count: Option<usize>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    songs: Option<Vec<Song>>,
}

#[derive(Debug, Serialize)]
struct Artist {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    picture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    albums: Option<Vec<Album>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Playlist {
    id: String,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cover: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    song_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    songs: Option<Vec<Song>>,
}

/// One kind of a search's results as served so far, in order, each item once, and where YouTube goes on.
struct Listed<T> {
    items: Vec<T>,
    seen: HashSet<String>,
    next: Option<String>,
}

impl<T> Default for Listed<T> {
    fn default() -> Self {
        Listed { items: Vec::new(), seen: HashSet::new(), next: None }
    }
}

impl<T> Listed<T> {
    /// Appends those of `more` not listed yet.
    fn add(&mut self, more: impl IntoIterator<Item = T>, id: impl Fn(&T) -> &str) {
        for item in more {
            if self.seen.insert(id(&item).to_string()) {
                self.items.push(item);
            }
        }
    }

    fn page(&self, want: Want) -> &[T] {
        let from = want.offset.min(self.items.len());
        &self.items[from..want.end().min(self.items.len())]
    }
}

/// A search's results as its pages were served: a later page goes on from them, never repeating one.
#[derive(Default)]
struct Paged {
    songs: Listed<yt::Song>,
    albums: Listed<yt::Album>,
    artists: Listed<yt::Artist>,
    playlists: Listed<yt::Playlist>,
    /// Whether the search's first part (the first page) is listed.
    first: bool,
    /// Whether the whole search is listed: its first part can lack songs still being looked up.
    whole: bool,
}

impl Paged {
    fn add(&mut self, found: yt::SearchResults) {
        self.songs.add(found.songs.into_iter().filter(downloadable), |s| &s.video_id);
        self.albums.add(found.albums, |a| &a.id);
        self.artists.add(found.artists, |a| &a.id);
        self.playlists.add(found.playlists, |p| &p.id);
        self.songs.next = self.songs.next.take().or(found.more.songs);
        self.albums.next = self.albums.next.take().or(found.more.albums);
    }
}

/// What the Bridge routes keep: each search's pages as long as its results are kept, and a few
/// playlists, which octo-fiesta asks twice (the playlist, then its songs).
/// Each search's pages by its [`key`], and when its first page was asked.
type Searches = HashMap<String, (Instant, Arc<Mutex<Paged>>)>;

#[derive(Default)]
pub struct State {
    searches: Mutex<Searches>,
    playlists: Kept<String, Arc<String>, 4>,
}

impl State {
    fn paged(&self, query: &str) -> Arc<Mutex<Paged>> {
        let mut searches = self.searches.lock().unwrap();
        searches.retain(|_, (at, _)| at.elapsed() < KEEP);
        Arc::clone(&searches.entry(key(query)).or_insert_with(|| (Instant::now(), Arc::default())).1)
    }
}

/// A kind with continuations: its list, and how a page of the search gives more of it.
type Paging<T> = (fn(&mut Paged) -> &mut Listed<T>, fn(yt::SearchResults) -> (Vec<T>, Option<String>), fn(&T) -> &str);

impl<H: crate::youtube::Ranges + Send + Sync + 'static> Api<H>
where
    H::Error: std::fmt::Display,
{
    pub(super) fn bridge(&self, route: Route, host: &str) -> Result<Answer<'_>, Failure> {
        let ok = |v: serde_json::Value| Ok(Answer::Json(200, v.to_string()));
        match route {
            Route::About => ok(json!({ "name": "octo-ytmusic", "version": "1", "audio": { "contentType": "audio/mp4", "bitRate": 128 } })),
            Route::Search(search) => ok(self.bridge_search(&search, host)?),
            Route::Song(id) => ok(json!(self.bridge_song(&self.info(self.ids.number(Kind::Song, &id))?, host))),
            Route::Album(id) => {
                let (album, tracks) = self.album_items(self.ids.number(Kind::Album, &id))?;
                let songs = tracks.iter().map(|t| self.bridge_song(t, host)).collect();
                ok(json!(self.bridge_album(&album, Some(songs), host)))
            }
            Route::Artist(id) => {
                let (page, albums) = self.artist_albums(self.ids.number(Kind::Artist, &id))?;
                let albums = albums.iter().map(|a| self.bridge_album(a, None, host)).collect();
                let picture = page.artist.thumbnail.as_deref().map(|t| image(host, &super::hex(t), ARTIST_PX));
                ok(json!(Artist { id: page.artist.id.clone(), name: page.artist.name.clone(), picture, albums: Some(albums) }))
            }
            Route::Playlist(id) => {
                let body = self.bridge.playlists.get_or(&id, || {
                    let (playlist, tracks) = self.playlist_items(self.ids.number(Kind::Playlist, &id))?;
                    let songs = tracks.iter().map(|t| self.bridge_song(t, host)).collect();
                    Ok(Arc::new(json!(self.bridge_playlist(&playlist, Some(songs), host)).to_string()))
                })?;
                Ok(Answer::Json(200, (*body).clone()))
            }
            Route::Audio(id) => {
                if self.failing.contains(&id) {
                    return Err(Failure::Upstream(format!("{id} fails on purpose (FAIL_VIDEOS)")));
                }
                self.audio(self.ids.number(Kind::Song, &id))
            }
            Route::Radio(id, count) => {
                let songs: Vec<Song> = self.youtube.radio(&id)?.iter().filter(|s| downloadable(s)).take(count)
                    .map(|s| self.bridge_song(&self.track(s, None), host)).collect();
                ok(json!(songs))
            }
            Route::Similar(id, count) => {
                let (page, _) = self.youtube.artist(&id)?;
                let artists: Vec<Artist> = page.similar.iter().take(count).map(|a| self.bridge_artist(&self.search_artist(a), host)).collect();
                ok(json!(artists))
            }
        }
    }

    /// Prepares what a Bridge search will likely be asked next: one completion of the query being typed,
    /// and the leading album's credits.
    pub(super) fn bridge_after(&self, search: &Search) {
        if search.query.starts_with(super::PREVIEW) {
            return;
        }
        if let (Some(deezer), true) = (&self.deezer, search.albums.count > 0 && search.albums.offset == 0) {
            if let Some(album) = self.youtube.search_first(&search.query).ok().and_then(|f| f.albums.into_iter().next()) {
                deezer.list_album(&album);
                let _ = Self::album(&self.youtube, deezer, &album.id, None);
            }
        }
        if search.songs.count > 0 && search.songs.offset == 0 && search.query.chars().count() >= GUESSED_FROM {
            self.youtube.guess(&search.query);
        }
    }

    /// A page of a search: the request opening it as fast as the hifi-api routes answer it (one page of
    /// YouTube's of each kind, asked side by side), a later one going on from what was served with
    /// YouTube's next pages, read only then. octo-fiesta's list of providers asks each from the start for
    /// as many as its page reaches, so a later request at offset 0 reads on too. A page is short only
    /// when YouTube has no more: an opening request asking for more than YouTube's first page holds
    /// reads on as well, which a client asking a page of YouTube's size never waits for.
    fn bridge_search(&self, search: &Search, host: &str) -> Result<serde_json::Value, Failure> {
        let kinds = [search.songs, search.albums, search.artists, search.playlists];
        if let Some(q) = search.query.strip_prefix(super::PREVIEW) {
            let found = if kinds.iter().any(|w| w.offset > 0) { yt::SearchResults::default() } else { self.youtube.preview(q) };
            self.covers.warm_rows(found.songs.iter().filter_map(|s| s.thumbnail.as_deref()), 3);
            return Ok(self.bridge_results(search, &found.songs, &found.albums, &found.artists, &found.playlists, host));
        }
        let q = search.query.as_str();
        let paged = self.bridge.paged(q);
        let mut p = paged.lock().unwrap();
        // The request that opens a search is answered with its first page alone, as fast as without paging.
        let opening = !p.first && !kinds.iter().any(|w| w.count > 0 && w.offset > 0);
        if opening {
            let first = self.search_first(q)?;
            let found = if search.songs.count > 0 { self.youtube.search_songs(q, first, SONGS_WAIT) } else { first };
            p.add(found);
            p.first = true;
            self.read_kinds(&mut p, search)?;
        } else {
            // Any later one asking past what is listed goes on: the whole search, then YouTube's next pages.
            let short = [
                search.songs.end() > p.songs.items.len(),
                search.albums.end() > p.albums.items.len(),
                search.artists.end() > p.artists.items.len(),
                search.playlists.end() > p.playlists.items.len(),
            ];
            if kinds.iter().zip(short).any(|(w, short)| short && w.count > 0) && !p.whole {
                p.add(self.youtube.search(q)?);
                p.whole = true;
                p.first = true;
            }
            self.read_kinds(&mut p, search)?;
        }
        let first_albums = search.albums.offset == 0;
        let mut v = self.bridge_results(search, p.songs.page(search.songs), &[], p.artists.page(search.artists), &[], host);
        // The first page's albums and playlists are counted (opened ahead), as the hifi-api routes count them.
        let page = p.albums.page(search.albums);
        let albums: Vec<AlbumRef> = if first_albums { self.counted_albums(page) } else { page.iter().map(|a| self.album_ref(a, self.known_count(&a.id))).collect() };
        v["albums"] = json!(albums.iter().map(|a| self.bridge_album(a, None, host)).collect::<Vec<_>>());
        let page = p.playlists.page(search.playlists);
        let playlists = if search.playlists.offset == 0 { self.headed_playlists(page) } else { page.to_vec() };
        v["playlists"] = json!(playlists.iter().map(|pl| self.bridge_playlist(&self.playlist_ref(pl, None), None, host)).collect::<Vec<_>>());
        Ok(v)
    }

    /// Reads on the kinds with next pages (songs and albums) until the pages `search` asks are listed.
    fn read_kinds(&self, p: &mut Paged, search: &Search) -> Result<(), Failure> {
        let songs: Paging<yt::Song> = (|p| &mut p.songs, |f| (f.songs.into_iter().filter(downloadable).collect(), f.more.songs), |s| &s.video_id);
        let albums: Paging<yt::Album> = (|p| &mut p.albums, |f| (f.albums, f.more.albums), |a| &a.id);
        if search.songs.count > 0 {
            self.read_on(p, search.songs, songs)?;
        }
        if search.albums.count > 0 {
            self.read_on(p, search.albums, albums)?;
        }
        Ok(())
    }

    /// Reads YouTube's next pages of a kind until the page `want` is listed or YouTube has no more.
    fn read_on<T>(&self, p: &mut Paged, want: Want, (list, take, id): Paging<T>) -> Result<(), Failure> {
        let mut pages = SPARE_PAGES + want.end().saturating_sub(list(p).items.len()) / 20;
        while list(p).items.len() < want.end() && pages > 0 {
            let Some(token) = list(p).next.take() else { break };
            pages -= 1;
            match run(self.youtube.tube.search_more(&self.youtube.http, &token)) {
                Ok(found) => {
                    let (more, next) = take(found);
                    let listed = list(p);
                    listed.add(more, id);
                    listed.next = next;
                }
                Err(e) => {
                    // Asked again by the next request
                    list(p).next = Some(token);
                    return Err(e.into());
                }
            }
        }
        Ok(())
    }

    /// The songs of an album page opened already; none when it is not.
    fn known_count(&self, id: &str) -> usize {
        self.youtube.albums.settled_with(&id.to_string(), |p| p.songs.iter().filter(|s| downloadable(s)).count()).flatten().unwrap_or(0)
    }

    fn bridge_results(&self, search: &Search, songs: &[yt::Song], albums: &[yt::Album], artists: &[yt::Artist], playlists: &[yt::Playlist], host: &str) -> serde_json::Value {
        let take = |w: Want| w.count;
        let songs: Vec<Song> = songs.iter().filter(|s| downloadable(s)).take(take(search.songs)).map(|s| self.bridge_song(&self.track(s, None), host)).collect();
        let albums: Vec<Album> = albums.iter().take(take(search.albums)).map(|a| self.bridge_album(&self.album_ref(a, 0), None, host)).collect();
        let artists: Vec<Artist> = artists.iter().take(take(search.artists)).map(|a| self.bridge_artist(&self.search_artist(a), host)).collect();
        let playlists: Vec<Playlist> = playlists.iter().take(take(search.playlists)).map(|p| self.bridge_playlist(&self.playlist_ref(p, None), None, host)).collect();
        json!({ "songs": songs, "albums": albums, "artists": artists, "playlists": playlists })
    }

    fn named(&self, a: &ArtistRef) -> Option<Named> {
        Some(Named { id: self.ids.youtube(Kind::Artist, a.id)?, name: a.name.clone() })
    }

    fn bridge_song(&self, t: &Track, host: &str) -> Song {
        let album = t.album.as_ref();
        Song {
            id: self.ids.youtube(Kind::Song, t.id).unwrap_or_default(),
            title: t.title.clone(),
            artists: t.artists.iter().filter_map(|a| self.named(a)).collect(),
            album: album.and_then(|a| Some(AlbumLink { id: self.ids.youtube(Kind::Album, a.id)?, title: a.title.clone() })),
            track: (t.track_number > 0).then_some(t.track_number),
            disc: (t.volume_number > 0).then_some(t.volume_number),
            duration: (t.duration > 0).then_some(t.duration),
            year: album.and_then(|a| year(a.release_date.as_deref())),
            cover: album.and_then(|a| a.cover.as_deref()).map(|c| image(host, c, covers::LARGE)),
            isrc: t.isrc.clone(),
            explicit: t.explicit,
        }
    }

    fn bridge_album(&self, a: &AlbumRef, songs: Option<Vec<Song>>, host: &str) -> Album {
        Album {
            id: self.ids.youtube(Kind::Album, a.id).unwrap_or_default(),
            title: a.title.clone(),
            artists: a.artists.iter().filter_map(|a| self.named(a)).collect(),
            year: year(a.release_date.as_deref()),
            cover: a.cover.as_deref().map(|c| image(host, c, covers::LARGE)),
            song_count: songs.as_ref().map(Vec::len).or((a.number_of_tracks > 0).then_some(a.number_of_tracks)),
            kind: match a.kind.as_deref() {
                Some("ALBUM") => Some("album"),
                Some("EP") => Some("ep"),
                // A video's own release is one song
                Some("SINGLE" | VIDEO_RELEASE) => Some("single"),
                _ => None,
            },
            songs,
        }
    }

    fn bridge_artist(&self, a: &ArtistRef, host: &str) -> Artist {
        Artist {
            id: self.ids.youtube(Kind::Artist, a.id).unwrap_or_default(),
            name: a.name.clone(),
            picture: a.picture.as_deref().map(|p| image(host, p, ARTIST_PX)),
            albums: None,
        }
    }

    fn bridge_playlist(&self, p: &PlaylistRef, songs: Option<Vec<Song>>, host: &str) -> Playlist {
        Playlist {
            id: p.uuid.parse().ok().and_then(|n| self.ids.youtube(Kind::Playlist, n)).unwrap_or_default(),
            title: p.title.clone(),
            owner: p.creator.name.clone(),
            cover: p.square_image.as_deref().map(|c| image(host, c, covers::LARGE)),
            song_count: songs.as_ref().map(Vec::len).or((p.number_of_tracks > 0).then_some(p.number_of_tracks)),
            songs,
        }
    }
}

/// A cover id (a thumbnail URL in hex, see [`super::hex`]) as an image this server serves: square,
/// `px` wide.
fn image(host: &str, cover: &str, px: u32) -> String {
    debug_assert!(unhex(cover).is_some());
    format!("http://{host}/images/{cover}/{px}x{px}.jpg")
}

/// The year of a release date (`2013` or `2013-05-17`).
fn year(date: Option<&str>) -> Option<u32> {
    date?.get(..4)?.parse().ok().filter(|&y| y > 0)
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use serde_json::Value;

    use super::super::tests::{api, json, ok, routed_api};
    use super::*;
    use crate::youtube::tests::fixture;
    use crate::youtube::YouTube;

    const SHELF: &str = "/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/1/musicShelfRenderer";

    /// The fixture `name` (a filtered search's page, or a next page at `/continuationContents/...`) going on
    /// to the page `next`.
    fn going_on(name: &str, at: &str, next: &str) -> Vec<u8> {
        let mut v: Value = serde_json::from_slice(&fixture(name)).unwrap();
        v.pointer_mut(at).unwrap()["continuations"] = json!([{ "nextContinuationData": { "continuation": next } }]);
        v.to_string().into_bytes()
    }

    /// An API whose "daft punk" search has two more pages of songs and one more of albums.
    fn paging_api(name: &str) -> Api<crate::youtube::tests::Fake> {
        let api = routed_api(name, Vec::new());
        let more = "/continuationContents/musicShelfContinuation";
        api.youtube.http.pages.lock().unwrap().extend([
            ("search songs".to_string(), going_on("search_songs", SHELF, "songs-2")),
            ("search albums".to_string(), going_on("search_albums", SHELF, "albums-2")),
            ("songs-2".to_string(), going_on("search_songs_more", more, "songs-3")),
            // The third page repeats the second: nothing new, and no page after it
            ("songs-3".to_string(), fixture("search_songs_more")),
            ("albums-2".to_string(), fixture("search_albums_more")),
        ]);
        api
    }

    fn continuations(api: &Api<crate::youtube::tests::Fake>) -> Vec<String> {
        api.youtube.http.asked.lock().unwrap().iter().filter_map(|r| r.body.as_deref())
            .filter_map(|b| serde_json::from_str::<Value>(b).ok()?["continuation"].as_str().map(String::from)).collect()
    }

    fn ids(v: &Value) -> Vec<String> {
        v.as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn routes() {
        let params = |q: &str| form_urlencoded::parse(q.as_bytes()).into_owned().collect::<HashMap<String, String>>();
        let search = route("/search", &params("q=daft+punk&songs=5&songOffset=10&albums=0&artistOffset=3&playlists=500")).unwrap();
        assert_eq!(search, Route::Search(Search {
            query: "daft punk".into(),
            songs: Want { count: 5, offset: 10 },
            albums: Want { count: 0, offset: 0 },
            artists: Want { count: 20, offset: 3 },
            playlists: Want { count: MOST, offset: 0 },
        }));
        assert_eq!(route("/", &params("")), Some(Route::About));
        assert_eq!(route("/songs/abc_-1/audio", &params("")), Some(Route::Audio("abc_-1".into())));
        assert_eq!(route("/albums/video%3Aabc", &params("")), Some(Route::Album("video:abc".into())));
        assert_eq!(route("/songs/x/radio", &params("count=7")), Some(Route::Radio("x".into(), 7)));
        assert_eq!(route("/artists/UCx/similar", &params("")), Some(Route::Similar("UCx".into(), 20)));
        assert_eq!(route("/search", &params("s=daft")), None, "the hifi-api search");
        assert_eq!(route("/songs", &params("")), None);
    }

    #[test]
    fn about_names_the_audio_format() {
        let v = ok(&api("bridge-about", Vec::new()), "/", "");
        assert_eq!(v["version"], "1");
        assert_eq!(v["audio"]["contentType"], "audio/mp4");
    }

    /// The first page is the hifi-api routes' search, one page of each kind: no next page is read for a
    /// page within it. One asking for more than it holds reads on, as a short page is the last.
    #[test]
    fn a_first_page_reads_on_only_past_youtubes_first() {
        let api = paging_api("bridge-first");
        let v = ok(&api, "/search", "q=daft%20punk&songs=1&albums=3&artists=2&playlists=1");
        assert_eq!(v["songs"].as_array().unwrap().len(), 1);
        assert_eq!(v["albums"].as_array().unwrap().len(), 3);
        assert_eq!(v["artists"].as_array().unwrap().len(), 2);
        assert_eq!(v["playlists"].as_array().unwrap().len(), 1);
        assert_eq!(continuations(&api), Vec::<String>::new());
        let song = &v["songs"][0];
        assert!(song["id"].as_str().is_some_and(|id| !id.is_empty()) && song["title"].is_string());
        assert!(song["artists"][0]["id"].is_string());
        assert!(song["cover"].as_str().unwrap().starts_with("http://fixture:8090/images/"));
        assert_eq!(v["albums"][0]["title"], "Random Access Memories");
        assert!(v["artists"][0]["picture"].as_str().unwrap().ends_with("/750x750.jpg"));
        let first = api.youtube.search("daft punk").unwrap().songs.iter().filter(|s| downloadable(s)).count();
        let again = ok(&api, "/search", "q=daft%20punk&songs=100&albums=0&artists=0&playlists=0");
        assert!(again["songs"].as_array().unwrap().len() > first);
        assert_eq!(continuations(&api), ["songs-2", "songs-3"]);

        // A search opened asking for more than its first page holds reads on at once.
        let api = paging_api("bridge-first-more");
        let opened = ok(&api, "/search", "q=daft%20punk&songs=100&albums=0&artists=0&playlists=0");
        assert!(opened["songs"].as_array().unwrap().len() > first);
        assert_eq!(continuations(&api), ["songs-2", "songs-3"]);
    }

    /// Later pages go on from what was served, YouTube's next pages read only for them; nothing repeats,
    /// and a page past the last is empty.
    #[test]
    fn later_pages_go_on_without_repeating_and_end() {
        let api = paging_api("bridge-paging");
        // Within what one of YouTube's pages holds in the fixtures: a first page reads no next one.
        let size = |kind: &str| if kind == "songs" { 5 } else { 3 };
        let page = |kind: &str, offset: usize| {
            let others = ["songs", "albums", "artists", "playlists"].iter().filter(|k| **k != kind).map(|k| format!("&{k}=0")).collect::<String>();
            ids(&ok(&api, "/search", &format!("q=Daft+Punk&{kind}={}&{}Offset={offset}{others}", size(kind), &kind[..kind.len() - 1]))[kind])
        };
        let all = |kind: &str| {
            let mut listed = Vec::new();
            for offset in (0..200).step_by(size(kind)) {
                let got = page(kind, offset);
                assert!(got.len() <= size(kind));
                listed.extend(got.iter().cloned());
                if got.len() < size(kind) {
                    break;
                }
            }
            let unique: HashSet<&String> = listed.iter().collect();
            assert_eq!(unique.len(), listed.len(), "no {kind} twice: {listed:?}");
            listed
        };
        assert_eq!(page("songs", 0).len(), size("songs"));
        assert_eq!(continuations(&api), Vec::<String>::new(), "the first page reads none");
        let songs = all("songs");
        let more = YouTube::new(crate::youtube::tests::Fake::new(vec![(200, fixture("search_songs_more"))]));
        let second = run(more.tube.search_more(&more.http, "x")).unwrap().songs;
        assert!(!second.is_empty() && second.iter().all(|s| songs.contains(&s.video_id)), "the next page's songs follow");
        assert_eq!(continuations(&api), ["songs-2", "songs-3"], "each next page once, none past the last");
        assert!(page("songs", 500).is_empty());

        let first = api.youtube.search("daft punk").unwrap().albums.len();
        let albums = all("albums");
        assert!(albums.len() > first, "the albums' next page read: {} of {first}", albums.len());
        assert_eq!(continuations(&api), ["songs-2", "songs-3", "albums-2"]);
    }

    /// A first search asked for a later page lists the whole search, then reads on.
    #[test]
    fn a_later_page_asked_first_starts_from_the_whole_search() {
        let api = paging_api("bridge-later-first");
        let whole = api.youtube.search("daft punk").unwrap().songs.iter().filter(|s| downloadable(s)).count();
        let v = ok(&api, "/search", &format!("q=daft+punk&songs=5&songOffset={whole}&albums=0&artists=0&playlists=0"));
        // The fixture's next page adds two songs, its last page none
        assert_eq!(v["songs"].as_array().unwrap().len(), 2);
        assert_eq!(continuations(&api), ["songs-2", "songs-3"]);
    }

    #[test]
    fn a_preview_has_no_later_page() {
        let api = routed_api("bridge-preview", Vec::new());
        let v = ok(&api, "/search", "q=nori-preview%3Adaft+punk&songs=5&songOffset=5");
        assert!(v["songs"].as_array().unwrap().is_empty());
        assert_eq!(api.youtube.http.asked.lock().unwrap().len(), 0);
    }

    #[test]
    fn an_album_with_its_songs() {
        let api = api("bridge-album", vec![(200, fixture("album"))]);
        let v = ok(&api, "/albums/MPREb_K8qWMWVqXGi", "");
        assert_eq!(v["id"], "MPREb_K8qWMWVqXGi");
        assert_eq!(v["title"], "Random Access Memories");
        assert_eq!(v["year"], 2013);
        assert_eq!(v["type"], "album");
        let songs = v["songs"].as_array().unwrap();
        assert_eq!(v["songCount"], songs.len());
        assert_eq!(songs[0]["title"], "Give Life Back to Music");
        assert_eq!(songs[0]["track"], 1);
        assert!(songs.iter().all(|s| s["album"]["id"] == "MPREb_K8qWMWVqXGi" && s["duration"].as_u64() > Some(0)));
        // Its songs are known by their ids
        let id = songs[0]["id"].as_str().unwrap();
        assert_eq!(ok(&api, &format!("/songs/{id}"), "")["title"], "Give Life Back to Music");
    }

    #[test]
    fn an_artist_with_its_albums() {
        let api = api("bridge-artist", vec![(200, fixture("artist"))]);
        let v = ok(&api, "/artists/UC_kRDKYrUlrbtrSiyu5Tflg", "");
        let (page, _) = api.youtube.artist("UC_kRDKYrUlrbtrSiyu5Tflg").unwrap();
        assert_eq!(v["name"], page.artist.name.as_str());
        let titles: Vec<&str> = v["albums"].as_array().unwrap().iter().map(|a| a["title"].as_str().unwrap()).collect();
        assert_eq!(titles, page.albums.iter().map(|a| a.title.as_str()).collect::<Vec<_>>());
        let similar = ok(&api, "/artists/UC_kRDKYrUlrbtrSiyu5Tflg/similar", "count=2");
        assert_eq!(similar.as_array().unwrap().len(), page.similar.len().min(2));
    }

    #[test]
    fn a_playlist_with_its_songs() {
        let api = api("bridge-playlist", vec![(200, fixture("playlist")), (200, fixture("playlist_more"))]);
        let id = "VLOLAK5uy_lNVBcjNtiCwq-n95uoxJ-Gd4vsfMkyZNs";
        let v = ok(&api, &format!("/playlists/{id}"), "");
        assert_eq!(ok(&api, &format!("/playlists/{id}"), ""), v, "kept for the second ask");
        assert_eq!(v["id"], id);
        assert_eq!(v["title"], "Top songs");
        assert_eq!(v["songCount"], v["songs"].as_array().unwrap().len());
        assert_eq!(v["songs"][0]["title"], "Instant Crush (feat. Julian Casablancas)");
    }

    #[test]
    fn an_unknown_route_is_404() {
        let api = api("bridge-404", Vec::new());
        assert_eq!(json(api.answer("/nothing/here", "", "fixture:8090")).0, 404);
    }

    #[test]
    fn audio_is_the_whole_file_with_its_length() {
        let length = YouTube::new(crate::youtube::tests::Fake::new(vec![(200, fixture("player"))])).audio("x").unwrap().length;
        let mut data = vec![7; 64 * 1024];
        data.resize(length as usize, 8);
        let api = routed_api("bridge-audio", vec![(200, fixture("player")), (206, data)]);
        let Answer::Audio { length: told, mut body } = api.answer("/songs/hHZ4ej144rc/audio", "", "fixture:8090") else { panic!("no audio") };
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        assert_eq!((told, bytes.len() as u64), (length, length));
    }
}
