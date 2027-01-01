//! Subtitle files that sit next to a video, and what their names say about them.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{Result, WrapErr, bail};

const SUBTITLE_EXTS: [&str; 2] = ["ass", "srt"];

/// ISO 639-1 code, ISO 639-2 bibliographic and terminological codes, and English name.
const LANGUAGES: &[(&str, &str, &str, &str)] = &[
    ("ar", "ara", "ara", "Arabic"),
    ("bg", "bul", "bul", "Bulgarian"),
    ("bn", "ben", "ben", "Bengali"),
    ("ca", "cat", "cat", "Catalan"),
    ("cs", "cze", "ces", "Czech"),
    ("cy", "wel", "cym", "Welsh"),
    ("da", "dan", "dan", "Danish"),
    ("de", "ger", "deu", "German"),
    ("el", "gre", "ell", "Greek"),
    ("en", "eng", "eng", "English"),
    ("es", "spa", "spa", "Spanish"),
    ("et", "est", "est", "Estonian"),
    ("eu", "baq", "eus", "Basque"),
    ("fa", "per", "fas", "Persian"),
    ("fi", "fin", "fin", "Finnish"),
    ("fr", "fre", "fra", "French"),
    ("ga", "gle", "gle", "Irish"),
    ("gl", "glg", "glg", "Galician"),
    ("he", "heb", "heb", "Hebrew"),
    ("hi", "hin", "hin", "Hindi"),
    ("hr", "hrv", "hrv", "Croatian"),
    ("hu", "hun", "hun", "Hungarian"),
    ("id", "ind", "ind", "Indonesian"),
    ("is", "ice", "isl", "Icelandic"),
    ("it", "ita", "ita", "Italian"),
    ("ja", "jpn", "jpn", "Japanese"),
    ("ko", "kor", "kor", "Korean"),
    ("lt", "lit", "lit", "Lithuanian"),
    ("lv", "lav", "lav", "Latvian"),
    ("mk", "mac", "mkd", "Macedonian"),
    ("ms", "may", "msa", "Malay"),
    ("nb", "nob", "nob", "Norwegian Bokmål"),
    ("nl", "dut", "nld", "Dutch"),
    ("nn", "nno", "nno", "Norwegian Nynorsk"),
    ("no", "nor", "nor", "Norwegian"),
    ("pl", "pol", "pol", "Polish"),
    ("pt", "por", "por", "Portuguese"),
    ("ro", "rum", "ron", "Romanian"),
    ("ru", "rus", "rus", "Russian"),
    ("sk", "slo", "slk", "Slovak"),
    ("sl", "slv", "slv", "Slovenian"),
    ("sq", "alb", "sqi", "Albanian"),
    ("sr", "srp", "srp", "Serbian"),
    ("sv", "swe", "swe", "Swedish"),
    ("ta", "tam", "tam", "Tamil"),
    ("te", "tel", "tel", "Telugu"),
    ("th", "tha", "tha", "Thai"),
    ("tr", "tur", "tur", "Turkish"),
    ("uk", "ukr", "ukr", "Ukrainian"),
    ("ur", "urd", "urd", "Urdu"),
    ("vi", "vie", "vie", "Vietnamese"),
    ("zh", "chi", "zho", "Chinese"),
];

/// What the part of a subtitle file's name after the video's, such as `.en.forced`, says.
#[derive(Debug, Default, PartialEq)]
pub struct Tags {
    /// ISO 639-2 bibliographic code, as Matroska files use.
    pub lang: Option<&'static str>,
    pub forced: bool,
    pub hearing_impaired: bool,
}

/// The subtitle files named after `video`, in name order.
pub fn find(video: &Path) -> Result<Vec<PathBuf>> {
    let Some(dir) = video.parent() else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for child in std::fs::read_dir(dir)? {
        let child = child?.path();
        let is_subtitle = child
            .extension()
            .is_some_and(|ext| SUBTITLE_EXTS.contains(&&*ext.to_string_lossy().to_lowercase()));
        if is_subtitle && suffix(video, &child).is_some() && !child.is_dir() {
            found.push(child);
        }
    }
    found.sort();
    Ok(found)
}

