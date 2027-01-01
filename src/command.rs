use std::collections::HashMap;
use std::iter::Iterator;
use std::path::Path;
use std::path::PathBuf;

use crate::ARGS;
use crate::external;
use crate::input::FieldOrder;
use crate::input::Stream;
use crate::input::StreamMappings;
use crate::interface::VideoEncoder;
use crate::tv::TVOptions;
use crate::util;

use color_eyre::eyre::{Result, eyre};
use ffmpeg::codec;
use itertools::Itertools;
use question::Answer;
use tap::Tap;
use tokio::process::Command;
use tracing::*;

pub fn generate_output_filename<P: AsRef<Path>>(
    path: P,
    tv_options: &Option<TVOptions>,
    rename_title: Option<&str>,
) -> Result<String> {
    let path = path.as_ref();
    Ok(if let Some(tv_options) = tv_options {
        format!(
            "{} - s{:02}e{:02}.mkv",
            tv_options.title, tv_options.season, tv_options.episode
        )
    } else if let Some(rename_title) = rename_title {
        rename_title.to_owned().tap_mut(|rename_title| {
            if !rename_title.ends_with(".mkv") {
                rename_title.push_str(".mkv")
            }
        })
    } else {
        let mkv_path = path.with_extension("mkv");
        mkv_path
            .file_name()
            .ok_or_else(|| eyre!("Input path '{}' has no filename", path.display()))?
            .to_str()
            .ok_or_else(|| eyre!("Input filename '{}' is not valid UTF-8", path.display()))?
            .to_owned()
    })
}

trait GetEncoderExt {
    fn get_encoder(&self) -> Result<&'static str>;
}

impl GetEncoderExt for codec::Id {
    fn get_encoder(&self) -> Result<&'static str> {
        use codec::Id;
        Ok(match self {
            Id::AAC => "libfdk_aac",
            Id::FLAC => "flac",
            Id::H264 => "libx264",
            Id::HEVC => match ARGS.encoder {
                VideoEncoder::Libx264 => {
                    return Err(eyre!("HEVC is not supported with libx264"));
                }
                VideoEncoder::Libx265 => "libx265",
                VideoEncoder::Nvenc => "hevc_nvenc",
            },
            Id::SSA => "ass",
            _ => return Err(eyre!("No encoder known for output codec {self:?}")),
        })
    }
}

/// Which of a file's audio and subtitle streams were moved to the front to be marked as default.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultStreams {
    pub audio: bool,
    pub subtitle: bool,
}

/// Moves the user's chosen default audio and subtitle streams to the front of `mappings`.
pub fn move_defaults_first(input_path: &Path, mappings: &mut StreamMappings) -> DefaultStreams {
    let mut default_audio_set = false;
    if let Some(lang) = ARGS.default_audio_language.as_deref() {
        match mappings
            .audio
            .iter()
            .enumerate()
            .filter(|(_, stream)| stream.as_audio().and_then(|x| x.lang.as_deref()) == Some(lang))
            .map(|(idx, _)| idx)
            .nth(ARGS.default_audio_stream)
        {
            None => {
                error!(
                    filename = ?input_path,
                    "Stream with language {lang} could not be found. Has it been discarded?"
                );
            }
            Some(target_stream_idx) => {
                mappings.audio.swap(0, target_stream_idx);
                default_audio_set = true;
            }
        }
    }

    let mut default_subtitle_set = false;
    if let Some(lang) = ARGS.default_subtitle_language.as_deref() {
        match mappings
            .subtitle
            .iter()
            .enumerate()
            .filter(|(_, stream)| {
                stream
                    .as_subtitle()
                    .and_then(|x| x.lang.as_deref())
                    .is_some_and(|x| external::same_language(x, lang))
            })
            .map(|(idx, _)| idx)
            .nth(ARGS.default_subtitle_stream)
        {
            None => {
                error!(
                    filename = ?input_path,
                    "Stream with language {lang} could not be found. Has it been discarded?"
                );
            }
            Some(target_stream_idx) => {
                mappings.subtitle.swap(0, target_stream_idx);
                default_subtitle_set = true;
            }
        }
    }

    DefaultStreams {
        audio: default_audio_set,
        subtitle: default_subtitle_set,
    }
}

