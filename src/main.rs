//! octo-ytmusic: YouTube Music behind octo-fiesta's Bridge API (`MUSIC_SERVICE=Bridge`,
//! `BRIDGE_URL=<this server>`), and behind the API of a Tidal hifi-api instance for an octo-fiesta
//! without it (`MUSIC_SERVICE=Tidal`, `TIDAL_HIFI_API_URL=<this server>`). The server caches YouTube's answers for ten minutes. An
//! account page (`ACCOUNT_PORT`) signs it in to a YouTube Music account in a browser it runs.

mod account;
mod api;
mod browser;
mod covers;
mod deezer;
mod ids;
mod mp4;
mod page;
mod tls;
mod youtube;

use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tiny_http::{Header, Response, Server};

use api::{Answer, Api};
use covers::Covers;
use deezer::Deezer;
use ids::Ids;
use youtube::{Wire, YouTube};

fn setting(name: &str, default: &str) -> String {
    env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name, value).expect("ASCII header")
}

fn main() {
    let country = setting("YTMUSIC_COUNTRY", "");
    let tube = youtube::client(&country).unwrap_or_else(|message| {
        eprintln!("{message}");
        std::process::exit(2)
    });
    let address = format!("{}:{}", setting("BIND_ADDRESS", "0.0.0.0"), setting("PORT", "8090"));
    let ids_file = PathBuf::from(setting("IDS_FILE", "ids.tsv"));
    let ids = Ids::open(ids_file.clone()).expect("the ids file reads");
    let failing: HashSet<String> = setting("FAIL_VIDEOS", "").split(',').map(str::trim).filter(|v| !v.is_empty()).map(String::from).collect();
    // Off with DEEZER_LOOKUP=false: no ISRCs, BPMs or release days then.
    let deezer = (setting("DEEZER_LOOKUP", "true") != "false").then(|| Deezer::new(Wire::quick(Duration::from_secs(3))));
    let images = Wire::quick(Duration::from_secs(15));
    images.keep_warm(&[("yt3.googleusercontent.com", 6)]);
    let covers = Covers::ahead(6, Arc::new(move |url: &str| youtube::image(&images, url)));
    let wire = Wire::new();
    // Where a search's requests go: YouTube Music's (four at once, then the pages it opens ahead) and
    // the player's.
    wire.keep_warm(&[("music.youtube.com", 12), ("www.youtube.com", 2), ("yt3.googleusercontent.com", 1)]);
    let youtube = YouTube::with_client(wire, tube);
    let account = account::Account::open(Arc::clone(&youtube), PathBuf::from(setting("ACCOUNT_FILE", "account.json")));
    account.keep_fresh();
    if let Some(port) = env::var("ACCOUNT_PORT").ok().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()) {
        let at = format!("{}:{port}", setting("BIND_ADDRESS", "0.0.0.0"));
        let listener = std::net::TcpListener::bind(&at).unwrap_or_else(|e| panic!("cannot listen on {at}: {e}"));
        eprintln!("account page on http://{at}");
        let browser = browser::SignIn::new(Arc::clone(&account), setting("SIGN_IN_BROWSER", "firefox-esr"), env::temp_dir().join("octo-ytmusic-sign-in"));
        let page = Arc::new(page::Page { account, browser, novnc: PathBuf::from(setting("NOVNC_DIR", "/usr/share/novnc")) });
        std::thread::spawn(move || page::serve(listener, page));
    }
    let mut api = Api::new(youtube, deezer, covers, ids, failing);
    if let Ok(ms) = setting("COUNT_WAIT_MS", "").parse() {
        api.count_wait = Duration::from_millis(ms);
    }
    let api = Arc::new(api);

    // Covers while browsing: answer resources.tidal.com over TLS (see tls.rs). Off unless COVERS_PORT is set.
    if let Some(port) = env::var("COVERS_PORT").ok().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()) {
        let dir = ids_file.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let system = PathBuf::from(setting("SYSTEM_CA_FILE", "/etc/ssl/certs/ca-certificates.crt"));
        let ssl = tls::prepare(dir, &system).unwrap_or_else(|e| panic!("cannot make the covers certificate in {}: {e}", dir.display()));
        let covers = format!("{}:{port}", setting("BIND_ADDRESS", "0.0.0.0"));
        let server = Server::https(&covers, ssl).unwrap_or_else(|e| panic!("cannot listen on {covers}: {e}"));
        eprintln!("covers for {} on https://{covers}; octo-fiesta trusts {}", tls::HOST, dir.join("ca-bundle.crt").display());
        let api = Arc::clone(&api);
        std::thread::spawn(move || serve(&server, &api));
    }

    let server = Server::http(&address).unwrap_or_else(|e| panic!("cannot listen on {address}: {e}"));
    eprintln!("octo-ytmusic listening on http://{address}");
    serve(&server, &api);
}

/// Answers `server`'s requests, each on a thread of its own.
fn serve(server: &Server, api: &Arc<Api<Wire>>) {
    for request in server.incoming_requests() {
        let api = Arc::clone(api);
        std::thread::spawn(move || {
            let started = Instant::now();
            let url = request.url().to_string();
            let (path, query) = url.split_once('?').unwrap_or((&url, ""));
            // Deezer's lookups for what a search finds go out beside its answer.
            if path.starts_with("/search") {
                let ahead = Arc::clone(&api);
                let (p, q) = (path.to_string(), query.to_string());
                std::thread::spawn(move || ahead.after(&p, &q));
            }
            let host = request.headers().iter().find(|h| h.field.equiv("Host")).map(|h| h.value.to_string()).unwrap_or_default();
            let (status, sent) = match api.answer(path, query, &host) {
                Answer::Json(status, body) => {
                    let response = Response::from_string(body).with_status_code(status).with_header(header("Content-Type", "application/json"));
                    (status, request.respond(response))
                }
                Answer::Image(bytes) => (200, request.respond(Response::from_data(bytes).with_header(header("Content-Type", "image/jpeg")))),
                Answer::Audio { length, body } => {
                    // With its length, as a CDN sends a file: tiny_http would chunk it.
                    let response = Response::new(200.into(), vec![header("Content-Type", "audio/mp4")], body, Some(length as usize), None).with_chunked_threshold(usize::MAX);
                    (200, request.respond(response))
                }
            };
            let outcome = sent.map_or_else(|e| format!(" (not sent: {e})"), |()| String::new());
            eprintln!("{status} {host}{url} {} ms{outcome}", started.elapsed().as_millis());
        });
    }
}
