//! Keep recent YouTube covers and fetch a screenful ahead. Long playlists leave the rest
//! for direct requests so they cannot fill the work queue for minutes.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};

use innertube_music as yt;

/// Stock octo-fiesta browses at 640 pixels and embeds 1280 pixels in downloads.
pub const DISPLAY: u32 = 640;
pub const LARGE: u32 = 1280;

/// JPEG quality asked of Google's image servers: 80 is about 40% lighter than its 90, alike to the eye.
const QUALITY: u32 = 80;

/// The most bytes of images kept: some 250 covers at both sizes.
const KEPT_BYTES: usize = 64 * 1024 * 1024;

/// The URL of thumbnail `base` at `px` square, as light as looks the same.
pub fn url(base: &str, px: u32) -> String {
    yt::thumbnail_url(base, px).replace("-l90-", &format!("-l{QUALITY}-"))
}

/// JPEG quality a cropped cover is written at.
const CROPPED_QUALITY: u8 = 85;

/// `image` cut to the square at its middle, as a JPEG: a video's still is 16:9, and a client cropping
/// it itself loses its corners, where octo-fiesta marks a cover not yet downloaded. A square image,
/// or one that is not a JPEG it can read, comes as it is.
pub fn square(image: Vec<u8>) -> Vec<u8> {
    use image::ImageDecoder;
    let Ok(jpeg) = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&image)) else { return image };
    let (w, h) = jpeg.dimensions();
    if w == h {
        return image;
    }
    let Ok(decoded) = image::DynamicImage::from_decoder(jpeg) else { return image };
    let side = w.min(h);
    let cropped = decoded.crop_imm((w - side) / 2, (h - side) / 2, side, side).into_rgb8();
    let mut out = Vec::new();
    match image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, CROPPED_QUALITY).encode_image(&cropped) {
        Ok(()) => out,
        Err(_) => image,
    }
}

/// Fetches an image by URL; None when it does not come.
pub type Fetch = dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync;

type Picture = Arc<Vec<u8>>;
type Pending = Arc<OnceLock<Option<Picture>>>;

pub struct Covers {
    kept: Arc<Mutex<Kept>>,
    /// Where URLs to fetch ahead are sent; None fetches nothing ahead.
    ahead: Option<SyncSender<String>>,
}

/// The last images by URL, up to [`KEPT_BYTES`] of them, and the URLs being fetched.
#[derive(Default)]
struct Kept {
    images: HashMap<String, Picture>,
    order: VecDeque<String>,
    bytes: usize,
    asked: HashMap<String, Pending>,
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
        let (send, receive) = sync_channel::<String>(8);
        let receive = Arc::new(Mutex::new(receive));
        for _ in 0..workers {
            let (kept, receive, fetch) = (Arc::clone(&kept), Arc::clone(&receive), Arc::clone(&fetch));
            std::thread::spawn(move || work(&kept, &receive, &*fetch));
        }
        Covers { kept, ahead: Some(send) }
    }

    pub fn get_or_fetch(&self, url: &str, fetch: impl FnOnce() -> Option<Vec<u8>>) -> Option<Picture> {
        load(&self.kept, url, fetch)
    }

    #[cfg(test)]
    pub fn get(&self, url: &str) -> Option<Arc<Vec<u8>>> {
        self.kept.lock().unwrap().images.get(url).cloned()
    }

    #[cfg(test)]
    pub fn keep(&self, url: &str, image: Vec<u8>) -> Arc<Vec<u8>> {
        self.kept.lock().unwrap().keep(url, image)
    }

    /// Repeated tracks from one album occupy one place in the first screen.
    pub fn warm_rows<'a>(&self, thumbnails: impl Iterator<Item = &'a str>, limit: usize) {
        let mut seen = std::collections::HashSet::new();
        for base in thumbnails.filter(|t| seen.insert(*t)).take(limit) {
            self.warm(url(base, DISPLAY));
        }
    }

    /// Fetches `url` ahead unless it is kept or already being fetched.
    pub fn warm(&self, url: String) {
        let Some(ahead) = &self.ahead else { return };
        let mut kept = self.kept.lock().unwrap();
        if kept.images.contains_key(&url) || kept.asked.contains_key(&url) {
            return;
        }
        kept.asked.insert(url.clone(), Pending::default());
        if let Err(TrySendError::Full(url) | TrySendError::Disconnected(url)) = ahead.try_send(url) {
            kept.asked.remove(&url);
        }
    }
}