pub fn generate_ffmpeg_command<P: AsRef<Path>>(
    input_path: P,
    associated_subs: &[PathBuf],
    output_path: P,
    mappings: StreamMappings,
    target_codecs: HashMap<(usize, usize), Option<codec::Id>>,
    defaults: DefaultStreams,
) -> std::result::Result<Command, CommandError> {
    let mut command = Command::new(&ARGS.ffmpeg_path);
    command.arg("-hide_banner"); // Remove gpl banner

    if !ARGS.simulate && output_path.as_ref().exists() {
        if ARGS.overwrite
            || util::confirm(
                &format!(
                    "Output file '{}' already exists. Overwrite?",
                    output_path.as_ref().display()
                ),
                Some(Answer::YES),
            )?
        {
            warn!(file = ?output_path.as_ref().to_string_lossy(),
                "Output file already exists. Overwriting"
            );
            command.arg("-y");
        } else {
            error!(file = ?output_path.as_ref().to_string_lossy(),
                "Output file already exists."
            );
            return Err(CommandError::FileExists);
        }
    }

    let video_stream = match mappings.video.first() {
        Some(Stream::Video(x)) => x,
        _ => return Err(CommandError::NoVideoStream),
    };

    // Reencode video if:
    // - The video codec is not the same as the target codec
    // - `--deinterlace` is passed
    // - `--force-reencode` is passed
    let reencoding_video = target_codec(&target_codecs, (video_stream.file, video_stream.index))?
        .is_some()
        || ARGS.force_deinterlace
        || ARGS.reencode_video;

    let mut reencoding_audio = false;
    for stream in &mappings.audio {
        if target_codec(&target_codecs, (stream.file(), stream.index()))?.is_some() {
            reencoding_audio = true;
            break;
        }
    }

    if reencoding_video && !ARGS.no_hwaccel {
        use codec::Id;
        match video_stream.codec {
            Id::H264 => {
                command.arg("-c:v");
                command.arg("h264_cuvid");
            }
            Id::HEVC => {
                command.arg("-c:v");
                command.arg("hevc_cuvid");
            }
            Id::MJPEG => {
                command.arg("-c:v");
                command.arg("mjpeg_cuvid");
            }
            Id::MPEG1VIDEO => {
                command.arg("-c:v");
                command.arg("mpeg1_cuvid");
            }
            Id::MPEG2VIDEO => {
                command.arg("-c:v");
                command.arg("mpeg2_cuvid");
            }
            Id::MPEG4 => {
                command.arg("-c:v");
                command.arg("mpeg4_cuvid");
            }
            Id::VC1 => {
                command.arg("-c:v");
                command.arg("vc1_cuvid");
            }
            Id::VP8 => {
                command.arg("-c:v");
                command.arg("vp8_cuvid");
            }
            Id::VP9 => {
                command.arg("-c:v");
                command.arg("vp9_cuvid");
            }

            _ => {
                warn!("No hardware acceleration available for video stream. Using generic mode.");
                command.arg("-hwaccel");
                command.arg("auto");
            }
        }
    }

    command.arg("-fflags");
    command.arg({
        let mut flags = vec!["+genpts"];
        if !ARGS.input_fflags.is_empty() {
            for flag in &ARGS.input_fflags {
                flags.push(flag);
            }
        }
        flags.join("")
    });

    command.arg("-i");
    command.arg(input_path.as_ref().as_os_str());

    for path in associated_subs {
        command.arg("-i");
        command.arg(path.as_os_str());
    }

    // With large files this is needed to avoid an ffmpeg crash
    command.args(["-max_muxing_queue_size", "16384"]);

    let generate_codec_args = |command: &mut Command,
                               stream_type: char,
                               key: (usize, usize),
                               index_out: usize|
     -> Result<()> {
        let codec = target_codec(&target_codecs, key)?;
        command.arg(format!("-c:{}:{}", stream_type, index_out));
        if let Some(&codec) = codec.as_ref() {
            command.arg(codec.get_encoder()?);
        } else if mappings
            .video
            .iter()
            .map(|x| (x.file(), x.index()))
            .contains(&key)
            && ARGS.reencode_video
        {
            let encoder = match ARGS.encoder {
                VideoEncoder::Libx264 => "libx264",
                VideoEncoder::Libx265 => "libx265",
                VideoEncoder::Nvenc => "hevc_nvenc",
            };
            command.arg(encoder);
        } else {
            command.arg("copy");
        }
        Ok(())
    };

    for (out_index, stream) in mappings.video.iter().enumerate() {
        generate_codec_args(
            &mut command,
            'v',
            (stream.file(), stream.index()),
            out_index,
        )?;
    }

    const NVENC_FLAGS: &[&str] = &["-profile:v", "main", "-b:v", "0", "-rc-lookahead", "32"];

    const LIBX264_FLAGS: &[&str] = &["-profile:v", "high", "-rc-lookahead", "250"];

    const LIBX265_FLAGS: &[&str] = &["-profile:v", "main10", "-x265-params", "rc-lookahead=250"];

    const LIBFDK_AAC_FLAGS: &[&str] = &["-cutoff", "18000", "-vbr", "5"];

    if reencoding_video {
        // Insert the encoder flags for the video stream
        match ARGS.encoder {
            VideoEncoder::Libx264 => {
                command.arg("-crf");
                command.arg(ARGS.crf.to_string());
                command.args(LIBX264_FLAGS);

                if let Some(ref x) = ARGS.tune {
                    let s = x.to_string().to_lowercase();
                    command.arg("-tune");
                    command.arg(s);
                }
            }
            VideoEncoder::Libx265 => {
                command.arg("-crf");
                command.arg(ARGS.crf.to_string());
                command.args(LIBX265_FLAGS);
                if ARGS.tune.is_some() {
                    warn!("Tune is not supported for libx265");
                }
            }
            VideoEncoder::Nvenc => {
                command.args(["-rc", "constqp", "-qp"]);
                command.arg(ARGS.crf.to_string());
                command.args(NVENC_FLAGS);
            }
        }

        // Apply video encoder preset.
        command.arg("-preset");
        command.arg(ARGS.preset.to_string());

        // Whether to deinterlace the video.
        let deinterlace = matches!(video_stream.field_order, FieldOrder::Interlaced)
            && !ARGS.no_deinterlace
            || ARGS.force_deinterlace;

        // Using an array instead of 2 variables so Iterator::join() can be used.
        // let mut filter_args = [None; 2];
        // let [crop_filter, deinterlace_filter] = &mut filter_args;

        // If a crop filter is set, use it.
        let crop_filter = ARGS.crop.as_ref().map(|x| x.to_string());

        let deinterlace_filter = if deinterlace {
            const NNEDI_FILTER: &str = "idet,fieldmatch=mode=pc_n_ub:combmatch=full:combpel=70,nnedi=deint=interlaced:pscrn=none:threads=32:weights=";

            trace!("Deinterlacing video");
            Some(format!("{}{}", NNEDI_FILTER, ARGS.nnedi_weights))
        } else {
            None
        };

        let it = std::iter::once(crop_filter).chain(std::iter::once(deinterlace_filter));
        if it.clone().any(|x| x.is_some()) {
            command.arg("-filter:v");
            command.arg(it.flatten().join(","));
        }
    }

    for (out_index, stream) in mappings.audio.iter().enumerate() {
        generate_codec_args(
            &mut command,
            'a',
            (stream.file(), stream.index()),
            out_index,
        )?;
    }

    if reencoding_audio && target_codecs.values().contains(&Some(codec::Id::AAC)) {
        // Apply libfdk_aac flags if it is being used.
        command.args(LIBFDK_AAC_FLAGS);
    }

    for (out_index, stream) in mappings.subtitle.iter().enumerate() {
        generate_codec_args(
            &mut command,
            's',
            (stream.file(), stream.index()),
            out_index,
        )?;
    }

    if defaults.audio {
        // Set the default disposition for all audio streams to 0 (not default)
        for stream_idx in 1..mappings.audio.len() {
            command.arg(format!("-disposition:a:{}", stream_idx));
            command.arg("0");
        }

        // Then mark the first stream as default
        command.arg("-disposition:a:0");
        command.arg("default");
    }

    if defaults.subtitle {
        // Set the default disposition for all subtitle streams to 0 (not default)
        for stream_idx in 1..mappings.subtitle.len() {
            command.arg(format!("-disposition:s:{}", stream_idx));
            command.arg("0");
        }

        // Then mark the first stream as default
        command.arg("-disposition:s:0");
        command.arg("default");
    }

    // Subtitle files have no tags of their own to be copied
    for (i, subtitle) in mappings
        .subtitle
        .iter()
        .filter_map(Stream::as_subtitle)
        .enumerate()
        .filter(|(_, subtitle)| subtitle.file != 0)
    {
        if let Some(lang) = &subtitle.lang {
            command.arg(format!("-metadata:s:s:{i}"));
            command.arg(format!("language={lang}"));
        }
        let flags = [
            (defaults.subtitle && i == 0, "default"),
            (subtitle.is_forced, "forced"),
            (subtitle.is_hearing_impaired, "hearing_impaired"),
        ];
        let disposition = flags
            .iter()
            .filter_map(|&(set, flag)| set.then_some(flag))
            .join("+");
        if !disposition.is_empty() {
            command.arg(format!("-disposition:s:{i}"));
            command.arg(disposition);
        }
    }

    // Map each stream from the input file
    for stream in mappings.iter() {
        command.arg("-map");
        command.arg(format!("{}:{}", stream.file(), stream.index()));
    }

    for i in 0..associated_subs.len() + 1 {
        // Retain attachments and data, unless disabled
        if !ARGS.discard_attachments {
            command.args(["-map", &format!("{}:d:?", i)]);
            command.args(["-map", &format!("{}:t:?", i)]);
        }
    }

    // drop stream N from every file
    // note that is is very unlikely that subtitle files will have more than one stream, and
    // dropping stream 0 would be a very strange thing to do
    for index in &ARGS.drop_stream {
        for file in 0..(associated_subs.len() + 1) {
            command.args(["-map", &format!("-{}:{}", file, index)]);
        }
    }

    // Ensure all streams have titles
    for (i, sub_stream) in mappings
        .subtitle
        .iter()
        .filter_map(Stream::as_subtitle)
        .enumerate()
    {
        command.arg(format!("-metadata:s:s:{i}"));
        command.arg(format!("title={}", sub_stream.title));
    }

    for (i, audio_stream) in mappings
        .audio
        .iter()
        .filter_map(Stream::as_audio)
        .enumerate()
    {
        command.arg(format!("-metadata:s:a:{i}"));
        command.arg(format!("title={}", audio_stream.title));
    }

    command.arg(output_path.as_ref().as_os_str());

    Ok(command)
}

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("output file already exists")]
    FileExists,
    #[error("input file does not contain a video stream")]
    NoVideoStream,
    #[error(transparent)]
    Other(#[from] color_eyre::Report),
}

fn target_codec(
    target_codecs: &HashMap<(usize, usize), Option<codec::Id>>,
    (file, index): (usize, usize),
) -> Result<Option<codec::Id>> {
    target_codecs
        .get(&(file, index))
        .copied()
        .ok_or_else(|| eyre!("No codec mapping for stream {file}:{index}"))
}
