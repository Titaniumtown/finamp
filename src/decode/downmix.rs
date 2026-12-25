//! Folding any channel layout down to stereo.
//!
//! The weights are the usual ones (ITU-R BS.775, and what ffmpeg does for
//! float audio): centre and surrounds go in at -3 dB, a single rear centre
//! at -6 dB to each side, and the low-frequency channel is left out.
//! Nothing is scaled down to make room: a fold-down that goes over full
//! scale is dealt with by the limiter at the end of the chain.

use symphonia::core::audio::{Channels, Position};

use crate::CHANNELS;

const HALF_POWER: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Where a channel sits, as far as folding down is concerned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Left,
    Right,
    Centre,
    /// Beside or behind the listener.
    SurroundLeft,
    SurroundRight,
    RearCentre,
    /// Low-frequency effects and anything with no place in stereo.
    Unused,
}

impl Place {
    /// What the channel adds to the left and right outputs.
    fn weights(self) -> [f32; 2] {
        match self {
            Place::Left => [1.0, 0.0],
            Place::Right => [0.0, 1.0],
            Place::Centre => [HALF_POWER, HALF_POWER],
            Place::SurroundLeft => [HALF_POWER, 0.0],
            Place::SurroundRight => [0.0, HALF_POWER],
            Place::RearCentre => [0.5, 0.5],
            Place::Unused => [0.0, 0.0],
        }
    }
}

/// The channels of Vorbis and Opus streams, which come in a fixed order
/// for each channel count.
#[cfg_attr(not(feature = "opus"), allow(dead_code))]
pub fn vorbis_order(channels: usize) -> Option<&'static [Place]> {
    use Place::*;
    Some(match channels {
        3 => &[Left, Centre, Right],
        4 => &[Left, Right, SurroundLeft, SurroundRight],
        5 => &[Left, Centre, Right, SurroundLeft, SurroundRight],
        6 => &[Left, Centre, Right, SurroundLeft, SurroundRight, Unused],
        7 => &[Left, Centre, Right, SurroundLeft, SurroundRight, RearCentre, Unused],
        8 => &[Left, Centre, Right, SurroundLeft, SurroundRight, SurroundLeft, SurroundRight, Unused],
        _ => return None,
    })
}

/// The channels of an AAC stream in one of its standard layouts, which
/// come in the order the stream holds them: centre first.
pub fn aac_order(channels: usize) -> Option<&'static [Place]> {
    use Place::*;
    Some(match channels {
        3 => &[Centre, Left, Right],
        4 => &[Centre, Left, Right, RearCentre],
        5 => &[Centre, Left, Right, SurroundLeft, SurroundRight],
        6 => &[Centre, Left, Right, SurroundLeft, SurroundRight, Unused],
        7 => &[Centre, Left, Right, SurroundLeft, SurroundRight, RearCentre, Unused],
        8 => &[Centre, Left, Right, SurroundLeft, SurroundRight, SurroundLeft, SurroundRight, Unused],
        _ => return None,
    })
}

fn place_of(position: Position) -> Place {
    const LEFT: Position = Position::FRONT_LEFT.union(Position::FRONT_LEFT_CENTER).union(Position::FRONT_LEFT_WIDE);
    const RIGHT: Position = Position::FRONT_RIGHT.union(Position::FRONT_RIGHT_CENTER).union(Position::FRONT_RIGHT_WIDE);
    const CENTRE: Position = Position::FRONT_CENTER;
    const SURROUND_LEFT: Position = Position::REAR_LEFT
        .union(Position::SIDE_LEFT)
        .union(Position::TOP_FRONT_LEFT)
        .union(Position::TOP_REAR_LEFT)
        .union(Position::TOP_SIDE_LEFT);
    const SURROUND_RIGHT: Position = Position::REAR_RIGHT
        .union(Position::SIDE_RIGHT)
        .union(Position::TOP_FRONT_RIGHT)
        .union(Position::TOP_REAR_RIGHT)
        .union(Position::TOP_SIDE_RIGHT);
    const REAR_CENTRE: Position = Position::REAR_CENTER.union(Position::TOP_FRONT_CENTER).union(Position::TOP_REAR_CENTER);
    if LEFT.contains(position) {
        Place::Left
    } else if RIGHT.contains(position) {
        Place::Right
    } else if CENTRE.contains(position) {
        Place::Centre
    } else if SURROUND_LEFT.contains(position) {
        Place::SurroundLeft
    } else if SURROUND_RIGHT.contains(position) {
        Place::SurroundRight
    } else if REAR_CENTRE.contains(position) {
        Place::RearCentre
    } else {
        Place::Unused
    }
}

