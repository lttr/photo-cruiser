//! When a photo or video was taken, for the order of a folder ([`crate::catalog`]): times
//! are local wall-clock times as `YYYYMMDDhhmmss`, like [`crate::catalog::name_time`].
//!
//! - Photos: EXIF `DateTimeOriginal`, else `DateTimeDigitized`, else `DateTime` (JPEG and
//!   HEIF/AVIF). EXIF has the camera's local time, which is what a folder sorts by.
//! - Videos: the MP4/MOV movie header's creation time. It is UTC, so it is shown in the
//!   system's time zone; otherwise a summer clip would sort two hours before the photos
//!   taken with it.
//!
//! A time that is clearly wrong doesn't count ([`checked`]): the photo sorts by the time
//! in its name, else by its name.
//!
//! Reading takes a file's head, so a folder on a network share is read in the background
//! (the app) and remembered between runs ([`cache_file`]).

use crate::catalog::{date_time, is_video, name_time};
use crate::meta::{Exif, Ifd};
use crate::source::one_at_a_time;
use crate::{Error, Result};
use jiff::SignedDuration;
use jiff::civil::DateTime;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// A time taken this far from the time in the name is the camera's clock gone wrong (a
/// reset clock says 2000-01-01). Two days, as a name with only a date covers a whole day.
const NAME_TOLERANCE: SignedDuration = SignedDuration::from_hours(48);

/// The time `path` was taken, as the file says (not yet [`checked`]); `None` if it doesn't
/// say or can't be read.
pub fn read(path: &Path) -> Option<u64> {
    if is_video(path) {
        return video(path);
    }
    let ext = crate::catalog::extension(&path.file_name()?.to_string_lossy())?;
    if matches!(ext.as_str(), "heic" | "heif" | "avif") {
        let exif = crate::decode::metadata(path).ok()?.exif?;
        return from_exif(&Exif::parse(&exif)?);
    }
    let _one = one_at_a_time(path);
    let head = crate::decode::read_jpeg_head(path).ok()??;
    from_exif(&Exif::parse(head.parsed().exif?)?)
}

/// The time taken in EXIF: `DateTimeOriginal`, `DateTimeDigitized`, then `DateTime`, the
/// first that is a date.
pub fn from_exif(x: &Exif) -> Option<u64> {
    [(Ifd::Exif, 0x9003), (Ifd::Exif, 0x9004), (Ifd::Main, 0x0132)]
        .into_iter()
        .find_map(|(ifd, tag)| parse_exif(x.text(ifd, tag)?))
}

/// `2026:08:15 17:32:35` (EXIF's format) as `20260815173235`; `None` for a blank or zeroed
/// one (`0000:00:00 00:00:00`).
pub fn parse_exif(s: &str) -> Option<u64> {
    let digits: String = s.chars().take(19).filter(char::is_ascii_digit).collect();
    date_time(&digits)
}

/// The time to sort `name` by: `taken` if it is a real date and time, not in the future
/// (`now`, local) and not days away from a time in the name; else the time in the name.
pub fn checked(name: &str, taken: Option<u64>, now: u64) -> Option<u64> {
    let in_name = name_time(name);
    let now = civil(now);
    let taken = taken.and_then(civil).filter(|t| {
        let future = now.is_some_and(|now| t.duration_since(now) > SignedDuration::from_hours(24));
        let off_name = in_name.and_then(civil).is_some_and(|n| t.duration_since(n).abs() > NAME_TOLERANCE);
        !future && !off_name
    });
    taken.map(stamp).or(in_name)
}

/// `YYYYMMDDhhmmss` as `2026-08-15 17:32:35`.
pub fn format(t: u64) -> String {
    let p = |div: u64| (t / div) % 100;
    format!(
        "{}-{:02}-{:02} {:02}:{:02}:{:02}",
        t / 10_000_000_000,
        p(100_000_000),
        p(1_000_000),
        p(10_000),
        p(100),
        p(1)
    )
}

/// The local time now, as `YYYYMMDDhhmmss`.
pub fn now() -> u64 {
    stamp(jiff::ZonedDateTime::now().datetime())
}

/// `YYYYMMDDhhmmss` as a date and time, if it is a real one (no 31 February).
fn civil(t: u64) -> Option<DateTime> {
    let part = |div: u64, modulo: u64| ((t / div) % modulo) as i8;
    let year = i16::try_from(t / 10_000_000_000).ok()?;
    DateTime::new(
        year,
        part(100_000_000, 100),
        part(1_000_000, 100),
        part(10_000, 100),
        part(100, 100),
        part(1, 100),
        0,
    )
    .ok()
    .filter(|d| (1970..=2099).contains(&d.year()))
}

