//! What a Matroska or WebM file says about the end of its audio.
//!
//! Opus is encoded in whole packets, so the last one usually runs past
//! the end of the music. Ogg says where the music ends in its page
//! positions; Matroska says it with a `DiscardPadding` on the last
//! block: so many nanoseconds of this block are not audio. The container
//! reader does not pass that on, so it is read here.

use super::input::ByteSource;

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const CLUSTER: u32 = 0x1F43_B675;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const DISCARD_PADDING: u32 = 0x75A2;

/// The most elements looked at on one level.
const MAX_ELEMENTS: usize = 500_000;
/// The largest index (seek head, cues) or block group read into memory.
const MAX_BODY: u64 = 8 * 1024 * 1024;

struct Element {
    id: u32,
    body: u64,
    /// `None` when the element does not say how long it is.
    end: Option<u64>,
}

fn read(source: &mut dyn ByteSource, mut at: u64, buf: &mut [u8]) -> usize {
    let mut done = 0;
    while done < buf.len() {
        match source.read_at(at, &mut buf[done..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                done += n;
                at += n as u64;
            }
        }
    }
    done
}

/// An element's id and length from the bytes at its start, and how many
/// bytes those took.
fn header(bytes: &[u8]) -> Option<(u32, Option<u64>, usize)> {
    let id_len = bytes.first()?.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = bytes.get(..id_len)?.iter().fold(0u32, |id, b| id << 8 | u32::from(*b));
    let size_len = bytes.get(id_len)?.leading_zeros() as usize + 1;
    if size_len > 8 {
        return None;
    }
    let raw = bytes.get(id_len..id_len + size_len)?;
    let mask = 0xffu8.checked_shr(size_len as u32).unwrap_or(0);
    let size = raw[1..].iter().fold(u64::from(raw[0] & mask), |n, b| n << 8 | u64::from(*b));
    // All ones: the length is not stated.
    let unknown = size == (1u64 << (7 * size_len)) - 1;
    Some((id, (!unknown).then_some(size), id_len + size_len))
}

fn element_at(source: &mut dyn ByteSource, at: u64) -> Option<Element> {
    let mut bytes = [0u8; 12];
    let got = read(source, at, &mut bytes);
    let (id, size, taken) = header(&bytes[..got])?;
    let body = at + taken as u64;
    Some(Element { id, body, end: size.map(|s| body.saturating_add(s)) })
}

/// The elements directly inside `bytes`.
fn children(bytes: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let (id, size, taken) = header(bytes.get(at..)?)?;
        let body = bytes.get(at + taken..(at + taken).checked_add(usize::try_from(size?).ok()?)?)?;
        at += taken + body.len();
        Some((id, body))
    })
}

fn unsigned(bytes: &[u8]) -> u64 {
    bytes.iter().take(8).fold(0, |n, b| n << 8 | u64::from(*b))
}

fn body(source: &mut dyn ByteSource, element: &Element) -> Option<Vec<u8>> {
    let len = element.end?.checked_sub(element.body).filter(|len| *len <= MAX_BODY)?;
    let mut bytes = vec![0u8; len as usize];
    (read(source, element.body, &mut bytes) == bytes.len()).then_some(bytes)
}

/// The track a block belongs to: the number its data starts with.
fn block_track(block: &[u8]) -> Option<u64> {
    let len = block.first()?.leading_zeros() as usize + 1;
    let raw = block.get(..len)?;
    let mask = 0xffu8.checked_shr(len as u32).unwrap_or(0);
    Some(raw[1..].iter().fold(u64::from(raw[0] & mask), |n, b| n << 8 | u64::from(*b)))
}

