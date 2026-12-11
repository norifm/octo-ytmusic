//! YouTube covers, kept in memory and fetched ahead. octo-fiesta fetches a cover only when a client
//! asks for it, and from a phone that fetch from Google takes about a second; a search or a page shows
//! dozens. So every cover this server lists is fetched right away in the background, a few at a time,
//! and octo-fiesta's fetch is answered from memory.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use innertube_music as yt;

/// The size octo-fiesta fetches a cover at for browsing (`640x640.jpg`); a download's is 1280.
pub const BROWSE_PX: u32 = 640;

/// JPEG quality asked of Google's image servers: 80 is about 40% lighter than its 90, alike to the eye.
const QUALITY: u32 = 80;

/// About 80 KB each at 640 px: some 40 MB.
const KEPT: usize = 500;

/// The URL of thumbnail `base` at `px` square, as light as looks the same.
pub fn url(base: &str, px: u32) -> String {
    yt::thumbnail_url(base, px).replace("-l90-", &format!("-l{QUALITY}-"))
}

/// Fetches an image by URL; None when it does not come.
pub type Fetch = dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync;

pub struct Covers {
    kept: Arc<Mutex<Kept>>,
    /// Where URLs to fetch ahead are sent; None fetches nothing ahead.
    ahead: Option<Sender<String>>,
}

/// The last [`KEPT`] images by URL, and the URLs being fetched.
#[derive(Default)]
struct Kept {
    images: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    asked: HashSet<String>,
}

impl Covers {
    /// Covers kept as they are fetched, none fetched ahead.
    #[cfg(test)]
    pub fn new() -> Self {
        Covers { kept: Arc::default(), ahead: None }
    }

    /// Covers fetched ahead by `workers` threads with `fetch`.
    pub fn ahead(workers: usize, fetch: Arc<Fetch>) -> Self {
        let kept: Arc<Mutex<Kept>> = Arc::default();
        let (send, receive) = channel::<String>();
        let receive = Arc::new(Mutex::new(receive));
        for _ in 0..workers {
            let (kept, receive, fetch) = (Arc::clone(&kept), Arc::clone(&receive), Arc::clone(&fetch));
            std::thread::spawn(move || work(&kept, &receive, &*fetch));
        }
        Covers { kept, ahead: Some(send) }
    }

    pub fn get(&self, url: &str) -> Option<Arc<Vec<u8>>> {
        self.kept.lock().unwrap().images.get(url).cloned()
    }

    pub fn keep(&self, url: &str, image: Vec<u8>) -> Arc<Vec<u8>> {
        self.kept.lock().unwrap().keep(url, image)
    }

    /// Fetches `url` ahead unless it is kept or already being fetched.
    pub fn warm(&self, url: String) {
        let Some(ahead) = &self.ahead else { return };
        let mut kept = self.kept.lock().unwrap();
        if kept.images.contains_key(&url) || !kept.asked.insert(url.clone()) {
            return;
        }
        drop(kept);
        let _ = ahead.send(url);
    }
}

impl Kept {
    fn keep(&mut self, url: &str, image: Vec<u8>) -> Arc<Vec<u8>> {
        let image = Arc::new(image);
        if self.images.insert(url.to_string(), Arc::clone(&image)).is_none() {
            self.order.push_back(url.to_string());
        }
        while self.order.len() > KEPT {
            if let Some(old) = self.order.pop_front() {
                self.images.remove(&old);
            }
        }
        image
    }
}

fn work(kept: &Mutex<Kept>, receive: &Mutex<Receiver<String>>, fetch: &Fetch) {
    loop {
        let Ok(url) = receive.lock().unwrap().recv() else { return };
        let image = fetch(&url);
        let mut kept = kept.lock().unwrap();
        kept.asked.remove(&url);
        if let Some(image) = image {
            kept.keep(&url, image);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_warmed_cover_is_kept_once_fetched() {
        let fetched = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&fetched);
        let covers = Covers::ahead(2, Arc::new(move |u: &str| {
            log.lock().unwrap().push(u.to_string());
            Some(u.as_bytes().to_vec())
        }));
        covers.warm("a".into());
        covers.warm("a".into());
        let start = Instant::now();
        while covers.get("a").is_none() && start.elapsed() < Duration::from_secs(5) {
            std::thread::yield_now();
        }
        assert_eq!(covers.get("a").as_deref().map(Vec::as_slice), Some(&b"a"[..]));
        covers.warm("a".into());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(*fetched.lock().unwrap(), ["a"], "fetched once");
    }

    #[test]
    fn the_oldest_are_let_go() {
        let covers = Covers::new();
        for i in 0..=KEPT {
            covers.keep(&i.to_string(), vec![0]);
        }
        assert!(covers.get("0").is_none() && covers.get("1").is_some() && covers.get(&KEPT.to_string()).is_some());
        covers.warm("x".into());
        assert!(covers.get("x").is_none(), "without workers nothing is fetched ahead");
    }

    #[test]
    fn a_lighter_jpeg_of_the_same_size() {
        assert_eq!(url("https://lh3.googleusercontent.com/abc", 640), "https://lh3.googleusercontent.com/abc=w640-h640-p-l80-rj");
    }
}
