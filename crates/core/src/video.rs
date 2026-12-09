//! Videos: listed among the photos, shown by a poster frame, played in the app (the
//! system's video player on request), exported as a copy. Never edited.
//!
//! The poster and the size come from the `ffmpeg` and `ffprobe` programs (FFmpeg reads
//! every common container and codec; linking it would add a large native dependency for
//! one frame). Both apply the video's rotation, so a phone's portrait clip stands upright.
//! Without them, a video lists but shows [`Error::NoFfmpeg`].

use crate::decode::{Decoded, Format, Probe};
use crate::source::one_at_a_time;
use crate::{Error, Result};
use std::path::Path;
use std::process::{Command, Stdio};

/// Extensions (lower case) listed as videos.
pub const EXTENSIONS: &[&str] =
    &["mp4", "m4v", "mov", "mkv", "webm", "avi", "3gp", "mts", "m2ts", "mpg", "mpeg", "wmv"];

/// The poster is the frame this far in (past a fade-in or a shaky start), or the first
/// one of a shorter clip.
const POSTER_AT_S: &str = "1";

/// Size, length and codec, from the container's headers.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    /// Displayed size: after the rotation.
    pub width: u32,
    pub height: u32,
    /// Seconds; 0 if the container doesn't say.
    pub duration: f64,
    /// FFmpeg's name of the video codec (`h264`, `hevc`, `vp9`, …).
    pub codec: String,
    /// Average frames per second; [`DEFAULT_FPS`] if the container doesn't say. Phones
    /// record a variable rate, so this is an average (29.2 for a "30 fps" clip).
    pub fps: f64,
}

/// Frame rate assumed when `ffprobe` reports none.
pub const DEFAULT_FPS: f64 = 30.0;

pub fn info(path: &Path) -> Result<Info> {
    let _one = one_at_a_time(path);
    let out = run(
        path,
        Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-of", "json", "-show_entries"])
            .arg(
                "stream=width,height,codec_name,avg_frame_rate:stream_side_data=rotation:stream_tags=rotate:format=duration",
            )
            .arg(path),
    )?;
    parse_info(&out).ok_or_else(|| Error::decode(path, "no video stream"))
}

/// What the info panel shows of a video: [`Info`], and from the container's tags and
/// its audio stream what they say.
#[derive(Clone, Debug, PartialEq)]
pub struct Details {
    pub info: Info,
    /// Phones write these: `Apple`, `iPhone 13`.
    pub make: Option<String>,
    pub model: Option<String>,
    /// Latitude and longitude in signed decimal degrees (south and west negative).
    pub location: Option<(f64, f64)>,
    /// `AAC · stereo · 48 kHz`, if it has sound.
    pub audio: Option<String>,
    /// Bits per second of the whole file.
    pub bit_rate: Option<u64>,
}

/// [`Info`] and more, for the info panel (one `ffprobe` run over all streams).
pub fn details(path: &Path) -> Result<Details> {
    let _one = one_at_a_time(path);
    let out = run(
        path,
        Command::new("ffprobe")
            .args(["-v", "error", "-of", "json", "-show_entries"])
            .arg(
                "stream=codec_type,width,height,codec_name,avg_frame_rate,channels,channel_layout,sample_rate\
            :stream_side_data=rotation:stream_tags=rotate:format=duration,bit_rate:format_tags",
            )
            .arg(path),
    )?;
    parse_details(&out).ok_or_else(|| Error::decode(path, "no video stream"))
}

