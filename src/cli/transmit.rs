use crate::codec::{create_encoder, CodecType};
use crate::network::{create_transmit_socket, RtpPacket};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::time::{Duration, Instant};
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum TransmitError {
    #[error("Invalid address: {0}")]
    #[allow(dead_code)]
    InvalidAddress(String),

    #[error("File not found: {0}")]
    FileNotFound(String),

    #[error("Unsupported audio format: {0}")]
    UnsupportedFormat(String),

    #[error("Codec error: {0}")]
    Codec(#[from] crate::codec::CodecError),

    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("Audio decode error: {0}")]
    AudioDecode(String),
}

pub struct TransmitOptions {
    pub file: std::path::PathBuf,
    pub address: Ipv4Addr,
    pub port: u16,
    pub codec: CodecType,
    pub ttl: u8,
    pub loop_audio: bool,
    pub interface: Option<Ipv4Addr>,
    pub quiet: bool,
}

/// Run the transmit command
pub async fn run_transmit(options: TransmitOptions) -> Result<(), TransmitError> {
    if !options.file.exists() {
        return Err(TransmitError::FileNotFound(
            options.file.to_string_lossy().to_string(),
        ));
    }

    // Create transmit socket
    let socket = create_transmit_socket(options.ttl, options.interface).await?;
    let dest = SocketAddrV4::new(options.address, options.port);

    // Create encoder
    let mut encoder = create_encoder(options.codec)?;
    let frame_size = encoder.frame_size();
    let sample_rate = encoder.sample_rate();

    if !options.quiet {
        println!("Transmitting {} to {}:{}", options.file.display(), options.address, options.port);
        println!("  Codec: {}", options.codec.name());
        println!("  TTL: {}", options.ttl);
        println!();
    }

    // Generate a random SSRC
    let ssrc: u32 = rand_ssrc();

    // RTP stream state, held across `--loop` iterations. Resetting any of this
    // per iteration restarts the sequence at 0 mid-stream, which the receiver
    // correctly reads as a burst of stale reordered packets and drops wholesale
    // ("got old packet 0, expected 72, gap 72 <= max_reorder (100), dropping!").
    // The loop is meant to be one continuous page, not a new stream each pass.
    let mut sequence: u16 = 0;
    let mut timestamp: u32 = 0;
    let mut total_samples_sent: u64 = 0;

    // RFC 3551: G.722 carries a 8 kHz RTP clock despite sampling at 16 kHz, so
    // its timestamp advances by half the frame's sample count. Every other
    // codec here advances by the full count.
    let ts_increment = options.codec.rtp_timestamp_increment(frame_size);

    // Read and encode the whole file up front, exactly as the Polycom
    // transmitter does. Encoding inside the send loop put a per-frame codec
    // round-trip on the critical path: frames carrying 20 ms of audio went out
    // every ~26 ms, so the receiver starved by ~30% and the page played back
    // choppy with a stream of resampler timestamp discontinuities. The pacing
    // sleep below can only ever wait, never catch up, so any per-frame work
    // that overruns the frame duration becomes the send rate.
    let samples = read_audio_file(&options.file, sample_rate)?;

    if !options.quiet {
        let duration = samples.len() as f64 / sample_rate as f64;
        println!("  Duration: {:.1}s ({} samples)", duration, samples.len());
        print!("  Encoding...");
        io::stdout().flush().ok();
    }

    // (encoded payload, input samples it represents) - the last frame is padded
    // to a whole frame but must only advance the clock by its real sample count.
    let mut encoded_frames: Vec<(Vec<u8>, usize)> = Vec::new();
    for chunk in samples.chunks(frame_size) {
        let frame: Vec<i16> = if chunk.len() < frame_size {
            let mut padded = chunk.to_vec();
            padded.resize(frame_size, 0);
            padded
        } else {
            chunk.to_vec()
        };
        encoded_frames.push((encoder.encode(&frame)?, chunk.len()));
    }

    if !options.quiet {
        println!(" {} frames", encoded_frames.len());
    }

    // Start the pacing clock AFTER encoding, not before. Encoding a long file
    // takes real time, and the sleep below only ever waits for the clock to
    // catch up -- so a clock started before the encode is already far past
    // every frame's target and the whole page floods out at once (audible as a
    // single click at the receiver).
    let start = Instant::now();

    loop {
        // Progress is per-iteration; the RTP and pacing counters above are not.
        let mut iter_samples_sent = 0usize;

        for (encoded, chunk_len) in &encoded_frames {
            // Build RTP packet
            let packet = RtpPacket::build(
                options.codec.payload_type(),
                sequence,
                timestamp,
                ssrc,
                encoded,
                false,
            );

            // Send
            socket.send_to(&packet, dest).await?;

            sequence = sequence.wrapping_add(1);
            timestamp = timestamp.wrapping_add(ts_increment);
            iter_samples_sent += chunk_len;
            total_samples_sent += *chunk_len as u64;

            // Rate limiting - sleep to maintain real-time pace. Paced against
            // the whole stream, so looping does not drift a frame per pass.
            let expected_time =
                Duration::from_secs_f64(total_samples_sent as f64 / sample_rate as f64);
            let elapsed = start.elapsed();
            if expected_time > elapsed {
                tokio::time::sleep(expected_time - elapsed).await;
            }

            // Progress update
            if !options.quiet && sequence.is_multiple_of(50) {
                let progress = 100.0 * iter_samples_sent as f64 / samples.len() as f64;
                print!("\r  Progress: {:.1}%   ", progress);
                io::stdout().flush().ok();
            }
        }

        if !options.quiet {
            println!("\r  Progress: 100.0% - Complete");
        }

        if !options.loop_audio {
            break;
        }

        if !options.quiet {
            println!("  Looping...");
        }
    }

    Ok(())
}

