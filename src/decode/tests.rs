use std::sync::Arc;

use super::*;

/// A 16-bit stereo WAV file whose left channel counts frames, so any
/// sample says which frame it is.
fn counting_wav(frames: u32, rate: u32) -> Arc<[u8]> {
    let data_len = frames * 4;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * 4).to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        let left = (i % 30000) as i16;
        // Something with a spectrum on the right, for the rate converter.
        let right = ((i as f32 * 0.05).sin() * 9000.0 + (i as f32 * 0.31).sin() * 4000.0) as i16;
        v.extend_from_slice(&left.to_le_bytes());
        v.extend_from_slice(&right.to_le_bytes());
    }
    v.into()
}

fn open(bytes: &Arc<[u8]>) -> TrackDecoder {
    TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some("wav")).expect("opens")
}

fn rest(track: &mut TrackDecoder) -> Vec<f32> {
    let mut all = Vec::new();
    while let Some(block) = track.next_block() {
        all.extend_from_slice(block);
    }
    all
}

#[test]
fn a_track_decodes_whole_and_knows_its_length() {
    let bytes = counting_wav(50_000, 44_100);
    let mut track = open(&bytes);
    assert_eq!(track.info().rate, 44_100);
    assert_eq!(track.info().frames, Some(50_000));
    assert_eq!(track.position(), 0);
    let all = rest(&mut track);
    assert_eq!(all.len(), 50_000 * CHANNELS);
    assert_eq!(all[2 * 12_345], 12_345.0 / 32768.0);
    assert_eq!(track.position(), 50_000);
}

#[test]
fn a_seek_lands_on_the_exact_frame() {
    let bytes = counting_wav(50_000, 44_100);
    let whole = rest(&mut open(&bytes));
    let mut track = open(&bytes);
    for at in [0u64, 1, 4095, 4096, 4097, 25_000, 49_999, 50_000, 60_000, 7] {
        track.seek(at).expect("seeks");
        let at = at.min(50_000) as usize;
        assert_eq!(track.position(), at as u64);
        let got = rest(&mut track);
        assert_eq!(got.len(), whole.len() - at * CHANNELS, "length after seeking to {at}");
        assert!(got == whole[at * CHANNELS..], "audio after seeking to {at}");
    }
}

#[test]
fn a_seek_through_the_rate_converter_matches_playing_through() {
    let bytes = counting_wav(120_000, 44_100);
    let read_all = |source: &mut FileSource| {
        let mut all = Vec::new();
        let mut buf = vec![0.0f32; 3000 * CHANNELS];
        loop {
            let got = source.read(&mut buf);
            all.extend_from_slice(&buf[..got * CHANNELS]);
            if got < 3000 {
                return all;
            }
        }
    };
    let mut source = FileSource::new(open(&bytes), 48_000).expect("converter");
    let total = source.frames().expect("length known");
    let whole = read_all(&mut source);
    assert_eq!(whole.len() as u64, total * CHANNELS as u64);
    for at in [0u64, 1, 1000, 2239, 2240, 2241, 50_000, 99_999, total - 1, total] {
        assert!(source.seek(at));
        let got = read_all(&mut source);
        assert!(got == whole[at as usize * CHANNELS..], "audio after seeking to {at}");
    }
}

#[test]
fn reading_past_a_seek_to_the_end_gives_nothing() {
    let bytes = counting_wav(10_000, 48_000);
    let mut source = FileSource::new(open(&bytes), 48_000).expect("opens");
    assert!(source.seek(10_000));
    let mut buf = [0.0f32; 64];
    assert_eq!(source.read(&mut buf), 0);
    assert!(source.seek(9_990));
    assert_eq!(source.read(&mut buf), 10);
}

#[cfg(feature = "opus")]
#[test]
fn opus_headers_are_read() {
    let mut head = Vec::from(*b"OpusHead");
    head.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0x00, 0xFF, 0]);
    let parsed = opus::Head::parse(&head).expect("parses");
    assert_eq!(parsed.channels, 2);
    assert_eq!(parsed.gain_db(), -1.0);
    assert!(opus::Decoder::new(&parsed).is_ok());
    // Too short, wrong signature, and stereo-only mapping with six channels.
    assert!(opus::Head::parse(&head[..18]).is_none());
    assert!(opus::Head::parse(b"OpusTags\x01\x02\x38\x01\x80\xBB\x00\x00\x00\x00\x00").is_none());
    head[9] = 6;
    assert!(opus::Head::parse(&head).is_none());
}

#[cfg(feature = "opus")]
#[test]
fn opus_decoder_survives_bad_packets() {
    let mut head = Vec::from(*b"OpusHead");
    head.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
    let mut decoder = opus::Decoder::new(&opus::Head::parse(&head).unwrap()).unwrap();
    let mut out = Vec::new();
    // An empty packet and one whose length byte promises more than it has.
    assert_eq!(decoder.decode(&[], &mut out), None);
    assert_eq!(decoder.decode(&[0xFF, 0xFF, 0xFF], &mut out), None);
    assert!(out.is_empty());
    // A valid packet: 20 ms of silence in one CELT frame.
    assert_eq!(decoder.decode(&[0xFC, 0xFF, 0xFE], &mut out), Some(960));
    assert_eq!(out.len(), 960 * CHANNELS);
}

