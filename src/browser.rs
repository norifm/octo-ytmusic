//! The sign-in browser: Firefox on a screen of its own (Xvnc), shown on the account page through noVNC.
//! It starts when someone chooses to sign in and stops once YouTube takes the session read from its
//! profile, so nothing runs the rest of the time. Nothing drives Firefox: Google sees a person
//! signing in to an ordinary browser.

use std::fs;
use std::io;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use innertube_music as yt;

use crate::account::{Account, Refusal};

/// The X display and VNC port the browser is shown on, reachable from this machine only.
const DISPLAY: &str = ":7";
pub const VNC_PORT: u16 = 5907;

/// How often the profile is read for a signed-in session.
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// How long a sign-in may take before the browser is stopped.
const GIVE_UP_AFTER: Duration = Duration::from_secs(15 * 60);

/// How long Xvnc may take to listen.
const SCREEN_WAIT: Duration = Duration::from_secs(10);

/// A quiet profile: no first-run pages, no saved passwords, nothing sent to Mozilla.
const PREFS: &str = r#"user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("browser.aboutwelcome.enabled", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("signon.rememberSignons", false);
user_pref("browser.translations.automaticallyPopup", false);
user_pref("fission.autostart", false);
user_pref("dom.ipc.processCount", 1);
"#;

/// Processes started together, stopped together (the last started first) when dropped.
struct Processes(Vec<Child>);

impl Processes {
    fn start(&mut self, program: &str, args: &[&str]) -> io::Result<&mut Child> {
        let child = Command::new(program).args(args).env("DISPLAY", DISPLAY).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        self.0.push(child);
        Ok(self.0.last_mut().expect("just pushed"))
    }
}

