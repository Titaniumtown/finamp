//! What an MP4 file says about where its audio really starts and ends.
//!
//! AAC and its relatives come with extra frames at the start (the encoder's
//! lead-in) and padding at the end. An MP4 file records how much to drop in
//! its edit list, and files from iTunes also in an `iTunSMPB` tag, which
//! counts in samples and so is exact whatever clock the file uses. The
//! container reader does not pass either on, so they are read here.

use super::input::ByteSource;

/// The stretch of the decoded audio that is the actual track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gapless {
    /// Frames to drop at the start.
    pub lead: u64,
    /// Frames of real audio after that, when the file says.
    pub frames: Option<u64>,
    /// The clock `lead` and `frames` count in, in ticks per second.
    pub timescale: u32,
    /// Whether `frames` is where the audio ends, to be cut there. False
    /// when it was added up from a file's fragments: that is how long
    /// the track is, but the decoder's own end is kept, as it is when
    /// such a file is played while it arrives and has no length yet.
    pub exact: bool,
}

/// Boxes nested deeper than this are not followed.
const MAX_DEPTH: usize = 8;
/// The most boxes looked at, so a damaged file cannot keep us busy.
const MAX_BOXES: usize = 4096;
/// The largest box payload read into memory.
const MAX_PAYLOAD: u64 = 64 * 1024;

struct Walk<'a> {
    source: &'a mut dyn ByteSource,
    boxes_left: usize,
    movie_timescale: u32,
    /// Per track: (is audio, media timescale, edits as (duration, media time)).
    tracks: Vec<Track>,
    smpb: Option<String>,
    /// The length of a file stored in fragments, on the movie's clock.
    fragments_duration: Option<u64>,
    /// The file is stored in fragments.
    fragmented: bool,
    /// Per track id, the length of a sample where a fragment does not say.
    sample_defaults: Vec<(u32, u32)>,
    /// Where the index ends: fragments come after it.
    index_end: u64,
}

#[derive(Default)]
struct Track {
    audio: bool,
    id: u32,
    timescale: u32,
    edits: Vec<(u64, i64)>,
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

impl Walk<'_> {
    fn read(&mut self, mut offset: u64, buf: &mut [u8]) -> bool {
        let mut done = 0;
        while done < buf.len() {
            match self.source.read_at(offset, &mut buf[done..]) {
                Ok(0) | Err(_) => return false,
                Ok(n) => {
                    done += n;
                    offset += n as u64;
                }
            }
        }
        true
    }

    fn payload(&mut self, from: u64, to: u64) -> Option<Vec<u8>> {
        let len = to.checked_sub(from).filter(|len| *len <= MAX_PAYLOAD)?;
        let mut body = vec![0u8; len as usize];
        self.read(from, &mut body).then_some(body)
    }

    /// For a file that is still arriving: reads `from..to` from end to
    /// end, so that it is fetched as one piece. The index of an MP4 file
    /// is read by hopping about in it, here and then again by the
    /// container reader, and each hop to a part that has not arrived is
    /// a request of its own.
    fn fetch_in_one_go(&mut self, mut from: u64, to: u64) {
        if self.source.ready(from) >= to.saturating_sub(from) {
            return;
        }
        let mut scratch = vec![0u8; 32 * 1024];
        while from < to {
            let want = scratch.len().min((to - from) as usize);
            match self.source.read_at(from, &mut scratch[..want]) {
                Ok(0) | Err(_) => return,
                Ok(n) => from += n as u64,
            }
        }
    }

    /// Goes through the boxes in `from..to`, whose parents are `path`.
    fn boxes(&mut self, mut from: u64, to: u64, path: &mut Vec<[u8; 4]>) {
        while from + 8 <= to && self.boxes_left > 0 {
            self.boxes_left -= 1;
            let mut header = [0u8; 16];
            if !self.read(from, &mut header[..8]) {
                return;
            }
            let kind = [header[4], header[5], header[6], header[7]];
            let (body, end) = match be32(&header) {
                // The box runs to the end of its parent.
                0 => (from + 8, to),
                1 => {
                    if !self.read(from + 8, &mut header[8..]) {
                        return;
                    }
                    (from + 16, from.saturating_add(be64(&header[8..])))
                }
                size => (from + 8, from + u64::from(size)),
            };
            if end < body || end > to {
                return;
            }
            self.one(&kind, body, end, path);
            from = end;
        }
    }