fn stamp(d: DateTime) -> u64 {
    let n = |v: i8| u64::from(v.unsigned_abs());
    (((((d.year().unsigned_abs() as u64 * 100 + n(d.month())) * 100 + n(d.day())) * 100 + n(d.hour())) * 100
        + n(d.minute()))
        * 100)
        + n(d.second())
}

/// Seconds from 1904-01-01 (the MP4/MOV epoch) to 1970-01-01.
const MP4_EPOCH: i64 = 2_082_844_800;

/// A video's creation time (its movie header, UTC) in the system's time zone.
fn video(path: &Path) -> Option<u64> {
    let _one = one_at_a_time(path);
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let moov = boxes(&mut f, 0, len).into_iter().find(|b| &b.kind == b"moov")?;
    let mvhd = boxes(&mut f, moov.start, moov.end).into_iter().find(|b| &b.kind == b"mvhd")?;
    f.seek(SeekFrom::Start(mvhd.start)).ok()?;
    let mut h = [0u8; 12];
    f.read_exact(&mut h).ok()?;
    let secs = match h[0] {
        1 => u64::from_be_bytes(h[4..12].try_into().ok()?),
        _ => u64::from(u32::from_be_bytes(h[4..8].try_into().ok()?)),
    };
    utc_to_local(i64::try_from(secs).ok().filter(|s| *s > 0)? - MP4_EPOCH)
}

/// Unix seconds (UTC) as local time in the system's time zone.
pub fn utc_to_local(unix: i64) -> Option<u64> {
    let t = jiff::Timestamp::from_second(unix).ok()?;
    Some(stamp(t.to_zoned_datetime(jiff::tz::TimeZone::system()).datetime()))
}

/// An MP4 box: its type, and where its content starts and it ends.
struct Mp4Box {
    kind: [u8; 4],
    start: u64,
    end: u64,
}

/// The boxes from `at` to `end` (at most 64: the top level of a file, or a box's children).
fn boxes(f: &mut File, mut at: u64, end: u64) -> Vec<Mp4Box> {
    let mut out = Vec::new();
    while at + 8 <= end && out.len() < 64 {
        let mut h = [0u8; 8];
        if f.seek(SeekFrom::Start(at)).is_err() || f.read_exact(&mut h).is_err() {
            break;
        }
        let kind: [u8; 4] = h[4..].try_into().expect("4 bytes");
        let (size, head) = match u32::from_be_bytes(h[..4].try_into().expect("4 bytes")) {
            0 => (end - at, 8),
            1 => {
                let mut large = [0u8; 8];
                if f.read_exact(&mut large).is_err() {
                    break;
                }
                (u64::from_be_bytes(large), 16)
            }
            n => (u64::from(n), 8),
        };
        if size < head {
            break;
        }
        out.push(Mp4Box { kind, start: at + head, end: (at + size).min(end) });
        at += size;
    }
    out
}

/// The cache of the times taken in `dir` under `root` (the app's cache folder): one file
/// per folder, named by a hash of its path.
pub fn cache_file(root: &Path, dir: &Path) -> PathBuf {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(dir.as_os_str().as_encoded_bytes());
    let hex: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
    root.join("taken").join(format!("{hex}.json"))
}

/// `$XDG_CACHE_HOME/photo-cruiser`, else `~/.cache/photo-cruiser`.
pub fn default_cache_root() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("photo-cruiser"))
}

