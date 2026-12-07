//! `export_batch::export` on temp copies of the fixtures (never on `fixtures/`).

use photo_cruiser_core::decode::{self, Metadata};
use photo_cruiser_core::export::{self, Encoding};
use photo_cruiser_core::export_batch::{Edits, FileReport, Options, Report, export};
use photo_cruiser_core::meta;
use photo_cruiser_core::render::{self, RenderOpts};
use photo_cruiser_core::{EditStack, Error, Op, Rect, probe, rating, store};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures").join(name)
}

/// A temp folder with `(fixture, relative target)` copies.
fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (from, to) in files {
        let to = dir.path().join("in").join(to);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(fixture(from), &to).unwrap();
    }
    dir
}

fn run(dir: &Path, opts: &Options) -> Report {
    export(&[dir.join("in")], &dir.join("out"), opts).unwrap()
}

fn file<'a>(r: &'a Report, rel: &str) -> &'a FileReport {
    r.files.iter().find(|f| f.source.ends_with(rel)).unwrap_or_else(|| panic!("{rel} not in {:#?}", r.files))
}

/// Every file under `dir`, relative, sorted.
fn listing(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let mut out = vec![];
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn mirrors_the_tree_converts_and_skips_hidden() {
    let dir = tree(&[
        ("img2.jpg", "img2.jpg"),
        ("img1.png", "a/img1.png"),
        ("img5.HEIC", "a/b/img5.HEIC"),
        ("img9.webp", "a/b/img9.webp"),
        ("img2.jpg", ".photo-cruiser/x.jpg"),
        ("img2.jpg", ".hidden/y.jpg"),
        ("notes.txt", "empty/notes.txt"),
    ]);
    let r = run(dir.path(), &Options::default());
    assert_eq!(
        listing(&dir.path().join("out")),
        ["a/b/img5.jpg", "a/b/img9.jpg", "a/img1.jpg", "img2.jpg"],
        "hidden folders and non-photos left out, no empty folders"
    );
    assert_eq!((r.count, r.failed), (4, 0));
    assert_eq!(file(&r, "a/img1.png").reason, "converted");
    for f in &r.files {
        assert_eq!(probe(&f.output).unwrap().format, decode::Format::Jpeg, "{:?}", f.output);
    }
    assert_eq!(probe(&dir.path().join("out/a/b/img5.jpg")).unwrap().width, 320);
}

#[test]
fn output_must_be_new_or_empty() {
    let dir = tree(&[("img2.jpg", "img2.jpg")]);
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("old.txt"), "x").unwrap();
    let e = export(&[dir.path().join("in")], &out, &Options::default()).unwrap_err();
    assert!(matches!(e, Error::NotEmpty { .. }), "{e}");
    assert_eq!(listing(&out), ["old.txt"], "nothing written");

    // Exporting a folder into itself is refused too, and so is a file as the output.
    let e = export(&[dir.path().join("in")], &dir.path().join("in"), &Options::default()).unwrap_err();
    assert!(matches!(e, Error::NotEmpty { .. }), "{e}");
    let e = export(&[dir.path().join("in")], &out.join("old.txt"), &Options::default()).unwrap_err();
    assert!(matches!(e, Error::NotEmpty { .. }), "{e}");

    // An empty folder is fine; a missing one is created; a missing parent is an error.
    std::fs::create_dir(dir.path().join("empty")).unwrap();
    export(&[dir.path().join("in")], &dir.path().join("empty"), &Options::default()).unwrap();
    export(&[dir.path().join("in")], &dir.path().join("new"), &Options::default()).unwrap();
    assert!(dir.path().join("new/img2.jpg").is_file());
    let e = export(&[dir.path().join("in")], &dir.path().join("no/such"), &Options::default()).unwrap_err();
    assert_eq!(e.kind(), "io");
}

#[test]
fn starred_only_and_the_star_carries_over() {
    let dir = tree(&[("img2.jpg", "img2.jpg"), ("img1.png", "img1.png"), ("img5.HEIC", "img5.HEIC")]);
    let input = dir.path().join("in");
    rating::star(&input.join("img1.png"), true).unwrap();
    rating::star(&input.join("img5.HEIC"), true).unwrap();
    let r = run(dir.path(), &Options { starred: true, ..Options::default() });
    assert_eq!(listing(&dir.path().join("out")), ["img1.jpg", "img5.jpg"]);
    for f in &r.files {
        assert!(rating::is_starred(rating::read(&f.output).unwrap()), "{:?}", f.output);
        assert!(!rating::sidecar(&f.output).exists(), "star inside the JPEG, no sidecar");
    }
}

