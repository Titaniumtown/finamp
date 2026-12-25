//! A look at an Ogg file's first pages, for one thing the reader cannot
//! cope with: pages that claim to finish no packet when they finish some.
//!
//! Every Ogg page says where the stream is at the end of the last packet
//! that finishes on it, or -1 if none does. Files exist, played without
//! complaint by other players, whose muxer wrote -1 on pages full of
//! finished packets. The reader works out packet times from those
//! positions, and in such a file a seek lands tens of thousands of frames
//! from its target.

use super::input::ByteSource;

/// How much of the file is looked at.
const SCAN_BYTES: usize = 128 * 1024;

const MAX_PAGES: usize = 64;

/// What the Ogg reader reads at the end of a file to learn how long the
/// track is: the largest page there can be.
const END_SCAN_BYTES: u64 = 65_307;

/// Whether this is an Ogg file whose end has not arrived yet. Opening
/// such a file the ordinary way waits for some 64 kB from its far end
/// before the first note: seconds of music, at the bit rates Ogg is used
/// for.
pub fn end_not_there(source: &mut dyn ByteSource) -> bool {
    let mut magic = [0u8; 4];
    // A stream of no known length (one a server makes as it goes) has
    // no end to look at yet, wherever it has got to.
    if let Some(len) = source.len() {
        let tail = len.min(END_SCAN_BYTES);
        if source.ready(len - tail) >= tail {
            return false;
        }
    }
    matches!(source.read_at(0, &mut magic), Ok(4)) && &magic == b"OggS"
}

/// Whether page positions in this file cannot be trusted. False for
/// anything that is not Ogg.
pub fn loose_positions(source: &mut dyn ByteSource) -> bool {
    let mut head = vec![0u8; SCAN_BYTES];
    let mut have = 0;
    while have < head.len() {
        match source.read_at(have as u64, &mut head[have..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => have += n,
        }
        if have >= 4 && &head[..4] != b"OggS" {
            return false;
        }
    }
    scan(&head[..have])
}

fn scan(bytes: &[u8]) -> bool {
    let mut at = 0;
    for _ in 0..MAX_PAGES {
        let Some(header) = bytes.get(at..at + 27) else { return false };
        if &header[..4] != b"OggS" {
            return false;
        }
        let position = i64::from_le_bytes([
            header[6], header[7], header[8], header[9], header[10], header[11], header[12], header[13],
        ]);
        let segments = usize::from(header[26]);
        let Some(lacing) = bytes.get(at + 27..at + 27 + segments) else { return false };
        // A segment shorter than 255 bytes ends a packet.
        if position == -1 && lacing.iter().any(|&l| l < 255) {
            return true;
        }
        at += 27 + segments + lacing.iter().map(|&l| usize::from(l)).sum::<usize>();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(position: i64, lacing: &[u8]) -> Vec<u8> {
        let mut p = b"OggS".to_vec();
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(&position.to_le_bytes());
        p.extend_from_slice(&[0; 12]);
        p.push(lacing.len() as u8);
        p.extend_from_slice(lacing);
        p.extend(std::iter::repeat_n(0u8, lacing.iter().map(|&l| usize::from(l)).sum()));
        p
    }

    #[test]
    fn a_page_without_a_position_that_finishes_packets_is_noticed() {
        // In order: every page with a position, or a page wholly inside
        // one long packet with none.
        let fine = [page(0, &[30]), page(4096, &[200, 255, 10]), page(-1, &[255, 255]), page(9000, &[40, 17])].concat();
        assert!(!scan(&fine));
        let loose = [page(0, &[30]), page(4096, &[200, 100]), page(-1, &[255, 12, 80]), page(9000, &[1])].concat();
        assert!(scan(&loose));
        // Not Ogg, cut short, or empty: nothing to say.
        assert!(!scan(b"fLaC and so on"));
        assert!(!scan(&loose[..40]));
        assert!(!scan(&[]));
    }
}