/// How much of the last block of `track` is padding, in nanoseconds.
/// `None` for files that are not Matroska and when nothing could be made
/// of the file; `Some(0)` when the last block is all audio.
///
/// It reads the start of the file and its last cluster, which it finds
/// through the file's index of clusters when there is one. Without one
/// it goes from cluster to cluster, but only if the whole file is there:
/// for one still arriving that would be a request for every cluster.
pub fn end_padding(source: &mut dyn ByteSource, track: u32) -> Option<u64> {
    let len = source.len()?;
    let mut magic = [0u8; 4];
    if read(source, 0, &mut magic) != 4 || magic != [0x1A, 0x45, 0xDF, 0xA3] {
        return None;
    }
    let ebml = element_at(source, 0)?;
    let segment = element_at(source, ebml.end?).filter(|e| e.id == SEGMENT)?;
    let segment_end = segment.end.unwrap_or(len).min(len);

    // What comes before the first cluster, the index of indexes among it.
    let mut at = segment.body;
    let mut cues_at = None;
    let mut first_cluster = None;
    for _ in 0..64 {
        let Some(element) = element_at(source, at).filter(|_| at < segment_end) else { break };
        match element.id {
            CLUSTER => {
                first_cluster = Some(at);
                break;
            }
            SEEK_HEAD => {
                for (_, seek) in children(&body(source, &element)?).filter(|(id, _)| *id == SEEK) {
                    let mut points_to_cues = false;
                    let mut position = None;
                    for (id, value) in children(seek) {
                        match id {
                            SEEK_ID => points_to_cues = unsigned(value) == u64::from(CUES),
                            SEEK_POSITION => position = Some(unsigned(value)),
                            _ => {}
                        }
                    }
                    if let (true, Some(position)) = (points_to_cues, position) {
                        cues_at = Some(segment.body.saturating_add(position));
                    }
                }
            }
            CUES => cues_at = Some(at),
            _ => {}
        }
        at = element.end?;
    }

    // The last cluster the index knows of, or else the first there is.
    let indexed = cues_at.filter(|at| *at < segment_end).and_then(|at| {
        let cues = element_at(source, at).filter(|e| e.id == CUES)?;
        let cues = body(source, &cues)?;
        children(&cues)
            .filter(|(id, _)| *id == CUE_POINT)
            .flat_map(|(_, point)| children(point).filter(|(id, _)| *id == CUE_TRACK_POSITIONS))
            .flat_map(|(_, positions)| children(positions).filter(|(id, _)| *id == CUE_CLUSTER_POSITION))
            .map(|(_, position)| segment.body.saturating_add(unsigned(position)))
            .max()
    });
    let whole = source.ready(0) >= len;
    let mut at = match (indexed, first_cluster) {
        (Some(indexed), _) if indexed < segment_end => indexed,
        (_, Some(first)) if whole => first,
        _ => return None,
    };

    // On from there to the last cluster.
    let mut last = None;
    for _ in 0..MAX_ELEMENTS {
        if at >= segment_end {
            break;
        }
        let Some(element) = element_at(source, at) else { break };
        // A cluster of unstated length runs to wherever the next begins:
        // a recording of a live stream. Not followed.
        let end = element.end?;
        if element.id == CLUSTER {
            last = Some((element.body, end.min(segment_end)));
        }
        at = end;
    }
    let (mut at, end) = last?;

    // The last block of the track in it.
    let mut padding = None;
    for _ in 0..MAX_ELEMENTS {
        if at >= end {
            break;
        }
        let Some(element) = element_at(source, at) else { break };
        let element_end = element.end?;
        match element.id {
            SIMPLE_BLOCK => {
                let mut start = [0u8; 8];
                let got = read(source, element.body, &mut start);
                if block_track(&start[..got]) == Some(u64::from(track)) {
                    padding = Some(0);
                }
            }
            BLOCK_GROUP => {
                let group = body(source, &element)?;
                let ours = children(&group).any(|(id, block)| id == BLOCK && block_track(block) == Some(u64::from(track)));
                if ours {
                    let stated = children(&group).find(|(id, _)| *id == DISCARD_PADDING).map(|(_, value)| {
                        // A signed number; a negative one means something
                        // else (audio to drop at the start).
                        let n = value.iter().take(8).fold(if value.first().is_some_and(|b| b & 0x80 != 0) { -1i64 } else { 0 }, |n, b| n << 8 | i64::from(*b));
                        n.max(0) as u64
                    });
                    padding = Some(stated.unwrap_or(0));
                }
            }
            _ => {}
        }
        at = element_end;
    }
    padding
}

#[cfg(test)]
mod tests {
    use super::super::input::MemoryBytes;
    use super::*;

    /// An element with a length written in `size_len` bytes.
    fn element(id: u32, body: &[u8], size_len: usize) -> Vec<u8> {
        let mut v: Vec<u8> = id.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
        let size = body.len() as u64 | 1u64 << (7 * size_len);
        v.extend_from_slice(&size.to_be_bytes()[8 - size_len..]);
        v.extend_from_slice(body);
        v
    }

    fn block(track: u8) -> Vec<u8> {
        // Track number, a relative time, flags, and some data.
        vec![0x80 | track, 0, 0, 0, 1, 2, 3, 4]
    }

