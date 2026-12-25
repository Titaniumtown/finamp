//! The container readers and decoders the engine is built with.
//!
//! Symphonia's own lists, with the AAC decoder added from the engine's
//! changed copy of it (`vendor/symphonia-codec-aac`), which takes surround
//! where the released one refuses it.

use std::sync::OnceLock;

use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::formats::probe::Probe;

pub fn codecs() -> &'static CodecRegistry {
    static CODECS: OnceLock<CodecRegistry> = OnceLock::new();
    CODECS.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        #[cfg(feature = "aac")]
        registry.register_audio_decoder::<symphonia_codec_aac::AacDecoder>();
        registry
    })
}

pub fn probe() -> &'static Probe {
    static PROBE: OnceLock<Probe> = OnceLock::new();
    PROBE.get_or_init(|| {
        let mut probe = Probe::default();
        // AAC in its own framing first, as in Symphonia's own list.
        #[cfg(feature = "aac")]
        probe.register_format::<symphonia_codec_aac::AdtsReader<'_>>();
        symphonia::default::register_enabled_formats(&mut probe);
        probe
    })
}