#[test]
fn no_star_leaves_the_star_out() {
    let dir = tree(&[("img2.jpg", "img2.jpg"), ("img1.png", "img1.png"), ("img5.HEIC", "img5.HEIC")]);
    let input = dir.path().join("in");
    for name in ["img2.jpg", "img1.png", "img5.HEIC"] {
        rating::star(&input.join(name), true).unwrap();
    }
    let r = run(dir.path(), &Options { starred: true, no_star: true, ..Options::default() });
    assert_eq!(r.files.len(), 3);
    for f in &r.files {
        assert_ne!(f.action, "failed", "{:?}", f.error);
        assert_eq!(rating::read(&f.output).unwrap(), 0, "{:?}", f.output);
        assert!(rating::is_starred(rating::read(&f.source).unwrap()), "the photo keeps its star");
    }
}

#[test]
fn name_clash_jpeg_keeps_its_name() {
    let dir = tree(&[("img5.HEIC", "p.HEIC"), ("img2.jpg", "p.JPG"), ("img1.png", "p.png")]);
    let r = run(dir.path(), &Options::default());
    assert_eq!(listing(&dir.path().join("out")), ["p (2).jpg", "p (3).jpg", "p.JPG"]);
    assert!(!file(&r, "p.JPG").renamed);
    assert!(file(&r, "p.HEIC").output.ends_with("p (2).jpg"));
    assert!(file(&r, "p.HEIC").renamed);
    assert!(file(&r, "p.png").output.ends_with("p (3).jpg"));
}

#[test]
fn edited_photos_render_once_from_the_original() {
    let dir = tree(&[("img2.jpg", "saved.jpg"), ("img1.png", "dirty.png")]);
    let input = dir.path().join("in");
    let crop = |w| EditStack::default().with(Op::Crop(Rect::new(10.0, 20.0, w, 100.0)));
    // Saved: the file in the folder is already cropped; the export starts from the backup
    // with the current (wider) stack, not from the saved file.
    let saved = input.join("saved.jpg");
    store::save(&saved, &crop(100.0)).unwrap();
    store::store_stack(&saved, &crop(200.0)).unwrap();
    // Dirty, never saved: only the sidecar has the edits.
    store::store_stack(&input.join("dirty.png"), &crop(150.0)).unwrap();

    let r = run(dir.path(), &Options::default());
    let out = file(&r, "saved.jpg");
    assert_eq!((out.action, out.reason), ("encoded", "edited"));
    let p = probe(&out.output).unwrap();
    assert_eq!((p.width, p.height), (200, 100));
    let p = probe(&file(&r, "dirty.png").output).unwrap();
    assert_eq!((p.width, p.height), (150, 100));

    // Pixels: the export is render(original, stack), up to JPEG loss.
    let original = decode::decode(&store::original(&saved)).unwrap();
    let want = render::render(&original, &crop(200.0), RenderOpts::default()).unwrap();
    let got = image::open(&out.output).unwrap().into_rgba8();
    let diff: f64 = want.pixels().zip(got.pixels()).map(|(a, b)| a.0[0].abs_diff(b.0[0]) as f64).sum::<f64>()
        / (200.0 * 100.0);
    assert!(diff < 3.0, "mean diff {diff}");
}

#[test]
fn unedited_jpeg_copied_unless_re_encoding_saves_enough() {
    let dir = tree(&[("save/q98.jpg", "q98.jpg"), ("save/q75.jpg", "q75.jpg")]);
    let r = run(dir.path(), &Options::default());
    let q98 = file(&r, "q98.jpg");
    assert_eq!((q98.action, q98.reason), ("encoded", "smaller"));
    assert!((q98.bytes as f64) <= q98.source_bytes as f64 * 0.8, "{} vs {}", q98.bytes, q98.source_bytes);
    let q75 = file(&r, "q75.jpg");
    assert_eq!((q75.action, q75.reason), ("copied", "original"));
    assert_eq!(std::fs::read(&q75.output).unwrap(), std::fs::read(&q75.source).unwrap(), "byte for byte");
}

