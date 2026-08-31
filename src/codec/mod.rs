pub mod g711;
pub mod g722;
pub mod opus;
pub mod pcm;
pub mod subprocess;
pub mod traits;

pub use g711::{G711AlawCodec, G711UlawCodec};
pub use opus::{OpusDecoder, OpusEncoder};
pub use pcm::L16Codec;
pub use subprocess::{FfmpegG711AlawEncoder, FfmpegG711UlawEncoder, FfmpegG722Decoder, FfmpegG722Encoder};
pub use traits::{AudioDecoder, AudioEncoder, CodecError, CodecType};

/// Create a decoder for the given codec type
pub fn create_decoder(codec_type: CodecType) -> Result<Box<dyn AudioDecoder>, CodecError> {
    match codec_type {
        CodecType::G711Ulaw => Ok(Box::new(G711UlawCodec::new())),
        CodecType::G711Alaw => Ok(Box::new(G711AlawCodec::new())),
        CodecType::G722 => Ok(Box::new(FfmpegG722Decoder::new()?)),
        CodecType::Opus => Ok(Box::new(OpusDecoder::new_stereo()?)),
        CodecType::L16 => Ok(Box::new(L16Codec::standard_mono())),
    }
}

/// Create a decoder based on RTP payload type
pub fn create_decoder_for_payload_type(pt: u8) -> Result<Box<dyn AudioDecoder>, CodecError> {
    match CodecType::from_payload_type(pt) {
        Some(codec_type) => create_decoder(codec_type),
        None => Err(CodecError::UnsupportedPayloadType(pt)),
    }
}

/// Create an encoder for the given codec type
pub fn create_encoder(codec_type: CodecType) -> Result<Box<dyn AudioEncoder>, CodecError> {
    match codec_type {
        CodecType::G711Ulaw => Ok(Box::new(G711UlawCodec::new())),
        CodecType::G711Alaw => Ok(Box::new(G711AlawCodec::new())),
        CodecType::G722 => Ok(Box::new(FfmpegG722Encoder::new()?)),
        CodecType::Opus => Ok(Box::new(OpusEncoder::new_mono(24000)?)),
        // Must match CodecType::L16 (44100) and static payload type 11, which
        // RFC 3551 defines as L16/44100/1. Building a telephony (8 kHz) encoder
        // here labelled the stream 44.1 kHz, so receivers played it ~5.5x too
        // fast -- and the L16 decoder below already assumed 44100.
        CodecType::L16 => Ok(Box::new(L16Codec::standard_mono())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every encoder must run at the sample rate its `CodecType` advertises,
    /// because that rate is what the RTP payload type declares to the receiver.
    /// L16 drifted from this: an 8 kHz encoder shipped under payload type 11,
    /// which means L16/44100/1.
    #[test]
    fn encoders_run_at_the_rate_their_payload_type_declares() {
        for codec in [
            CodecType::G711Ulaw,
            CodecType::G711Alaw,
            CodecType::G722,
            CodecType::L16,
        ] {
            let Ok(enc) = create_encoder(codec) else {
                continue; // codec needs an external tool that may be absent
            };
            assert_eq!(
                enc.sample_rate(),
                codec.sample_rate(),
                "{} encoder rate does not match its declared rate",
                codec.name()
            );
        }
    }

    /// Encoder and decoder for the same codec must agree, or the tool cannot
    /// even monitor its own transmission correctly.
    #[test]
    fn encoder_and_decoder_agree_on_rate() {
        for codec in [CodecType::G711Ulaw, CodecType::G711Alaw, CodecType::L16] {
            let (Ok(enc), Ok(dec)) = (create_encoder(codec), create_decoder(codec)) else {
                continue;
            };
            assert_eq!(enc.sample_rate(), dec.sample_rate(), "{}", codec.name());
        }
    }

    #[test]
    fn test_create_decoder_ulaw() {
        let decoder = create_decoder(CodecType::G711Ulaw);
        assert!(decoder.is_ok());
        assert_eq!(decoder.unwrap().codec_type(), CodecType::G711Ulaw);
    }

    #[test]
    fn test_create_decoder_alaw() {
        let decoder = create_decoder(CodecType::G711Alaw);
        assert!(decoder.is_ok());
        assert_eq!(decoder.unwrap().codec_type(), CodecType::G711Alaw);
    }

    #[test]
    fn test_create_decoder_by_payload_type() {
        // PCMU
        let decoder = create_decoder_for_payload_type(0);
        assert!(decoder.is_ok());
        assert_eq!(decoder.unwrap().codec_type(), CodecType::G711Ulaw);

        // PCMA
        let decoder = create_decoder_for_payload_type(8);
        assert!(decoder.is_ok());
        assert_eq!(decoder.unwrap().codec_type(), CodecType::G711Alaw);
    }

    #[test]
    fn test_create_encoder() {
        let encoder = create_encoder(CodecType::G711Ulaw);
        assert!(encoder.is_ok());
    }
}