    fn one(&mut self, kind: &[u8; 4], body: u64, end: u64, path: &mut Vec<[u8; 4]>) {
        let inside = |path: &[[u8; 4]], parents: &[&[u8; 4]]| {
            path.len() == parents.len() && path.iter().zip(parents).all(|(a, b)| a == *b)
        };
        let container = match kind {
            b"moov" => path.is_empty(),
            b"trak" | b"udta" | b"mvex" => inside(path, &[b"moov"]),
            b"edts" | b"mdia" => inside(path, &[b"moov", b"trak"]),
            b"meta" => inside(path, &[b"moov", b"udta"]),
            b"ilst" => inside(path, &[b"moov", b"udta", b"meta"]),
            b"----" => inside(path, &[b"moov", b"udta", b"meta", b"ilst"]),
            _ => false,
        };
        if container && path.len() < MAX_DEPTH {
            if kind == b"moov" {
                self.fetch_in_one_go(body, end);
            }
            if kind == b"trak" {
                self.tracks.push(Track::default());
            }
            // `meta` has four bytes of version and flags before its boxes.
            let body = if kind == b"meta" { body + 4 } else { body };
            path.push(*kind);
            if kind == b"----" {
                self.custom_tag(body, end);
            } else {
                self.boxes(body, end, path);
            }
            path.pop();
            if kind == b"mvex" {
                self.fragmented = true;
            }
            if kind == b"moov" {
                self.index_end = end;
                // Everything wanted is in here. What follows is audio, and
                // in a file stored in fragments a great many boxes of it.
                self.boxes_left = 0;
            }
            return;
        }
        match kind {
            b"mvhd" if inside(path, &[b"moov"]) => {
                if let Some(ts) = self.payload(body, end).and_then(|b| timescale(&b)) {
                    self.movie_timescale = ts;
                }
            }
            b"mehd" if inside(path, &[b"moov", b"mvex"]) => {
                // Version and flags, then the length in 32 or 64 bits.
                self.fragments_duration = self.payload(body, end.min(body + 12)).and_then(|b| match b.first()? {
                    0 => Some(u64::from(be32(b.get(4..8)?))),
                    _ => Some(be64(b.get(4..12)?)),
                });
            }
            b"tkhd" if inside(path, &[b"moov", b"trak"]) => {
                // Version and flags, two times (32 or 64 bits each), the id.
                let id = self.payload(body, end.min(body + 24)).and_then(|b| {
                    let at = if *b.first()? == 1 { 20 } else { 12 };
                    b.get(at..at + 4).map(be32)
                });
                if let (Some(id), Some(track)) = (id, self.tracks.last_mut()) {
                    track.id = id;
                }
            }
            b"trex" if inside(path, &[b"moov", b"mvex"]) => {
                // Version and flags, track id, description index, duration.
                if let Some(b) = self.payload(body, end.min(body + 16)).filter(|b| b.len() >= 16) {
                    self.sample_defaults.push((be32(&b[4..8]), be32(&b[12..16])));
                }
            }
            b"mdhd" if inside(path, &[b"moov", b"trak", b"mdia"]) => {
                let ts = self.payload(body, end).and_then(|b| timescale(&b));
                if let (Some(ts), Some(track)) = (ts, self.tracks.last_mut()) {
                    track.timescale = ts;
                }
            }
            b"hdlr" if inside(path, &[b"moov", b"trak", b"mdia"]) => {
                let audio = self.payload(body, end.min(body + 12)).is_some_and(|b| b.len() >= 12 && &b[8..12] == b"soun");
                if let Some(track) = self.tracks.last_mut() {
                    track.audio = audio;
                }
            }
            b"elst" if inside(path, &[b"moov", b"trak", b"edts"]) => {
                let edits = self.payload(body, end).map(|b| edit_list(&b)).unwrap_or_default();
                if let Some(track) = self.tracks.last_mut() {
                    track.edits = edits;
                }
            }
            _ => {}
        }
    }

    /// A free-form tag: `mean`, `name` and `data` boxes. Keeps the value
    /// when the name is `iTunSMPB`.
    fn custom_tag(&mut self, mut from: u64, to: u64) {
        let mut named = false;
        while from + 8 <= to && self.boxes_left > 0 {
            self.boxes_left -= 1;
            let mut header = [0u8; 8];
            if !self.read(from, &mut header) {
                return;
            }
            let size = u64::from(be32(&header));
            let end = from + size;
            if size < 8 || end > to {
                return;
            }
            match &header[4..8] {
                // Four bytes of version and flags, then the text.
                b"name" => named = self.payload(from + 12, end).is_some_and(|b| b == b"iTunSMPB"),
                // Type and locale, four bytes each, then the value.
                b"data" if named => {
                    self.smpb = self.payload(from + 16, end).map(|b| String::from_utf8_lossy(&b).into_owned());
                }
                _ => {}
            }
            from = end;
        }
    }
}

