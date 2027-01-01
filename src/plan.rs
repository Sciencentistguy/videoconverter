//! `--plan`: what a conversion would do, for programs that drive videoconverter.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use ffmpeg::codec;
use serde::Serialize;

use crate::input::{Stream, StreamMappings};

#[derive(Serialize)]
struct Plan<'a> {
    input: &'a Path,
    output: &'a Path,
    /// The subtitle files read, whether or not any of their streams are kept. The first is
    /// `file` 1.
    external_subs: &'a [PathBuf],
    video: Vec<Planned<'a>>,
    audio: Vec<Planned<'a>>,
    subtitles: Vec<Planned<'a>>,
}

/// One stream the output keeps, in output order.
#[derive(Serialize)]
struct Planned<'a> {
    /// Which input the stream comes from: 0 for the video file, then any subtitle files.
    file: usize,
    /// The stream's index within that input, as ffprobe numbers it.
    index: usize,
    /// The codec it will have in the output, by ffmpeg's name for it.
    codec: &'static str,
    /// Whether it is copied as it is rather than re-encoded.
    copy: bool,
    #[serde(flatten)]
    subtitle: Option<SubtitleTags<'a>>,
}

/// How a subtitle stream will be tagged in the output.
#[derive(Serialize)]
struct SubtitleTags<'a> {
    language: Option<&'a str>,
    title: &'a str,
    forced: bool,
    hearing_impaired: bool,
}

/// The JSON line describing how `input` would be converted to `output`.
pub fn describe(
    input: &Path,
    output: &Path,
    external_subs: &[PathBuf],
    mappings: &StreamMappings,
    codecs: &HashMap<(usize, usize), Option<codec::Id>>,
) -> String {
    fn plan_streams<'a>(
        streams: &'a [Stream],
        codecs: &HashMap<(usize, usize), Option<codec::Id>>,
    ) -> Vec<Planned<'a>> {
        streams
            .iter()
            .map(|stream| {
                let target = codecs
                    .get(&(stream.file(), stream.index()))
                    .copied()
                    .flatten();
                Planned {
                    file: stream.file(),
                    index: stream.index(),
                    codec: target.unwrap_or(stream.codec()).name(),
                    copy: target.is_none(),
                    subtitle: stream.as_subtitle().map(|subtitle| SubtitleTags {
                        language: subtitle.lang.as_deref(),
                        title: &subtitle.title,
                        forced: subtitle.is_forced,
                        hearing_impaired: subtitle.is_hearing_impaired,
                    }),
                }
            })
            .collect()
    }
    let plan = Plan {
        input,
        output,
        external_subs,
        video: plan_streams(&mappings.video, codecs),
        audio: plan_streams(&mappings.audio, codecs),
        subtitles: plan_streams(&mappings.subtitle, codecs),
    };
    serde_json::to_string(&plan).expect("a plan always serialises")
}
