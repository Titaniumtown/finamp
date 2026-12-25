//! What an AAC stream says of itself in its configuration (the "audio
//! specific config" a container carries for it).

/// What a stream's configuration says it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    /// The "audio object type": 2 is plain AAC, 5 says SBR, 29 SBR and PS.
    pub object: u32,
    /// The rate of the coded band.
    pub rate: u32,
}

pub const RATES: [u32; 13] =
    [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];

impl Config {
    pub fn parse(config: &[u8]) -> Option<Self> {
        let mut at = 0usize;
        let mut bits = |n: usize| -> Option<u32> {
            let mut value = 0;
            for _ in 0..n {
                let byte = *config.get(at / 8)?;
                value = value << 1 | u32::from(byte >> (7 - at % 8) & 1);
                at += 1;
            }
            Some(value)
        };
        let mut object = bits(5)?;
        if object == 31 {
            object = 32 + bits(6)?;
        }
        let rate = match bits(4)? {
            15 => bits(24)?,
            index => *RATES.get(index as usize)?,
        };
        Some(Self { object, rate })
    }

    /// Whether a stream so described can carry more than the Rust decoder
    /// gives: one that says so, or one whose rate is low enough for its
    /// upper half to be carried unannounced, as is usual.
    #[cfg(feature = "fdk-aac")]
    pub fn may_be_more_than_plain(&self) -> bool {
        self.object != 2 || self.rate <= 24_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_is_read_for_its_kind_and_rate() {
        let plain = Config::parse(&[0x12, 0x10]).expect("plain");
        assert_eq!(plain, Config { object: 2, rate: 44_100 });
        #[cfg(feature = "fdk-aac")]
        assert!(!plain.may_be_more_than_plain());
        // Plain by its own account, at a rate where SBR goes unannounced.
        let low = Config::parse(&[0x13, 0x90]).expect("low rate");
        assert_eq!(low, Config { object: 2, rate: 22_050 });
        #[cfg(feature = "fdk-aac")]
        assert!(low.may_be_more_than_plain());
        // SBR announced: object 5, the coded band at 22.05 kHz.
        let sbr = Config::parse(&[0x2b, 0x92, 0x08, 0x00]).expect("SBR");
        assert_eq!(sbr, Config { object: 5, rate: 22_050 });
        #[cfg(feature = "fdk-aac")]
        assert!(sbr.may_be_more_than_plain());
        // An escaped object type (42, the newer "USAC") and a rate given in full.
        let usac = Config::parse(&[0xf9, 0x5e, 0x01, 0x77, 0x00, 0x00]).expect("escaped");
        assert_eq!(usac, Config { object: 42, rate: 48_000 });
        assert_eq!(Config::parse(&[0x12]), None);
        assert_eq!(Config::parse(&[]), None);
    }
}
