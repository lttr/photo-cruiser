//! A folder of photos (and videos, which list among them): filtering, and ordering by the
//! time taken ([`sort_by_taken`]); listing alone orders by the time in the file name, else
//! natural ordering.

use crate::Result;
use crate::source::{LocalDir, Source};
use serde::Serialize;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Extensions (lower case) that are listed as photos.
pub const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "avif", "heic", "heif"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Folder {
    pub path: PathBuf,
    pub entries: Vec<Entry>,
}

impl Folder {
    /// List a local directory: top level only, hidden files skipped, known photo and video
    /// extensions (case-insensitive), in [`listing_cmp`] order.
    pub fn open(path: impl AsRef<Path>) -> Result<Folder> {
        let path = path.as_ref();
        Folder::from_source(path, &LocalDir::new(path))
    }

    pub fn from_source(path: &Path, source: &impl Source) -> Result<Folder> {
        let mut entries: Vec<Entry> = source
            .list()?
            .into_iter()
            .filter(|e| e.is_file && !e.name.starts_with('.') && is_listed_name(&e.name))
            .map(|e| Entry { name: e.name, path: e.path })
            .collect();
        entries.sort_by(|a, b| listing_cmp(&a.name, &b.name));
        Ok(Folder { path: path.to_path_buf(), entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Lower-case extension of `name`, if any.
pub fn extension(name: &str) -> Option<String> {
    Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase())
}

pub fn is_photo_name(name: &str) -> bool {
    extension(name).is_some_and(|e| EXTENSIONS.contains(&e.as_str()))
}

/// A video by its extension ([`crate::video::EXTENSIONS`]). Works on paths too.
pub fn is_video_name(name: &str) -> bool {
    extension(name).is_some_and(|e| crate::video::EXTENSIONS.contains(&e.as_str()))
}

/// [`is_video_name`] for a path.
pub fn is_video(path: &Path) -> bool {
    path.file_name().is_some_and(|n| is_video_name(&n.to_string_lossy()))
}

/// A photo or a video: what a [`Folder`] lists.
pub fn is_listed_name(name: &str) -> bool {
    is_photo_name(name) || is_video_name(name)
}

/// The order of a folder's photos: by the time in their names ([`name_time`]), so that a
/// phone's `VID20251026105042.mp4` lands between the photos taken around it, not after all
/// the `IMG…` ones. Names without a time follow, in [`natural_cmp`] order; so do ties.
/// The names alone decide (reading every file's EXIF would make a share slow to open).
pub fn listing_cmp(a: &str, b: &str) -> Ordering {
    time_cmp((a, name_time(a)), (b, name_time(b)))
}

/// Names by their times (`YYYYMMDDhhmmss`): those with one first, oldest first; then
/// those without, in [`natural_cmp`] order, which also breaks ties.
pub fn time_cmp((a, at): (&str, Option<u64>), (b, bt): (&str, Option<u64>)) -> Ordering {
    match (at, bt) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
    .then_with(|| natural_cmp(a, b))
}

/// Put `entries` in the order they were taken: by `taken` (the time the file says, see
/// [`crate::taken::read`]) where it isn't clearly wrong ([`crate::taken::checked`]), else
/// by the time in the name, else by name. With no times taken known, this is
/// [`listing_cmp`] order.
pub fn sort_by_taken(entries: &mut [Entry], taken: impl Fn(&Entry) -> Option<u64>) {
    let now = crate::taken::now();
    let mut keyed: Vec<(Option<u64>, Entry)> =
        entries.iter().map(|e| (crate::taken::checked(&e.name, taken(e), now), e.clone())).collect();
    keyed.sort_by(|(x, a), (y, b)| time_cmp((&a.name, *x), (&b.name, *y)));
    for (slot, (_, e)) in entries.iter_mut().zip(keyed) {
        *slot = e;
    }
}

/// The date and time in a file name, as `YYYYMMDDhhmmss` (time 0 if the name has only a
/// date): the first group of digits that starts a plausible date, reading on across single
/// `-` `_` `.` ` ` `:` between digits. Covers `IMG20251026104850`, `VID_20251026_104850`,
/// `PXL_20251026_104850123`, `20251026_104850`, `2025-10-26 10.48.50`,
/// `Screenshot_2025-10-26-10-48-50` and `WhatsApp Image 2025-10-26 at 10.48.50` (date only).
/// A camera's counter (`IMG_1234`, `DSC00042`) is not a date.
pub fn name_time(name: &str) -> Option<u64> {
    let stem = Path::new(name).file_stem()?.to_string_lossy();
    let chars: Vec<char> = stem.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() || (i > 0 && chars[i - 1].is_ascii_digit()) {
            i += 1;
            continue;
        }
        // A run: digits, with single separators between them.
        let mut digits = String::new();
        let mut j = i;
        while j < chars.len() {
            match chars[j] {
                c if c.is_ascii_digit() => digits.push(c),
                '-' | '_' | '.' | ' ' | ':' if chars.get(j + 1).is_some_and(char::is_ascii_digit) => {}
                _ => break,
            }
            j += 1;
        }
        if let Some(t) = date_time(&digits) {
            return Some(t);
        }
        // The date may start at a later group of the run (`trip 3 20251026`).
        i += 1;
    }
    None
}

/// `YYYYMMDD[hhmmss…]` from the start of `digits`, checked to be a real date (and time).
pub(crate) fn date_time(digits: &str) -> Option<u64> {
    let num = |r: std::ops::Range<usize>| digits.get(r)?.parse::<u64>().ok();
    let (y, m, d) = (num(0..4)?, num(4..6)?, num(6..8)?);
    if !(1970..=2099).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let date = (y * 100 + m) * 100 + d;
    let time = match (num(8..10), num(10..12), num(12..14)) {
        (Some(h), Some(mi), Some(s)) if h < 24 && mi < 60 && s < 60 => (h * 100 + mi) * 100 + s,
        _ => 0,
    };
    Some(date * 1_000_000 + time)
}

/// Natural, case-insensitive compare: digit runs compare numerically (`img2 < img10`).
/// Ties fall back to a plain comparison so the order is total and stable.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let num = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.next_if(char::is_ascii_digit) {
                        s.push(c);
                    }
                    s.trim_start_matches('0').to_string()
                };
                let (na, nb) = (num(&mut x), num(&mut y));
                let ord = na.len().cmp(&nb.len()).then(na.cmp(&nb));
                if ord.is_ne() {
                    return ord;
                }
            }
            (Some(p), Some(q)) => {
                let ord = p.to_lowercase().cmp(q.to_lowercase());
                if ord.is_ne() {
                    return ord;
                }
                x.next();
                y.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::RawEntry;

    struct Fake(Vec<(&'static str, bool)>);

    impl Source for Fake {
        fn list(&self) -> Result<Vec<RawEntry>> {
            Ok(self
                .0
                .iter()
                .map(|(n, f)| RawEntry { name: n.to_string(), path: n.into(), is_file: *f })
                .collect())
        }
        fn read(&self, _: &Path) -> Result<Vec<u8>> {
            unreachable!()
        }
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["img10.jpg", "IMG2.jpg", "img1.jpg", "b.jpg", "A.jpg", "img02.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["A.jpg", "b.jpg", "img1.jpg", "IMG2.jpg", "img02.jpg", "img10.jpg"]);
    }

    #[test]
    fn times_in_names() {
        let t = |n| name_time(n);
        assert_eq!(t("IMG20251026104850.jpg"), Some(20251026104850));
        assert_eq!(t("VID_20251026_104850.mp4"), Some(20251026104850));
        assert_eq!(t("PXL_20251026_104850123.MP.jpg"), Some(20251026104850));
        assert_eq!(t("2025-10-26 10.48.50.jpg"), Some(20251026104850));
        assert_eq!(t("Screenshot_2025-10-26-10-48-50.png"), Some(20251026104850));
        assert_eq!(t("WhatsApp Image 2025-10-26 at 10.48.50.jpeg"), Some(20251026000000));
        assert_eq!(t("trip 3 20251026.jpg"), Some(20251026000000));
        for none in ["IMG_1234.JPG", "DSC00042.jpg", "a.jpg", "2025 holiday.jpg", "IMG_20251399.jpg"] {
            assert_eq!(t(none), None, "{none}");
        }
    }

    #[test]
    fn order_by_time_taken() {
        let names =
            ["DSC_0002.JPG", "IMG20260912081918.jpg", "DSC_0001.JPG", "b.png", "a.png", "DSC_0003.JPG"];
        let mut entries: Vec<Entry> =
            names.iter().map(|n| Entry { name: n.to_string(), path: PathBuf::from(n) }).collect();
        let taken = |e: &Entry| match e.name.as_str() {
            "DSC_0001.JPG" => Some(20260912090000),
            "DSC_0002.JPG" => Some(20260912070000),
            // In the future: no time, so by name after those with one.
            "DSC_0003.JPG" => Some(20990101000000),
            // Days off the name: the name's time.
            "IMG20260912081918.jpg" => Some(20200101000000),
            _ => None,
        };
        sort_by_taken(&mut entries, taken);
        let order: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            order,
            ["DSC_0002.JPG", "IMG20260912081918.jpg", "DSC_0001.JPG", "a.png", "b.png", "DSC_0003.JPG"]
        );
        // With no times known: the listing's order.
        sort_by_taken(&mut entries, |_| None);
        let mut by_name = names.to_vec();
        by_name.sort_by(|a, b| listing_cmp(a, b));
        assert_eq!(entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), by_name);
    }

    #[test]
    fn listing_order_by_time_in_name() {
        let mut v = vec![
            "VID20251026105042.mp4",
            "b.jpg",
            "IMG20251026110436.jpg",
            "IMG20251026104850.jpg",
            "a.jpg",
            "IMG20251026104850_edit.jpg",
        ];
        v.sort_by(|a, b| listing_cmp(a, b));
        assert_eq!(
            v,
            [
                "IMG20251026104850.jpg",
                "IMG20251026104850_edit.jpg",
                "VID20251026105042.mp4",
                "IMG20251026110436.jpg",
                "a.jpg",
                "b.jpg",
            ]
        );
    }

    #[test]
    fn filtering() {
        let src = Fake(vec![
            ("b.HEIC", true),
            ("a.jpg", true),
            (".hidden.jpg", true),
            ("notes.txt", true),
            ("dir.jpg", false),
            ("noext", true),
            ("c.Avif", true),
            ("clip.MOV", true),
        ]);
        let f = Folder::from_source(Path::new("x"), &src).unwrap();
        let names: Vec<_> = f.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.jpg", "b.HEIC", "c.Avif", "clip.MOV"]);
    }
}