#[test]
fn metadata_and_mtime_carry_over() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    std::fs::create_dir(&input).unwrap();
    // A JPEG with an ICC profile and EXIF orientation 6, from the rotated fixture.
    let src = fixture("img3-exif6.jpg");
    let exif = decode::metadata(&src).unwrap().exif.unwrap();
    let raw = image::open(&src).unwrap(); // `image` doesn't apply orientation itself
    let photo = input.join("rot.jpg");
    let icc = b"fake icc profile".to_vec();
    let encoding = Encoding::Jpeg { settings: Box::default(), quality: 100 };
    export::write(&raw.to_rgba8(), &photo, &encoding, &Metadata { icc: Some(icc.clone()), exif: Some(exif) })
        .unwrap();
    let mtime = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    std::fs::File::options().write(true).open(&photo).unwrap().set_modified(mtime).unwrap();

    // Force the encode: every unedited JPEG is re-encoded with a negative saving.
    let r = run(dir.path(), &Options { min_saving: -100.0, ..Options::default() });
    let out = &file(&r, "rot.jpg").output;
    assert_eq!(file(&r, "rot.jpg").action, "encoded");
    let p = probe(out).unwrap();
    assert_eq!((p.width, p.height, p.orientation), (240, 320, 1), "pixels upright, EXIF says so");
    let meta = decode::metadata(out).unwrap();
    assert_eq!(meta.icc, Some(icc));
    assert_eq!(meta::exif_orientation(&meta.exif.unwrap()), Some(1));
    assert_eq!(std::fs::metadata(out).unwrap().modified().unwrap(), mtime);
}

#[test]
fn a_broken_photo_fails_alone() {
    let dir = tree(&[("img12-broken.jpg", "img12-broken.jpg"), ("img2.jpg", "img2.jpg")]);
    let r = run(dir.path(), &Options::default());
    assert_eq!((r.count, r.failed, r.encoded + r.copied), (2, 1, 1));
    let broken = file(&r, "img12-broken.jpg");
    assert_eq!(broken.action, "failed");
    assert_eq!(broken.error.as_ref().unwrap().kind, "decode");
    assert_eq!(listing(&dir.path().join("out")), ["img2.jpg"], "no half-written or temp files");
}

#[test]
fn bigger_than_max_side_is_scaled_down() {
    let dir = tree(&[("save/q75.jpg", "q75.jpg"), ("img1.png", "img1.png")]);
    let r = run(dir.path(), &Options { max_side: Some(160), ..Options::default() });
    // Copied before (re-encoding saves too little); too big now, so encoded at the new size.
    let q75 = file(&r, "q75.jpg");
    let p = probe(&q75.output).unwrap();
    assert_eq!((q75.action, q75.reason, q75.resized), ("encoded", "resized", true));
    assert_eq!(p.width.max(p.height), 160);
    assert_eq!((q75.width, q75.height), (p.width, p.height));
    let png = file(&r, "img1.png");
    assert_eq!((png.reason, png.resized, png.width, png.height), ("converted", true, 160, 120));

    // Small enough: untouched.
    let dir = tree(&[("img1.png", "img1.png")]);
    let r = run(dir.path(), &Options { max_side: Some(320), ..Options::default() });
    let png = file(&r, "img1.png");
    assert_eq!((png.resized, png.width, png.height), (false, 320, 240));
}

#[test]
fn chroma_sampling_follows_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    std::fs::create_dir(&input).unwrap();
    let img = image::open(fixture("img2.jpg")).unwrap().to_rgba8();
    for (name, sampling) in [("s444.jpg", (1, 1)), ("s422.jpg", (2, 1)), ("s420.jpg", (2, 2))] {
        let settings = meta::JpegSettings { sampling, ..Default::default() };
        let encoding = Encoding::Jpeg { settings: Box::new(settings), quality: 100 };
        export::write(&img, &input.join(name), &encoding, &Metadata::default()).unwrap();
        assert_eq!(decode::chroma_sampling(&input.join(name)).unwrap(), sampling, "{name}");
    }
    std::fs::copy(fixture("img1.png"), input.join("img1.png")).unwrap();
    std::fs::copy(fixture("img5.HEIC"), input.join("img5.HEIC")).unwrap();

    let r = run(dir.path(), &Options { min_saving: -100.0, ..Options::default() });
    for (name, sampling, label) in [
        ("s444.jpg", (1, 1), "4:4:4"),
        ("s422.jpg", (2, 1), "4:2:2"),
        ("s420.jpg", (2, 2), "4:2:0"),
        ("img1.png", (1, 1), "4:4:4"),
    ] {
        let f = file(&r, name);
        assert_eq!((f.action, f.sampling), ("encoded", label), "{name}");
        let written = decode::jpeg_settings(&f.output).unwrap().unwrap().sampling;
        assert_eq!(written, sampling, "{name}");
    }
    // HEIC: whatever libheif says the photo has, the JPEG has.
    let heic = file(&r, "img5.HEIC");
    let want = decode::chroma_sampling(&input.join("img5.HEIC")).unwrap();
    assert_eq!(decode::jpeg_settings(&heic.output).unwrap().unwrap().sampling, want);
}

