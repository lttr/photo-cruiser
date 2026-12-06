//! The folder tree: where to find photo folders (home, network shares, drives) and a tree
//! of their subfolders to move around in with the keyboard. Listing a folder can be slow
//! (an SMB share), so the [`Tree`] only asks for listings ([`Tree::next_job`]); the caller
//! runs [`subdirs`] / [`roots`] where it likes and hands the result back ([`Tree::finish`]).

use crate::catalog::natural_cmp;
use crate::{Error, Result};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// A folder in the tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Dir {
    pub name: String,
    pub path: PathBuf,
}

impl Dir {
    fn new(name: impl Into<String>, path: impl Into<PathBuf>) -> Dir {
        Dir { name: name.into(), path: path.into() }
    }
}

/// The folders in `path`: hidden ones skipped, symlinks to folders followed, natural
/// case-insensitive order.
pub fn subdirs(path: &Path) -> Result<Vec<Dir>> {
    let dir = std::fs::read_dir(path).map_err(|e| Error::io(path, e))?;
    let mut dirs: Vec<Dir> = dir
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let is_dir = match e.file_type() {
                Ok(t) if t.is_symlink() => e.path().is_dir(),
                Ok(t) => t.is_dir(),
                Err(_) => false,
            };
            is_dir.then(|| Dir::new(name, e.path()))
        })
        .collect();
    dirs.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    Ok(dirs)
}

/// File systems listed as network shares (from `/proc/self/mounts`).
const NETWORK_FS: &[&str] = &["cifs", "smb3", "smbfs", "nfs", "nfs4", "fuse.sshfs"];

/// Where the tree starts: the home folder, network shares (SMB shares mounted by the file
/// manager under `$XDG_RUNTIME_DIR/gvfs`, and CIFS / NFS mounts), drives under
/// `/media/$USER`, and the whole file system. Never looks inside a share, so a share that
/// doesn't answer can't hold it up.
pub fn roots() -> Vec<Dir> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let names = |dir: &Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        v.sort_by(|a, b| natural_cmp(a, b));
        v
    };
    let runtime = env("XDG_RUNTIME_DIR");
    let gvfs = runtime.as_ref().map(|r| r.join("gvfs"));
    let media = env("USER").map(|u| Path::new("/media").join(u));
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    roots_from(&Places {
        home: env("HOME"),
        gvfs: gvfs.as_ref().map(|g| (g.clone(), names(g))),
        mounts: &mounts,
        media: media.as_ref().map(|m| (m.clone(), names(m))),
    })
}

/// What [`roots`] reads, for testing.
struct Places<'a> {
    home: Option<PathBuf>,
    /// The gvfs mount folder and the names in it.
    gvfs: Option<(PathBuf, Vec<String>)>,
    /// `/proc/self/mounts`.
    mounts: &'a str,
    /// `/media/$USER` and the names in it.
    media: Option<(PathBuf, Vec<String>)>,
}

fn roots_from(p: &Places) -> Vec<Dir> {
    let mut out = Vec::new();
    if let Some(home) = &p.home {
        out.push(Dir::new("Home", home));
    }
    if let Some((dir, names)) = &p.gvfs {
        out.extend(names.iter().map(|n| Dir::new(gvfs_label(n), dir.join(n))));
    }
    for line in p.mounts.lines() {
        let mut f = line.split_whitespace();
        let (Some(_), Some(at), Some(fs)) = (f.next(), f.next(), f.next()) else { continue };
        if NETWORK_FS.contains(&fs) {
            let at = PathBuf::from(unescape_mount(at));
            let name =
                at.file_name().map_or_else(|| at.display().to_string(), |n| n.to_string_lossy().into());
            out.push(Dir::new(name, at));
        }
    }
    if let Some((dir, names)) = &p.media {
        out.extend(names.iter().filter(|n| !n.starts_with('.')).map(|n| Dir::new(n.clone(), dir.join(n))));
    }
    out.push(Dir::new("File system", "/"));
    let mut seen = HashSet::new();
    out.retain(|d| seen.insert(d.path.clone()));
    out
}

