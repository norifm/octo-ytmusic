//! The API of a SquidWTF Tidal instance (a hifi-api server), as octo-fiesta's SquidWTF provider asks it
//! (`Services/SquidWTF/SquidWTFMetadataService.cs`, `SquidWTFDownloadService.cs`) and reads it
//! (`Models/SquidWTF/TidalApiResponses.cs`), answered from YouTube Music.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use base64::Engine;
use innertube_music as yt;
use serde::Serialize;
use serde_json::json;

use crate::ids::{Ids, Kind};
use crate::youtube::{Failure, Parts, YouTube};

/// octo-fiesta announces a song whose quality is lossy as AAC (`TidalQuality.ExpectedFormat`).
const AUDIO_QUALITY: &str = "HIGH";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    SearchSongs(String),
    SearchAlbums(String),
    SearchArtists(String),
    SearchPlaylists,
    Info(i64),
    Track(i64),
    Album(i64),
    Artist(i64),
    ArtistAlbums(i64),
    Audio(i64),
    /// A cover at `resources.tidal.com/images/<cover>/<px>x<px>.jpg`, for a test that sends that host here.
    Image { cover: String, px: u32 },
}

fn route(path: &str, query: &str) -> Option<Route> {
    let params: HashMap<String, String> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let text = |key: &str| params.get(key).cloned();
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
        "/search" => text("s").map(Route::SearchSongs)
            .or_else(|| text("al").map(Route::SearchAlbums))
            .or_else(|| text("a").map(Route::SearchArtists))
            .or_else(|| text("p").map(|_| Route::SearchPlaylists)),
        "/info" => number("id").map(Route::Info),
        "/track" => number("id").map(Route::Track),
        "/album" => number("id").map(Route::Album),
        "/artist" => number("id").map(Route::Artist).or_else(|| number("f").map(Route::ArtistAlbums)),
        _ => None,
    }
}

/// What a request is answered with.
pub enum Answer<'a, H> {
    Json(u16, String),
    Redirect(String),
    Audio { length: u64, body: Parts<'a, H> },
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
    artist: Option<ArtistRef>,
    artists: Vec<ArtistRef>,
    album: Option<AlbumRef>,
}

pub struct Api<H> {
    youtube: YouTube<H>,
    ids: Ids,
    /// Songs whose stream is refused, to try a provider failure.
    failing: HashSet<String>,
    /// Each song as last listed, for `/info`.
    listed: Mutex<HashMap<i64, Track>>,
}