    fn group(track: u8, padding_ns: Option<i64>) -> Vec<u8> {
        let mut body = element(BLOCK, &block(track), 1);
        if let Some(ns) = padding_ns {
            body.extend(element(DISCARD_PADDING, &ns.to_be_bytes()[4..], 1));
        }
        element(BLOCK_GROUP, &body, 2)
    }

    fn cluster(blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut body = element(0xE7, &[0, 0], 1);
        blocks.iter().for_each(|b| body.extend_from_slice(b));
        element(CLUSTER, &body, 4)
    }

    /// A file of these clusters, with an index of them at the end if asked.
    fn file(clusters: &[Vec<u8>], with_index: bool) -> Vec<u8> {
        let info = element(0x1549_A966, &[0; 10], 1);
        // The seek head is of a fixed size, so where the rest is, is known
        // before it is written.
        let seek_head_len = 4 + 1 + (2 + 1 + (2 + 1 + 4) + (2 + 1 + 4));
        let mut positions = Vec::new();
        let mut at = seek_head_len + info.len();
        for c in clusters {
            positions.push(at as u32);
            at += c.len();
        }
        let seek = [element(SEEK_ID, &CUES.to_be_bytes(), 1), element(SEEK_POSITION, &(at as u32).to_be_bytes(), 1)].concat();
        let seek_head = element(SEEK_HEAD, &element(SEEK, &seek, 1), 1);
        assert_eq!(seek_head.len(), seek_head_len);
        let cues: Vec<u8> = positions
            .iter()
            .flat_map(|p| {
                let place = element(CUE_CLUSTER_POSITION, &p.to_be_bytes(), 1);
                element(CUE_POINT, &[element(0xB3, &[0], 1), element(CUE_TRACK_POSITIONS, &place, 1)].concat(), 1)
            })
            .collect();
        let mut body = if with_index { seek_head } else { element(0xEC, &[0; 22], 1) };
        body.extend(info);
        clusters.iter().for_each(|c| body.extend_from_slice(c));
        if with_index {
            body.extend(element(CUES, &cues, 2));
        }
        let mut v = element(0x1A45_DFA3, &[0x42, 0x82, 0x84, b'w', b'e', b'b', b'm'], 1);
        v.extend(element(SEGMENT, &body, 8));
        v
    }

    #[test]
    fn the_padding_of_the_last_block_is_found_through_the_index_or_without_it() {
        let clusters = [
            cluster(&[element(SIMPLE_BLOCK, &block(1), 1), group(1, Some(999))]),
            cluster(&[group(1, None), group(2, Some(5)), group(1, Some(13_500_000)), group(2, Some(7))]),
        ];
        for with_index in [true, false] {
            let bytes = file(&clusters, with_index);
            assert_eq!(end_padding(&mut MemoryBytes(bytes.clone().into()), 1), Some(13_500_000), "index: {with_index}");
            assert_eq!(end_padding(&mut MemoryBytes(bytes.clone().into()), 2), Some(7));
            // A track with no blocks in the last cluster.
            assert_eq!(end_padding(&mut MemoryBytes(bytes.into()), 3), None);
        }
    }

    #[test]
    fn a_last_block_without_padding_has_none() {
        let plain = file(&[cluster(&[group(1, Some(40)), element(SIMPLE_BLOCK, &block(1), 1)])], true);
        assert_eq!(end_padding(&mut MemoryBytes(plain.into()), 1), Some(0));
        let unstated = file(&[cluster(&[group(1, None)])], true);
        assert_eq!(end_padding(&mut MemoryBytes(unstated.into()), 1), Some(0));
        let negative = file(&[cluster(&[group(1, Some(-5))])], true);
        assert_eq!(end_padding(&mut MemoryBytes(negative.into()), 1), Some(0));
    }

    #[test]
    fn other_files_and_damaged_ones_say_nothing() {
        assert_eq!(end_padding(&mut MemoryBytes(b"OggS and so on".to_vec().into()), 1), None);
        let whole = file(&[cluster(&[group(1, Some(40))])], true);
        for cut in [10, 30, 60, whole.len() - 3] {
            // Whatever comes of it, it does not panic or loop.
            let _ = end_padding(&mut MemoryBytes(whole[..cut].to_vec().into()), 1);
        }
        let mut junk = whole.clone();
        for i in (20..junk.len()).step_by(3) {
            junk[i] ^= 0x5a;
            let _ = end_padding(&mut MemoryBytes(junk.clone().into()), 1);
        }
    }
}
