//! The YouTube account the bridge browses as, the way nori's YouTube Music plugin keeps one: a browser
//! session's cookies, taken from the sign-in browser (browser.rs) or pasted, kept in a file, rotated as a browser rotates them, and
//! given up only when YouTube refuses them. A song is played as a visitor, and as the account
//! when YouTube refuses the visitor.

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use innertube_music as yt;
use serde::{Deserialize, Serialize};

use crate::youtube::{run, Failure, YouTube};

/// How often a signed-in session is looked at: its changed cookies saved, its rotation done when due.
const LOOK_EVERY: Duration = Duration::from_secs(60);

/// The session as kept in the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Kept {
    /// The `Cookie` header's value.
    cookies: String,
    /// When the cookies were last rotated (Unix seconds).
    rotated_at: u64,
    /// The account's name, as YouTube shows it.
    name: String,
    /// YouTube refused the cookies: browsing is a visitor's until someone signs in again.
    ended: bool,
}

/// What the account page shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    SignedOut,
    SignedIn(String),
    Ended(String),
}

/// Why a sign-in changed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The text holds no signed-in session's cookies.
    NoSession,
    /// YouTube did not take them.
    Refused,
    /// YouTube could not be asked.
    Unreachable(String),
}

pub struct Account<H> {
    youtube: Arc<YouTube<H>>,
    file: PathBuf,
    /// Held across a rotation or a sign-in: one change to the session at a time.
    kept: Mutex<Option<Kept>>,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl<H: yt::Http + Send + Sync + 'static> Account<H>
where
    H::Error: std::fmt::Display,
{
    /// The session kept in `file`, signed in on `youtube` unless it ended. A file that cannot be read
    /// is reported and taken as no session: the page then asks for one.
    pub fn open(youtube: Arc<YouTube<H>>, file: PathBuf) -> Arc<Self> {
        let kept = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice::<Kept>(&bytes).map_err(|e| eprintln!("account: {} is not a session ({e}), signed out", file.display())).ok(),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => {
                eprintln!("account: cannot read {} ({e}), signed out", file.display());
                None
            }
        };
        if let Some(k) = kept.as_ref().filter(|k| !k.ended) {
            youtube.tube.set_cookies(Some(yt::Cookies::parse(&k.cookies)));
            eprintln!("account: browsing as {}", k.name);
        }
        Arc::new(Account { youtube, file, kept: Mutex::new(kept) })
    }

    pub fn state(&self) -> State {
        match &*self.kept.lock().unwrap() {
            None => State::SignedOut,
            Some(k) if k.ended => State::Ended(k.name.clone()),
            Some(k) => State::SignedIn(k.name.clone()),
        }
    }

    /// Signs in with a browser session's cookies (a `Cookie` header or a cookies.txt), checked by asking
    /// YouTube for the account's name. A refusal leaves the session as it was.
    pub fn sign_in(&self, text: &str) -> Result<String, Refusal> {
        let jar = yt::Cookies::parse(text);
        if !jar.signed_in() {
            return Err(Refusal::NoSession);
        }
        let mut kept = self.kept.lock().unwrap();
        // Asked apart: the bridge's own requests keep their session unless YouTube takes these.
        let probe = yt::InnerTube::default();
        probe.set_cookies(Some(jar));
        let name = run(probe.account_name(&self.youtube.http)).map_err(|e| match e {
            yt::Error::SignedOut | yt::Error::Refused | yt::Error::Status(401 | 403) => Refusal::Refused,
            e => Refusal::Unreachable(why(e)),
        })?;
        let cookies = probe.cookies().map(|c| c.header()).unwrap_or_default();
        self.youtube.tube.set_cookies(Some(yt::Cookies::parse(&cookies)));
        // Fresh from the browser: it was just rotated.
        self.keep(&mut kept, Some(Kept { cookies, rotated_at: unix_now(), name: name.clone(), ended: false }));
        eprintln!("account: signed in as {name}");
        Ok(name)
    }