/// `smb-share:server=nas,share=photo,user=me` → `photo on nas`; other gvfs mounts
/// (`sftp:host=box`) → `box (sftp)`.
fn gvfs_label(name: &str) -> String {
    let Some((kind, params)) = name.split_once(':') else { return name.into() };
    let get = |k: &str| params.split(',').find_map(|p| p.strip_prefix(k)?.strip_prefix('='));
    match (kind, get("share"), get("server"), get("host")) {
        ("smb-share", Some(share), Some(server), _) => format!("{share} on {server}"),
        (_, _, Some(host), _) | (_, _, _, Some(host)) => format!("{host} ({kind})"),
        _ => name.into(),
    }
}

/// Mount points in `/proc/mounts` write a space as `\040` (and tab, newline, `\` alike).
fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct =
            b.get(i + 1..i + 4).filter(|d| b[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match oct {
            Some(d) => {
                out.push(d.iter().fold(0u8, |n, c| n.wrapping_mul(8) + (c - b'0')));
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What to list: the tree's roots, or a folder's subfolders.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum Target {
    Roots,
    Dir(PathBuf),
}

/// What the tree knows about a folder's subfolders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listing {
    Reading,
    Read(Vec<Dir>),
    Failed(String),
}

/// Whether a row has subfolders to show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kids {
    /// Not read yet: it may.
    Unknown,
    Reading,
    Some,
    None,
    Failed(String),
}

/// One line of the tree as it shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Row {
    /// Which root it is under (a folder may show under two roots).
    pub root: usize,
    pub name: String,
    pub path: PathBuf,
    pub depth: usize,
    pub expanded: bool,
    pub kids: Kids,
}

/// The tree's state: the roots, the listings read so far, which folders are expanded and
/// the cursor. Folders are known by path; the cursor also by the root it is under.
#[derive(Clone, Debug, Default)]
pub struct Tree {
    roots: Option<Vec<Dir>>,
    listings: HashMap<PathBuf, Listing>,
    expanded: HashSet<PathBuf>,
    cursor: Option<(usize, PathBuf)>,
    /// A folder to show once the roots are read ([`Tree::reveal`]).
    reveal: Option<PathBuf>,
    /// The last folder revealed: the folders on the way to it show even if hidden.
    kept: Option<PathBuf>,
    wanted: VecDeque<Target>,
    running: HashSet<Target>,
}

impl Tree {
    /// Read the roots and every expanded folder again (the tree was shown). What is
    /// known keeps showing until the new listing is there.
    pub fn refresh(&mut self) {
        self.want(Target::Roots);
        let mut open: Vec<_> = self.expanded.iter().cloned().collect();
        open.sort();
        for path in open {
            self.want(Target::Dir(path));
        }
    }

    fn want(&mut self, target: Target) {
        if !self.wanted.contains(&target) && !self.running.contains(&target) {
            if let Target::Dir(p) = &target {
                self.listings.entry(p.clone()).or_insert(Listing::Reading);
            }
            self.wanted.push_back(target);
        }
    }

    /// The next listing to read, if any; it counts as running until [`Tree::finish`].
    pub fn next_job(&mut self) -> Option<Target> {
        let t = self.wanted.pop_front()?;
        self.running.insert(t.clone());
        Some(t)
    }

    /// No listing waiting or being read.
    pub fn is_idle(&self) -> bool {
        self.wanted.is_empty() && self.running.is_empty()
    }

    /// A listing was read.
    pub fn finish(&mut self, target: Target, result: std::result::Result<Vec<Dir>, String>) {
        self.running.remove(&target);
        match target {
            Target::Roots => {
                self.roots = Some(result.unwrap_or_default());
                if let Some(path) = self.reveal.take() {
                    self.reveal(&path);
                }
            }
            Target::Dir(path) => {
                let listing = match result {
                    Ok(dirs) => Listing::Read(dirs),
                    Err(e) => Listing::Failed(e),
                };
                self.listings.insert(path.clone(), listing);
                self.keep_in(&path);
            }
        }
    }

    pub fn roots(&self) -> Option<&[Dir]> {
        self.roots.as_deref()
    }

    /// Add the folder on the way to [`Tree::kept`] to `dir`'s listing if it isn't in it
    /// (hidden).
    fn keep_in(&mut self, dir: &Path) {
        let Some(kept) = &self.kept else { return };
        let Ok(rest) = kept.strip_prefix(dir) else { return };
        let Some(child) = rest.components().next() else { return };
        let Some(Listing::Read(dirs)) = self.listings.get_mut(dir) else { return };
        let path = dir.join(child);
        if !dirs.iter().any(|d| d.path == path) {
            let name = child.as_os_str().to_string_lossy().into_owned();
            dirs.push(Dir { name, path });
            dirs.sort_by(|a, b| natural_cmp(&a.name, &b.name));
        }
    }

    /// The rows as they show: every root, and under each expanded folder its subfolders.
    pub fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for (i, root) in self.roots.iter().flatten().enumerate() {
            self.push_rows(&mut rows, i, root, 0);
        }
        rows
    }

    fn push_rows(&self, rows: &mut Vec<Row>, root: usize, dir: &Dir, depth: usize) {
        let expanded = self.expanded.contains(&dir.path);
        let listing = self.listings.get(&dir.path);
        let kids = match listing {
            None => Kids::Unknown,
            Some(Listing::Reading) => Kids::Reading,
            Some(Listing::Read(v)) if v.is_empty() => Kids::None,
            Some(Listing::Read(_)) => Kids::Some,
            Some(Listing::Failed(e)) => Kids::Failed(e.clone()),
        };
        rows.push(Row { root, name: dir.name.clone(), path: dir.path.clone(), depth, expanded, kids });
        if let (true, Some(Listing::Read(dirs))) = (expanded, listing) {
            for d in dirs {
                self.push_rows(rows, root, d, depth + 1);
            }
        }
    }

    /// The cursor's row in `rows`: its folder, or while that isn't listed yet, the
    /// nearest shown folder above it.
    pub fn cursor_row(&self, rows: &[Row]) -> Option<usize> {
        let (root, path) = self.cursor.as_ref()?;
        rows.iter()
            .enumerate()
            .filter(|(_, r)| r.root == *root && path.starts_with(&r.path))
            .max_by_key(|(_, r)| r.depth)
            .map(|(i, _)| i)
    }

    /// The cursor's folder.
    pub fn cursor(&self) -> Option<&Path> {
        self.cursor.as_ref().map(|(_, p)| p.as_path())
    }

    fn set_cursor(&mut self, row: &Row) {
        self.cursor = Some((row.root, row.path.clone()));
    }

    /// Put the cursor on row `index`.
    pub fn select(&mut self, index: usize) {
        if let Some(row) = self.rows().get(index) {
            self.set_cursor(row);
        }
    }

    /// Move the cursor `delta` rows, stopping at the ends. No cursor: onto the first row.
    pub fn move_by(&mut self, delta: isize) {
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let to = match self.cursor_row(&rows) {
            Some(i) => i.saturating_add_signed(delta).min(rows.len() - 1),
            None => 0,
        };
        self.set_cursor(&rows[to]);
    }

    pub fn first(&mut self) {
        if let Some(row) = self.rows().first() {
            self.set_cursor(row);
        }
    }

    pub fn last(&mut self) {
        if let Some(row) = self.rows().last() {
            self.set_cursor(row);
        }
    }

    /// `→`: expand the cursor's folder; already expanded: onto its first subfolder.
    pub fn expand(&mut self) {
        let rows = self.rows();
        let Some(i) = self.cursor_row(&rows) else { return self.first() };
        let row = &rows[i];
        match (&row.kids, row.expanded) {
            (Kids::None, _) => {}
            (Kids::Some, true) => self.set_cursor(&rows[i + 1]),
            (_, true) => {}
            (_, false) => self.open(&row.path.clone()),
        }
    }

    /// `←`: collapse the cursor's folder; already collapsed: onto its parent.
    pub fn collapse(&mut self) {
        let rows = self.rows();
        let Some(i) = self.cursor_row(&rows) else { return self.first() };
        let row = &rows[i];
        if row.expanded && row.kids != Kids::None {
            self.expanded.remove(&row.path);
            self.set_cursor(&rows[i]);
        } else if let Some(parent) = rows[..i].iter().rev().find(|r| r.depth + 1 == row.depth) {
            self.set_cursor(parent);
        }
    }

    /// Expand / collapse row `index` (a click on its arrow). The cursor stays, unless it
    /// was inside the folder collapsed: then it goes onto it.
    pub fn toggle(&mut self, index: usize) {
        let rows = self.rows();
        let Some(row) = rows.get(index) else { return };
        if !row.expanded {
            return self.open(&row.path.clone());
        }
        self.expanded.remove(&row.path);
        let inside = self.cursor.as_ref().is_some_and(|(r, p)| *r == row.root && p.starts_with(&row.path));
        if inside {
            self.set_cursor(row);
        }
    }

    /// Expand `path`, reading its subfolders if they aren't known.
    fn open(&mut self, path: &Path) {
        self.expanded.insert(path.to_path_buf());
        match self.listings.get(path) {
            Some(Listing::Read(_) | Listing::Reading) => {}
            _ => self.want(Target::Dir(path.to_path_buf())),
        }
    }

    /// Show `folder`: expand the folders above it under the root it is in (the deepest
    /// one that holds it) and put the cursor on it. Waits for the roots if needed.
    pub fn reveal(&mut self, folder: &Path) {
        let Some(roots) = &self.roots else {
            self.reveal = Some(folder.to_path_buf());
            return;
        };
        let best = roots
            .iter()
            .enumerate()
            .filter(|(_, r)| folder.starts_with(&r.path))
            .max_by_key(|(_, r)| r.path.components().count());
        let Some((i, root)) = best else { return };
        let root = root.path.clone();
        let mut above: Vec<&Path> = folder.ancestors().skip(1).take_while(|a| a.starts_with(&root)).collect();
        above.reverse();
        self.kept = Some(folder.to_path_buf());
        for a in above {
            self.open(a);
            self.keep_in(a);
        }
        self.cursor = Some((i, folder.to_path_buf()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str, path: &str) -> Dir {
        Dir::new(name, path)
    }

    #[test]
    fn subdirs_lists_visible_folders_in_natural_order() {
        let t = tempfile::tempdir().unwrap();
        for d in ["b10", "b2", "A", ".hidden"] {
            std::fs::create_dir(t.path().join(d)).unwrap();
        }
        std::fs::write(t.path().join("photo.jpg"), b"x").unwrap();
        std::os::unix::fs::symlink(t.path().join("A"), t.path().join("link")).unwrap();
        std::os::unix::fs::symlink(t.path().join("photo.jpg"), t.path().join("file-link")).unwrap();
        let names: Vec<_> = subdirs(t.path()).unwrap().into_iter().map(|d| d.name).collect();
        assert_eq!(names, ["A", "b2", "b10", "link"]);
        assert!(subdirs(&t.path().join("missing")).is_err());
    }

    #[test]
    fn roots_include_shares_and_drives() {
        let mounts = "/dev/sda1 / ext4 rw 0 0\n\
                      //nas/photo /mnt/nas\\040photo cifs rw 0 0\n\
                      nas:/vol /srv/vol nfs4 rw 0 0\n\
                      gvfsd-fuse /run/user/1000/gvfs fuse.gvfsd-fuse rw 0 0\n";
        let roots = roots_from(&Places {
            home: Some("/home/me".into()),
            gvfs: Some((
                "/run/user/1000/gvfs".into(),
                vec!["smb-share:server=nas.local,share=photo".into(), "sftp:host=box".into()],
            )),
            mounts,
            media: Some(("/media/me".into(), vec!["USB".into()])),
        });
        assert_eq!(
            roots,
            [
                dir("Home", "/home/me"),
                dir("photo on nas.local", "/run/user/1000/gvfs/smb-share:server=nas.local,share=photo"),
                dir("box (sftp)", "/run/user/1000/gvfs/sftp:host=box"),
                dir("nas photo", "/mnt/nas photo"),
                dir("vol", "/srv/vol"),
                dir("USB", "/media/me/USB"),
                dir("File system", "/"),
            ]
        );
        let bare = roots_from(&Places { home: None, gvfs: None, mounts: "", media: None });
        assert_eq!(bare, [dir("File system", "/")]);
    }

    /// Run every wanted listing against a fake file system.
    fn settle(t: &mut Tree, fs: &HashMap<&str, Vec<&str>>) {
        while let Some(job) = t.next_job() {
            let result = match &job {
                Target::Roots => Ok(vec![dir("Home", "/home/me"), dir("File system", "/")]),
                Target::Dir(p) => match fs.get(p.to_str().unwrap()) {
                    Some(names) => Ok(names.iter().map(|n| Dir::new(*n, p.join(n))).collect()),
                    None => Err(format!("can't read {}", p.display())),
                },
            };
            t.finish(job, result);
        }
    }

    fn fake() -> HashMap<&'static str, Vec<&'static str>> {
        HashMap::from([
            ("/home/me", vec!["Photos", "empty"]),
            ("/home/me/Photos", vec!["2024", "2025"]),
            ("/home/me/Photos/2024", vec![]),
            ("/home/me/Photos/2025", vec![]),
            ("/home/me/empty", vec![]),
            ("/", vec!["home", "srv"]),
        ])
    }

    fn shown(t: &Tree) -> Vec<String> {
        let rows = t.rows();
        let cur = t.cursor_row(&rows);
        rows.iter()
            .enumerate()
            .map(|(i, r)| {
                let mark = if Some(i) == cur { ">" } else { " " };
                let arrow = match (&r.kids, r.expanded) {
                    (Kids::None, _) => " ",
                    (Kids::Failed(_), _) => "!",
                    (_, true) => "v",
                    (_, false) => "+",
                };
                format!("{mark}{}{arrow}{}", "  ".repeat(r.depth), r.name)
            })
            .collect()
    }

    #[test]
    fn reveal_expands_the_folders_above() {
        let fs = fake();
        let mut t = Tree::default();
        t.refresh();
        t.reveal(Path::new("/home/me/Photos/2025"));
        settle(&mut t, &fs);
        assert_eq!(
            shown(&t),
            [" vHome", "   vPhotos", "     +2024", ">    +2025", "   +empty", " +File system"]
        );
        // The deepest root wins: not under File system.
        assert_eq!(t.cursor(), Some(Path::new("/home/me/Photos/2025")));
    }

    #[test]
    fn keyboard_moves_expands_and_collapses() {
        let fs = fake();
        let mut t = Tree::default();
        t.refresh();
        settle(&mut t, &fs);
        assert_eq!(shown(&t), [" +Home", " +File system"]);
        t.move_by(1);
        assert_eq!(t.cursor(), Some(Path::new("/home/me")), "no cursor yet: the first row");
        t.expand();
        assert_eq!(shown(&t), [">vHome", " +File system"], "reading");
        settle(&mut t, &fs);
        assert_eq!(shown(&t), [">vHome", "   +Photos", "   +empty", " +File system"]);
        t.expand();
        assert_eq!(t.cursor(), Some(Path::new("/home/me/Photos")), "expanded: onto the first child");
        t.move_by(1);
        t.expand();
        settle(&mut t, &fs);
        assert_eq!(shown(&t), [" vHome", "   +Photos", ">   empty", " +File system"], "no subfolders");
        t.expand();
        assert_eq!(t.cursor(), Some(Path::new("/home/me/empty")), "a leaf: nothing to do");
        t.collapse();
        assert_eq!(t.cursor(), Some(Path::new("/home/me")), "collapsed already: onto the parent");
        t.collapse();
        assert_eq!(shown(&t), [">+Home", " +File system"]);
        t.move_by(5);
        assert_eq!(t.cursor(), Some(Path::new("/")), "stops at the end");
        t.move_by(-5);
        assert_eq!(t.cursor(), Some(Path::new("/home/me")));
        t.last();
        t.expand();
        settle(&mut t, &fs);
        t.move_by(1);
        t.expand();
        settle(&mut t, &fs);
        assert_eq!(shown(&t), [" +Home", " vFile system", ">  !home", "   +srv"], "unreadable");
        t.first();
        assert_eq!(t.cursor(), Some(Path::new("/home/me")));
    }

    #[test]
    fn toggle_collapsing_moves_the_cursor_out() {
        let fs = fake();
        let mut t = Tree::default();
        t.refresh();
        t.reveal(Path::new("/home/me/Photos/2024"));
        settle(&mut t, &fs);
        t.toggle(1);
        assert_eq!(shown(&t), [" vHome", ">  +Photos", "   +empty", " +File system"]);
        t.toggle(1);
        assert_eq!(
            shown(&t),
            [" vHome", ">  vPhotos", "     +2024", "     +2025", "   +empty", " +File system"]
        );
        t.toggle(5);
        settle(&mut t, &fs);
        assert_eq!(t.cursor(), Some(Path::new("/home/me/Photos")), "elsewhere: the cursor stays");
        t.select(2);
        assert_eq!(t.cursor(), Some(Path::new("/home/me/Photos/2024")));
    }

    #[test]
    fn refresh_keeps_showing_what_is_known() {
        let mut fs = fake();
        let mut t = Tree::default();
        t.refresh();
        t.reveal(Path::new("/home/me/Photos"));
        settle(&mut t, &fs);
        fs.insert("/home/me", vec!["Photos", "empty", "new"]);
        t.refresh();
        assert_eq!(shown(&t), [" vHome", ">  +Photos", "   +empty", " +File system"]);
        settle(&mut t, &fs);
        assert_eq!(shown(&t), [" vHome", ">  +Photos", "   +empty", "   +new", " +File system"]);
        assert!(t.is_idle());
    }

    #[test]
    fn hidden_folders_show_on_the_way_to_the_revealed_one() {
        let mut fs = fake();
        fs.insert("/home/me/.cache", vec!["pics"]);
        let mut t = Tree::default();
        t.refresh();
        t.reveal(Path::new("/home/me/.cache/pics"));
        settle(&mut t, &fs);
        assert_eq!(
            shown(&t),
            [" vHome", "   v.cache", ">    +pics", "   +empty", "   +Photos", " +File system"]
        );
        // Read already: added at once.
        t.reveal(Path::new("/home/me/.other"));
        assert_eq!(shown(&t)[3], ">  +.other");
    }

    #[test]
    fn labels() {
        assert_eq!(gvfs_label("smb-share:server=nas,share=photo,user=me"), "photo on nas");
        assert_eq!(gvfs_label("mtp:host=Phone"), "Phone (mtp)");
        assert_eq!(gvfs_label("odd"), "odd");
        assert_eq!(unescape_mount("/mnt/a\\040b\\134c"), "/mnt/a b\\c");
    }
}
