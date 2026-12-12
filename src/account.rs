//! Read-only Google authorization for a private bridge. No Google token goes to the music provider.
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::{digest, rand::{SecureRandom, SystemRandom}};
use serde::{Deserialize, Serialize};
use tiny_http::{Method, Request, Response, Server};

use crate::header;
use crate::youtube::{Failure, Kept};

const HOST: &str = "127.0.0.1:8091";
const ORIGIN: &str = "http://127.0.0.1:8091";
const CALLBACK: &str = "http://127.0.0.1:8091/callback";
const SCOPE: &str = "https://www.googleapis.com/auth/youtube.readonly";
const AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const LIKES: &str = "https://www.googleapis.com/youtube/v3/videos?part=snippet&myRating=like&maxResults=50&fields=items(id,snippet(categoryId))";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const REVOKE: &str = "https://oauth2.googleapis.com/revoke";
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
struct Credentials {
    web: Web,
}

#[derive(Deserialize)]
struct Web {
    client_id: String,
    client_secret: String,
    redirect_uris: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    client_id: String,
    refresh_token: String,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    expires_in: u32,
    refresh_token: Option<String>,
    scope: Option<String>,
}

#[derive(Deserialize)]
struct Videos {
    items: Vec<Video>,
}

#[derive(Deserialize)]
struct Video {
    id: String,
    snippet: Snippet,
}

#[derive(Deserialize)]
struct Snippet {
    #[serde(rename = "categoryId")]
    category_id: String,
}

struct Google {
    client: Web,
    http: ureq::Agent,
    token: String,
    likes: String,
    revoke: String,
}

impl Google {
    fn new(client: Web) -> Self {
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(8)))
            .build();
        Self { client, http: config.into(), token: TOKEN.into(), likes: LIKES.into(), revoke: REVOKE.into() }
    }

    fn exchange(&self, params: &[(&str, &str)]) -> Result<Token> {
        let mut form = vec![("client_id", self.client.client_id.as_str()), ("client_secret", self.client.client_secret.as_str())];
        form.extend_from_slice(params);
        let mut response = self.http.post(&self.token).send_form(form)
            .map_err(|_| "Google authorization failed. Check the client configuration and sign in again.")?;
        let body = response.body_mut().with_config().limit(65536).read_to_vec().map_err(|_| "Cannot read Google's answer.")?;
        let token: Token = serde_json::from_slice(&body).map_err(|_| "Google did not return an access token.")?;
        if token.access_token.is_empty() || token.scope.as_ref().is_some_and(|s| !s.split_whitespace().any(|v| v == SCOPE)) {
            return Err("Allow read-only YouTube access when you sign in.");
        }
        Ok(token)
    }

    fn music(&self, token: &str) -> Result<Vec<String>> {
        let mut response = self.http.get(&self.likes).header("Authorization", format!("Bearer {token}")).call()
            .map_err(|_| "Cannot read likes. Enable YouTube Data API v3 and allow read-only access.")?;
        let body = response.body_mut().with_config().limit(262144).read_to_vec().map_err(|_| "Cannot read YouTube's answer.")?;
        let videos: Videos = serde_json::from_slice(&body).map_err(|_| "Unexpected YouTube answer.")?;
        Ok(videos.items.into_iter().filter(|v| v.snippet.category_id == "10").map(|v| v.id).collect())
    }

    fn revoke(&self, token: &str) -> bool {
        self.http.post(&self.revoke).send_form([("token", token)]).is_ok_and(|r| r.status().is_success())
    }
}

struct Access {
    value: String,
    until: Instant,
}

impl From<Token> for Access {
    fn from(token: Token) -> Self {
        Self { value: token.access_token, until: Instant::now() + Duration::from_secs(token.expires_in.saturating_sub(60).into()) }
    }
}

/// A change of account replaces both caches, including any requests still in flight.
pub struct Session {
    grant: Grant,
    access: Mutex<Option<Access>>,
    ids: Kept<(), Vec<String>>,
    pub results: Kept<&'static str, innertube_music::SearchResults>,
}

