//! Numbers for YouTube's ids. The imitated API names songs, albums and artists by 64-bit integers (playlists by a string, here the same number);
//! YouTube by strings (`dQw4w9WgXcQ`, `MPREb_…`, `UC…`). Each string gets a number derived from it, and
//! the pairs are kept in a file: octo-fiesta stores the numbers in its mappings, so they must outlive a
//! restart.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Song,
    Album,
    Artist,
    Playlist,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Song => "song",
            Kind::Album => "album",
            Kind::Artist => "artist",
            Kind::Playlist => "playlist",
        }
    }

    fn from_tag(tag: &str) -> Option<Kind> {
        [Kind::Song, Kind::Album, Kind::Artist, Kind::Playlist].into_iter().find(|k| k.tag() == tag)
    }
}

/// Each number given out, by kind, and the YouTube id it stands for.
type Known = HashMap<(Kind, i64), String>;

pub struct Ids {
    file: PathBuf,
    /// The numbers known, and the file new ones are added to, held open: a search gives out a hundred.
    known: Mutex<(Known, Option<File>)>,
}

impl Ids {
    /// The numbers kept in `file` (one `kind<TAB>number<TAB>youtube id` per line); none when it is missing.
    pub fn open(file: PathBuf) -> io::Result<Ids> {
        let mut known = HashMap::new();
        match File::open(&file) {
            Ok(f) => {
                for line in BufReader::new(f).lines() {
                    let line = line?;
                    let mut fields = line.split('\t');
                    if let (Some(kind), Some(Ok(number)), Some(id)) = (fields.next().and_then(Kind::from_tag), fields.next().map(str::parse), fields.next()) {
                        known.insert((kind, number), id.to_string());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Ids { file, known: Mutex::new((known, None)) })
    }

    /// The number for YouTube id `youtube`, kept on first sight.
    pub fn number(&self, kind: Kind, youtube: &str) -> i64 {
        let number = hash(kind, youtube);
        let mut guard = self.known.lock().unwrap();
        let (known, file) = &mut *guard;
        if known.contains_key(&(kind, number)) {
            return number;
        }
        known.insert((kind, number), youtube.to_string());
        let line = format!("{}\t{number}\t{youtube}\n", kind.tag());
        if file.is_none() {
            *file = OpenOptions::new().create(true).append(true).open(&self.file).map_err(|e| eprintln!("cannot open {}: {e}", self.file.display())).ok();
        }
        if let Some(f) = file {
            if let Err(e) = f.write_all(line.as_bytes()) {
                eprintln!("could not keep id {youtube} in {}: {e}", self.file.display());
            }
        }
        number
    }

    /// The YouTube id given `number`; None when this server never gave it out.
    pub fn youtube(&self, kind: Kind, number: i64) -> Option<String> {
        self.known.lock().unwrap().0.get(&(kind, number)).cloned()
    }
}

/// FNV-1a over the kind and the id, as a positive number: the same id gets the same number on every
/// server, so a lost file loses only the way back.
fn hash(kind: Kind, id: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in kind.tag().bytes().chain(*b":").chain(id.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h & i64::MAX as u64) as i64
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A fresh file under the system's temporary folder, named after the test.
    pub fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("octo-ytmusic-{}-{name}.tsv", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn a_number_leads_back_to_its_id_after_a_restart() {
        let file = scratch("restart");
        let ids = Ids::open(file.clone()).unwrap();
        let song = ids.number(Kind::Song, "dQw4w9WgXcQ");
        let artist = ids.number(Kind::Artist, "UCuAXFkgsw1L7xaCfnd5JJOw");
        assert_eq!(ids.number(Kind::Song, "dQw4w9WgXcQ"), song, "stable");
        assert!(song > 0 && artist > 0);

        let reopened = Ids::open(file.clone()).unwrap();
        assert_eq!(reopened.youtube(Kind::Song, song).as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(reopened.youtube(Kind::Artist, artist).as_deref(), Some("UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert_eq!(reopened.youtube(Kind::Album, song), None, "a song's number is no album's");
        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), 2, "each id written once");
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn the_same_id_of_another_kind_is_another_number() {
        assert_ne!(hash(Kind::Song, "x"), hash(Kind::Album, "x"));
    }
}