#[test]
fn files_pcr_cant_read_are_listed() {
    let dir = tree(&[("img2.jpg", "img2.jpg"), ("notes.txt", "a/notes.txt"), ("img2.jpg", ".hidden/y.jpg")]);
    let input = dir.path().join("in");
    for name in ["song.mp3", "a/scan.tif", "img2.jpg.xmp", "IMG_1.AAE", ".DS_Store", ".hidden/v.mp4"] {
        std::fs::write(input.join(name), b"x").unwrap();
    }
    let r = run(dir.path(), &Options::default());
    let rel: Vec<_> = r
        .unreadable
        .iter()
        .map(|p| p.strip_prefix(&r.inputs[0]).unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(rel, ["song.mp3", "a/notes.txt", "a/scan.tif"], "sidecars and hidden files aren't listed");
    assert_eq!((r.count, r.failed), (1, 0), "a warning, not a failure");
}

#[test]
fn a_star_that_cant_be_written_fails_the_photo() {
    // A copied JPEG whose XMP isn't UTF-8 can't take the star (kept in a sidecar here).
    let dir = tree(&[("save/q75.jpg", "q75.jpg")]);
    let photo = dir.path().join("in/q75.jpg");
    let bytes = std::fs::read(&photo).unwrap();
    let payload = [b"http://ns.adobe.com/xap/1.0/\0".as_slice(), &[0xff, 0xfe, 0x80, 0x81]].concat();
    let mut app1 = vec![0xff, 0xe1];
    app1.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    app1.extend_from_slice(&payload);
    std::fs::write(&photo, [&bytes[..2], &app1, &bytes[2..]].concat()).unwrap();
    let xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="1"/></rdf:RDF></x:xmpmeta>"#;
    std::fs::write(rating::sidecar(&photo), xmp).unwrap();
    assert!(rating::is_starred(rating::read(&photo).unwrap()));

    let r = run(dir.path(), &Options { starred: true, ..Options::default() });
    assert_eq!((r.count, r.failed), (1, 1));
    assert_eq!(file(&r, "q75.jpg").error.as_ref().unwrap().kind, "decode");
    assert_eq!(listing(&dir.path().join("out")), Vec::<String>::new(), "nothing left behind");
}

/// Export the photos under `dir/in` named `inputs` to `dir/<output>`.
fn run_on(dir: &Path, inputs: &[&str], output: &str, opts: &Options) -> Result<Report, Error> {
    let inputs: Vec<PathBuf> = inputs.iter().map(|i| dir.join("in").join(i)).collect();
    export(&inputs, &dir.join(output), opts)
}

#[test]
fn one_photo_to_a_file() {
    let dir = tree(&[("save/q75.jpg", "q75.jpg"), ("save/q98.jpg", "q98.jpg"), ("img5.HEIC", "img5.HEIC")]);
    let d = dir.path();
    // An unedited JPEG that wouldn't shrink enough: copied byte for byte, under the new name.
    let r = run_on(d, &["q75.jpg"], "a.jpg", &Options::default()).unwrap();
    assert_eq!((r.count, r.copied), (1, 1));
    assert_eq!(r.files[0].output, d.join("a.jpg"));
    assert_eq!(std::fs::read(d.join("a.jpg")).unwrap(), std::fs::read(d.join("in/q75.jpg")).unwrap());

    // `--quality` asks for a smaller one.
    let r = run_on(d, &["q75.jpg"], "b.JPEG", &Options { quality: 50, ..Options::default() }).unwrap();
    assert_eq!((r.files[0].action, r.files[0].reason), ("encoded", "smaller"));
    assert!(r.bytes < r.source_bytes);

    // HEIC to JPEG, with the size capped: longer side 160.
    let r =
        run_on(d, &["img5.HEIC"], "c.jpg", &Options { max_side: Some(160), ..Options::default() }).unwrap();
    let p = probe(&d.join("c.jpg")).unwrap();
    assert_eq!((p.format, p.width.max(p.height)), (decode::Format::Jpeg, 160));
    assert_eq!((r.files[0].reason, r.files[0].resized), ("converted", true));

    // PNG: never a copy, capped too.
    let r = run_on(d, &["q98.jpg"], "d.png", &Options { max_side: Some(100), ..Options::default() }).unwrap();
    let f = &r.files[0];
    assert_eq!((f.action, f.reason, f.sampling), ("encoded", "converted", "4:4:4"));
    let p = probe(&d.join("d.png")).unwrap();
    assert_eq!((p.format, p.width.max(p.height)), (decode::Format::Png, 100));
    assert_eq!((f.width, f.height), (p.width, p.height));
    assert!(!d.join(".d.png.pc-tmp.xmp").exists() && !d.join(".d.png.pc-tmp").exists());
}

#[test]
fn an_existing_output_file_is_refused() {
    let dir = tree(&[("img2.jpg", "img2.jpg")]);
    let d = dir.path();
    std::fs::write(d.join("taken.jpg"), "keep me").unwrap();
    let e = run_on(d, &["img2.jpg"], "taken.jpg", &Options::default()).unwrap_err();
    assert!(matches!(e, Error::NameTaken { .. }), "{e}");
    assert_eq!(std::fs::read(d.join("taken.jpg")).unwrap(), b"keep me");
    let e = run_on(d, &["img2.jpg"], "no/such.jpg", &Options::default()).unwrap_err();
    assert_eq!(e.kind(), "io");
    let e = run_on(d, &["nope.jpg"], "x.jpg", &Options::default()).unwrap_err();
    assert_eq!(e.kind(), "io");
}

#[test]
fn one_photo_into_a_folder() {
    let dir = tree(&[("img5.HEIC", "img5.HEIC")]);
    let r = run_on(dir.path(), &["img5.HEIC"], "out", &Options::default()).unwrap();
    assert_eq!(listing(&dir.path().join("out")), ["img5.jpg"]);
    assert_eq!(r.count, 1);
}

#[test]
fn several_inputs_folders_by_name_photos_on_top() {
    let dir = tree(&[
        ("img2.jpg", "x/a/img2.jpg"),
        ("img1.png", "x/a/sub/img1.png"),
        ("img2.jpg", "y/a/img2.jpg"),
        ("img5.HEIC", "p.HEIC"),
        ("img2.jpg", "p.jpg"),
    ]);
    let r = run_on(dir.path(), &["x/a", "p.HEIC", "y/a", "p.jpg"], "out", &Options::default()).unwrap();
    assert_eq!(
        listing(&dir.path().join("out")),
        ["a (2)/img2.jpg", "a/img2.jpg", "a/sub/img1.jpg", "p (2).jpg", "p.jpg"]
    );
    assert_eq!((r.count, r.failed, r.inputs.len()), (5, 0, 4));
    assert!(file(&r, "p.HEIC").renamed && !file(&r, "p.jpg").renamed);
    assert!(file(&r, "y/a/img2.jpg").output.ends_with("a (2)/img2.jpg"));
}

#[test]
fn starred_filters_a_named_photo() {
    let dir = tree(&[("img2.jpg", "img2.jpg"), ("img1.png", "img1.png")]);
    let d = dir.path();
    rating::star(&d.join("in/img1.png"), true).unwrap();
    let starred = Options { starred: true, ..Options::default() };
    let r = run_on(d, &["img2.jpg"], "a.jpg", &starred).unwrap();
    assert_eq!(r.count, 0);
    assert!(!d.join("a.jpg").exists());
    let r = run_on(d, &["img2.jpg", "img1.png"], "out", &starred).unwrap();
    assert_eq!(listing(&d.join("out")), ["img1.jpg"]);
    assert_eq!(r.count, 1);
    // The star of a PNG output goes into its sidecar.
    run_on(d, &["img1.png"], "b.png", &starred).unwrap();
    assert!(rating::is_starred(rating::read(&d.join("b.png")).unwrap()));
}

#[test]
fn rejected_left_out_of_folders_not_when_named() {
    let dir = tree(&[("img2.jpg", "img2.jpg"), ("img1.png", "a/img1.png"), ("img5.HEIC", "a/img5.HEIC")]);
    let d = dir.path();
    rating::reject(&d.join("in/img2.jpg"), true).unwrap();
    rating::reject(&d.join("in/a/img5.HEIC"), true).unwrap();
    let r = run(d, &Options::default());
    assert_eq!(listing(&d.join("out")), ["a/img1.jpg"]);
    assert_eq!(r.count, 1);
    let mut rejected: Vec<_> = r.rejected.iter().map(|p| p.file_name().unwrap().to_owned()).collect();
    rejected.sort();
    assert_eq!(rejected, ["img2.jpg", "img5.HEIC"]);
    // Several inputs: a folder's rejected photo is left out, a named one is exported.
    let r = run_on(d, &["a", "img2.jpg"], "out2", &Options::default()).unwrap();
    assert_eq!(listing(&d.join("out2")), ["a/img1.jpg", "img2.jpg"]);
    assert_eq!(r.rejected.len(), 1);
    // One named photo to a file.
    run_on(d, &["img2.jpg"], "c.jpg", &Options::default()).unwrap();
    assert!(d.join("c.jpg").is_file());
    // `starred` doesn't list them: they aren't starred either.
    rating::star(&d.join("in/a/img1.png"), true).unwrap();
    let r = run_on(d, &[""], "out3", &Options { starred: true, ..Options::default() }).unwrap();
    assert_eq!((listing(&d.join("out3")), r.rejected.len()), (vec!["a/img1.jpg".to_string()], 0));
}

#[test]
fn edits_given_or_none() {
    let dir = tree(&[("img2.jpg", "img2.jpg")]);
    let d = dir.path();
    let photo = d.join("in/img2.jpg");
    store::store_stack(&photo, &EditStack::default().with(Op::Crop(Rect::new(0.0, 0.0, 100.0, 50.0))))
        .unwrap();
    let crop = EditStack::default().with(Op::Crop(Rect::new(0.0, 0.0, 60.0, 40.0)));
    let given = Options { edits: Edits::Stack(crop), ..Options::default() };
    let r = run_on(d, &["img2.jpg"], "given.jpg", &given).unwrap();
    assert_eq!((r.files[0].width, r.files[0].height, r.files[0].reason), (60, 40, "edited"));
    let r =
        run_on(d, &["img2.jpg"], "none.jpg", &Options { edits: Edits::None, ..Options::default() }).unwrap();
    assert_eq!((r.files[0].width, r.files[0].height), (320, 240));
    let r = run_on(d, &["img2.jpg"], "own.jpg", &Options::default()).unwrap();
    assert_eq!((r.files[0].width, r.files[0].height), (100, 50));
}

#[test]
fn videos_are_copied_with_their_names_and_stars() {
    let dir = tree(&[
        ("video/clip.mp4", "clip.mp4"),
        ("video/portrait.MOV", "a/portrait.MOV"),
        ("video/photo.jpg", "a/photo.jpg"),
        ("img1.png", "a/portrait.png"),
        ("video/clip.mp4", "rejected.mp4"),
    ]);
    let input = dir.path().join("in");
    let mtime = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    std::fs::File::options().write(true).open(input.join("clip.mp4")).unwrap().set_modified(mtime).unwrap();
    rating::star(&input.join("a/portrait.MOV"), true).unwrap();
    rating::reject(&input.join("rejected.mp4"), true).unwrap();
    let r = run(dir.path(), &Options::default());
    assert_eq!(
        listing(&dir.path().join("out")),
        ["a/photo.jpg", "a/portrait.MOV", "a/portrait.MOV.xmp", "a/portrait.jpg", "clip.mp4"],
        "videos keep their names; the star in a sidecar; rejected left out"
    );
    assert_eq!((r.count, r.failed), (4, 0));
    assert!(r.unreadable.is_empty(), "{:?}", r.unreadable);
    let clip = file(&r, "clip.mp4");
    assert_eq!((clip.action, clip.reason, clip.width, clip.height), ("copied", "video", 160, 120));
    let out = dir.path().join("out");
    assert_eq!(std::fs::read(out.join("clip.mp4")).unwrap(), std::fs::read(input.join("clip.mp4")).unwrap());
    assert_eq!(std::fs::metadata(out.join("clip.mp4")).unwrap().modified().unwrap(), mtime);
    assert_eq!(rating::read(&out.join("a/portrait.MOV")).unwrap(), 1);

    // Starred only: just the starred video. Without the star: no sidecar.
    let starred = Options { starred: true, no_star: true, ..Options::default() };
    let r = export(std::slice::from_ref(&input), &dir.path().join("starred"), &starred).unwrap();
    assert_eq!(r.count, 1);
    assert_eq!(listing(&dir.path().join("starred")), ["a/portrait.MOV"]);

    // One video to a file of a video type.
    let one = dir.path().join("one.mp4");
    export(&[input.join("clip.mp4")], &one, &Options::default()).unwrap();
    assert!(one.is_file());
}