/// Folds interleaved audio of some layout down to stereo.
#[derive(Clone, Debug, PartialEq)]
pub struct Downmix {
    /// Per input channel, what it adds to left and right.
    weights: Vec<[f32; 2]>,
}

impl Downmix {
    pub fn from_places(places: &[Place]) -> Self {
        Self { weights: places.iter().map(|p| p.weights()).collect() }
    }

    /// For channels whose places are not known: mono goes to both sides,
    /// anything wider keeps its first two channels.
    pub fn unplaced(channels: usize) -> Self {
        let mut weights = vec![[0.0, 0.0]; channels];
        match channels {
            0 => {}
            1 => weights[0] = [1.0, 1.0],
            _ => {
                weights[0] = [1.0, 0.0];
                weights[1] = [0.0, 1.0];
            }
        }
        Self { weights }
    }

    /// For a layout as the container reader describes it.
    pub fn for_layout(layout: &Channels) -> Self {
        let count = layout.count();
        match layout {
            Channels::Positioned(positions) if count == 1 => {
                let _ = positions;
                Self::unplaced(1)
            }
            Channels::Positioned(positions) => {
                // Channels come in the order of the position bits.
                let places: Vec<Place> = positions.iter().map(place_of).collect();
                let has = |p: Place| places.contains(&p);
                if places.len() != count || !(has(Place::Left) && has(Place::Right)) {
                    return Self::unplaced(count);
                }
                Self::from_places(&places)
            }
            _ => Self::unplaced(count),
        }
    }

    pub fn channels(&self) -> usize {
        self.weights.len()
    }

    /// Appends `input` (interleaved, [`Downmix::channels`] wide) to `out`
    /// as stereo.
    pub fn apply(&self, input: &[f32], out: &mut Vec<f32>) {
        let width = self.weights.len();
        if width == 0 {
            return;
        }
        out.reserve(input.len() / width * CHANNELS);
        for frame in input.chunks_exact(width) {
            let (mut left, mut right) = (0.0f32, 0.0f32);
            for (sample, [to_left, to_right]) in frame.iter().zip(&self.weights) {
                left += sample * to_left;
                right += sample * to_right;
            }
            out.push(left);
            out.push(right);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_point_one_folds_down_by_the_usual_weights() {
        // Front left, front right, centre, low frequency, rear left, rear right.
        let layout = Channels::Positioned(
            Position::FRONT_LEFT
                | Position::FRONT_RIGHT
                | Position::FRONT_CENTER
                | Position::LFE1
                | Position::REAR_LEFT
                | Position::REAR_RIGHT,
        );
        let mix = Downmix::for_layout(&layout);
        assert_eq!(mix.channels(), 6);
        let mut out = Vec::new();
        mix.apply(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0], &mut out);
        mix.apply(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0], &mut out);
        mix.apply(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0], &mut out);
        mix.apply(&[0.0, 0.0, 0.0, 0.0, 0.0, 1.0], &mut out);
        assert_eq!(out, [1.0, 0.0, HALF_POWER, HALF_POWER, 0.0, 0.0, 0.0, HALF_POWER]);
    }

    #[test]
    fn mono_goes_to_both_sides_and_unknown_layouts_keep_their_front_pair() {
        let mut out = Vec::new();
        Downmix::for_layout(&Channels::Positioned(Position::FRONT_CENTER)).apply(&[0.5, -0.25], &mut out);
        assert_eq!(out, [0.5, 0.5, -0.25, -0.25]);
        out.clear();
        Downmix::for_layout(&Channels::Discrete(4)).apply(&[0.1, 0.2, 0.3, 0.4], &mut out);
        assert_eq!(out, [0.1, 0.2]);
    }

    #[test]
    fn the_vorbis_orders_have_one_place_per_channel() {
        for channels in 3..=8 {
            assert_eq!(vorbis_order(channels).map(<[Place]>::len), Some(channels));
        }
        assert_eq!(vorbis_order(2), None);
    }

    #[test]
    fn the_aac_orders_have_one_place_per_channel_and_start_with_the_centre() {
        for channels in 3..=8 {
            let order = aac_order(channels).expect("a standard layout");
            assert_eq!(order.len(), channels);
            assert_eq!(order[..3], [Place::Centre, Place::Left, Place::Right]);
        }
        assert_eq!(aac_order(2), None);
    }
}