impl Drop for Processes {
    fn drop(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A running sign-in browser.
struct Running {
    /// The screen, its window manager and Firefox, in that order.
    processes: Processes,
    profile: PathBuf,
    started: Instant,
    /// Which start this is: a watcher left from an earlier one stops looking.
    run: u64,
}

pub struct SignIn<H> {
    account: Arc<Account<H>>,
    firefox: String,
    /// Where the profile goes while the browser runs.
    profile: PathBuf,
    running: Mutex<Option<Running>>,
    runs: Mutex<u64>,
}

impl<H: yt::Http + Send + Sync + 'static> SignIn<H>
where
    H::Error: std::fmt::Display,
{
    pub fn new(account: Arc<Account<H>>, firefox: String, profile: PathBuf) -> Arc<Self> {
        Arc::new(SignIn { account, firefox, profile, running: Mutex::default(), runs: Mutex::default() })
    }

    pub fn running(&self) -> bool {
        self.running.lock().unwrap().is_some()
    }

    /// Starts the browser on Google's sign-in page, unless it runs already.
    pub fn start(self: &Arc<Self>) -> io::Result<()> {
        let mut running = self.running.lock().unwrap();
        if running.is_some() {
            return Ok(());
        }
        let _ = fs::remove_dir_all(&self.profile);
        fs::create_dir_all(&self.profile)?;
        fs::write(self.profile.join("user.js"), PREFS)?;
        let mut processes = Processes(Vec::new());
        let port = VNC_PORT.to_string();
        let screen = processes.start("Xvnc", &[DISPLAY, "-geometry", "1280x800", "-depth", "24", "-SecurityTypes", "None", "-localhost", "-rfbport", &port, "-AlwaysShared"])?;
        wait_for_screen(screen)?;
        // Keeps Firefox filling the screen as the page resizes it.
        processes.start("matchbox-window-manager", &["-use_titlebar", "no"])?;
        let profile = self.profile.to_string_lossy();
        processes.start(&self.firefox, &["--no-remote", "--kiosk", "--profile", &profile, yt::auth::SIGN_IN_PAGE])?;
        let run = {
            let mut runs = self.runs.lock().unwrap();
            *runs += 1;
            *runs
        };
        *running = Some(Running { processes, profile: self.profile.clone(), started: Instant::now(), run });
        eprintln!("account: sign-in browser started");
        let me = Arc::clone(self);
        std::thread::spawn(move || me.watch(run));
        Ok(())
    }

    /// Stops the browser and removes its profile.
    pub fn stop(&self) {
        if let Some(r) = self.running.lock().unwrap().take() {
            drop(r.processes);
            let _ = fs::remove_dir_all(&r.profile);
            eprintln!("account: sign-in browser stopped");
        }
    }

    /// Reads the profile every [`LOOK_EVERY`] until YouTube takes its session, the browser ends, or
    /// [`GIVE_UP_AFTER`] passes.
    fn watch(&self, run: u64) {
        let mut tried = String::new();
        loop {
            std::thread::sleep(LOOK_EVERY);
            let profile = {
                let mut running = self.running.lock().unwrap();
                let Some(r) = running.as_mut().filter(|r| r.run == run) else { return };
                let ended = r.processes.0.iter_mut().any(|p| !matches!(p.try_wait(), Ok(None)));
                if ended || r.started.elapsed() >= GIVE_UP_AFTER {
                    drop(running);
                    eprintln!("account: sign-in browser {}", if ended { "closed" } else { "gave up waiting" });
                    return self.stop();
                }
                r.profile.clone()
            };
            let Some(cookies) = youtube_session(&profile) else { continue };
            // A session YouTube refused is tried again only once the browser's cookies change.
            if cookies == tried {
                continue;
            }
            match self.account.sign_in(&cookies) {
                Ok(_) => return self.stop(),
                Err(Refusal::Unreachable(why)) => eprintln!("account: sign-in not checked ({why})"),
                Err(_) => tried = cookies,
            }
        }
    }
}

/// Waits until `screen` listens for VNC.
fn wait_for_screen(screen: &mut Child) -> io::Result<()> {
    let until = Instant::now() + SCREEN_WAIT;
    loop {
        if TcpStream::connect(("127.0.0.1", VNC_PORT)).is_ok() {
            return Ok(());
        }
        if let Some(status) = screen.try_wait()? {
            return Err(io::Error::other(format!("Xvnc ended ({status})")));
        }
        if Instant::now() >= until {
            return Err(io::Error::other("Xvnc did not listen"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The `Cookie` header music.youtube.com gets from the profile in `profile`, when it holds a
/// signed-in session. Firefox keeps its cookie database open, so a copy is read.
pub fn youtube_session(profile: &Path) -> Option<String> {
    let copy = profile.join("read");
    fs::create_dir_all(&copy).ok()?;
    let db = copy.join("cookies.sqlite");
    fs::copy(profile.join("cookies.sqlite"), &db).ok()?;
    let wal = copy.join("cookies.sqlite-wal");
    if fs::copy(profile.join("cookies.sqlite-wal"), &wal).is_err() {
        let _ = fs::remove_file(&wal);
    }
    let header = cookie_header(&db).map_err(|e| eprintln!("account: browser cookies not read ({e})")).ok()?;
    yt::Cookies::parse(&header).signed_in().then_some(header)
}

/// The first-party cookies music.youtube.com is sent, the more specific host's last so they win.
fn cookie_header(db: &Path) -> rusqlite::Result<String> {
    let db = rusqlite::Connection::open(db)?;
    let mut rows = db.prepare(
        "SELECT name, value FROM moz_cookies
         WHERE originAttributes = '' AND host IN ('.youtube.com', 'youtube.com', '.music.youtube.com', 'music.youtube.com')
         ORDER BY length(host), id",
    )?;
    let pairs = rows.query_map([], |row| Ok(format!("{}={}", row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    Ok(yt::Cookies::parse(&pairs.collect::<rusqlite::Result<Vec<_>>>()?.join("; ")).header())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(rows: &[(&str, &str, &str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("octo-ytmusic-browser-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = rusqlite::Connection::open(dir.join("cookies.sqlite")).unwrap();
        db.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE moz_cookies (id INTEGER PRIMARY KEY, originAttributes TEXT NOT NULL DEFAULT '', name TEXT, value TEXT, host TEXT, path TEXT);").unwrap();
        for (host, name, value, origin) in rows {
            db.execute("INSERT INTO moz_cookies (originAttributes, name, value, host, path) VALUES (?1, ?2, ?3, ?4, '/')", [origin, name, value, host]).unwrap();
        }
        // Left open, as Firefox keeps it: the rows are still in the WAL.
        std::mem::forget(db);
        dir
    }

    #[test]
    fn the_session_is_youtube_s_first_party_cookies() {
        let dir = profile(&[
            (".google.com", "SAPISID", "google", ""),
            (".youtube.com", "SAPISID", "sapi", ""),
            ("www.youtube.com", "PREF", "www", ""),
            (".youtube.com", "SID", "sid", "^partitionKey=%28https%2Cexample.com%29"),
            ("music.youtube.com", "SAPISID", "music", ""),
            (".youtube.com", "SID", "sid", ""),
        ]);
        assert_eq!(youtube_session(&dir).as_deref(), Some("SAPISID=music; SID=sid"));
    }

    #[test]
    fn no_session_before_youtube_signs_in() {
        assert_eq!(youtube_session(&profile(&[(".google.com", "SAPISID", "google", ""), (".youtube.com", "VISITOR_INFO1_LIVE", "v", "")])), None);
        let empty = std::env::temp_dir().join(format!("octo-ytmusic-browser-none-{}", std::process::id()));
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(youtube_session(&empty), None, "Firefox has written no cookies yet");
    }
}