/// The times taken (by file name) in a cache file; empty if it is missing or broken.
pub fn load_cache(file: &Path) -> HashMap<String, Option<u64>> {
    std::fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Write a cache file (through a temporary file, so a crash leaves the old one).
pub fn save_cache(file: &Path, taken: &HashMap<String, Option<u64>>) -> Result<()> {
    let dir = file.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let tmp = file.with_extension("json.tmp");
    let json = serde_json::to_vec(taken).expect("a map of strings and numbers");
    std::fs::write(&tmp, json).map_err(|e| Error::io(&tmp, e))?;
    std::fs::rename(&tmp, file).map_err(|e| Error::io(file, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 20261209120000;

    #[test]
    fn exif_times() {
        assert_eq!(parse_exif("2026:08:15 17:32:35"), Some(20260815173235));
        assert_eq!(parse_exif("2026:08:15 17:32:35+02:00"), Some(20260815173235));
        assert_eq!(parse_exif("2026:08:15"), Some(20260815000000));
        for none in ["0000:00:00 00:00:00", "    :  :     :  :  ", "", "2026:13:01 10:00:00"] {
            assert_eq!(parse_exif(none), None, "{none:?}");
        }
    }

    #[test]
    fn clearly_wrong_times_fall_back_to_the_name() {
        let c = |name, t| checked(name, Some(t), NOW);
        // A camera counter: the time taken decides.
        assert_eq!(c("DSC_1234.JPG", 20260912075001), Some(20260912075001));
        // Agrees with the name (a phone): the time taken, to the second.
        assert_eq!(c("IMG20260912081918.jpg", 20260912081918), Some(20260912081918));
        // A date-only name: a time later that day still agrees.
        assert_eq!(c("IMG-20260803-WA0028.jpg", 20260803221500), Some(20260803221500));
        // A reset clock: the name's time.
        assert_eq!(c("IMG20260912081918.jpg", 20000101000312), Some(20260912081918));
        // In the future, or not a real date: the name, else nothing.
        assert_eq!(c("DSC_1234.JPG", 20270101100000), None);
        assert_eq!(c("IMG20260912081918.jpg", 20270101100000), Some(20260912081918));
        assert_eq!(c("DSC_1234.JPG", 20260231100000), None);
        assert_eq!(c("DSC_1234.JPG", 19691231235959), None);
        // Later today is fine (a clock a bit ahead).
        assert_eq!(c("DSC_1234.JPG", 20261209180000), Some(20261209180000));
        assert_eq!(checked("IMG20260912081918.jpg", None, NOW), Some(20260912081918));
        assert_eq!(checked("DSC_1234.JPG", None, NOW), None);
    }

    #[test]
    fn formats() {
        assert_eq!(format(20260815073205), "2026-08-15 07:32:05");
    }

    #[test]
    fn stamps_round_trip() {
        for t in [20260815173235, 19700101000000, 20991231235959] {
            assert_eq!(civil(t).map(stamp), Some(t));
        }
    }

    /// A file with an `ftyp` box, then `moov` holding `mvhd` (version `v`, created at `secs`
    /// after 1904), with a 64-bit `mdat` size in between, as cameras write.
    fn mp4(v: u8, secs: u64) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(16u32.to_be_bytes());
        b.extend(b"ftypisom\0\0\0\0");
        b.extend(1u32.to_be_bytes());
        b.extend(b"mdat");
        b.extend(20u64.to_be_bytes());
        b.extend([0u8; 4]);
        let mut mvhd = vec![v, 0, 0, 0];
        match v {
            1 => mvhd.extend(secs.to_be_bytes()),
            _ => mvhd.extend((secs as u32).to_be_bytes()),
        }
        mvhd.extend([0u8; 80]);
        let moov_len = 8 + 8 + mvhd.len();
        b.extend((moov_len as u32).to_be_bytes());
        b.extend(b"moov");
        b.extend(((8 + mvhd.len()) as u32).to_be_bytes());
        b.extend(b"mvhd");
        b.extend(mvhd);
        b
    }

    #[test]
    fn video_creation_time_in_local_time() {
        let dir = tempfile::tempdir().unwrap();
        // 2026-08-15 15:32:35 UTC.
        let unix = 1_786_807_955;
        for v in [0, 1] {
            let path = dir.path().join(format!("v{v}.MOV"));
            std::fs::write(&path, mp4(v, (unix + MP4_EPOCH) as u64)).unwrap();
            assert_eq!(read(&path), utc_to_local(unix), "version {v}");
        }
        let blank = dir.path().join("blank.mp4");
        std::fs::write(&blank, mp4(0, 0)).unwrap();
        assert_eq!(read(&blank), None, "no creation time");
        std::fs::write(&blank, b"not a video").unwrap();
        assert_eq!(read(&blank), None);
    }

    #[test]
    fn utc_to_local_uses_the_time_zone() {
        // Whatever the system's zone, the result is within a day of UTC.
        let local = civil(utc_to_local(1_786_807_955).unwrap()).unwrap();
        let utc = civil(20260815153235).unwrap();
        assert!(local.duration_since(utc).abs() <= SignedDuration::from_hours(14), "{local}");
    }

    #[test]
    fn cache_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let file = cache_file(dir.path(), Path::new("/photos/2026-08 Tábor"));
        assert_ne!(file, cache_file(dir.path(), Path::new("/photos/2026-09")));
        assert!(load_cache(&file).is_empty());
        let taken = HashMap::from([("a.jpg".to_string(), Some(20260815173235)), ("b.png".to_string(), None)]);
        save_cache(&file, &taken).unwrap();
        assert_eq!(load_cache(&file), taken);
        std::fs::write(&file, b"{broken").unwrap();
        assert!(load_cache(&file).is_empty());
    }
}
