use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use crate::ARGS;
use crate::external;
use crate::interface::AudioReencodeType;
use crate::interface::StreamRef;
use crate::interface::VideoEncoder;

use color_eyre::eyre::{Result, WrapErr};
use ffmpeg::ChannelLayout;
pub use ffmpeg::codec;
pub use ffmpeg::codec::Context;
pub use ffmpeg::codec::Parameters;
pub use ffmpeg::format::context::Input;
use ffmpeg::format::stream::Disposition;
pub use ffmpeg::media::Type;
use tracing::*;

#[derive(Debug, Clone, Copy)]
pub enum FieldOrder {
    Progressive,
    Unknown,
    Interlaced,
}

#[derive(Debug, Clone)]
pub struct Video {
    pub file: usize,
    pub index: usize,
    pub codec: codec::Id,
    pub field_order: FieldOrder,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Audio {
    pub file: usize,
    pub index: usize,
    pub codec: codec::Id,
    pub lang: Option<String>,
    pub channels: i32,
    pub channel_layout: ChannelLayout,
    pub profile: Option<ffmpeg::codec::Profile>,
    pub original_title: Option<String>,
    pub title: String,
    pub is_forced: bool,
}

#[derive(Debug, Clone)]
pub struct Subtitle {
    pub file: usize,
    pub index: usize,
    pub codec: codec::Id,
    pub lang: Option<String>,
    pub original_title: Option<String>,
    pub title: String,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
}

#[derive(Debug, Clone)]
pub enum Stream {
    Video(Video),
    Audio(Audio),
    Subtitle(Subtitle),
}

pub struct StreamMappings {
    pub video: Vec<Stream>,
    pub audio: Vec<Stream>,
    pub subtitle: Vec<Stream>,
}

impl Stream {
    pub fn file(&self) -> usize {
        match self {
            Stream::Video(x) => x.file,
            Stream::Audio(x) => x.file,
            Stream::Subtitle(x) => x.file,
        }
    }

    pub fn index(&self) -> usize {
        match self {
            Stream::Video(x) => x.index,
            Stream::Audio(x) => x.index,
            Stream::Subtitle(x) => x.index,
        }
    }

    pub fn codec(&self) -> codec::Id {
        match self {
            Stream::Video(x) => x.codec,
            Stream::Audio(x) => x.codec,
            Stream::Subtitle(x) => x.codec,
        }
    }

    pub fn as_audio(&self) -> Option<&Audio> {
        if let Self::Audio(v) = self {
            Some(v)
        } else {
            None
        }
    }

    fn video(
        file: usize,
        index: usize,
        codec_context: Context,
        codec_parameters: Parameters,
    ) -> Self {
        let codec = codec_parameters.id();

        let decoder = codec_context.decoder().video();
        // SAFETY: we have a shared reference to the decoder, and field_order is a repr(u32) enum that owns no resources
        let field_order = match unsafe { decoder.map(|x| (*x.as_ptr()).field_order) } {
            Ok(ffmpeg::ffi::AVFieldOrder::AV_FIELD_PROGRESSIVE) => FieldOrder::Progressive,
            Ok(ffmpeg::ffi::AVFieldOrder::AV_FIELD_TT) => FieldOrder::Interlaced,
            Ok(ffmpeg::ffi::AVFieldOrder::AV_FIELD_TB) => FieldOrder::Interlaced,
            Ok(ffmpeg::ffi::AVFieldOrder::AV_FIELD_BT) => FieldOrder::Interlaced,
            Ok(ffmpeg::ffi::AVFieldOrder::AV_FIELD_BB) => FieldOrder::Interlaced,
            Ok(ffmpeg::ffi::AVFieldOrder::AV_FIELD_UNKNOWN) => FieldOrder::Unknown,

            Err(x) => {
                error!(stream = %index, err = ?x, "Error getting field order");
                FieldOrder::Unknown
            }
        };

        Self::Video(Video {
            file,
            index,
            codec,
            field_order,
        })
    }

    fn audio(
        file: usize,
        index: usize,
        codec_context: Context,
        codec_parameters: Parameters,
        tags: ffmpeg::DictionaryRef,
        disposition: Disposition,
    ) -> Result<Stream> {
        let codec = codec_parameters.id();
        let lang = tags.get("language").map(|f| f.to_string());
        let decoder = codec_context
            .decoder()
            .audio()
            .wrap_err("Failed to open audio decoder")?;
        let channel_layout = decoder.channel_layout().to_owned();
        let channels = channel_layout.channels();
        let profile = match decoder.profile() {
            codec::Profile::Unknown => None,
            x => Some(x),
        };
        let is_forced = disposition.contains(Disposition::FORCED);
        let original_title = tags.get("title").map(|x| x.to_string());
        let title = stream_title(original_title.as_deref(), lang.as_deref(), is_forced);

        Ok(Self::Audio(Audio {
            file,
            index,
            codec,
            lang,
            channels,
            channel_layout: channel_layout.to_owned(),
            profile,
            original_title,
            title,
            is_forced,
        }))
    }