impl<H: yt::Http + Sync> Api<H>
where
    H::Error: std::fmt::Display,
{
    pub fn new(youtube: YouTube<H>, ids: Ids, failing: HashSet<String>) -> Self {
        Api { youtube, ids, failing, listed: Mutex::new(HashMap::new()) }
    }

    /// The answer to `path?query`; `host` is the address octo-fiesta reached this server at.
    pub fn answer(&self, path: &str, query: &str, host: &str) -> Answer<'_, H> {
        let Some(route) = route(path, query) else {
            return failure(Failure::NotFound(format!("no route {path}")));
        };
        match self.routed(route, host) {
            Ok(answer) => answer,
            Err(e) => failure(e),
        }
    }

    fn routed(&self, route: Route, host: &str) -> Result<Answer<'_, H>, Failure> {
        let data = |v: serde_json::Value| Ok(Answer::Json(200, json!({ "version": "2.0", "data": v }).to_string()));
        match route {
            Route::SearchSongs(q) => {
                let songs: Vec<Track> = self.youtube.search(&q)?.songs.iter().map(|s| self.track(s, None)).collect();
                data(json!(listing(songs)))
            }
            Route::SearchAlbums(q) => {
                let albums: Vec<AlbumRef> = self.youtube.search(&q)?.albums.iter().map(|a| self.album_ref(a, 0)).collect();
                data(json!({ "albums": listing(albums) }))
            }
            Route::SearchArtists(q) => {
                let artists: Vec<ArtistRef> = self.youtube.search(&q)?.artists.iter().map(|a| self.artist_ref(&a.id, &a.name, a.thumbnail.as_deref())).collect();
                data(json!({ "artists": listing(artists) }))
            }
            Route::SearchPlaylists => data(json!({ "playlists": listing(Vec::<()>::new()) })),
            Route::Info(n) => {
                let known = self.listed.lock().unwrap().get(&n).cloned();
                let track = match known {
                    Some(t) => t,
                    None => self.track(&self.youtube.song(&self.youtube_id(Kind::Song, n)?)?, None),
                };
                data(json!(track))
            }
            Route::Track(n) => {
                let video = self.youtube_id(Kind::Song, n)?;
                if self.failing.contains(&video) {
                    return Err(Failure::Upstream(format!("{video} fails on purpose (FAIL_VIDEOS)")));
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
                let page = self.youtube.album(&self.youtube_id(Kind::Album, n)?)?;
                let album = self.album_ref(&page.album, page.songs.len());
                let items: Vec<_> = page.songs.iter().map(|s| json!({ "type": "track", "item": self.track(s, Some(&album)) })).collect();
                let mut v = json!(album);
                v["items"] = json!(items);
                data(v)
            }
            Route::Artist(n) => {
                let page = self.youtube.artist(&self.youtube_id(Kind::Artist, n)?)?;
                let a = &page.artist;
                let cover = a.thumbnail.as_deref().map(|t| json!({ "id": n, "name": a.name, "750": yt::thumbnail_url(t, 750) }));
                Ok(Answer::Json(200, json!({ "version": "2.0", "artist": self.artist_ref(&a.id, &a.name, a.thumbnail.as_deref()), "cover": cover }).to_string()))
            }
            Route::ArtistAlbums(n) => {
                let page = self.youtube.artist(&self.youtube_id(Kind::Artist, n)?)?;
                let albums: Vec<AlbumRef> = page.albums.iter().map(|a| self.album_ref(a, 0)).collect();
                Ok(Answer::Json(200, json!({ "version": "2.0", "albums": listing(albums) }).to_string()))
            }
            Route::Audio(n) => {
                let video = self.youtube_id(Kind::Song, n)?;
                let audio = self.youtube.audio(&video)?;
                Ok(Answer::Audio { length: audio.length, body: self.youtube.read(audio) })
            }
            Route::Image { cover, px } => {
                let base = unhex(&cover).ok_or_else(|| Failure::NotFound(format!("no cover {cover}")))?;
                Ok(Answer::Redirect(yt::thumbnail_url(&base, px)))
            }
        }
    }

    fn youtube_id(&self, kind: Kind, number: i64) -> Result<String, Failure> {
        self.ids.youtube(kind, number).ok_or_else(|| Failure::NotFound(format!("no {kind:?} {number}")))
    }

    fn artist_ref(&self, id: &str, name: &str, thumbnail: Option<&str>) -> ArtistRef {
        ArtistRef { id: self.ids.number(Kind::Artist, id), name: name.to_string(), picture: thumbnail.map(hex) }
    }

    fn artists(&self, links: &[yt::ArtistLink]) -> Vec<ArtistRef> {
        links.iter().map(|a| self.artist_ref(&a.id, &a.name, None)).collect()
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
            artist: artists.first().cloned(),
            artists,
        }
    }

    /// Song `s` as a track, on `album` when it was listed on its page; remembered for `/info`.
    fn track(&self, s: &yt::Song, album: Option<&AlbumRef>) -> Track {
        let artists = self.artists(&s.artists);
        let album = album.cloned().or_else(|| {
            s.album.as_ref().map(|link| AlbumRef {
                id: self.ids.number(Kind::Album, &link.id),
                title: link.name.clone(),
                cover: s.thumbnail.as_deref().map(hex),
                number_of_tracks: 0,
                release_date: (s.year > 0).then(|| s.year.to_string()),
                kind: None,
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
            artist: artists.first().cloned(),
            artists,
            album,
        };
        self.listed.lock().unwrap().insert(track.id, track.clone());
        track
    }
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
    url.bytes().map(|b| format!("{b:02x}")).collect()
}

fn unhex(cover: &str) -> Option<String> {
    let bytes: Option<Vec<u8>> = (0..cover.len()).step_by(2).map(|i| u8::from_str_radix(cover.get(i..i + 2)?, 16).ok()).collect();
    String::from_utf8(bytes?).ok()
}

/// The status hifi-api answers for `e`, with its `detail` body. octo-fiesta takes a 404 as the
/// answer and any other error as a broken instance.
fn failure<'a, H>(e: Failure) -> Answer<'a, H> {
    let (status, detail) = match e {
        Failure::NotFound(d) => (404, d),
        Failure::Refused(d) => (403, d),
        Failure::Upstream(d) => (502, d),
    };
    Answer::Json(status, json!({ "detail": detail }).to_string())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use serde_json::Value;

    use super::*;
    use crate::ids::tests::scratch;
    use crate::youtube::tests::{fixture, Fake};

    fn api(name: &str, answers: Vec<(u16, Vec<u8>)>) -> Api<Fake> {
        Api::new(YouTube::new(Fake::new(answers)), Ids::open(scratch(name)).unwrap(), HashSet::from(["failing".to_string()]))
    }

    fn json<H>(answer: Answer<'_, H>) -> (u16, Value) {
        match answer {
            Answer::Json(status, body) => (status, serde_json::from_str(&body).unwrap()),
            _ => panic!("not JSON"),
        }
    }

    fn ok<H: yt::Http + Sync>(api: &Api<H>, path: &str, query: &str) -> Value
    where
        H::Error: std::fmt::Display,
    {
        let (status, v) = json(api.answer(path, query, "fixture:8090"));
        assert_eq!(status, 200, "{path}?{query}: {v}");
        v
    }

    fn search() -> Vec<(u16, Vec<u8>)> {
        ["search_all", "search_songs", "search_albums", "search_artists", "queue"].map(|f| (200, fixture(f))).to_vec()
    }

    #[test]
    fn routes() {
        let table = [
            ("/search/", "s=daft%20punk", Some(Route::SearchSongs("daft punk".into()))),
            ("/search/", "al=a+b", Some(Route::SearchAlbums("a b".into()))),
            ("/search/", "a=x", Some(Route::SearchArtists("x".into()))),
            ("/search/", "p=x", Some(Route::SearchPlaylists)),
            ("/info/", "id=-7", Some(Route::Info(-7))),
            ("/track/", "id=7&quality=LOSSLESS", Some(Route::Track(7))),
            ("/album/", "id=7", Some(Route::Album(7))),
            ("/artist/", "id=7", Some(Route::Artist(7))),
            ("/artist/", "f=7&skip_tracks=true", Some(Route::ArtistAlbums(7))),
            ("/audio/7", "", Some(Route::Audio(7))),
            ("/images/6869/640x640.jpg", "", Some(Route::Image { cover: "6869".into(), px: 640 })),
            ("/info/", "id=song", None),
            ("/search/", "", None),
            ("/playlist/", "id=x", None),
        ];
        for (path, query, want) in table {
            assert_eq!(route(path, query), want, "{path}?{query}");
        }
    }

    /// A searched song's details, its stream, its album's cover: each by the numbers the search gave.
    #[test]
    fn a_searched_song_is_found_again_by_its_number() {
        let api = api("search", search());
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
        let Answer::Redirect(to) = api.answer(&format!("/images/{cover}/640x640.jpg"), "", "fixture:8090") else { panic!("no redirect") };
        let song = searched.songs.iter().find(|s| api.ids.number(Kind::Song, &s.video_id) == album["id"].as_i64().unwrap()).unwrap();
        assert_eq!(to, yt::thumbnail_url(song.thumbnail.as_deref().unwrap(), 640));
    }

    #[test]
    fn albums_and_artists_of_a_search() {
        let api = api("search-kinds", search());
        let albums = ok(&api, "/search/", "al=daft%20punk");
        assert_eq!(albums["data"]["albums"]["items"][0]["title"], "Random Access Memories");
        let artists = ok(&api, "/search/", "a=daft%20punk");
        assert_eq!(artists["data"]["artists"]["items"][0]["name"], "Daft Punk");
        assert_eq!(ok(&api, "/search/", "p=daft%20punk")["data"]["playlists"]["items"], json!([]));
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
    fn an_artist_and_its_albums() {
        let api = api("artist", vec![(200, fixture("artist"))]);
        let page = api.youtube.artist("UC_kRDKYrUlrbtrSiyu5Tflg").unwrap();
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
    fn a_stream_is_the_whole_aac_file() {
        let player = fixture("player");
        let length = crate::youtube::aac(&player).unwrap().length;
        let api = api("audio", vec![(200, player), (206, vec![7; length as usize])]);
        let n = api.ids.number(Kind::Song, "x");
        let Answer::Audio { length: told, mut body } = api.answer(&format!("/audio/{n}"), "", "fixture:8090") else { panic!("no audio") };
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        assert_eq!((told, bytes.len() as u64), (length, length));
    }

    #[test]
    fn failures_answer_hifi_apis_statuses() {
        let api = api("failures", vec![(200, fixture("unplayable"))]);
        let failing = api.ids.number(Kind::Song, "failing");
        let unplayable = api.ids.number(Kind::Song, "gone");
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
