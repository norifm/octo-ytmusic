//! The account page (`ACCOUNT_PORT`): who the bridge browses as, signing in in the sign-in browser
//! (browser.rs) shown here through noVNC, pasting cookies as the other way, and signing out. Its own
//! small HTTP server: the browser's screen comes over a WebSocket on the same port.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use innertube_music as yt;

use crate::account::{Account, Refusal, State};
use crate::browser::{SignIn, VNC_PORT};

/// The most a request's head may weigh.
const LARGEST_HEAD: usize = 16 * 1024;

/// The most a form may weigh: a pasted cookies.txt of a busy browser is a few KiB.
const LARGEST_FORM: usize = 256 * 1024;

pub struct Page<H> {
    pub account: Arc<Account<H>>,
    pub browser: Arc<SignIn<H>>,
    /// noVNC's files, served under `/novnc/`.
    pub novnc: PathBuf,
}

/// A request: its method, path, query, headers (names in lowercase) and body.
#[derive(Debug, Default)]
struct Asked {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Asked {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// Whether a form came from this page: a browser names the page's origin, and another site's form
    /// is turned away.
    fn same_origin(&self) -> bool {
        match (self.header("origin"), self.header("host")) {
            (None, _) => true,
            (Some(origin), Some(host)) => origin.split_once("://").is_some_and(|(_, at)| at.eq_ignore_ascii_case(host)),
            (Some(_), None) => false,
        }
    }

    fn form(&self, field: &str) -> String {
        form_urlencoded::parse(&self.body).find(|(k, _)| k == field).map(|(_, v)| v.into_owned()).unwrap_or_default()
    }
}

fn read_request(reader: &mut impl BufRead) -> io::Result<Asked> {
    let mut head = Vec::new();
    loop {
        let before = head.len();
        if Read::take(&mut *reader, (LARGEST_HEAD - before) as u64).read_until(b'\n', &mut head)? == 0 || head.len() >= LARGEST_HEAD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "request head cut short or too long"));
        }
        if head[before..] == *b"\r\n" || head[before..] == *b"\n" {
            break;
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (first.next().unwrap_or_default(), first.next().unwrap_or_default());
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let headers: Vec<_> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let mut asked = Asked { method: method.to_string(), path: path.to_string(), query: query.to_string(), headers, body: Vec::new() };
    let length: usize = asked.header("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    if length > LARGEST_FORM {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
    }
    asked.body.resize(length, 0);
    reader.read_exact(&mut asked.body)?;
    Ok(asked)
}