/// The largest fragment header read into memory.
const MAX_FRAGMENT_HEADER: u64 = 4 * 1024 * 1024;
/// The most fragments counted: at a second each, more than a day.
const MAX_FRAGMENTS: usize = 200_000;

/// Adds up the lengths of the samples of track `id` in every fragment
/// from `from` to `to`, on the track's clock. `None` if anything about
/// the fragments is not understood.
fn fragments_length(source: &mut dyn ByteSource, mut from: u64, to: u64, id: u32, default: u32) -> Option<u64> {
    let mut read = |at: u64, buf: &mut [u8]| {
        let mut done = 0;
        while done < buf.len() {
            match source.read_at(at + done as u64, &mut buf[done..]) {
                Ok(0) | Err(_) => return false,
                Ok(n) => done += n,
            }
        }
        true
    };
    let mut total = 0u64;
    let mut seen = 0;
    let mut header = [0u8; 16];
    while from + 8 <= to {
        if !read(from, &mut header[..8]) {
            return None;
        }
        let (body, end) = match be32(&header) {
            0 => (from + 8, to),
            1 => {
                if !read(from + 8, &mut header[8..]) {
                    return None;
                }
                (from + 16, from.checked_add(be64(&header[8..]))?)
            }
            size => (from + 8, from + u64::from(size)),
        };
        if end < body || end > to {
            return None;
        }
        if &header[4..8] == b"moof" {
            seen += 1;
            if seen > MAX_FRAGMENTS || end - body > MAX_FRAGMENT_HEADER {
                return None;
            }
            let mut moof = vec![0u8; (end - body) as usize];
            if !read(body, &mut moof) {
                return None;
            }
            total = total.checked_add(fragment_length(&moof, id, default)?)?;
        }
        from = end;
    }
    (seen > 0).then_some(total)
}

/// The boxes directly inside `bytes`: kind and body.
fn children(bytes: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let header = bytes.get(at..at + 8)?;
        let size = be32(header) as usize;
        let body = bytes.get(at + 8..at.checked_add(size)?)?;
        at += size;
        Some((&header[4..8], body))
    })
}

/// The length of track `id`'s samples in one fragment header.
fn fragment_length(moof: &[u8], id: u32, default: u32) -> Option<u64> {
    let mut total = 0u64;
    for (_, traf) in children(moof).filter(|(kind, _)| *kind == b"traf") {
        let mut each = default;
        let mut ours = false;
        for (kind, body) in children(traf) {
            match kind {
                b"tfhd" => {
                    let flags = be32(body.get(..4)?) & 0x00ff_ffff;
                    ours = be32(body.get(4..8)?) == id;
                    // What comes before the sample length, if present.
                    let mut at = 8;
                    at += if flags & 0x1 != 0 { 8 } else { 0 };
                    at += if flags & 0x2 != 0 { 4 } else { 0 };
                    if flags & 0x8 != 0 {
                        each = be32(body.get(at..at + 4)?);
                    }
                }
                b"trun" if ours => {
                    let flags = be32(body.get(..4)?) & 0x00ff_ffff;
                    let count = be32(body.get(4..8)?) as usize;
                    let mut at = 8usize;
                    at += if flags & 0x1 != 0 { 4 } else { 0 };
                    at += if flags & 0x4 != 0 { 4 } else { 0 };
                    if flags & 0x100 == 0 {
                        total = total.checked_add(u64::from(each).checked_mul(count as u64)?)?;
                        continue;
                    }
                    // Per sample: length, then whichever of size, flags
                    // and offset the flags name.
                    let step = 4 + [0x200, 0x400, 0x800].iter().filter(|f| flags & **f != 0).count() * 4;
                    let rows = body.get(at..at.checked_add(count.checked_mul(step)?)?)?;
                    total = total.checked_add(rows.chunks_exact(step).map(|row| u64::from(be32(row))).sum::<u64>())?;
                }
                _ => {}
            }
        }
    }
    Some(total)
}