fn parse_details(json: &[u8]) -> Option<Details> {
    let info = parse_info(json)?;
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let format = v.get("format");
    let tag = |keys: &[&str]| {
        let tags = format?.get("tags")?;
        keys.iter()
            .find_map(|k| tags.get(*k)?.as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    };
    let make = tag(&["com.apple.quicktime.make", "com.android.manufacturer", "make"]);
    let model = tag(&["com.apple.quicktime.model", "com.android.model", "model"]);
    let location =
        tag(&["com.apple.quicktime.location.ISO6709", "location", "location-eng"]).and_then(|l| iso6709(&l));
    let streams = v.get("streams")?.as_array()?;
    let audio =
        streams.iter().find(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("audio")).map(|a| {
            let codec = a.get("codec_name").and_then(|c| c.as_str()).unwrap_or_default().to_uppercase();
            let channels = match a.get("channel_layout").and_then(|c| c.as_str()) {
                Some(l) if !l.is_empty() => l.to_string(),
                _ => {
                    a.get("channels").and_then(|c| c.as_u64()).map(|n| format!("{n} ch")).unwrap_or_default()
                }
            };
            let rate = a
                .get("sample_rate")
                .and_then(|r| r.as_str()?.parse::<f64>().ok())
                .filter(|r| *r > 0.0)
                .map(|r| format!("{} kHz", trim(r / 1000.0)))
                .unwrap_or_default();
            let mut parts = vec![codec, channels, rate];
            parts.retain(|p| !p.is_empty());
            parts.join(" · ")
        });
    let bit_rate = format.and_then(|f| f.get("bit_rate")?.as_str()?.parse().ok()).filter(|b| *b > 0);
    Some(Details { info, make, model, location, audio, bit_rate })
}

/// An ISO 6709 position in decimal degrees, as phones write it: `+50.0755+014.4378+250.000/`.
fn iso6709(s: &str) -> Option<(f64, f64)> {
    let s = s.trim().trim_end_matches('/');
    let mut starts = s.char_indices().filter(|(_, c)| *c == '+' || *c == '-').map(|(i, _)| i);
    let (a, b) = (starts.next()?, starts.next()?);
    let end = starts.next().unwrap_or(s.len());
    let (lat, lon): (f64, f64) = (s.get(a..b)?.parse().ok()?, s.get(b..end)?.parse().ok()?);
    ((a == 0) && lat.abs() <= 90.0 && lon.abs() <= 180.0).then_some((lat, lon))
}

/// `x` with at most one decimal, without a trailing zero.
fn trim(x: f64) -> String {
    let s = format!("{x:.1}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

fn parse_info(json: &[u8]) -> Option<Info> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    // The first video stream (with `-select_streams v:0` the only one, without a type).
    let s = v
        .get("streams")?
        .as_array()?
        .iter()
        .find(|s| s.get("codec_type").and_then(|t| t.as_str()).is_none_or(|t| t == "video"))?;
    let (w, h) = (s.get("width")?.as_u64()? as u32, s.get("height")?.as_u64()? as u32);
    // Newer FFmpeg reports a display matrix, older a `rotate` tag.
    let side = s.get("side_data_list").and_then(|l| l.as_array()).into_iter().flatten();
    let rotation = side
        .filter_map(|d| d.get("rotation")?.as_f64())
        .next()
        .or_else(|| s.get("tags")?.get("rotate")?.as_str()?.parse().ok())
        .unwrap_or(0.0);
    let quarter = (rotation / 90.0).round() as i64;
    let (width, height) = if quarter % 2 != 0 { (h, w) } else { (w, h) };
    let duration = v.get("format").and_then(|f| f.get("duration")?.as_str()?.parse().ok()).unwrap_or(0.0);
    let codec = s.get("codec_name").and_then(|c| c.as_str()).unwrap_or_default().to_string();
    let fps = s.get("avg_frame_rate").and_then(|r| rate(r.as_str()?)).unwrap_or(DEFAULT_FPS);
    Some(Info { width, height, duration, codec, fps })
}

/// `30000/1001` → 29.97; `0/0` and nonsense → `None`.
fn rate(r: &str) -> Option<f64> {
    let (n, d) = r.split_once('/').unwrap_or((r, "1"));
    let fps = n.trim().parse::<f64>().ok()? / d.trim().parse::<f64>().ok()?;
    (fps.is_finite() && fps > 0.0).then_some(fps)
}

pub fn probe(path: &Path) -> Result<Probe> {
    let i = info(path)?;
    Ok(Probe { format: Format::Video, width: i.width, height: i.height, orientation: 1 })
}

/// The poster frame at full size, upright.
pub fn poster(path: &Path) -> Result<Decoded> {
    let _one = one_at_a_time(path);
    let mut bmp = frame(path, POSTER_AT_S)?;
    if bmp.is_empty() {
        // Shorter than that: no frame there.
        bmp = frame(path, "0")?;
    }
    if bmp.is_empty() {
        return Err(Error::decode(path, "no video frame"));
    }
    let image = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
        .map_err(|e| Error::decode(path, e))?
        .into_rgba8();
    let (source_width, source_height) = image.dimensions();
    Ok(Decoded { image, format: Format::Video, source_width, source_height })
}

/// One frame at `at` seconds as a BMP (quick to write and read); empty past the end.
fn frame(path: &Path, at: &str) -> Result<Vec<u8>> {
    run(
        path,
        Command::new("ffmpeg").args(["-v", "error", "-nostdin", "-ss", at, "-i"]).arg(path).args([
            "-frames:v",
            "1",
            "-an",
            "-f",
            "image2pipe",
            "-c:v",
            "bmp",
            "-",
        ]),
    )
}

fn run(path: &Path, cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.stdin(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Error::NoFfmpeg { path: path.to_path_buf() },
        _ => Error::io(path, e),
    })?;
    if !out.status.success() {
        if !path.exists() {
            return Err(Error::io(path, std::io::ErrorKind::NotFound.into()));
        }
        return Err(Error::decode(path, String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("")));
    }
    Ok(out.stdout)
}

/// `1:05`, `12:00`, `1:02:03`; under 10 s with a tenth: `3.4 s`.
pub fn duration_text(seconds: f64) -> String {
    if seconds < 10.0 {
        return format!("{seconds:.1} s");
    }
    let s = seconds.round() as u64;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_turns_the_size_with_the_rotation() {
        let json =
            br#"{"streams":[{"codec_name":"h264","width":160,"height":120,"avg_frame_rate":"30000/1001",
            "side_data_list":[{"rotation":-90}]}],"format":{"duration":"2.000000"}}"#;
        let i = parse_info(json).unwrap();
        assert_eq!((i.width, i.height, i.duration, i.codec.as_str()), (120, 160, 2.0, "h264"));
        assert!((i.fps - 29.97).abs() < 0.01);
        let old = br#"{"streams":[{"width":160,"height":120,"tags":{"rotate":"180"}}]}"#;
        assert_eq!(
            parse_info(old).map(|i| (i.width, i.height, i.duration, i.fps)),
            Some((160, 120, 0.0, 30.0))
        );
        let vfr = br#"{"streams":[{"width":1,"height":1,"avg_frame_rate":"0/0"}]}"#;
        assert_eq!(parse_info(vfr).map(|i| i.fps), Some(DEFAULT_FPS));
        assert_eq!(parse_info(br#"{"streams":[]}"#), None);
    }

    #[test]
    fn details_of_a_phone_clip() {
        let json = br#"{"streams":[
            {"codec_type":"audio","codec_name":"aac","channels":2,"channel_layout":"stereo","sample_rate":"48000"},
            {"codec_type":"video","codec_name":"hevc","width":1920,"height":1080,"avg_frame_rate":"30/1"}],
            "format":{"duration":"12.5","bit_rate":"15012345","tags":{"com.apple.quicktime.make":"Apple",
            "com.apple.quicktime.model":"iPhone 13","com.apple.quicktime.location.ISO6709":"+50.0755-014.4378+250.000/"}}}"#;
        let d = parse_details(json).unwrap();
        assert_eq!((d.info.width, d.info.codec.as_str(), d.info.fps), (1920, "hevc", 30.0));
        assert_eq!((d.make.as_deref(), d.model.as_deref()), (Some("Apple"), Some("iPhone 13")));
        assert_eq!(d.location, Some((50.0755, -14.4378)));
        assert_eq!(d.audio.as_deref(), Some("AAC · stereo · 48 kHz"));
        assert_eq!(d.bit_rate, Some(15_012_345));
        let android = br#"{"streams":[{"codec_type":"video","width":1,"height":1,"codec_name":"h264"},
            {"codec_type":"audio","codec_name":"aac","channels":1,"sample_rate":"44100"}],
            "format":{"tags":{"com.android.manufacturer":"Google","com.android.model":"Pixel 8","location":"-33.8568+151.2153/"}}}"#;
        let d = parse_details(android).unwrap();
        assert_eq!((d.make.as_deref(), d.location), (Some("Google"), Some((-33.8568, 151.2153))));
        assert_eq!((d.audio.as_deref(), d.bit_rate), (Some("AAC · 1 ch · 44.1 kHz"), None));
        assert_eq!((iso6709("nonsense"), iso6709("+95.0+10.0/")), (None, None));
    }

    #[test]
    fn durations() {
        assert_eq!(duration_text(3.42), "3.4 s");
        assert_eq!(duration_text(65.2), "1:05");
        assert_eq!(duration_text(3723.0), "1:02:03");
    }
}