impl Session {
    fn new(grant: Grant) -> Self {
        Self { grant, access: Mutex::new(None), ids: Kept::new(), results: Kept::new() }
    }

    pub fn music(&self, account: &Account) -> std::result::Result<Vec<String>, Failure> {
        self.ids.get_or(&(), || {
            let problem = |s: &'static str| Failure::Upstream(s.to_string());
            let mut access = self.access.lock().unwrap();
            if access.as_ref().is_none_or(|a| a.until <= Instant::now()) {
                let fresh = account.google.exchange(&[("grant_type", "refresh_token"), ("refresh_token", &self.grant.refresh_token)]).map_err(problem)?;
                *access = Some(fresh.into());
            }
            let token = access.as_ref().ok_or_else(|| problem("Sign in again."))?;
            account.google.music(&token.value).map_err(problem)
        })
    }
}

pub struct Account {
    google: Google,
    file: PathBuf,
    current: Mutex<Option<Arc<Session>>>,
}

impl Account {
    pub fn session(&self) -> Option<Arc<Session>> {
        self.current.lock().unwrap().clone()
    }

    fn open(google: Google, file: PathBuf) -> Result<Self> {
        let session = match fs::read(&file) {
            Ok(data) => {
                let grant: Grant = serde_json::from_slice(&data).map_err(|_| "Cannot read the saved Google login.")?;
                if grant.client_id != google.client.client_id || grant.refresh_token.is_empty() {
                    return Err("Saved Google login belongs to a different or incomplete client configuration.");
                }
                Some(Arc::new(Session::new(grant)))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err("Cannot open the saved Google login."),
        };
        Ok(Self { google, file, current: Mutex::new(session) })
    }

    fn connect(&self, code: &str, verifier: &str) -> Result<()> {
        let mut token = self.google.exchange(&[
            ("grant_type", "authorization_code"), ("code", code), ("code_verifier", verifier), ("redirect_uri", CALLBACK)
        ])?;
        let refresh_token = token.refresh_token.take().filter(|s| !s.is_empty()).ok_or("Allow offline access and sign in again.")?;
        let session = Session::new(Grant { client_id: self.google.client.client_id.clone(), refresh_token });
        let ids = self.google.music(&token.access_token)?;
        session.ids.get_or(&(), || Ok(ids)).map_err(|_| "Cannot keep the liked songs.")?;
        *session.access.lock().unwrap() = Some(token.into());
        save(&self.file, &session.grant).map_err(|_| "Cannot save login. Check permissions on the private account directory.")?;
        *self.current.lock().unwrap() = Some(Arc::new(session));
        Ok(())
    }

    fn disconnect(&self) -> Result<()> {
        let Some(session) = self.session() else { return Ok(()) };
        match fs::remove_file(&self.file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("Cannot remove the saved login. Check the account directory permissions."),
        }
        *self.current.lock().unwrap() = None;
        let revoked = self.google.revoke(&session.grant.refresh_token);
        if revoked { Ok(()) } else { Err("Signed out locally. Remove access in your Google Account as well.") }
    }
}

fn save(path: &Path, grant: &Grant) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", nonce().map_err(io::Error::other)?));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(&tmp)?;
    let result = (|| {
        f.write_all(&serde_json::to_vec(grant)?)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn nonce() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| "Cannot start a secure login.")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

struct Pending {
    state: String,
    browser: String,
    verifier: String,
    started: Instant,
}

impl Pending {
    fn new() -> Result<Self> {
        Ok(Self { state: nonce()?, browser: nonce()?, verifier: nonce()?, started: Instant::now() })
    }

    fn destination(&self, client: &Web) -> String {
        let challenge = URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, self.verifier.as_bytes()));
        let query = form_urlencoded::Serializer::new(String::new()).extend_pairs([
            ("response_type", "code"), ("scope", SCOPE), ("client_id", &client.client_id), ("redirect_uri", CALLBACK),
            ("state", &self.state), ("code_challenge", &challenge), ("code_challenge_method", "S256"),
            ("access_type", "offline"), ("prompt", "consent select_account"),
        ]).finish();
        format!("{AUTHORIZE}?{query}")
    }
}

