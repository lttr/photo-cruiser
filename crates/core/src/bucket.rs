//! The bucket: photos and videos picked from any folders (`\` in the app), to be seen
//! together and copied into one folder. A list of paths in the order they were added,
//! kept between runs in `$XDG_STATE_HOME/photo-cruiser/bucket.json` (else
//! `~/.local/state/…`). The app and `pcr bucket` share the file.
//!
//! Copying ([`copy`]) copies the files byte for byte, with their file time, and a star
//! sidecar (`IMG_1234.HEIC.xmp`) along with its photo. Saved edits are in the file already.
//! Nothing is ever overwritten: a file that is already in the target with the same content
//! is skipped (so copying again only adds what is new); another file of the same name
//! makes the copy `IMG_1234 (2).JPG`.

use crate::{Error, Result, rating};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bucket {
    /// In the order they were added.
    pub paths: Vec<PathBuf>,
}

/// `$XDG_STATE_HOME/photo-cruiser/bucket.json`, else `~/.local/state/photo-cruiser/bucket.json`.
pub fn default_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))?;
    Some(base.join("photo-cruiser").join("bucket.json"))
}

impl Bucket {
    /// The bucket in `file`; empty if it is missing. A broken file is an error (it is
    /// never replaced silently: it holds a selection the user made).
    pub fn load(file: &Path) -> Result<Bucket> {
        match std::fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| Error::io(file, std::io::Error::new(std::io::ErrorKind::InvalidData, e))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Bucket::default()),
            Err(e) => Err(Error::io(file, e)),
        }
    }

    /// Write through a temporary file, so a crash leaves the old one.
    pub fn save(&self, file: &Path) -> Result<()> {
        let dir = file.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        let tmp = file.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(self).expect("a list of paths");
        std::fs::write(&tmp, json).map_err(|e| Error::io(&tmp, e))?;
        std::fs::rename(&tmp, file).map_err(|e| Error::io(file, e))
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.paths.iter().any(|p| p == path)
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Add `path` (at the end) or take it out; returns whether it is in now.
    pub fn toggle(&mut self, path: &Path) -> bool {
        match self.paths.iter().position(|p| p == path) {
            Some(i) => {
                self.paths.remove(i);
                false
            }
            None => {
                self.paths.push(path.to_path_buf());
                true
            }
        }
    }

    /// A photo got a new path (Save converted it): the bucket follows it.
    pub fn renamed(&mut self, from: &Path, to: &Path) {
        for p in self.paths.iter_mut().filter(|p| *p == from) {
            *p = to.to_path_buf();
        }
    }
}

/// What [`copy`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CopyReport {
    /// The copies made.
    pub copied: Vec<PathBuf>,
    /// Files already in the target with the same content (nothing to do).
    pub present: Vec<PathBuf>,
    /// Files that couldn't be copied (missing, unreadable, …), with the error.
    pub failed: Vec<(PathBuf, String)>,
}

/// Copy `paths` into the folder `target` (created if missing): see the module docs. One
/// file failing doesn't stop the others; it is in the report. Only an unusable target is
/// an error.
pub fn copy(paths: &[PathBuf], target: &Path) -> Result<CopyReport> {
    std::fs::create_dir_all(target).map_err(|e| Error::io(target, e))?;
    let mut report = CopyReport::default();
    for path in paths {
        match copy_one(path, target) {
            Ok(Some(to)) => report.copied.push(to),
            Ok(None) => report.present.push(path.clone()),
            Err(e) => report.failed.push((path.clone(), e.to_string().trim_end().to_string())),
        }
    }
    Ok(report)
}

/// Copy one file and its star sidecar; `None`: the same file is there already.
fn copy_one(path: &Path, target: &Path) -> Result<Option<PathBuf>> {
    let meta = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
    if !meta.is_file() {
        return Err(Error::io(path, std::io::Error::other("not a file")));
    }
    let name = path.file_name().ok_or_else(|| Error::io(path, std::io::Error::other("no file name")))?;
    let name = Path::new(name);
    let (stem, ext) = (
        name.file_stem().unwrap_or_default().to_string_lossy(),
        name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default(),
    );
    let mut n = 1;
    let to = loop {
        let candidate = match n {
            1 => target.join(name),
            n => target.join(format!("{stem} ({n}){ext}")),
        };
        if !candidate.exists() && !rating::sidecar(&candidate).exists() {
            break candidate;
        }
        if same_content(path, &candidate)? {
            return Ok(None);
        }
        n += 1;
    };
    copy_file(path, &to, meta.modified().ok())?;
    let side = rating::sidecar(path);
    if side.is_file() {
        let mtime = std::fs::metadata(&side).and_then(|m| m.modified()).ok();
        copy_file(&side, &rating::sidecar(&to), mtime)?;
    }
    Ok(Some(to))
}

