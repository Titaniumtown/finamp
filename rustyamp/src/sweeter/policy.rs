//! Decides whether a pair of queue items is joined with a transition or
//! simply played back to back.
//!
//! The rules follow the reference player: a queue that is nothing but albums
//! played in order is left gapless from end to end, and long-form items
//! (audiobook chapters, podcast episodes) never take part in a transition.
//! Going further, tracks that follow one another on an album are left gapless
//! whatever else is in the queue.

/// What the engine needs to know about a queue item to apply the rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackTag {
    /// Identifies the album; `None` or empty when the item has none.
    pub album: Option<String>,
    /// Disc number within the album.
    pub disc: Option<u32>,
    /// Track number within the disc. Some libraries fold the disc in as
    /// hundreds (201 = disc 2, track 1); both forms are understood.
    pub track: Option<u32>,
    /// Audiobook chapter, podcast episode or anything else that keeps a
    /// listening position.
    pub long_form: bool,
}

/// How to choose transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FadeMode {
    /// Tracks are joined end to start.
    #[default]
    Off,
    /// A plain timed crossfade.
    Crossfade,
    /// Overlap chosen from the loudness ramps of the two tracks.
    Sweet,
    /// Planned, beat-aware transitions.
    Sweeter,
}

/// Whether the whole queue is one or more albums in track order.
///
/// An album may begin anywhere only if it is the first thing in the queue;
/// every later album must begin at its first track. Within an album each
/// item must be the next track, or the first track of the next disc.
pub fn is_consecutive_albums<'a>(queue: impl IntoIterator<Item = &'a TrackTag>) -> bool {
    let mut album: Option<&str> = None;
    let mut track: Option<u32> = None;
    let mut disc: Option<u32> = None;
    let mut consecutive = false;
    let first_of_disc = |t: Option<u32>| t.is_some_and(|t| t % 100 == 1);
    let follows = |a: Option<u32>, b: Option<u32>| matches!((a, b), (Some(a), Some(b)) if a + 1 == b);

    for item in queue {
        let item_album = item.album.as_deref().filter(|a| !a.is_empty());
        if album.is_some() && album == item_album {
            let ok = track.is_none()
                || (follows(track, item.track) && disc == item.disc)
                || (first_of_disc(item.track) && follows(disc, item.disc))
                || (follows(track, item.track) && follows(disc, item.disc))
                || (item.track.is_some_and(|t| t > 100) && first_of_disc(item.track) && disc == item.disc);
            if !ok {
                return false;
            }
            consecutive |= track.is_some_and(|t| t != 0);
            track = item.track;
            disc = item.disc;
        } else if first_of_disc(item.track) || album.is_none() {
            album = item_album;
            track = item.track;
            disc = item.disc;
        } else {
            // Jumped into the middle of another album.
            return false;
        }
    }
    consecutive
}

/// The mode to use for the join between two neighbouring items.
///
/// Tracks that follow one another on an album stay gapless in any queue.
/// `queue_is_albums` is [`is_consecutive_albums`] for the queue as it
/// stands, where one album goes gapless into the next as well; it has to
/// be re-evaluated whenever the queue changes.
pub fn mode_for_pair(mode: FadeMode, queue_is_albums: bool, from: &TrackTag, to: &TrackTag) -> FadeMode {
    if queue_is_albums || from.long_form || to.long_form || is_consecutive_albums([from, to]) {
        FadeMode::Off
    } else {
        mode
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(album: &str, disc: u32, track: u32) -> TrackTag {
        TrackTag { album: Some(album.into()), disc: Some(disc), track: Some(track), long_form: false }
    }

    #[test]
    fn one_album_in_order() {
        assert!(is_consecutive_albums(&[t("a", 1, 1), t("a", 1, 2), t("a", 1, 3)]));
        // Starting partway through is fine for the first album.
        assert!(is_consecutive_albums(&[t("a", 1, 4), t("a", 1, 5)]));
    }

    #[test]
    fn several_albums_and_discs() {
        assert!(is_consecutive_albums(&[t("a", 1, 9), t("a", 1, 10), t("b", 1, 1), t("b", 1, 2)]));
        assert!(is_consecutive_albums(&[t("a", 1, 11), t("a", 1, 12), t("a", 2, 1), t("a", 2, 2)]));
        // Disc folded into the track number.
        assert!(is_consecutive_albums(&[t("a", 1, 112), t("a", 1, 201), t("a", 1, 202)]));
    }

    #[test]
    fn shuffled_or_mixed_queues_are_not_albums() {
        assert!(!is_consecutive_albums(&[t("a", 1, 1), t("a", 1, 3)]));
        assert!(!is_consecutive_albums(&[t("a", 1, 2), t("a", 1, 1)]));
        // A second album entered in the middle.
        assert!(!is_consecutive_albums(&[t("a", 1, 1), t("a", 1, 2), t("b", 1, 5)]));
        // One track each from different albums: in order, but never two
        // tracks in a row from the same album.
        assert!(!is_consecutive_albums(&[t("a", 1, 1), t("b", 1, 1), t("c", 1, 1)]));
        assert!(!is_consecutive_albums(&[]));
        assert!(!is_consecutive_albums(&[t("a", 1, 1)]));
    }

    #[test]
    fn items_without_an_album() {
        let loose = TrackTag::default();
        assert!(!is_consecutive_albums(&[loose.clone(), loose.clone()]));
        assert!(!is_consecutive_albums(&[t("a", 1, 1), t("a", 1, 2), loose]));
    }

    #[test]
    fn pair_rules() {
        let (a, b) = (t("a", 1, 1), t("b", 1, 7));
        assert_eq!(mode_for_pair(FadeMode::Sweeter, false, &a, &b), FadeMode::Sweeter);
        assert_eq!(mode_for_pair(FadeMode::Sweeter, true, &a, &b), FadeMode::Off);
        let chapter = TrackTag { long_form: true, ..a.clone() };
        assert_eq!(mode_for_pair(FadeMode::Sweet, false, &chapter, &b), FadeMode::Off);
        assert_eq!(mode_for_pair(FadeMode::Sweet, false, &a, &chapter), FadeMode::Off);
    }

    #[test]
    fn what_follows_on_an_album_is_not_faded_in_any_queue() {
        let sweet = |a: &TrackTag, b: &TrackTag| mode_for_pair(FadeMode::Sweet, false, a, b);
        assert_eq!(sweet(&t("a", 1, 1), &t("a", 1, 2)), FadeMode::Off);
        assert_eq!(sweet(&t("a", 1, 9), &t("a", 2, 1)), FadeMode::Off);
        // Of one album, but not in its order.
        assert_eq!(sweet(&t("a", 1, 2), &t("a", 1, 1)), FadeMode::Sweet);
        assert_eq!(sweet(&t("a", 1, 1), &t("a", 1, 3)), FadeMode::Sweet);
        // On to another album, or nothing is known of either.
        assert_eq!(sweet(&t("a", 1, 9), &t("b", 1, 1)), FadeMode::Sweet);
        assert_eq!(sweet(&TrackTag::default(), &TrackTag::default()), FadeMode::Sweet);
    }
}