    /// Forgets the session here; the browser that gave it is not signed out.
    pub fn sign_out(&self) {
        let mut kept = self.kept.lock().unwrap();
        self.youtube.tube.set_cookies(None);
        self.keep(&mut kept, None);
        eprintln!("account: signed out");
    }

    /// Saves cookies YouTube changed and rotates the session when due, as a browser with the page open
    /// would. A refused rotation ends the session; any other failure is tried again at the next look.
    pub fn look(&self, now: u64) {
        let mut kept = self.kept.lock().unwrap();
        let Some(k) = kept.clone().filter(|k| !k.ended) else { return };
        let tube = &self.youtube.tube;
        if !yt::auth::rotation_due(k.rotated_at, now) {
            if let Some(changed) = tube.take_changed() {
                self.keep(&mut kept, Some(Kept { cookies: changed.header(), ..k }));
            }
            return;
        }
        match run(tube.rotate(&self.youtube.http)) {
            Ok(_) => {
                tube.take_changed();
                let cookies = tube.cookies().map_or(k.cookies.clone(), |c| c.header());
                self.keep(&mut kept, Some(Kept { cookies, rotated_at: now, ..k }));
            }
            Err(yt::Error::SignedOut) => {
                eprintln!("account: YouTube ended {}'s session; sign in again on the account page", k.name);
                self.keep(&mut kept, Some(Kept { ended: true, ..k }));
            }
            Err(e) => eprintln!("account: not rotated ({}), tried again in a minute", why(e)),
        }
    }

    /// Looks at the session every [`LOOK_EVERY`] for as long as the bridge runs.
    pub fn keep_fresh(self: &Arc<Self>) {
        let me = Arc::clone(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(LOOK_EVERY);
            me.look(unix_now());
        });
    }

    /// Sets the session in memory and in the file at once; None removes the file. Home and the library
    /// are asked anew when the account changes. A file that cannot be written is reported: the session
    /// then lasts until the bridge stops.
    fn keep(&self, kept: &mut Option<Kept>, new: Option<Kept>) {
        let account_changed = kept.as_ref().map(|k| (&k.name, k.ended)) != new.as_ref().map(|k| (&k.name, k.ended));
        let written = match &new {
            Some(k) => write_private(&self.file, &serde_json::to_vec_pretty(k).expect("a session serializes")),
            None => fs::remove_file(&self.file).or_else(|e| if e.kind() == ErrorKind::NotFound { Ok(()) } else { Err(e) }),
        };
        if let Err(e) = written {
            eprintln!("account: cannot save the session in {} ({e})", self.file.display());
        }
        *kept = new;
        if account_changed {
            self.youtube.forget_account_pages();
        }
    }
}

/// Writes `bytes` to `file` through a file beside it, readable by this user alone.
fn write_private(file: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut beside = file.as_os_str().to_owned();
    beside.push(".new");
    let beside = PathBuf::from(beside);
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&beside)?, bytes)?;
    fs::rename(&beside, file)
}