/// An answer: status, content type and body; or a redirect.
enum Answer {
    Body(u16, &'static str, Vec<u8>),
    SeeOther(String),
}

fn respond(stream: &mut TcpStream, answer: Answer) -> io::Result<()> {
    let (status, head, body) = match answer {
        Answer::Body(status, kind, body) => (status, format!("Content-Type: {kind}\r\n"), body),
        Answer::SeeOther(to) => (303, format!("Location: {to}\r\n"), Vec::new()),
    };
    let reason = match status {
        200 => "OK",
        303 => "See Other",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    write!(stream, "HTTP/1.1 {status} {reason}\r\n{head}Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len())?;
    stream.write_all(&body)?;
    stream.flush()
}

/// Answers the page's connections, each on a thread of its own.
pub fn serve<H: yt::Http + Send + Sync + 'static>(listener: TcpListener, page: Arc<Page<H>>)
where
    H::Error: std::fmt::Display,
{
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let page = Arc::clone(&page);
        std::thread::spawn(move || {
            if let Err(e) = page.answer(stream) {
                if e.kind() != io::ErrorKind::UnexpectedEof {
                    eprintln!("account: page request failed ({e})");
                }
            }
        });
    }
}

impl<H: yt::Http + Send + Sync + 'static> Page<H>
where
    H::Error: std::fmt::Display,
{
    fn answer(&self, mut stream: TcpStream) -> io::Result<()> {
        let asked = read_request(&mut BufReader::new(stream.try_clone()?))?;
        let (method, path) = (asked.method.as_str(), asked.path.as_str());
        let answer = match (method, path) {
            ("GET", "/") => html(page(&self.account.state(), Notice::from_query(&asked.query))),
            ("GET", "/state") => {
                let state = match self.account.state() {
                    _ if self.browser.running() => "signing-in",
                    State::SignedIn(_) => "signed-in",
                    State::SignedOut | State::Ended(_) => "signed-out",
                };
                Answer::Body(200, "text/plain", state.into())
            }
            ("GET", "/browser") if self.browser.running() => html(include_str!("account-browser.html").to_string()),
            ("GET", "/browser") => Answer::SeeOther("/".into()),
            ("GET", "/browser/screen") if self.browser.running() => return screen(stream, &asked),
            ("GET", p) if p.starts_with("/novnc/") => file(&self.novnc, &p["/novnc/".len()..]),
            ("POST", _) if !asked.same_origin() => Answer::Body(403, "text/plain", b"Forbidden".to_vec()),
            ("POST", "/browser") => match self.browser.start() {
                Ok(()) => Answer::SeeOther("/browser".into()),
                Err(e) => {
                    eprintln!("account: sign-in browser not started ({e})");
                    see_page(Some(Notice::NoBrowser))
                }
            },
            ("POST", "/browser/stop") => {
                self.browser.stop();
                see_page(None)
            }
            ("POST", "/sign-in") => see_page(match self.account.sign_in(&asked.form("cookies")) {
                Ok(_) => None,
                Err(Refusal::NoSession) => Some(Notice::NoSession),
                Err(Refusal::Refused) => Some(Notice::Refused),
                Err(Refusal::Unreachable(why)) => {
                    eprintln!("account: sign-in not checked ({why})");
                    Some(Notice::Unreachable)
                }
            }),
            ("POST", "/sign-out") => {
                self.account.sign_out();
                see_page(Some(Notice::SignedOut))
            }
            _ => Answer::Body(404, "text/plain", b"Not found".to_vec()),
        };
        respond(&mut stream, answer)
    }
}

fn html(page: String) -> Answer {
    Answer::Body(200, "text/html; charset=utf-8", page.into_bytes())
}

/// noVNC's file `path` under `dir`.
fn file(dir: &Path, path: &str) -> Answer {
    let path = Path::new(path);
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Answer::Body(404, "text/plain", b"Not found".to_vec());
    }
    let kind = match path.extension().and_then(|e| e.to_str()) {
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("html") => "text/html; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    };
    match std::fs::read(dir.join(path)) {
        Ok(bytes) => Answer::Body(200, kind, bytes),
        Err(_) => Answer::Body(404, "text/plain", b"Not found".to_vec()),
    }
}

/// The sign-in browser's screen: the WebSocket noVNC opens, its messages passed to Xvnc and Xvnc's
/// bytes sent back, until either end closes.
fn screen(mut client: TcpStream, asked: &Asked) -> io::Result<()> {
    let Some(key) = asked.header("sec-websocket-key") else {
        return respond(&mut client, Answer::Body(400, "text/plain", b"Not a WebSocket".to_vec()));
    };
    let vnc = TcpStream::connect(("127.0.0.1", VNC_PORT))?;
    write!(client, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", accept_key(key))?;
    let to_client = Arc::new(Mutex::new(client.try_clone()?));
    let (mut from_vnc, closing_vnc) = (vnc.try_clone()?, vnc.try_clone()?);
    let sender = Arc::clone(&to_client);
    let down = std::thread::spawn(move || {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(n @ 1..) = from_vnc.read(&mut buffer) {
            if write_frame(&mut *sender.lock().unwrap(), 2, &buffer[..n]).is_err() {
                break;
            }
        }
        let _ = sender.lock().unwrap().shutdown(Shutdown::Both);
    });
    let up = pass_up(&mut BufReader::new(client), vnc, &to_client);
    let _ = closing_vnc.shutdown(Shutdown::Both);
    let _ = down.join();
    up
}

/// Passes the client's messages to `vnc`, answering pings, until it closes.
fn pass_up(client: &mut impl Read, mut vnc: TcpStream, to_client: &Mutex<TcpStream>) -> io::Result<()> {
    loop {
        let (opcode, payload) = read_frame(client)?;
        match opcode {
            0..=2 => vnc.write_all(&payload)?,
            8 => return Ok(()),
            9 => write_frame(&mut *to_client.lock().unwrap(), 10, &payload)?,
            _ => {}
        }
    }
}

/// The `Sec-WebSocket-Accept` for `key` (RFC 6455).
fn accept_key(key: &str) -> String {
    let digest = sha1_smol::Sha1::from(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11")).digest().bytes();
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// A client's frame: its opcode and unmasked payload.
fn read_frame(from: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 2];
    from.read_exact(&mut head)?;
    let opcode = head[0] & 0x0f;
    let length = match head[1] & 0x7f {
        126 => {
            let mut l = [0; 2];
            from.read_exact(&mut l)?;
            u16::from_be_bytes(l) as u64
        }
        127 => {
            let mut l = [0; 8];
            from.read_exact(&mut l)?;
            u64::from_be_bytes(l)
        }
        l => l as u64,
    };
    if length > LARGEST_FORM as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut mask = [0; 4];
    if head[1] & 0x80 != 0 {
        from.read_exact(&mut mask)?;
    }
    let mut payload = vec![0; length as usize];
    from.read_exact(&mut payload)?;
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    Ok((opcode, payload))
}

/// One whole unmasked frame, as a server sends it.
fn write_frame(to: &mut impl Write, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut head = vec![0x80 | opcode];
    match payload.len() {
        n @ 0..=125 => head.push(n as u8),
        n @ 126..=0xffff => {
            head.push(126);
            head.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            head.push(127);
            head.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    to.write_all(&head)?;
    to.write_all(payload)
}

/// What the page says after a sign-in or sign-out, named in its address so a reload shows it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notice {
    SignedOut,
    NoSession,
    Refused,
    Unreachable,
    NoBrowser,
}

impl Notice {
    const ALL: [Notice; 5] = [Notice::SignedOut, Notice::NoSession, Notice::Refused, Notice::Unreachable, Notice::NoBrowser];

    fn code(self) -> &'static str {
        match self {
            Notice::SignedOut => "signed-out",
            Notice::NoSession => "no-session",
            Notice::Refused => "refused",
            Notice::Unreachable => "unreachable",
            Notice::NoBrowser => "no-browser",
        }
    }

    fn from_query(query: &str) -> Option<Notice> {
        let code = form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "notice")?.1;
        Notice::ALL.into_iter().find(|n| n.code() == code)
    }

    fn words(self) -> &'static str {
        match self {
            Notice::SignedOut => "Signed out. The bridge browses YouTube Music as a visitor again.",
            Notice::NoSession => "These aren't a signed-in session's cookies. Copy them while signed in to YouTube Music.",
            Notice::Refused => "YouTube Music didn't accept these cookies. Sign in again in a private window and copy them anew.",
            Notice::Unreachable => "YouTube Music couldn't be reached. Try again in a moment.",
            Notice::NoBrowser => "The sign-in browser couldn't start here. Run the bridge's Docker image, or paste cookies instead.",
        }
    }
}

fn see_page(notice: Option<Notice>) -> Answer {
    Answer::SeeOther(notice.map_or("/".to_string(), |n| format!("/?notice={}", n.code())))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The account page for `state`, with `notice` above it.
fn page(state: &State, notice: Option<Notice>) -> String {
    let (title, body) = match state {
        State::SignedIn(name) => (format!("Signed in as {}", escape(name)), include_str!("account-signed-in.html")),
        State::Ended(name) => (format!("{}'s session ended", escape(name)), include_str!("account-sign-in.html")),
        State::SignedOut => ("Sign in to YouTube Music".to_string(), include_str!("account-sign-in.html")),
    };
    include_str!("account.html").replace("{title}", &title).replace("{notice}", notice.map_or("", Notice::words)).replace("{body}", body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_shows_the_account_and_escapes_its_name() {
        let shown = page(&State::SignedIn("<b>Ann</b>".into()), None);
        assert!(shown.contains("Signed in as &lt;b&gt;Ann&lt;/b&gt;"));
        assert!(shown.contains("action=\"/sign-out\""));
        let shown = page(&State::SignedOut, Notice::from_query("notice=refused"));
        assert!(shown.contains("action=\"/browser\"") && shown.contains("action=\"/sign-in\"") && shown.contains(Notice::Refused.words()));
        assert_eq!(Notice::from_query("notice=other"), None);
    }

    #[test]
    fn a_request_is_read_with_its_form() {
        let raw = b"POST /sign-in?x=1 HTTP/1.1\r\nHost: s10:8091\r\nOrigin: http://s10:8091\r\nContent-Length: 15\r\n\r\ncookies=a%3D1;b";
        let asked = read_request(&mut &raw[..]).unwrap();
        assert_eq!((asked.method.as_str(), asked.path.as_str(), asked.query.as_str()), ("POST", "/sign-in", "x=1"));
        assert_eq!(asked.form("cookies"), "a=1;b");
        assert!(asked.same_origin());
        let elsewhere = read_request(&mut &b"POST /sign-out HTTP/1.1\r\nHost: s10:8091\r\nOrigin: http://evil.example\r\n\r\n"[..]).unwrap();
        assert!(!elsewhere.same_origin());
        assert!(read_request(&mut &b"GET / HTTP/1.1\r\nHost: x"[..]).is_err(), "a head cut short");
    }

    /// The RFC's own example key.
    #[test]
    fn the_websocket_accept_key_is_the_rfc_s() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn frames_are_unmasked_and_written_whole() {
        for length in [5, 300, 70_000] {
            let payload: Vec<u8> = (0..length).map(|i| i as u8).collect();
            let mask = [1, 2, 3, 4];
            let mut sent = vec![0x82];
            match length {
                n if n < 126 => sent.push(0x80 | n as u8),
                n if n <= 0xffff => {
                    sent.push(0x80 | 126);
                    sent.extend_from_slice(&(n as u16).to_be_bytes());
                }
                n => {
                    sent.push(0x80 | 127);
                    sent.extend_from_slice(&(n as u64).to_be_bytes());
                }
            }
            sent.extend_from_slice(&mask);
            sent.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
            assert_eq!(read_frame(&mut &sent[..]).unwrap(), (2, payload.clone()));

            let mut written = Vec::new();
            write_frame(&mut written, 2, &payload).unwrap();
            let unmasked: Vec<u8> = written.iter().enumerate().map(|(i, b)| if i == 1 { b | 0x80 } else { *b }).collect();
            let header = written.len() - length;
            let mut as_client = unmasked[..header].to_vec();
            as_client.extend_from_slice(&[0; 4]);
            as_client.extend_from_slice(&written[header..]);
            assert_eq!(read_frame(&mut &as_client[..]).unwrap(), (2, payload), "a frame of {length} bytes");
        }
    }
}
