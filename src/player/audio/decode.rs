use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use symphonia::core::{
    codecs::{
        CodecParameters,
        audio::{
            AudioDecoder as Codec, AudioDecoderOptions, CODEC_ID_NULL_AUDIO,
            well_known::CODEC_ID_OPUS,
        },
    },
    errors::Error as SymphoniaError,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, probe::Hint},
    io::{MediaSource, MediaSourceStream},
    meta::MetadataOptions,
    units::Time,
};

use super::{buffer::HttpSource, hls::HlsSource};
use crate::innertube;

#[derive(Clone)]
pub enum Input {
    Http(Arc<HttpSource>),
    Hls(Arc<HlsSource>),
    File(PathBuf),
}

trait ReadSeek: Read + Seek + Send + Sync {}
impl<T: Read + Seek + Send + Sync> ReadSeek for T {}

impl Input {
    fn open(&self, cancel: &Arc<AtomicBool>) -> io::Result<Box<dyn ReadSeek>> {
        Ok(match self {
            Self::Http(source) => Box::new(source.cursor(cancel.clone())),
            Self::Hls(source) => Box::new(source.cursor(cancel.clone())),
            Self::File(path) => Box::new(File::open(path)?),
        })
    }

    pub fn error(&self) -> Option<innertube::Error> {
        match self {
            Self::Http(source) => source.error(),
            Self::Hls(source) => source.error(),
            Self::File(_) => None,
        }
    }

    /// How much of the track is there without a gap from the reader on, 0..1.
    pub fn buffered_fraction(&self) -> f32 {
        match self {
            Self::Http(source) => source.buffered_fraction(),
            Self::Hls(source) => source.buffered_fraction(),
            Self::File(_) => 1.0,
        }
    }

    pub fn bytes_received(&self) -> u64 {
        match self {
            Self::Http(source) => source.bytes_received(),
            Self::Hls(source) => source.bytes_received(),
            Self::File(_) => 0,
        }
    }
}

struct Source {
    inner: Box<dyn ReadSeek>,
    splice: Option<(u64, u64)>,
    pos: u64,
    len: Option<u64>,
}

impl Read for Source {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let mut limit = out.len();
        if let Some((header, from)) = self.splice {
            if self.pos < header {
                limit = limit.min((header - self.pos) as usize);
            } else if self.pos == header {
                self.inner.seek(SeekFrom::Start(from))?;
            }
        }
        let count = self.inner.read(&mut out[..limit])?;
        self.pos += count as u64;
        Ok(count)
    }
}

impl Seek for Source {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if self.splice.is_some() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.pos = self.inner.seek(to)?;
        Ok(self.pos)
    }
}