impl Kept {
    fn keep(&mut self, url: &str, image: Vec<u8>) -> Arc<Vec<u8>> {
        let image = Arc::new(image);
        self.bytes += image.len();
        match self.images.insert(url.to_string(), Arc::clone(&image)) {
            Some(old) => self.bytes -= old.len(),
            None => self.order.push_back(url.to_string()),
        }
        while self.bytes > KEPT_BYTES {
            let Some(oldest) = self.order.pop_front() else { break };
            if let Some(old) = self.images.remove(&oldest) {
                self.bytes -= old.len();
            }
        }
        image
    }
}

/// A direct request can start a queued fetch or share the one already on the wire.
fn load(kept: &Mutex<Kept>, url: &str, fetch: impl FnOnce() -> Option<Vec<u8>>) -> Option<Picture> {
    let pending = {
        let mut kept = kept.lock().unwrap();
        if let Some(image) = kept.images.get(url) {
            return Some(Arc::clone(image));
        }
        Arc::clone(kept.asked.entry(url.to_string()).or_default())
    };
    pending.get_or_init(|| {
        let image = fetch();
        let mut kept = kept.lock().unwrap();
        kept.asked.remove(url);
        image.map(|bytes| kept.keep(url, bytes))
    }).clone()
}

fn work(kept: &Mutex<Kept>, receive: &Mutex<Receiver<String>>, fetch: &Fetch) {
    loop {
        let Ok(url) = receive.lock().unwrap().recv() else { return };
        load(kept, &url, || fetch(&url));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_large_playlist_cannot_queue_all_its_covers() {
        let (started, waiting) = sync_channel(1);
        let (resume, gate) = sync_channel::<()>(0);
        let gate = Mutex::new(gate);
        let covers = Covers::ahead(1, Arc::new(move |_| {
            let _ = started.try_send(());
            let _ = gate.lock().unwrap().recv();
            None
        }));
        covers.warm("first".into());
        waiting.recv().unwrap();
        for n in 0..4000 {
            covers.warm(n.to_string());
        }
        let count = covers.kept.lock().unwrap().asked.len();
        assert_eq!(covers.get_or_fetch("3999", || Some(vec![1])).unwrap().as_slice(), &[1]);
        drop(resume);
        assert_eq!(count, 9, "one active fetch and eight waiting");
    }

    #[test]
    fn opening_a_queued_cover_does_not_fetch_it_twice() {
        let (send, receive) = sync_channel(2);
        let covers = Covers { kept: Arc::default(), ahead: Some(send) };
        covers.warm("a".into());
        assert_eq!(covers.get_or_fetch("a", || Some(vec![1])).unwrap().as_slice(), &[1]);
        let kept = Arc::clone(&covers.kept);
        drop(covers);
        work(&kept, &Mutex::new(receive), &|_| panic!("already fetched"));
    }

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
        let quarter = KEPT_BYTES / 4;
        for i in 0..5 {
            covers.keep(&i.to_string(), vec![0; quarter]);
        }
        assert!(covers.get("0").is_none() && covers.get("1").is_some() && covers.get("4").is_some(), "the oldest let go past the bound");
        covers.warm("x".into());
        assert!(covers.get("x").is_none(), "without workers nothing is fetched ahead");
    }

    /// A 16:9 still becomes its middle square, its sides cut off; a square cover and what is not a
    /// JPEG stay as they are.
    #[test]
    fn a_wide_cover_is_cut_to_its_middle_square() {
        let jpeg = |img: image::RgbImage| {
            let mut out = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95).encode_image(&img).unwrap();
            out
        };
        // Red sides around a white middle.
        let wide = jpeg(image::RgbImage::from_fn(160, 90, |x, _| if (35..125).contains(&x) { image::Rgb([255, 255, 255]) } else { image::Rgb([255, 0, 0]) }));
        let cut = image::load_from_memory(&square(wide)).unwrap().into_rgb8();
        assert_eq!(cut.dimensions(), (90, 90));
        assert!(cut.pixels().all(|p| p.0.iter().all(|&c| c > 200)), "only the middle is left");
        let already = jpeg(image::RgbImage::new(64, 64));
        assert_eq!(square(already.clone()), already);
        assert_eq!(square(b"not an image".to_vec()), b"not an image");
    }

    #[test]
    fn a_lighter_jpeg_of_the_same_size() {
        assert_eq!(url("https://lh3.googleusercontent.com/abc", 640), "https://lh3.googleusercontent.com/abc=w640-h640-p-l80-rj");
    }
}