/// The timescale from a movie or media header.
fn timescale(body: &[u8]) -> Option<u32> {
    // Version 1 has 64-bit times before it, version 0 32-bit ones.
    let at = if *body.first()? == 1 { 20 } else { 12 };
    body.get(at..at + 4).map(be32).filter(|ts| *ts > 0)
}

fn edit_list(body: &[u8]) -> Vec<(u64, i64)> {
    let mut edits = Vec::new();
    if body.len() < 8 {
        return edits;
    }
    let (wide, count) = (body[0] == 1, be32(&body[4..8]) as usize);
    let step = if wide { 20 } else { 12 };
    for entry in body[8..].chunks_exact(step).take(count.min(64)) {
        edits.push(if wide {
            (be64(entry), be64(&entry[8..]) as i64)
        } else {
            (u64::from(be32(entry)), i64::from(be32(&entry[4..]) as i32))
        });
    }
    edits
}

/// Reads an `iTunSMPB` value: hexadecimal fields, of which the second is
/// the lead-in, the third the padding and the fourth the number of real
/// samples.
fn parse_smpb(text: &str) -> Option<(u64, u64)> {
    let mut fields = text.split_whitespace().map(|f| u64::from_str_radix(f, 16).ok());
    let _zero = fields.next()??;
    let lead = fields.next()??;
    let _padding = fields.next()??;
    let frames = fields.next()??;
    (frames > 0).then_some((lead, frames))
}

/// Where the audio of an MP4 file is, when it comes before the file's
/// index: the bytes of the `mdat` box, from and to. `None` for other
/// files, and for MP4 files with the index first.
pub fn audio_before_index(source: &mut dyn ByteSource) -> Option<(u64, u64)> {
    let len = source.len()?;
    let mut at = 0u64;
    let mut header = [0u8; 16];
    let mut read = |at: u64, buf: &mut [u8]| {
        let mut done = 0;
        while done < buf.len() {
            match source.read_at(at + done as u64, &mut buf[done..]) {
                Ok(0) | Err(_) => return false,
                Ok(n) => done += n,
            }
        }
        true
    };
    for n in 0..64 {
        if at + 8 > len || !read(at, &mut header[..8]) {
            return None;
        }
        let kind = [header[4], header[5], header[6], header[7]];
        if n == 0 && &kind != b"ftyp" {
            return None;
        }
        let (body, end) = match be32(&header) {
            0 => (at + 8, len),
            1 => {
                if !read(at + 8, &mut header[8..]) {
                    return None;
                }
                (at + 16, at.checked_add(be64(&header[8..]))?)
            }
            size => (at + 8, at + u64::from(size)),
        };
        if end < body || end > len {
            return None;
        }
        match &kind {
            b"moov" | b"moof" => return None,
            b"mdat" => return (end < len).then_some((body, end)),
            _ => at = end,
        }
    }
    None
}

/// Looks for gapless information in an MP4 file. Returns `None` for other
/// files and for MP4 files that say nothing.
pub fn gapless(source: &mut dyn ByteSource) -> Option<Gapless> {
    let len = source.len()?;
    let mut start = [0u8; 8];
    let mut walk = Walk {
        source,
        boxes_left: MAX_BOXES,
        movie_timescale: 0,
        tracks: Vec::new(),
        smpb: None,
        fragments_duration: None,
        fragmented: false,
        sample_defaults: Vec::new(),
        index_end: 0,
    };
    if !walk.read(0, &mut start) || &start[4..8] != b"ftyp" {
        return None;
    }
    walk.boxes(0, len, &mut Vec::new());
    let track = walk.tracks.iter().find(|t| t.audio)?;
    if track.timescale == 0 {
        return None;
    }
    if let Some((lead, frames)) = walk.smpb.as_deref().and_then(parse_smpb) {
        return Some(Gapless { lead, frames: Some(frames), timescale: track.timescale, exact: true });
    }
    // Lengths are on the movie's clock, the start on the track's.
    let on_track_clock = |duration: u64| {
        (duration > 0 && walk.movie_timescale > 0)
            .then(|| (u128::from(duration) * u128::from(track.timescale) / u128::from(walk.movie_timescale)) as u64)
    };
    // A file stored in fragments states its whole length apart from the
    // tracks, whose own lengths are then zero.
    let stated = walk.fragments_duration.and_then(on_track_clock);
    // Where it does not, the fragments can be added up, if they are all
    // there: for a file still arriving that would be a request each.
    let was_counted = std::cell::Cell::new(false);
    let counted = || {
        if !walk.fragmented || walk.source.ready(0) < len {
            return None;
        }
        let default = walk.sample_defaults.iter().find(|(id, _)| *id == track.id).map_or(0, |(_, d)| *d);
        let length = fragments_length(walk.source, walk.index_end, len, track.id, default).filter(|n| *n > 0);
        was_counted.set(length.is_some());
        length
    };
    let whole = stated.or_else(counted);
    // An edit with media time -1 is a pause before the audio, not audio.
    let mut real = track.edits.iter().filter(|(_, media_time)| *media_time >= 0);
    let Some(&(duration, media_time)) = real.next() else {
        return whole.map(|frames| Gapless {
            lead: 0,
            frames: Some(frames),
            timescale: track.timescale,
            exact: !was_counted.get(),
        });
    };
    if real.next().is_some() {
        // Several pieces: not something a music file does.
        return None;
    }
    let lead = media_time as u64;
    let from_edit = on_track_clock(duration);
    let frames = from_edit.or(whole.map(|w| w.saturating_sub(lead)));
    Some(Gapless { lead, frames, timescale: track.timescale, exact: from_edit.is_some() || !was_counted.get() })
}

