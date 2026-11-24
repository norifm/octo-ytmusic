//! octo-ytmusic: YouTube Music behind the API of a SquidWTF Tidal instance, so an unmodified
//! octo-fiesta (`MUSIC_SERVICE=SquidWTF`, `SQUIDWTF_SOURCE=Tidal`, `SQUIDWTF_INSTANCE=<this server>`)
//! searches, browses and downloads from it. A test fixture: signed out, one request at a time per
//! caller, answers kept for ten minutes.

mod api;
mod ids;
mod youtube;

use std::collections::HashSet;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tiny_http::{Header, Response, Server};

use api::{Answer, Api};
use ids::Ids;
use youtube::{Wire, YouTube};

fn setting(name: &str, default: &str) -> String {
    env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name, value).expect("ASCII header")
}

fn main() {
    let address = format!("{}:{}", setting("BIND_ADDRESS", "0.0.0.0"), setting("PORT", "8090"));
    let ids = Ids::open(PathBuf::from(setting("IDS_FILE", "ids.tsv"))).expect("the ids file reads");
    let failing: HashSet<String> = setting("FAIL_VIDEOS", "").split(',').map(str::trim).filter(|v| !v.is_empty()).map(String::from).collect();
    let api = Arc::new(Api::new(YouTube::new(Wire::new()), ids, failing));
    let server = Server::http(&address).unwrap_or_else(|e| panic!("cannot listen on {address}: {e}"));
    eprintln!("octo-ytmusic listening on http://{address}");

    for request in server.incoming_requests() {
        let api = Arc::clone(&api);
        std::thread::spawn(move || {
            let started = Instant::now();
            let url = request.url().to_string();
            let (path, query) = url.split_once('?').unwrap_or((&url, ""));
            let host = request.headers().iter().find(|h| h.field.equiv("Host")).map(|h| h.value.to_string()).unwrap_or_default();
            let (status, sent) = match api.answer(path, query, &host) {
                Answer::Json(status, body) => {
                    let response = Response::from_string(body).with_status_code(status).with_header(header("Content-Type", "application/json"));
                    (status, request.respond(response))
                }
                Answer::Redirect(to) => (302, request.respond(Response::empty(302).with_header(header("Location", &to)))),
                Answer::Audio { length, body } => {
                    // With its length, as a CDN sends a file: tiny_http would chunk it.
                    let response = Response::new(200.into(), vec![header("Content-Type", "audio/mp4")], body, Some(length as usize), None).with_chunked_threshold(usize::MAX);
                    (200, request.respond(response))
                }
            };
            let outcome = sent.map_or_else(|e| format!(" (not sent: {e})"), |()| String::new());
            eprintln!("{status} {url} {} ms{outcome}", started.elapsed().as_millis());
        });
    }
}