/// Bytes that stop being readable part-way, as a share that went away.
/// The last few can still be read: opening a file looks there for tags,
/// and a player may well have those from before.
struct Failing {
    bytes: Arc<[u8]>,
    fails_from: u64,
}

impl ByteSource for Failing {
    fn len(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let tail = self.bytes.len() as u64 - 4_096;
        if offset >= self.fails_from && (offset < tail || self.fails_from == 0) {
            return Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "the share went away"));
        }
        let stop = if offset >= tail { self.bytes.len() as u64 } else { self.fails_from };
        let end = stop.min(offset + buf.len() as u64);
        let n = (end - offset.min(end)) as usize;
        buf[..n].copy_from_slice(&self.bytes[offset as usize..offset as usize + n]);
        Ok(n)
    }
}

#[test]
fn a_whole_track_reports_no_trouble() {
    let mut track = open(&counting_wav(48_000, 48_000));
    assert_eq!(rest(&mut track).len(), 96_000);
    assert_eq!(track.trouble(), crate::error::Trouble::default());
}

#[test]
fn a_file_that_is_cut_short_says_so() {
    // The header promises four seconds; a little over one is there.
    let whole = counting_wav(4 * 48_000, 48_000);
    let cut: Arc<[u8]> = whole[..44 + 50_000 * 4].into();
    let mut track = open(&cut);
    let got = rest(&mut track).len() / 2;
    assert!((49_000..=50_000).contains(&got), "{got} frames");
    let why = track.trouble().cut_short.expect("said");
    assert_eq!(why.kind, crate::error::ErrorKind::Damaged);
    assert!(why.message.starts_with("the track stops at 1.0 s of 4.0 s"), "{}", why.message);
    // A file a little short of what it says is too common to complain of.
    let nearly: Arc<[u8]> = whole[..44 + (4 * 48_000 - 20_000) * 4].into();
    let mut track = open(&nearly);
    rest(&mut track);
    assert_eq!(track.trouble().cut_short, None);
}

#[test]
fn reading_that_fails_is_told_apart_from_damage() {
    let bytes = counting_wav(20 * 48_000, 48_000);
    // Not even the start can be read: that is no verdict on the format.
    let dead = Failing { bytes: bytes.clone(), fails_from: 0 };
    match TrackDecoder::open(Box::new(dead), Some("wav")) {
        Err(DecodeError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset),
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("opened"),
    }
    let source = Failing { bytes, fails_from: 44 + 600_000 * 4 };
    let mut track = TrackDecoder::open(Box::new(source), Some("wav")).expect("opens");
    let got = rest(&mut track).len() / 2;
    assert!(got > 500_000 && got <= 600_000, "{got} frames");
    let why = track.trouble().cut_short.expect("said");
    assert_eq!(why.kind, crate::error::ErrorKind::Io, "{}", why.message);
    assert!(why.message.contains("the share went away"), "{}", why.message);
    // Going back to where reading works clears it.
    track.seek(1_000).expect("seeks");
    assert_eq!(track.trouble().cut_short, None);
    assert_eq!(track.next_block().expect("audio")[0], 1_000.0 / 32768.0);
}

/// A file of which only the start has arrived. What is asked of the
/// rest is given all the same, and reads at its very end are counted.
struct StartOnly {
    bytes: Arc<[u8]>,
    arrived: u64,
    end_reads: Arc<std::sync::atomic::AtomicU64>,
}

impl ByteSource for StartOnly {
    fn len(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let from = (offset as usize).min(self.bytes.len());
        let n = buf.len().min(self.bytes.len() - from);
        buf[..n].copy_from_slice(&self.bytes[from..from + n]);
        if n > 0 && offset + n as u64 > self.bytes.len() as u64 - 1024 {
            self.end_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(n)
    }

    fn ready(&self, offset: u64) -> u64 {
        self.arrived.saturating_sub(offset)
    }
}

#[test]
fn tags_at_the_end_of_an_arriving_file_are_left_alone_until_asked_for() {
    // A tag of the oldest kind: the last 128 bytes of the file.
    let mut bytes = counting_wav(48_000, 48_000).to_vec();
    let mut tag = vec![0u8; 128];
    tag[..3].copy_from_slice(b"TAG");
    tag[63..63 + 9].copy_from_slice(b"The Album");
    tag[126] = 7;
    bytes.extend_from_slice(&tag);
    let bytes: Arc<[u8]> = bytes.into();
    let beyond = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let source = || Box::new(StartOnly { bytes: bytes.clone(), arrived: 20_000, end_reads: beyond.clone() });

    let track = TrackDecoder::open(source(), Some("wav")).expect("opens");
    assert_eq!(track.info().tags.album, None);
    assert_eq!(beyond.load(std::sync::atomic::Ordering::Relaxed), 0, "opening did not go to the end");

    let tags = TrackDecoder::tags_of(source(), Some("wav")).expect("reads");
    assert_eq!(tags.album.as_deref(), Some("The Album"));
    assert_eq!(tags.track, Some(7));

    // A file that is all there has them from the start.
    let whole = TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some("wav")).expect("opens");
    assert_eq!(whole.info().tags.album.as_deref(), Some("The Album"));
}