/// Read an audio file and return samples at the target sample rate
fn read_audio_file(path: &Path, target_rate: u32) -> Result<Vec<i16>, TransmitError> {
    let file = std::fs::File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
        hint.with_extension(&ext.to_string_lossy());
    }

    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| TransmitError::UnsupportedFormat(e.to_string()))?;

    let mut format = probed.format;

    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
        .ok_or_else(|| TransmitError::UnsupportedFormat("No audio track found".into()))?;

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| TransmitError::UnsupportedFormat(e.to_string()))?;

    let track_id = track.id;
    let source_rate = track.codec_params.sample_rate.unwrap_or(target_rate);
    let channels = track.codec_params.channels.map(|c| c.count()).unwrap_or(1);

    let mut samples: Vec<i16> = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::IoError(_)) => break, // EOF
            Err(e) => return Err(TransmitError::AudioDecode(e.to_string())),
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = decoder
            .decode(&packet)
            .map_err(|e| TransmitError::AudioDecode(e.to_string()))?;

        // Convert to i16 samples
        let frame_samples = convert_to_i16(&decoded);

        // Mix to mono if stereo
        let mono_samples: Vec<i16> = if channels > 1 {
            frame_samples
                .chunks(channels)
                .map(|chunk| {
                    let sum: i32 = chunk.iter().map(|&s| s as i32).sum();
                    (sum / channels as i32) as i16
                })
                .collect()
        } else {
            frame_samples
        };

        samples.extend(mono_samples);
    }

    // Resample if needed
    if source_rate != target_rate {
        samples = simple_resample(&samples, source_rate, target_rate);
    }

    Ok(samples)
}

/// Convert audio buffer to i16 samples
fn convert_to_i16(buffer: &AudioBufferRef) -> Vec<i16> {
    match buffer {
        AudioBufferRef::S8(buf) => buf
            .chan(0)
            .iter()
            .map(|&s| (s as i16) * 256)
            .collect(),
        AudioBufferRef::S16(buf) => buf.chan(0).to_vec(),
        AudioBufferRef::S32(buf) => buf.chan(0).iter().map(|&s| (s >> 16) as i16).collect(),
        AudioBufferRef::F32(buf) => buf
            .chan(0)
            .iter()
            .map(|&s| (s * 32767.0).clamp(-32768.0, 32767.0) as i16)
            .collect(),
        AudioBufferRef::F64(buf) => buf
            .chan(0)
            .iter()
            .map(|&s| (s * 32767.0).clamp(-32768.0, 32767.0) as i16)
            .collect(),
        AudioBufferRef::U8(buf) => buf
            .chan(0)
            .iter()
            .map(|&s| ((s as i16 - 128) * 256))
            .collect(),
        AudioBufferRef::U16(buf) => buf
            .chan(0)
            .iter()
            .map(|&s| (s as i32 - 32768) as i16)
            .collect(),
        AudioBufferRef::U24(buf) => buf
            .chan(0)
            .iter()
            .map(|&s| ((s.inner() as i32 - 8_388_608) >> 8) as i16)
            .collect(),
        AudioBufferRef::S24(buf) => buf
            .chan(0)
            .iter()
            .map(|&s| (s.inner() >> 8) as i16)
            .collect(),
        AudioBufferRef::U32(buf) => buf
            .chan(0)
            .iter()
            // Convert unsigned 32-bit to signed 16-bit: subtract 2^31 to center, then shift
            .map(|&s| ((s as i64 - (1_i64 << 31)) >> 16) as i16)
            .collect(),
    }
}

/// Simple linear interpolation resampling
fn simple_resample(samples: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    let ratio = from_rate as f64 / to_rate as f64;
    let new_len = (samples.len() as f64 / ratio) as usize;

    (0..new_len)
        .map(|i| {
            let pos = i as f64 * ratio;
            let idx = pos.floor() as usize;
            let frac = pos.fract();

            if idx + 1 >= samples.len() {
                samples[idx.min(samples.len() - 1)]
            } else {
                let a = samples[idx] as f64;
                let b = samples[idx + 1] as f64;
                (a + (b - a) * frac) as i16
            }
        })
        .collect()
}

/// Generate a random SSRC
fn rand_ssrc() -> u32 {
    use std::time::SystemTime;
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u32;

    // Simple LCG (constants from glibc)
    seed.wrapping_mul(1_103_515_245).wrapping_add(12345)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_resample() {
        let samples: Vec<i16> = vec![0, 100, 200, 300, 400, 500, 600, 700];

        // Downsample 2:1
        let resampled = simple_resample(&samples, 16000, 8000);
        assert_eq!(resampled.len(), 4);

        // Upsample 1:2
        let resampled = simple_resample(&samples, 8000, 16000);
        assert_eq!(resampled.len(), 16);
    }
}
