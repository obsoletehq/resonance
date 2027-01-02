use symphonia::core::{
    audio::{
        AudioBuffer, AudioMut as _, AudioSpec, GenericAudioBufferRef,
        layouts::{CHANNEL_LAYOUT_MONO, CHANNEL_LAYOUT_STEREO},
    },
    codecs::{
        CodecInfo,
        audio::{AudioCodecParameters, AudioDecoder, FinalizeResult},
    },
    errors::{Error as SymphoniaError, Result},
    packet::PacketRef,
};

const CODEC_INFO: CodecInfo = CodecInfo {
    short_name: "opus",
    long_name: "Opus",
    profiles: &[],
};

/// Opus always decodes at 48 kHz, whatever rate the encoder was given.
const RATE: u32 = 48_000;
/// The `OpusHead` of the `CodecPrivate` of a WebM stream.
const HEAD_LEN: usize = 19;

pub struct OpusDecoder {
    params: AudioCodecParameters,
    decoder: opus_pure::OpusDecoder,
    spec: AudioSpec,
    pre_skip: u64,
    head_skip: u64,
    pcm: Vec<f32>,
    buffer: AudioBuffer<f32>,
}

/// The channels and pre-skip of an `OpusHead`, and 2 channels when there is none.
fn head(extra: Option<&[u8]>) -> (u32, u64) {
    match extra {
        Some(head) if head.len() >= HEAD_LEN && &head[..8] == b"OpusHead" => {
            let channels = u32::from(head[9]).clamp(1, 2);
            let pre_skip = u64::from(u16::from_le_bytes([head[10], head[11]]));
            (channels, pre_skip)
        }
        _ => (2, 0),
    }
}

impl OpusDecoder {
    pub fn new(params: &AudioCodecParameters) -> Result<Self> {
        let (channels, pre_skip) = head(params.extra_data.as_deref());
        let spec = AudioSpec::new(
            RATE,
            if channels == 1 {
                CHANNEL_LAYOUT_MONO
            } else {
                CHANNEL_LAYOUT_STEREO
            },
        );
        let decoder = opus_pure::OpusDecoder::new(RATE as i32, channels as usize)
            .map_err(|_| SymphoniaError::Unsupported("opus: no decoder"))?;
        Ok(Self {
            params: params.clone(),
            decoder,
            spec: spec.clone(),
            pre_skip,
            head_skip: pre_skip,
            pcm: vec![0.0; opus_pure::MAX_PACKET_SAMPLES * channels as usize],
            buffer: AudioBuffer::new(spec, opus_pure::MAX_PACKET_SAMPLES),
        })
    }
}

impl AudioDecoder for OpusDecoder {
    fn reset(&mut self) {
        let _ = self.decoder.reset_state();
        self.pre_skip = self.head_skip;
    }

    fn codec_info(&self) -> &CodecInfo {
        &CODEC_INFO
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
        let channels = self.spec.channels().count();
        let decoded = self
            .decoder
            .decode(packet.data, opus_pure::MAX_PACKET_SAMPLES, &mut self.pcm)
            .map_err(|_| {
                self.buffer.clear();
                SymphoniaError::DecodeError("opus: bad packet")
            })?;
        let skip = self.pre_skip.min(decoded as u64) as usize;
        self.pre_skip -= skip as u64;
        let frames = decoded - skip;
        self.buffer.clear();
        self.buffer.render_silence(Some(frames));
        for (channel, plane) in self.buffer.iter_planes_mut().enumerate() {
            for (frame, sample) in plane.iter_mut().enumerate() {
                *sample = self.pcm[(skip + frame) * channels + channel];
            }
        }
        Ok(GenericAudioBufferRef::F32(&self.buffer))
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult { verify_ok: None }
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        GenericAudioBufferRef::F32(&self.buffer)
    }
}

#[cfg(test)]
mod tests {
    use symphonia::core::{
        codecs::audio::{AudioCodecParameters, well_known::CODEC_ID_OPUS},
        packet::Packet,
        units::{Duration, Timestamp},
    };

    use super::*;

    #[test]
    fn decodes_a_packet_and_drops_the_encoder_delay() {
        let mut encoder =
            opus_pure::OpusEncoder::new(RATE as i32, 2, opus_pure::Application::Audio).unwrap();
        let pre_skip = encoder.lookahead();
        let mut packet = vec![0u8; opus_pure::MAX_PACKET_BYTES];
        let samples: Vec<f32> = (0..960 * 2)
            .map(|i| ((i / 2) as f32 * 0.01).sin() * 0.5)
            .collect();
        let len = encoder.encode(&samples, 960, &mut packet).unwrap();

        let mut head = Vec::from(&b"OpusHead"[..]);
        head.push(1);
        head.push(2);
        head.extend_from_slice(&(pre_skip as u16).to_le_bytes());
        head.extend_from_slice(&RATE.to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes());
        head.push(0);

        let mut params = AudioCodecParameters::new();
        params.codec = CODEC_ID_OPUS;
        params.sample_rate = Some(RATE);
        params.extra_data = Some(head.into_boxed_slice());
        let mut decoder = OpusDecoder::new(&params).unwrap();
        let packet = Packet::new(0, Timestamp::ZERO, Duration::new(0), packet[..len].to_vec());
        let frames = decoder.decode(&packet).unwrap().frames();
        assert_eq!(frames + pre_skip, 960);
        assert_eq!(decoder.spec.channels().count(), 2);
    }
}