#[cfg(test)]
mod tests {
    use super::super::input::MemoryBytes;
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn the_samples_of_a_fragment_are_added_up() {
        let full = |flags: u32, rest: &[u32]| {
            let mut v = flags.to_be_bytes().to_vec();
            rest.iter().for_each(|n| v.extend_from_slice(&n.to_be_bytes()));
            v
        };
        // Track 2, three samples that each state their length and size.
        let stated = boxed(
            b"traf",
            &[boxed(b"tfhd", &full(0, &[2])), boxed(b"trun", &full(0x301, &[3, 0, 1024, 9, 1024, 9, 1008, 9]))].concat(),
        );
        // Track 2, five samples of the length the fragment gives for all.
        let alike = boxed(
            b"traf",
            &[boxed(b"tfhd", &full(0x8, &[2, 960])), boxed(b"trun", &full(0x201, &[5, 0, 9, 9, 9, 9, 9]))].concat(),
        );
        // Another track, and samples of the length the index gives.
        let other = boxed(b"traf", &[boxed(b"tfhd", &full(0, &[1])), boxed(b"trun", &full(0, &[4]))].concat());
        let plain = boxed(b"traf", &[boxed(b"tfhd", &full(0, &[2])), boxed(b"trun", &full(0, &[4]))].concat());
        let moof = [boxed(b"mfhd", &[0; 8]), stated.clone(), alike, other, plain.clone()].concat();
        assert_eq!(fragment_length(&moof, 2, 512), Some(3056 + 5 * 960 + 4 * 512));
        // A box that is cut off is not counted.
        assert_eq!(fragment_length(&stated[..stated.len() - 6], 2, 512), Some(0));
        let short = boxed(b"traf", &[boxed(b"tfhd", &full(0, &[2])), boxed(b"trun", &full(0x100, &[3, 1024]))].concat());
        assert_eq!(fragment_length(&short, 2, 512), None);

        // Through a whole file: two fragments, each followed by its audio.
        let file = [boxed(b"ftyp", b"iso5"), boxed(b"moof", &stated), boxed(b"mdat", &[0; 27]), boxed(b"moof", &plain)]
            .concat();
        let len = file.len() as u64;
        assert_eq!(fragments_length(&mut MemoryBytes(file.into()), 0, len, 2, 512), Some(3056 + 4 * 512));
    }

    #[test]
    fn audio_ahead_of_the_index_is_found_and_audio_behind_it_is_not() {
        let whole = |parts: &[Vec<u8>]| MemoryBytes(parts.concat().into());
        let (ftyp, free, mdat, moov) =
            (boxed(b"ftyp", b"M4A "), boxed(b"free", &[]), boxed(b"mdat", &[7; 100]), boxed(b"moov", &[0; 40]));
        let mut index_last = whole(&[ftyp.clone(), free.clone(), mdat.clone(), moov.clone()]);
        // From behind the audio box's own header to its end.
        assert_eq!(audio_before_index(&mut index_last), Some((12 + 8 + 8, 12 + 8 + 108)));
        let mut index_first = whole(&[ftyp.clone(), moov.clone(), mdat.clone()]);
        assert_eq!(audio_before_index(&mut index_first), None);
        // No index behind the audio: nothing to get to by passing over it.
        let mut no_index = whole(&[ftyp.clone(), mdat.clone()]);
        assert_eq!(audio_before_index(&mut no_index), None);
        let mut fragments = whole(&[ftyp, boxed(b"moof", &[0; 16]), mdat]);
        assert_eq!(audio_before_index(&mut fragments), None);
        let mut other = MemoryBytes(b"OggS and so on, nothing like it".to_vec().into());
        assert_eq!(audio_before_index(&mut other), None);
    }