/// What went wrong with a call, for the log.
fn why<E: std::fmt::Display>(e: yt::Error<E>) -> String {
    match Failure::from(e) {
        Failure::NotFound(m) | Failure::Refused(m) | Failure::Upstream(m) => m,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::youtube::tests::{fixture, Fake};

    const SESSION: &str = "SAPISID=sapi; __Secure-3PAPISID=sapi3; SID=sid";

    fn file() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("octo-ytmusic-account-{}-{:?}", std::process::id(), std::thread::current().id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("session.json");
        let _ = fs::remove_file(&file);
        file
    }

    fn kept(file: &std::path::Path) -> Option<Kept> {
        fs::read(file).ok().map(|b| serde_json::from_slice(&b).unwrap())
    }

    #[test]
    fn a_sign_in_is_checked_kept_and_survives_a_restart() {
        let file = file();
        let account = Account::open(YouTube::new(Fake::new(vec![(200, fixture("account_menu"))])), file.clone());
        assert_eq!(account.sign_in(&format!("Cookie: {SESSION}")), Ok("Ann Example".into()));
        assert_eq!(account.state(), State::SignedIn("Ann Example".into()));
        assert_eq!(kept(&file).unwrap().cookies, SESSION);
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);

        let again = Account::open(YouTube::new(Fake::new(Vec::new())), file.clone());
        assert_eq!(again.state(), State::SignedIn("Ann Example".into()));
        assert_eq!(again.youtube.tube.cookies().unwrap().header(), SESSION, "requests go signed in");
    }

    #[test]
    fn a_failed_sign_in_changes_nothing() {
        let file = file();
        let account = Account::open(YouTube::new(Fake::new(vec![(200, fixture("signed_out")), (401, Vec::new())])), file.clone());
        assert_eq!(account.sign_in("VISITOR_INFO1_LIVE=v; YSC=w"), Err(Refusal::NoSession));
        assert_eq!(account.sign_in(SESSION), Err(Refusal::Refused));
        assert!(matches!(account.sign_in(SESSION), Err(Refusal::Unreachable(_))), "out of answers: the network is down");
        assert_eq!(account.state(), State::SignedOut);
        assert_eq!(account.youtube.tube.cookies(), None);
        assert!(!file.exists());
    }

    #[test]
    fn a_damaged_file_is_no_session() {
        let file = file();
        fs::write(&file, b"{ not json").unwrap();
        let account = Account::open(YouTube::new(Fake::new(Vec::new())), file);
        assert_eq!(account.state(), State::SignedOut);
        assert_eq!(account.youtube.tube.cookies(), None);
    }

    #[test]
    fn a_due_rotation_is_saved_and_a_refused_one_ends_the_session() {
        let file = file();
        let rotate_every = yt::auth::ROTATE_EVERY.as_secs();
        let k = Kept { cookies: SESSION.into(), rotated_at: 1_000, name: "Ann".into(), ended: false };
        fs::write(&file, serde_json::to_vec(&k).unwrap()).unwrap();
        let account = Account::open(YouTube::new(Fake::new(vec![(200, Vec::new()), (401, Vec::new())])), file.clone());

        account.look(1_000 + rotate_every - 1);
        assert!(account.youtube.http.asked.lock().unwrap().is_empty(), "not yet due");
        account.look(1_000 + rotate_every);
        assert_eq!(kept(&file).unwrap().rotated_at, 1_000 + rotate_every);

        account.look(1_000 + 2 * rotate_every);
        assert_eq!(account.state(), State::Ended("Ann".into()));
        assert!(kept(&file).unwrap().ended, "ended across a restart too");
        assert_eq!(account.youtube.tube.cookies(), None, "browsing as a visitor");
        account.look(1_000 + 3 * rotate_every);
        assert_eq!(account.youtube.http.asked.lock().unwrap().len(), 2, "an ended session is not rotated");
    }

    #[test]
    fn signing_out_forgets_the_session_and_the_account_s_home() {
        let file = file();
        let answers = vec![(200, fixture("account_menu")), (200, fixture("home")), (200, fixture("home_more")), (200, fixture("home")), (200, fixture("home_more"))];
        let account = Account::open(YouTube::new(Fake::routed(answers)), file.clone());
        account.sign_in(SESSION).unwrap();
        account.youtube.search("ytmusic:home").unwrap();
        account.sign_out();
        assert_eq!(account.state(), State::SignedOut);
        assert!(!file.exists());
        account.youtube.search("ytmusic:home").unwrap();
        let asked = account.youtube.http.asked.lock().unwrap();
        let homes: Vec<_> = asked.iter().filter(|r| r.body.as_deref().is_some_and(|b| b.contains("FEmusic_home"))).map(|r| r.header("Cookie").is_some()).collect();
        assert_eq!(homes, [true, false], "the account's Home, then a visitor's asked anew");
    }

    #[test]
    fn the_library_is_empty_signed_out() {
        let account = Account::open(YouTube::new(Fake::new(Vec::new())), file());
        assert_eq!(account.youtube.search("ytmusic:library").unwrap(), yt::SearchResults::default());
        assert!(account.youtube.http.asked.lock().unwrap().is_empty());
    }
}
