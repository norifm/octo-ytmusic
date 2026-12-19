//! A cover put into YouTube's AAC before octo-fiesta downloads it. octo-fiesta's Tidal provider fetches a
//! cover from `resources.tidal.com` only, which has none of YouTube's, and keeps a cover already in the
//! file when its own fetch fails; so a song lands in the library with its cover whichever way it came.
//!
//! YouTube's AAC is fragmented MP4: `ftyp`, `moov` (no samples of its own), `sidx`, then `moof`/`mdat`
//! pairs. Fragments find their data from their own `moof` and `sidx` counts from its own end, so a
//! longer `moov` moves nothing they point at.

/// Read through the movie box so tagging can start before the first media
/// fragment arrives. Keep the original prefix even if a box is unsupported.
pub fn movie_header(input: &mut impl std::io::Read, length: u64) -> std::io::Result<Vec<u8>> {
    let limit = length.min(64 * 1024) as usize;
    let mut bytes = Vec::new();
    for kind in [b"ftyp", b"moov"] {
        let start = bytes.len();
        if start + 8 > limit {
            break;
        }
        let mut header = [0; 8];
        input.read_exact(&mut header)?;
        bytes.extend_from_slice(&header);
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if &header[4..] != kind || !(8..=limit - start).contains(&size) {
            break;
        }
        bytes.resize(start + size, 0);
        input.read_exact(&mut bytes[start + 8..])?;
    }
    Ok(bytes)
}

/// `head` (the file's first bytes, its `ftyp` and `moov` among them) with `cover` in its `moov`'s
/// `udta`, retaining all media already read. None when `head` does not hold the
/// whole `moov`, the file is not fragmented, or the cover is not a JPEG or PNG: the file is then sent
/// as it is.
pub fn with_cover(head: &[u8], cover: &[u8]) -> Option<Vec<u8>> {
    let image_type: u32 = match cover {
        [0xff, 0xd8, ..] => 13,
        [0x89, b'P', b'N', b'G', ..] => 14,
        _ => return None,
    };
    let (ftyp, moov) = (boxes(head).next()?, boxes(head).nth(1)?);
    if ftyp.0 != *b"ftyp" || moov.0 != *b"moov" {
        return None;
    }
    let children: Vec<_> = boxes(moov.1).collect();
    // Without `mvex` the samples are found by offsets from the file's start (`stco`), which a longer
    // `moov` would break.
    if !children.iter().any(|(kind, _)| kind == b"mvex") {
        return None;
    }
    let mut body = Vec::new();
    for (kind, content) in children.iter().filter(|(kind, _)| kind != b"udta") {
        body.extend(boxed(kind, content));
    }
    body.extend(udta(image_type, cover));

    let mut out = head[..8 + ftyp.1.len()].to_vec();
    out.extend(boxed(b"moov", &body));
    out.extend_from_slice(&head[16 + ftyp.1.len() + moov.1.len()..]);
    Some(out)
}

/// `udta` › `meta` › `hdlr` (iTunes metadata) and `ilst` › `covr` › `data`.
fn udta(image_type: u32, cover: &[u8]) -> Vec<u8> {
    let data = [&image_type.to_be_bytes()[..], &[0; 4], cover].concat();
    let ilst = boxed(b"ilst", &boxed(b"covr", &boxed(b"data", &data)));
    let hdlr = boxed(b"hdlr", &[&[0; 8][..], b"mdir", b"appl", &[0; 9]].concat());
    let meta = boxed(b"meta", &[&[0; 4][..], &hdlr, &ilst].concat());
    boxed(b"udta", &meta)
}

fn boxed(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + content.len()).expect("a box under 4 GiB");
    [&size.to_be_bytes()[..], kind, content].concat()
}

/// The boxes laid one after another in `bytes`, as (kind, content), up to the first that is cut off
/// or has a size this does not read (64-bit, or to the end).
fn boxes(bytes: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let kind: [u8; 4] = rest.get(4..8)?.try_into().ok()?;
        let content = rest.get(8..Some(size).filter(|s| *s >= 8)?)?;
        rest = &rest[size..];
        Some((kind, content))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fragmented file as YouTube lays it out, small: `moof` points at its `mdat` from itself.
    fn file(with_mvex: bool) -> Vec<u8> {
        let mut moov = boxed(b"mvhd", &[1; 100]);
        if with_mvex {
            moov.extend(boxed(b"mvex", &boxed(b"trex", &[0; 24])));
        }
        moov.extend(boxed(b"trak", &[2; 50]));
        moov.extend(boxed(b"udta", &boxed(b"meta", &[3; 20])));
        [boxed(b"ftyp", b"dash\0\0\0\0iso6mp41"), boxed(b"moov", &moov), boxed(b"sidx", &[4; 30]), boxed(b"moof", &[5; 40]), boxed(b"mdat", &[6; 64])].concat()
    }

    const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 9, 9, 9];

    #[test]
    fn the_cover_goes_into_moov_and_the_rest_follows_unchanged() {
        let original = file(true);
        let moov_end = boxes(&original).take(2).map(|(_, c)| 8 + c.len()).sum::<usize>();
        let head = with_cover(&original[..moov_end + 10], JPEG).unwrap();
        let whole = [&head[..], &original[moov_end + 10..]].concat();
        let kinds: Vec<[u8; 4]> = boxes(&whole).map(|(k, _)| k).collect();
        assert_eq!(kinds, [*b"ftyp", *b"moov", *b"sidx", *b"moof", *b"mdat"]);
        assert!(whole.ends_with(&original[original.len() - 72..]), "sidx, moof and mdat byte for byte");

        let moov = boxes(&whole).nth(1).unwrap().1;
        let inner: Vec<[u8; 4]> = boxes(moov).map(|(k, _)| k).collect();
        assert_eq!(inner, [*b"mvhd", *b"mvex", *b"trak", *b"udta"], "YouTube's udta replaced");
        let udta = boxes(moov).last().unwrap().1;
        let meta = boxes(udta).next().unwrap().1;
        let (hdlr, ilst) = (boxes(&meta[4..]).next().unwrap(), boxes(&meta[4..]).nth(1).unwrap());
        assert_eq!((&hdlr.0, &hdlr.1[8..12]), (b"hdlr", &b"mdir"[..]));
        let data = boxes(boxes(ilst.1).next().unwrap().1).next().unwrap();
        assert_eq!(data.0, *b"data");
        assert_eq!((&data.1[..4], &data.1[8..]), (&13u32.to_be_bytes()[..], JPEG));
    }

    #[test]
    fn a_file_it_cannot_safely_change_is_left_alone() {
        assert_eq!(with_cover(&file(false), JPEG), None, "not fragmented: stco counts from the start");
        assert_eq!(with_cover(&file(true)[..60], JPEG), None, "moov not all in the head");
        assert_eq!(with_cover(&file(true), b"RIFF....WEBP"), None, "WebP has no covr type");
    }
}