type Page = Response<io::Cursor<Vec<u8>>>;

fn page(connected: bool, message: &str) -> Page {
    let (state, button, action) = if connected {
        ("Google account connected", "Disconnect Google account", "/logout")
    } else {
        ("Connect your YouTube account", "Sign in with Google", "/login")
    };
    let body = include_str!("account.html").replace("{state}", state).replace("{button}", button)
        .replace("{action}", action).replace("{message}", message);
    Response::from_string(body).with_header(header("Content-Type", "text/html; charset=utf-8"))
}

fn redirect(url: &str, browser: &str) -> Page {
    let age = if browser.is_empty() { 0 } else { 600 };
    Response::from_string("").with_status_code(303).with_header(header("Location", url))
        .with_header(header("Set-Cookie", &format!("octo_login={browser}; Path=/callback; HttpOnly; SameSite=Lax; Max-Age={age}")))
}

fn field<'a>(request: &'a Request, name: &'static str) -> &'a str {
    request.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str()).unwrap_or_default()
}

fn handle(account: &Account, pending: &mut Option<Pending>, request: &Request) -> Result<Page> {
    let (path, query) = request.url().split_once('?').unwrap_or((request.url(), ""));
    if field(request, "Host") != HOST || (*request.method() == Method::Post && field(request, "Origin") != ORIGIN) {
        return Ok(Response::from_string("Use the local login address.").with_status_code(403));
    }
    let session = account.session();
    match (request.method(), path) {
        (Method::Get, "/" | "/login") => {
            let Some(session) = session else { return Ok(page(false, "")) };
            let message = match session.music(account) {
                Ok(ids) if ids.is_empty() => "No music found among your last 50 likes. Home still shows regional picks.",
                Ok(_) => "",
                Err(_) => "YouTube likes are unavailable. If this continues, disconnect and sign in again.",
            };
            Ok(page(true, message))
        }
        (Method::Post, "/login") if session.is_none() => {
            let flow = Pending::new()?;
            let response = redirect(&flow.destination(&account.google.client), &flow.browser);
            *pending = Some(flow);
            Ok(response)
        }
        (Method::Get, "/callback") if session.is_none() => {
            let expired = "This sign-in link has expired. Start again in the same browser.";
            let flow = pending.as_ref().ok_or(expired)?;
            let param = |name| form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
            let browser = field(request, "Cookie").split(';').find_map(|s| s.trim().strip_prefix("octo_login="));
            if flow.started.elapsed() >= Duration::from_secs(600) || browser != Some(&flow.browser) || param("state").as_ref() != Some(&flow.state) {
                return Err(expired);
            }
            let flow = pending.take().ok_or(expired)?;
            let code = param("code").filter(|code| !code.is_empty()).ok_or("Sign-in canceled. No account was connected.")?;
            account.connect(&code, &flow.verifier)?;
            Ok(redirect("/", ""))
        }
        (Method::Post, "/logout") => {
            *pending = None;
            account.disconnect()?;
            Ok(redirect("/", ""))
        }
        _ => Ok(Response::from_string("Not found").with_status_code(404)),
    }
}

fn serve(server: Server, account: Arc<Account>) {
    let mut pending = None;
    for request in server.incoming_requests() {
        let response = handle(&account, &mut pending, &request)
            .unwrap_or_else(|message| page(account.session().is_some(), message).with_status_code(400))
            .with_header(header("Cache-Control", "no-store"))
            .with_header(header("Referrer-Policy", "no-referrer"))
            .with_header(header("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'"));
        let _ = request.respond(response);
    }
}

