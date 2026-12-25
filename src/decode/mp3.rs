//! Whether an MP3 file says how long it is.
//!
//! An MP3 file is a row of frames and nothing more. Its length is only
//! stated if the encoder put a tag (`Xing`, `Info` or `VBRI`) in the first
//! frame. Without one the reader estimates the length from the size of the
//! file, and then treats what lies past its estimate as padding. The
//! estimate is easily a frame short, and can be far off for a file whose
//! bit rate varies.

use super::input::ByteSource;

/// How far past the tags at the start the first frame is looked for.
const SEARCH_BYTES: usize = 8 * 1024;

/// True for an MP3 file whose first frame carries no length tag. False
/// for anything else, including files that cannot be made sense of.
pub fn length_is_a_guess(source: &mut dyn ByteSource) -> bool {
    let mut start = [0u8; 10];
    if !read_all(source, 0, &mut start) {
        return false;
    }
    // An ID3v2 tag in front states its own size, seven bits to the byte.
    let mut at = 0u64;
    if &start[..3] == b"ID3" {
        let size = start[6..10].iter().fold(0u64, |n, &b| (n << 7) | u64::from(b & 0x7F));
        at = 10 + size + if start[5] & 0x10 != 0 { 10 } else { 0 };
    } else if !(start[0] == 0xFF && start[1] & 0xE0 == 0xE0) {
        // Not an MP3 file: no need to wait for more of it to know.
        return false;
    }
    let mut buf = vec![0u8; SEARCH_BYTES];
    let mut have = 0;
    while have < buf.len() {
        match source.read_at(at + have as u64, &mut buf[have..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => have += n,
        }
    }
    first_frame_lacks_tag(&buf[..have], at == 0)
}

fn read_all(source: &mut dyn ByteSource, mut offset: u64, mut buf: &mut [u8]) -> bool {
    while !buf.is_empty() {
        match source.read_at(offset, buf) {
            Ok(0) | Err(_) => return false,
            Ok(n) => {
                offset += n as u64;
                buf = &mut buf[n..];
            }
        }
    }
    true
}

/// `bytes` starts where the audio should. With no ID3 tag in front, the
/// frame has to be right at the start for this to count as an MP3 file.
fn first_frame_lacks_tag(bytes: &[u8], at_file_start: bool) -> bool {
    let layer3 = |h: &[u8]| {
        h[0] == 0xFF
            && h[1] & 0xE0 == 0xE0      // sync
            && h[1] & 0x18 != 0x08      // a real MPEG version
            && h[1] & 0x06 == 0x02      // layer 3
            && h[2] & 0xF0 != 0xF0      // a real bit rate
            && h[2] & 0x0C != 0x0C      // a real sample rate
    };
    let reach = if at_file_start { 1 } else { bytes.len().saturating_sub(4) };
    let Some(frame) = (0..reach.min(bytes.len().saturating_sub(4))).find(|&i| layer3(&bytes[i..i + 4])) else {
        return false;
    };
    // The tag sits right after the frame's side information, which is at
    // most 32 bytes; VBRI is always 32 bytes in.
    let window = &bytes[frame + 4..bytes.len().min(frame + 4 + 40)];
    ![&b"Xing"[..], b"Info", b"VBRI"].iter().any(|tag| window.windows(4).any(|w| w == *tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(tag: Option<&[u8; 4]>) -> Vec<u8> {
        // MPEG-1 layer 3, 128 kbit/s, 44.1 kHz, stereo: 32 bytes of side
        // information.
        let mut f = vec![0xFF, 0xFB, 0x90, 0x00];
        f.extend_from_slice(&[0u8; 32]);
        f.extend_from_slice(tag.map_or(&[0u8; 4], |t| t));
        f.extend_from_slice(&[0u8; 377]);
        f
    }

    #[test]
    fn a_first_frame_with_and_without_a_length_tag() {
        assert!(first_frame_lacks_tag(&frame(None), true));
        assert!(!first_frame_lacks_tag(&frame(Some(b"Xing")), true));
        assert!(!first_frame_lacks_tag(&frame(Some(b"Info")), true));
        assert!(!first_frame_lacks_tag(&frame(Some(b"VBRI")), true));
        // After an ID3 tag there may be padding before the first frame.
        let padded = [vec![0u8; 300], frame(None)].concat();
        assert!(first_frame_lacks_tag(&padded, false));
        assert!(!first_frame_lacks_tag(&padded, true), "not at the start of a bare file: not taken for MP3");
        // Other files.
        assert!(!first_frame_lacks_tag(b"fLaC\0\0\0\x22 and so on, for a while longer than a header", true));
        assert!(!first_frame_lacks_tag(b"OggS\0\x02\0\0\0\0\0\0\0\0 and so on, for a while longer", true));
        assert!(!first_frame_lacks_tag(&[], true));
    }
}