/// Copy through a temporary name, so a broken copy never looks finished; keep the file time.
fn copy_file(from: &Path, to: &Path, mtime: Option<std::time::SystemTime>) -> Result<()> {
    let mut tmp = to.as_os_str().to_os_string();
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);
    std::fs::copy(from, &tmp).map_err(|e| Error::io(from, e))?;
    if let Some(t) = mtime {
        let _ = std::fs::File::options().write(true).open(&tmp).and_then(|f| f.set_modified(t));
    }
    // `to` may have appeared meanwhile: never overwrite it.
    if to.exists() {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::NameTaken { path: to.to_path_buf() });
    }
    std::fs::rename(&tmp, to).map_err(|e| Error::io(to, e))
}

/// `a` and `b` are files with the same bytes.
fn same_content(a: &Path, b: &Path) -> Result<bool> {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return Ok(false) };
    if !mb.is_file() || ma.len() != mb.len() {
        return Ok(false);
    }
    let open = |p: &Path| std::fs::File::open(p).map(std::io::BufReader::new).map_err(|e| Error::io(p, e));
    let (mut fa, mut fb) = (open(a)?, open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = fa.read(&mut ba).map_err(|e| Error::io(a, e))?;
        if n == 0 {
            return Ok(true);
        }
        fb.read_exact(&mut bb[..n]).map_err(|e| Error::io(b, e))?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state").join("bucket.json");
        assert_eq!(Bucket::load(&file).unwrap(), Bucket::default(), "missing: empty");
        let mut b = Bucket::default();
        assert!(b.toggle(Path::new("/a/1.jpg")));
        assert!(b.toggle(Path::new("/b/1.jpg")));
        assert!(!b.toggle(Path::new("/a/1.jpg")));
        assert!(b.toggle(Path::new("/a/2.heic")));
        b.renamed(Path::new("/a/2.heic"), Path::new("/a/2.jpg"));
        assert_eq!(b.paths, [PathBuf::from("/b/1.jpg"), PathBuf::from("/a/2.jpg")]);
        b.save(&file).unwrap();
        assert_eq!(Bucket::load(&file).unwrap(), b);
        std::fs::write(&file, "{nope").unwrap();
        assert!(Bucket::load(&file).is_err(), "broken: an error, not an empty bucket");
    }

    #[test]
    fn copy_keeps_time_and_sidecar_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, out) = (dir.path().join("a"), dir.path().join("b"), dir.path().join("out"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("IMG_1.jpg"), b"one").unwrap();
        std::fs::write(b.join("IMG_1.jpg"), b"other").unwrap();
        std::fs::write(b.join("clip.mp4"), b"video").unwrap();
        std::fs::write(b.join("clip.mp4.xmp"), b"<xmp/>").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        std::fs::File::options().write(true).open(a.join("IMG_1.jpg")).unwrap().set_modified(old).unwrap();
        let paths = vec![a.join("IMG_1.jpg"), b.join("IMG_1.jpg"), b.join("clip.mp4"), a.join("gone.jpg")];

        let r = copy(&paths, &out).unwrap();
        assert_eq!(r.copied, [out.join("IMG_1.jpg"), out.join("IMG_1 (2).jpg"), out.join("clip.mp4")]);
        assert_eq!(std::fs::read(out.join("IMG_1 (2).jpg")).unwrap(), b"other");
        assert_eq!(std::fs::read(out.join("clip.mp4.xmp")).unwrap(), b"<xmp/>", "the star goes along");
        assert_eq!(std::fs::metadata(out.join("IMG_1.jpg")).unwrap().modified().unwrap(), old);
        assert_eq!(r.failed.len(), 1, "a missing file is reported, the rest copied");
        assert!(r.present.is_empty());

        // Again: everything is there already, nothing new.
        let r = copy(&paths[..3], &out).unwrap();
        assert!(r.copied.is_empty());
        assert_eq!(r.present, &paths[..3]);
        let mut names: Vec<_> =
            std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["IMG_1 (2).jpg", "IMG_1.jpg", "clip.mp4", "clip.mp4.xmp"]);
    }
}