/// Run account management on its own listener. The SquidWTF and cover servers never handle a callback.
pub fn start() -> Result<Option<Arc<Account>>> {
    let Some(path) = std::env::var_os("YTMUSIC_OAUTH_CLIENT_FILE").filter(|s| !s.is_empty()) else { return Ok(None) };
    let bytes = fs::read(path).map_err(|_| "Cannot read YTMUSIC_OAUTH_CLIENT_FILE.")?;
    let credentials: Credentials = serde_json::from_slice(&bytes).map_err(|_| "Use the downloaded Google Web application OAuth client JSON.")?;
    let web = credentials.web;
    if web.client_id.is_empty() || web.client_secret.is_empty() || !web.redirect_uris.iter().any(|u| u == CALLBACK) {
        return Err("Register http://127.0.0.1:8091/callback in your Google Web application and download its JSON again.");
    }
    let dir = PathBuf::from(crate::setting("YTMUSIC_ACCOUNT_DIR", ".octo-ytmusic"));
    fs::create_dir_all(&dir).map_err(|_| "Cannot create the private account directory.")?;
    let account = Arc::new(Account::open(Google::new(web), dir.join("google.json"))?);
    let bind = crate::setting("YTMUSIC_LOGIN_BIND", "127.0.0.1");
    let server = Server::http((bind.as_str(), 8091)).map_err(|_| "Cannot open the login page on port 8091.")?;
    let manager = Arc::clone(&account);
    std::thread::spawn(move || serve(server, manager));
    eprintln!("Manage the shared YouTube account at {ORIGIN}/");
    Ok(Some(account))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::tests::scratch;
    use crate::youtube::{tests::{fixture, Fake}, YouTube};
    use tiny_http::TestRequest;

    fn google() -> Google {
        Google::new(Web { client_id: "example".into(), client_secret: "test-only".into(), redirect_uris: vec![CALLBACK.into()] })
    }

    fn send(account: &Account, pending: &mut Option<Pending>, method: Method, path: &str, browser: &str) -> Result<Page> {
        let request = TestRequest::new().with_method(method).with_path(path)
            .with_header(header("Origin", ORIGIN)).with_header(header("Host", HOST))
            .with_header(header("Cookie", &format!("octo_login={browser}")));
        handle(account, pending, &request.into())
    }

    #[test]
    fn only_a_fresh_callback_in_the_same_browser_can_complete_login() {
        let account = Account::open(google(), scratch("auth-denied")).unwrap();
        let mut pending = None;
        let foreign = TestRequest::new().with_method(Method::Post).with_path("/login")
            .with_header(header("Host", HOST)).with_header(header("Origin", "https://example.com"));
        assert_eq!(handle(&account, &mut pending, &foreign.into()).unwrap().status_code().0, 403);
        assert!(pending.is_none());
        for expired in [false, true] {
            send(&account, &mut pending, Method::Post, "/login", "").unwrap();
            let flow = pending.as_mut().unwrap();
            if expired { flow.started -= Duration::from_secs(601); }
            let browser = flow.browser.clone();
            let denied = format!("/callback?state={}&error=access_denied", flow.state);
            assert!(send(&account, &mut pending, Method::Get, &denied, "other").is_err());
            assert!(send(&account, &mut pending, Method::Get, "/callback?state=bad&code=x", &browser).is_err());
            assert!(pending.is_some());
            let err = send(&account, &mut pending, Method::Get, &denied, &browser).err().unwrap();
            assert!(err.contains(if expired { "expired" } else { "canceled" }));
            assert!(send(&account, &mut pending, Method::Get, &denied, &browser).is_err());
            assert!(account.session().is_none());
            assert!(!account.file.exists());
        }
    }

    #[test]
    fn google_login_personalizes_home_refreshes_after_restart_and_signs_out() {
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr());
        let provider = || Google {
            token: format!("{base}/token"), likes: format!("{base}/likes"), revoke: format!("{base}/revoke"), ..google()
        };
        let file = scratch("auth-connected");
        let account = Account::open(provider(), file.clone()).unwrap();
        let mut pending = None;
        let redirect = send(&account, &mut pending, Method::Post, "/login", "").unwrap();
        assert_eq!(redirect.status_code().0, 303);
        let location = redirect.headers().iter().find(|h| h.field.equiv("Location")).unwrap().value.as_str();
        assert!(location.starts_with(AUTHORIZE));
        let params: std::collections::HashMap<_, _> = form_urlencoded::parse(location.split_once('?').unwrap().1.as_bytes()).into_owned().collect();
        assert_eq!(params["scope"], SCOPE);
        assert_eq!(params["redirect_uri"], CALLBACK);
        assert_eq!(params["code_challenge_method"], "S256");
        assert!(!location.contains("test-only"));
        let challenge = params["code_challenge"].clone();
        let browser = pending.as_ref().unwrap().browser.clone();
        let callback = format!("/callback?state={}&code=abc", params["state"]);
        let mock = std::thread::spawn(move || {
            for (i, path) in ["/token", "/likes", "/token", "/likes", "/revoke"].iter().enumerate() {
                let mut request = server.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
                assert_eq!(request.url(), *path);
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let form: std::collections::HashMap<_, _> = form_urlencoded::parse(body.as_bytes()).into_owned().collect();
                let reply = match i {
                    0 => {
                        assert_eq!(form["code"], "abc");
                        assert_eq!(form["redirect_uri"], CALLBACK);
                        assert_eq!(URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, form["code_verifier"].as_bytes())), challenge);
                        r#"{"access_token":"initial","refresh_token":"renew","expires_in":3600}"#
                    }
                    2 => {
                        assert_eq!(form["grant_type"], "refresh_token");
                        assert_eq!(form["refresh_token"], "renew");
                        r#"{"access_token":"renewed","expires_in":3600}"#
                    }
                    4 => {
                        assert_eq!(form["token"], "renew");
                        "{}"
                    }
                    _ => {
                        assert_eq!(field(&request, "Authorization"), if i == 1 { "Bearer initial" } else { "Bearer renewed" });
                        r#"{"items":[{"id":"other","snippet":{"categoryId":"22"}},{"id":"hHZ4ej144rc","snippet":{"categoryId":"10"}}]}"#
                    }
                };
                request.respond(Response::from_string(reply)).unwrap();
            }
        });
        assert_eq!(send(&account, &mut pending, Method::Get, &callback, &browser).unwrap().status_code().0, 303);
        assert_eq!(send(&account, &mut pending, Method::Get, &callback, &browser).unwrap().status_code().0, 404);
        assert_eq!(account.session().unwrap().music(&account).unwrap(), ["hHZ4ej144rc"]);
        let saved = fs::read_to_string(&file).unwrap();
        assert!(!saved.contains("initial") && !saved.contains("test-only"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        drop(account);
        let account = Arc::new(Account::open(provider(), file.clone()).unwrap());
        let radio = String::from_utf8(fixture("radio")).unwrap().replace("dQw4w9WgXcQ", "hHZ4ej144rc").into_bytes();
        let fake = Fake::routed(vec![(200, fixture("home")), (200, fixture("home_more")), (200, radio)]);
        let yt = YouTube::with_client(fake, Default::default(), Some(account.clone()));
        let likes = yt.search_first("ytmusic:likes").unwrap();
        assert_eq!(likes.songs.len(), 1);
        assert_eq!(likes.songs[0].video_id, "hHZ4ej144rc");
        let feed = yt.search_first("ytmusic:home").unwrap();
        assert_eq!(feed.songs[0].video_id, "djV11Xbc914");
        assert_eq!(yt.search_first("ytmusic:home").unwrap(), feed);
        assert!(yt.http.asked.lock().unwrap().iter().all(|r| r.headers.iter().all(|(k, _)| !k.eq_ignore_ascii_case("Authorization")) && !r.url.contains("/player")));
        assert_eq!(send(&account, &mut pending, Method::Post, "/logout", "").unwrap().status_code().0, 303);
        assert!(yt.search_first("ytmusic:likes").unwrap().songs.is_empty());
        assert_eq!(yt.search_first("ytmusic:home").unwrap().songs[0].video_id, "hHZ4ej144rc");
        assert!(!file.exists());
        mock.join().unwrap();
    }
}