/// Fails unless `path` holds text that can be muxed: Matroska subtitles are always UTF-8, which
/// ffmpeg converts UTF-16 to, but it would copy any other encoding as it is.
pub fn check_encoding(path: &Path) -> Result<()> {
    let contents = std::fs::read(path).wrap_err_with(|| format!("Filepath: {}", path.display()))?;
    let utf16 = contents.starts_with(&[0xff, 0xfe]) || contents.starts_with(&[0xfe, 0xff]);
    if !utf16 && std::str::from_utf8(&contents).is_err() {
        bail!("'{}' is not UTF-8 or UTF-16", path.display());
    }
    Ok(())
}

/// The part of `subtitle`'s name between the video's name and the extension: empty, or starting
/// with a dot. `None` if it is not named after `video`.
fn suffix(video: &Path, subtitle: &Path) -> Option<String> {
    let video = video.file_stem()?.to_string_lossy();
    let subtitle = subtitle.file_stem()?.to_string_lossy();
    let suffix = subtitle.strip_prefix(&*video)?;
    (suffix.is_empty() || suffix.starts_with('.')).then(|| suffix.to_owned())
}

pub fn tags(video: &Path, subtitle: &Path) -> Tags {
    let suffix = suffix(video, subtitle).unwrap_or_default().to_lowercase();
    let parts: Vec<&str> = suffix.split('.').collect();
    let named = |wanted: &[&str]| parts.iter().any(|part| wanted.contains(part));
    let lang = parts
        .iter()
        .rev()
        .filter(|&&part| part != "hi")
        .find_map(|part| find_language(part));
    // `hi` is Hindi on its own, but hearing impaired beside another language.
    let hindi = named(&["hi"]) && lang.is_none();
    Tags {
        lang: if hindi { Some("hin") } else { lang },
        forced: named(&["forced"]),
        hearing_impaired: named(&["sdh", "cc"]) || (named(&["hi"]) && !hindi),
    }
}

/// Reads `en`, `eng`, `en-GB` or `english`.
fn find_language(part: &str) -> Option<&'static str> {
    let code = part.split(['-', '_']).next()?;
    LANGUAGES
        .iter()
        .find(|(short, bibliographic, terminological, name)| {
            [*short, *bibliographic, *terminological].contains(&code) || name.to_lowercase() == part
        })
        .map(|(_, bibliographic, ..)| *bibliographic)
}

/// Whether two ISO 639-2 codes are the same language, as `fre` and `fra` are.
pub fn same_language(a: &str, b: &str) -> bool {
    a == b
        || LANGUAGES
            .iter()
            .any(|(_, x, y, _)| [x, y].contains(&&a) && [x, y].contains(&&b))
}

/// The English name of a language, from either of its ISO 639-2 codes.
pub fn language_name(code: &str) -> Option<&'static str> {
    LANGUAGES
        .iter()
        .find(|(_, x, y, _)| [x, y].contains(&&code))
        .map(|(.., name)| *name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(subtitle: &str) -> (Option<&'static str>, bool, bool) {
        let tags = tags(Path::new("/in/Film.2000.mkv"), Path::new(subtitle));
        (tags.lang, tags.forced, tags.hearing_impaired)
    }

    #[test]
    fn names_give_language_and_flags() {
        for (name, expected) in [
            ("Film.2000.srt", (None, false, false)),
            ("Film.2000.en.srt", (Some("eng"), false, false)),
            ("Film.2000.EN.Forced.srt", (Some("eng"), true, false)),
            ("Film.2000.forced.fra.srt", (Some("fre"), true, false)),
            ("Film.2000.pt-BR.sdh.ass", (Some("por"), false, true)),
            ("Film.2000.English.cc.srt", (Some("eng"), false, true)),
            ("Film.2000.hi.srt", (Some("hin"), false, false)),
            ("Film.2000.en.hi.srt", (Some("eng"), false, true)),
            ("Film.2000.commentary.srt", (None, false, false)),
        ] {
            assert_eq!(read(name), expected, "{name}");
        }
    }

    #[test]
    fn only_names_extending_the_video_at_a_dot_belong_to_it() {
        let belongs = |name| suffix(Path::new("Show 1.mkv"), Path::new(name)).is_some();
        assert!(belongs("Show 1.srt"));
        assert!(belongs("Show 1.en.srt"));
        assert!(!belongs("Show 10.srt"));
        assert!(!belongs("Show 1 extras.srt"));
    }

    #[test]
    fn both_codes_of_a_language_match() {
        assert!(same_language("fre", "fra"));
        assert!(same_language("xyz", "xyz"));
        assert!(!same_language("fre", "ger"));
        assert_eq!(language_name("deu"), Some("German"));
    }
}