    fn header(timescale: u32) -> Vec<u8> {
        let mut body = vec![0u8; 12];
        body.extend_from_slice(&timescale.to_be_bytes());
        body.extend_from_slice(&[0u8; 8]);
        body
    }

    fn file(movie_ts: u32, media_ts: u32, edits: &[(u32, i32)], smpb: Option<&str>) -> MemoryBytes {
        let mut elst = vec![0u8; 4];
        elst.extend_from_slice(&(edits.len() as u32).to_be_bytes());
        for (duration, media_time) in edits {
            elst.extend_from_slice(&duration.to_be_bytes());
            elst.extend_from_slice(&media_time.to_be_bytes());
            elst.extend_from_slice(&[0, 1, 0, 0]);
        }
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"soun");
        hdlr.extend_from_slice(&[0u8; 12]);
        let mdia = [boxed(b"mdhd", &header(media_ts)), boxed(b"hdlr", &hdlr)].concat();
        let mut trak = boxed(b"mdia", &mdia);
        if !edits.is_empty() {
            trak = [boxed(b"edts", &boxed(b"elst", &elst)), trak].concat();
        }
        let mut moov = [boxed(b"mvhd", &header(movie_ts)), boxed(b"trak", &trak)].concat();
        if let Some(value) = smpb {
            let name = [&[0u8; 4][..], b"iTunSMPB"].concat();
            let data = [&[0, 0, 0, 1, 0, 0, 0, 0][..], value.as_bytes()].concat();
            let mean = [&[0u8; 4][..], b"com.apple.iTunes"].concat();
            let tag = [boxed(b"mean", &mean), boxed(b"name", &name), boxed(b"data", &data)].concat();
            let meta = [&[0u8; 4][..], &boxed(b"ilst", &boxed(b"----", &tag))].concat();
            moov.extend(boxed(b"udta", &boxed(b"meta", &meta)));
        }
        let bytes = [boxed(b"ftyp", b"M4A \0\0\0\0"), boxed(b"mdat", &[7u8; 100]), boxed(b"moov", &moov)].concat();
        MemoryBytes(bytes.into())
    }

    #[test]
    fn the_edit_list_gives_start_and_length() {
        let mut f = file(44_100, 44_100, &[(5_207_697, 1024)], None);
        assert_eq!(gapless(&mut f), Some(Gapless { lead: 1024, frames: Some(5_207_697), timescale: 44_100, exact: true }));
        // A movie clock in milliseconds: the length is as fine as it gets.
        let mut f = file(1000, 48_000, &[(2000, 2112)], None);
        assert_eq!(gapless(&mut f), Some(Gapless { lead: 2112, frames: Some(96_000), timescale: 48_000, exact: true }));
        // A pause before the audio is skipped over.
        let mut f = file(1000, 48_000, &[(500, -1), (2000, 2112)], None);
        assert_eq!(gapless(&mut f).map(|g| g.lead), Some(2112));
    }

    #[test]
    fn the_itunes_tag_wins_because_it_counts_samples() {
        let tag = " 00000000 00000840 000001CA 00000000003F9A76 00000000 00000000";
        let mut f = file(1000, 44_100, &[(94_520, 2112)], Some(tag));
        assert_eq!(gapless(&mut f), Some(Gapless { lead: 0x840, frames: Some(0x3F9A76), timescale: 44_100, exact: true }));
    }

    #[test]
    fn files_that_say_nothing_or_are_not_mp4_give_nothing() {
        assert_eq!(gapless(&mut file(1000, 44_100, &[], None)), None);
        assert_eq!(gapless(&mut file(1000, 44_100, &[(10, 0), (10, 500)], None)), None);
        assert_eq!(gapless(&mut MemoryBytes(b"fLaC\0\0\0\x22 not an mp4 file".to_vec().into())), None);
        // Cut short anywhere, it must still come back.
        let whole = file(1000, 44_100, &[(94_520, 2112)], Some(" 0 840 1CA 3F9A76"));
        for cut in 0..whole.0.len() {
            let _ = gapless(&mut MemoryBytes(whole.0[..cut].to_vec().into()));
        }
    }
}