    fn subtitle(
        file: usize,
        index: usize,
        codec_parameters: Parameters,
        tags: ffmpeg::DictionaryRef,
        disposition: Disposition,
    ) -> Stream {
        let codec = codec_parameters.id();
        let lang = tags.get("language").map(|f| f.to_string());
        let is_forced = disposition.contains(Disposition::FORCED);
        let original_title = tags.get("title").map(|x| x.to_string());
        let title = stream_title(original_title.as_deref(), lang.as_deref(), is_forced);

        Self::Subtitle(Subtitle {
            file,
            index,
            codec,
            lang,
            original_title,
            title,
            is_forced,
            is_hearing_impaired: disposition.contains(Disposition::HEARING_IMPAIRED),
        })
    }

    pub fn as_subtitle(&self) -> Option<&Subtitle> {
        if let Self::Subtitle(v) = self {
            Some(v)
        } else {
            None
        }
    }

    pub fn get_original_title(&self) -> Option<Option<&str>> {
        match self {
            Stream::Audio(x) => Some(x.original_title.as_deref()),
            Stream::Subtitle(x) => Some(x.original_title.as_deref()),
            _ => None,
        }
    }
    pub fn get_title(&self) -> Option<&str> {
        match self {
            Stream::Audio(x) => Some(&x.title),
            Stream::Subtitle(x) => Some(&x.title),
            _ => None,
        }
    }
}

impl StreamMappings {
    pub fn iter(&self) -> impl Iterator<Item = &Stream> {
        self.video
            .iter()
            .chain(self.audio.iter())
            .chain(self.subtitle.iter())
    }
}

pub fn parse_stream_metadata(file: Input, fileno: usize) -> Result<Vec<Stream>> {
    file.streams()
        .filter_map(|stream| -> Option<Result<Stream>> {
            let index = stream.index();
            let codec_parameters = stream.parameters();
            let codec_context =
                match ffmpeg::codec::context::Context::from_parameters(codec_parameters.clone()) {
                    Ok(context) => context,
                    Err(err) => {
                        return Some(Err(err).wrap_err_with(|| {
                            format!("Failed to read parameters of stream {index}")
                        }));
                    }
                };
            let tags = stream.metadata();
            let disposition = stream.disposition();

            match codec_context.medium() {
                Type::Video => Some(Ok(Stream::video(
                    fileno,
                    index,
                    codec_context,
                    codec_parameters,
                ))),
                Type::Audio => Some(Stream::audio(
                    fileno,
                    index,
                    codec_context,
                    codec_parameters,
                    tags,
                    disposition,
                )),
                Type::Subtitle => Some(Ok(Stream::subtitle(
                    fileno,
                    index,
                    codec_parameters,
                    tags,
                    disposition,
                ))),
                _ => None,
            }
        })
        .collect()
}

/// The streams of `path`, a subtitle file next to `video`, described by its name, as subtitle
/// files have no tags of their own.
pub fn parse_external_subtitle(video: &Path, path: &Path, fileno: usize) -> Result<Vec<Stream>> {
    external::check_encoding(path)?;
    let file =
        ffmpeg::format::input(path).wrap_err_with(|| format!("Filepath: {}", path.display()))?;
    let tags = external::tags(video, path);
    let mut streams = parse_stream_metadata(file, fileno)?;
    for stream in &mut streams {
        if let Stream::Subtitle(subtitle) = stream {
            subtitle.lang = tags.lang.map(str::to_owned);
            subtitle.is_forced = tags.forced;
            subtitle.is_hearing_impaired = tags.hearing_impaired;
            subtitle.title = stream_title(None, tags.lang, tags.forced);
            if tags.hearing_impaired {
                subtitle.title.push_str(" [SDH]");
            }
        }
    }
    Ok(streams)
}

pub fn get_stream_mappings(parsed: &[Stream]) -> StreamMappings {
    let mut videos = Vec::new();
    let mut audios = Vec::new();
    let mut subtitles = Vec::new();

    for stream in parsed {
        match stream {
            Stream::Video(x) => {
                if x.codec != codec::Id::MJPEG {
                    videos.push(Stream::Video(x.clone()));
                }
            }

            Stream::Audio(x) => {
                if !ARGS.override_audio.is_empty() {
                    if ARGS
                        .override_audio
                        .contains(&StreamRef::new(x.file, x.index))
                    {
                        audios.push(Stream::Audio(x.clone()));
                    }
                } else if ARGS.all_streams {
                    audios.push(Stream::Audio(x.clone()));
                } else if let Some(lang) = x.lang.as_deref()
                    && ARGS.audio_languages.iter().any(|x| x == lang)
                {
                    audios.push(Stream::Audio(x.clone()));
                }
            }

            Stream::Subtitle(x) => {
                if !ARGS.override_subs.is_empty() {
                    if ARGS
                        .override_subs
                        .contains(&StreamRef::new(x.file, x.index))
                    {
                        subtitles.push(Stream::Subtitle(x.clone()));
                    }
                } else if ARGS.all_streams {
                    subtitles.push(Stream::Subtitle(x.clone()));
                } else if let Some(lang) = x.lang.as_deref()
                    && ARGS
                        .subtitle_languages
                        .iter()
                        .any(|x| external::same_language(x, lang))
                {
                    subtitles.push(Stream::Subtitle(x.clone()));
                }
            }
        }
    }

    match videos.len() {
        0..=1 => {}
        n => {
            warn!(%n, "File has multiple video streams. Only the first stream will be kept");
            videos.truncate(1);
        }
    }

    if audios.is_empty() {
        warn!("No english audio streams found. Retaining all audio streams");
        for stream in parsed {
            if let Stream::Audio(x) = stream {
                audios.push(Stream::Audio(x.clone()));
            }
        }
    }

    if subtitles.is_empty() {
        warn!("No english subtitle streams found. Retaining all subtitle streams");
        for stream in parsed {
            if let Stream::Subtitle(x) = stream {
                subtitles.push(Stream::Subtitle(x.clone()));
            }
        }
    }

    StreamMappings {
        video: videos,
        audio: audios,
        subtitle: subtitles,
    }
}

#[rustfmt::skip]
fn is_pcm(x: codec::Id) -> bool {
    use codec::Id::*;

    // List pulled from the definition of codec::Id
    matches!(
        x,
        PCM_S16LE | PCM_S16BE | PCM_U16LE
        | PCM_U16BE | PCM_S8 | PCM_U8
        | PCM_MULAW | PCM_ALAW | PCM_S32LE
        | PCM_S32BE | PCM_U32LE | PCM_U32BE
        | PCM_S24LE | PCM_S24BE | PCM_U24LE
        | PCM_U24BE | PCM_S24DAUD | PCM_ZORK
        | PCM_S16LE_PLANAR | PCM_DVD | PCM_F32BE
        | PCM_F32LE | PCM_F64BE | PCM_F64LE
        | PCM_BLURAY | PCM_LXF | S302M
        | PCM_S8_PLANAR | PCM_S24LE_PLANAR | PCM_S32LE_PLANAR
        | PCM_S16BE_PLANAR | PCM_S64LE | PCM_S64BE
    )
}

fn is_lossless(x: &Audio) -> bool {
    use codec::Id::*;
    is_pcm(x.codec)
        || x.codec == TRUEHD
        || (x.codec == DTS
            && matches!(
                x.profile,
                Some(codec::Profile::DTS(codec::profile::DTS::HD_MA))
            ))
}

pub fn get_codec_mapping(
    stream_mappings: &StreamMappings,
) -> HashMap<(usize, usize), Option<codec::Id>> {
    use codec::Id::{AAC, DVD_SUBTITLE, FLAC, H264, HDMV_PGS_SUBTITLE, HEVC, MOV_TEXT, SSA};

    stream_mappings
        .iter()
        .map(|stream| {
            let index = (stream.file(), stream.index());
            match stream {
                Stream::Video(video) if !ARGS.copy_video => match video.codec {
                    HEVC | H264 if !ARGS.reencode_video => (index, None),
                    _ => (
                        index,
                        Some(match ARGS.encoder {
                            VideoEncoder::Libx264 => H264,
                            VideoEncoder::Libx265 => HEVC,
                            VideoEncoder::Nvenc => HEVC,
                        }),
                    ),
                },
                Stream::Audio(audio) => (
                    index,
                    match ARGS.audio_reencoding {
                        AudioReencodeType::None => None,
                        AudioReencodeType::PCM if is_pcm(audio.codec) => Some(FLAC),
                        AudioReencodeType::PCM => None,
                        _ if is_lossless(audio) => Some(FLAC),
                        AudioReencodeType::All => Some(AAC),
                        _ => None,
                    },
                ),
                Stream::Subtitle(subtitle) => match subtitle.codec {
                    MOV_TEXT => (index, Some(SSA)), // MOV_TEXT is not supported in mkv
                    HDMV_PGS_SUBTITLE | DVD_SUBTITLE => (index, None),
                    _ if ARGS.reencode_subs => (index, Some(SSA)),
                    _ => (index, None),
                },
                _ => (index, None),
            }
        })
        .collect()
}

pub fn length(input_filepath: impl AsRef<Path>) -> Result<Duration> {
    let input_filepath = input_filepath.as_ref();
    let ictx = ffmpeg::format::input(input_filepath)
        .wrap_err_with(|| format!("Filepath: {}", input_filepath.display()))?;
    let duration = ictx.duration();
    Ok(if duration > 0 {
        Duration::from_micros(duration as u64)
    } else {
        Duration::ZERO
    })
}

fn stream_title(original_title: Option<&str>, lang: Option<&str>, is_forced: bool) -> String {
    match original_title {
        Some(original_title) if !ARGS.normalize_titles => original_title.to_owned(),
        _ => {
            let mut title = lang.map(get_full_langname).unwrap_or("Unknown").to_owned();
            if is_forced {
                title.push_str(" [Forced]");
            }
            title
        }
    }
}

fn get_full_langname(lang_code: &str) -> &str {
    external::language_name(lang_code).unwrap_or_else(|| {
        warn!("Unknown language code: {}", lang_code);
        lang_code
    })
}