impl MediaSource for Source {
    fn is_seekable(&self) -> bool {
        self.splice.is_none()
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

/// The `sidx` of a fragmented mp4.
#[derive(Debug, PartialEq)]
struct Index {
    header_len: u64,
    /// `(start seconds, byte offset)` per fragment.
    fragments: Vec<(f64, u64)>,
    duration: f64,
    end: u64,
}

/// Fragments as in [`Index`], their duration in seconds and where the last one ends.
type Sidx = (Vec<(f64, u64)>, f64, u64);

const SIDX_LIMIT: u64 = 1 << 20;

fn parse_sidx(body: &[u8], end: u64) -> Option<Sidx> {
    let be = |at: usize, len: usize| -> Option<u64> {
        Some(
            body.get(at..at + len)?
                .iter()
                .fold(0, |n, b| (n << 8) | u64::from(*b)),
        )
    };
    let wide = if *body.first()? == 0 { 4 } else { 8 };
    let timescale = be(8, 4)? as f64;
    let first_offset = be(12 + wide, wide)?;
    let count = be(12 + 2 * wide + 2, 2)? as usize;
    let mut offset = end + first_offset;
    let mut time = 0.0;
    let mut fragments = Vec::with_capacity(count);
    for i in 0..count {
        let at = 12 + 2 * wide + 4 + i * 12;
        let size = be(at, 4)?;
        if size & 0x8000_0000 != 0 || timescale == 0.0 {
            return None;
        }
        fragments.push((time, offset));
        offset += size;
        time += be(at + 4, 4)? as f64 / timescale;
    }
    Some((fragments, time, offset))
}

fn hls_index(source: &HlsSource) -> Index {
    Index {
        header_len: 0,
        fragments: source.starts().zip(0..).collect(),
        duration: source.duration(),
        end: 0,
    }
}

/// The whole index of a file. One saved from an HLS stream has a `sidx` in every segment, each
/// for its own few seconds, so reading only the first would make the track that short.
fn read_file_index(reader: &mut dyn ReadSeek) -> io::Result<Option<Index>> {
    let Some(mut index) = read_index(reader)? else {
        return Ok(None);
    };
    while let Some((fragments, duration, end)) = next_sidx(reader, index.end)? {
        let start = index.duration;
        let later = fragments
            .into_iter()
            .map(|(time, offset)| (start + time, offset));
        index.fragments.extend(later);
        index.duration += duration;
        index.end = end;
    }
    Ok(Some(index))
}

/// The `sidx` of the segment at `at`, `None` at the end of the file.
fn next_sidx(reader: &mut dyn ReadSeek, mut at: u64) -> io::Result<Option<Sidx>> {
    for _ in 0..16 {
        let Some((kind, size)) = box_at(reader, at)? else {
            return Ok(None);
        };
        if &kind == b"sidx" && size < SIDX_LIMIT {
            let mut body = vec![0; size as usize - 8];
            reader.read_exact(&mut body)?;
            return Ok(parse_sidx(&body, at + size).filter(|(_, _, end)| *end > at + size));
        }
        if matches!(&kind, b"moof" | b"mdat") {
            return Ok(None);
        }
        at += size;
    }
    Ok(None)
}

fn box_at(reader: &mut dyn ReadSeek, at: u64) -> io::Result<Option<([u8; 4], u64)>> {
    reader.seek(SeekFrom::Start(at))?;
    let mut header = [0; 8];
    if reader.read_exact(&mut header).is_err() {
        return Ok(None);
    }
    let [a, b, c, d, kind @ ..] = header;
    let size = u64::from(u32::from_be_bytes([a, b, c, d]));
    Ok((size >= 8).then_some((kind, size)))
}

fn read_index(reader: &mut dyn ReadSeek) -> io::Result<Option<Index>> {
    let mut at = 0u64;
    let mut sidx = None;
    for _ in 0..16 {
        let Some((kind, size)) = box_at(reader, at)? else {
            break;
        };
        let kind = &kind;
        if at == 0 && kind != b"ftyp" {
            break;
        }
        if kind == b"moof" {
            return Ok(sidx.map(|(fragments, duration, end)| Index {
                header_len: at,
                fragments,
                duration,
                end,
            }));
        }
        if kind == b"mdat" {
            break;
        }
        if kind == b"sidx" && size < SIDX_LIMIT {
            let mut body = vec![0; size as usize - 8];
            reader.read_exact(&mut body)?;
            sidx = parse_sidx(&body, at + size);
        }
        at += size;
    }
    Ok(None)
}

struct Reader {
    format: Box<dyn FormatReader>,
    codec: Box<dyn Codec>,
    track: u32,
}

pub struct Decoder {
    input: Input,
    cancel: Arc<AtomicBool>,
    index: Option<Index>,
    reader: Reader,
    samples: Vec<f32>,
    skip: u64,
    units: f64,
    pub sample_rate: u32,
    /// Seconds, 0 when the container does not say.
    pub duration: f64,
}

fn open_reader(
    input: &Input,
    cancel: &Arc<AtomicBool>,
    splice: Option<(u64, u64)>,
) -> Result<Reader, SymphoniaError> {
    let mut inner = input.open(cancel)?;
    let len = match input {
        Input::Http(source) => source.len(),
        Input::Hls(_) => None,
        Input::File(path) => std::fs::metadata(path).ok().map(|m| m.len()),
    };
    inner.seek(SeekFrom::Start(0))?;
    let source = Source {
        inner,
        splice,
        pos: 0,
        len: len.filter(|_| splice.is_none()),
    };
    let mut hint = Hint::new();
    if let Input::File(path) = input
        && let Some(extension) = path.extension().and_then(|e| e.to_str())
    {
        hint.with_extension(extension);
    }
    let format = symphonia::default::get_probe().probe(
        &hint,
        MediaSourceStream::new(Box::new(source), Default::default()),
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;
    let (track_id, audio_params) = format
        .tracks()
        .iter()
        .find_map(|t| match t.codec_params.as_ref() {
            Some(CodecParameters::Audio(params))
                if params.codec != CODEC_ID_NULL_AUDIO && params.sample_rate.is_some() =>
            {
                Some((t.id, params))
            }
            _ => None,
        })
        .ok_or(SymphoniaError::Unsupported("no audio track"))?;
    let codec: Box<dyn Codec> = if audio_params.codec == CODEC_ID_OPUS {
        Box::new(super::opus::OpusDecoder::new(audio_params)?)
    } else {
        // Concatenated HLS MP3 streams (live or cached) carry segment 0's Xing frame count;
        // disabling gapless trimming prevents Symphonia 0.6 from truncating later segments.
        symphonia::default::get_codecs()
            .make_audio_decoder(audio_params, &AudioDecoderOptions::default().gapless(false))?
    };
    Ok(Reader {
        format,
        codec,
        track: track_id,
    })
}

impl Decoder {
    pub fn open(input: Input, cancel: Arc<AtomicBool>) -> Result<Self, SymphoniaError> {
        let index = match &input {
            Input::Hls(source) => Some(hls_index(source)),
            Input::File(_) => read_file_index(input.open(&cancel)?.as_mut())?,
            Input::Http(_) => read_index(input.open(&cancel)?.as_mut())?,
        };
        let splice = index
            .as_ref()
            .and_then(|i| Some((i.header_len, i.fragments.first()?.1)));
        let reader = open_reader(&input, &cancel, splice)?;
        let track = reader.format.tracks().iter().find(|t| t.id == reader.track);
        let sample_rate = track
            .and_then(|t| match t.codec_params.as_ref() {
                Some(CodecParameters::Audio(params)) => params.sample_rate,
                _ => None,
            })
            .unwrap_or(44_100);
        if sample_rate == 0 {
            return Err(SymphoniaError::Unsupported("zero sample rate"));
        }
        let container = track
            .and_then(|t| t.duration.and_then(|d| t.time_base?.calc_duration(d)))
            .map(|time| time.as_secs_f64())
            .or_else(|| {
                let frames = track?.num_frames?;
                Some(frames as f64 / f64::from(sample_rate))
            })
            .unwrap_or(0.0);
        let duration = index.as_ref().map_or(container, |i| i.duration);
        // mp4 keeps its timestamps in samples, WebM in milliseconds
        let units = track
            .and_then(|t| t.time_base)
            .map_or(f64::from(sample_rate), |base| {
                f64::from(base.denom.get()) / f64::from(base.numer.get())
            });
        Ok(Self {
            input,
            cancel,
            index,
            reader,
            samples: Vec::new(),
            skip: 0,
            units,
            sample_rate,
            duration,
        })
    }

    /// Continues from `seconds`.
    pub fn seek(&mut self, seconds: f64) -> Result<(), SymphoniaError> {
        let seconds = seconds.max(0.0);
        self.skip = 0;
        if let Some(index) = &self.index {
            let found = index
                .fragments
                .partition_point(|(start, _)| *start <= seconds);
            let (start, offset) = index
                .fragments
                .get(found.saturating_sub(1))
                .copied()
                .ok_or(SymphoniaError::Unsupported("empty fragment index"))?;
            self.reader = open_reader(&self.input, &self.cancel, Some((index.header_len, offset)))?;
            self.skip = ((seconds - start) * f64::from(self.sample_rate)) as u64;
            return Ok(());
        }
        let target = if self.duration > 0.0 {
            seconds.min((self.duration - 0.05).max(0.0))
        } else {
            seconds
        };
        let seeked = self.reader.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::try_from_secs_f64(target).unwrap_or_default(),
                track_id: Some(self.reader.track),
            },
        )?;
        let behind = seeked
            .required_ts
            .get()
            .saturating_sub(seeked.actual_ts.get())
            .max(0) as u64;
        self.skip = (behind as f64 * f64::from(self.sample_rate) / self.units) as u64;
        self.reader.codec.reset();
        Ok(())
    }

    pub fn next(&mut self, out: &mut Vec<[f32; 2]>) -> Result<bool, SymphoniaError> {
        let packet = loop {
            match self.reader.format.next_packet() {
                Ok(Some(packet)) if packet.track_id == self.reader.track => break packet,
                Ok(Some(_)) => {}
                Ok(None) => return Ok(false),
                Err(SymphoniaError::IoError(error))
                    if error.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
        };
        let decoded = match self.reader.codec.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(error)) => {
                log::warn!("bad audio packet: {error}");
                return Ok(true);
            }
            Err(error) => return Err(error),
        };
        let spec = decoded.spec();
        if spec.rate() == 0 {
            log::warn!("bad audio packet: zero sample rate");
            return Ok(true);
        }
        let channels = spec.channels().count().max(1);
        let frames = decoded.frames();
        self.samples.resize(frames * channels, 0.0);
        decoded.copy_to_slice_interleaved(&mut self.samples);
        self.sample_rate = spec.rate();
        let drop = (self.skip.min(frames as u64)) as usize;
        self.skip -= drop as u64;
        out.extend(
            self.samples
                .chunks_exact(channels)
                .skip(drop)
                .map(|frame| [frame[0], frame[1.min(channels - 1)]]),
        );
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fragment_index_gives_times_and_offsets() {
        let mut body = vec![0, 0, 0, 0];
        for word in [1u32, 1000, 0, 16] {
            body.extend(word.to_be_bytes());
        }
        body.extend([0, 0, 0, 2]);
        for (size, duration) in [(100u32, 10_000u32), (200, 5_000)] {
            body.extend(size.to_be_bytes());
            body.extend(duration.to_be_bytes());
            body.extend([0; 4]);
        }
        assert_eq!(
            parse_sidx(&body, 500),
            Some((vec![(0.0, 516), (10.0, 616)], 15.0, 816))
        );
    }
}
