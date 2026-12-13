//! Every fixture format through the real decoders. Fixtures: `just fixtures`.

use photo_cruiser_core::{Error, Folder, Format, decode, embedded_preview, probe, thumbnail};
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures").canonicalize().unwrap()
}

#[test]
fn folder_lists_photos_in_natural_order() {
    let f = Folder::open(fixtures()).unwrap();
    let names: Vec<_> = f.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "img1.png",
            "img2.jpg",
            "img3-exif6.jpg",
            "img4.AVIF",
            "img5.HEIC",
            "img9.webp",
            "img10.gif",
            "img11.bmp",
            "img12-broken.jpg"
        ]
    );
}

#[test]
fn decodes_every_format() {
    let cases = [
        ("img1.png", Format::Png, (320, 240), 1),
        ("img2.jpg", Format::Jpeg, (320, 240), 1),
        ("img3-exif6.jpg", Format::Jpeg, (240, 320), 6),
        ("img4.AVIF", Format::Avif, (320, 240), 1),
        ("img5.HEIC", Format::Heic, (320, 240), 1),
        ("img9.webp", Format::Webp, (160, 120), 1),
        ("img10.gif", Format::Gif, (160, 120), 1),
        ("img11.bmp", Format::Bmp, (64, 48), 1),
    ];
    for (name, format, size, orientation) in cases {
        let path = fixtures().join(name);
        let p = probe(&path).unwrap_or_else(|e| panic!("probe {name}: {e}"));
        assert_eq!((p.format, (p.width, p.height), p.orientation), (format, size, orientation), "{name}");
        let d = decode(&path).unwrap_or_else(|e| panic!("decode {name}: {e}"));
        assert_eq!(d.image.dimensions(), size, "{name}");
        assert_eq!(d.source_size(), size, "{name}");
        // The red marker square is drawn in the stored top-left corner; after EXIF 6
        // (rotate 90° CW) it ends up top-right.
        let (w, _) = size;
        let marker = if orientation == 6 { (w - 5, 5) } else { (5, 5) };
        let px = d.image.get_pixel(marker.0, marker.1).0;
        assert!(px[0] > 180 && px[1] < 80 && px[2] < 80, "{name}: marker pixel {px:?}");
    }
}

#[test]
fn broken_and_missing_files_are_errors() {
    let broken = fixtures().join("img12-broken.jpg");
    assert!(matches!(decode(&broken), Err(Error::Decode { .. })), "{:?}", decode(&broken).map(|_| ()));
    assert!(matches!(probe(&fixtures().join("nope.jpg")), Err(Error::Io { .. })));
    assert!(matches!(probe(&fixtures().join("nope.heic")), Err(Error::Io { .. })));
    assert!(matches!(decode(&fixtures().join("notes.txt")), Err(Error::Unsupported { .. })));
}

/// iPhone photos from iOS 18 on: libheif 1.17 rejects their references from the depth image
/// to the HDR gain map. They open without those references.
#[test]
fn heic_with_gain_map_refs_opens() {
    let path = fixtures().join("heif/gainmap.HEIC");
    let bytes = std::fs::read(&path).unwrap();
    let fixed =
        photo_cruiser_core::meta::heif_without_gain_map_aux_refs(&bytes).expect("a reference to rename");
    assert_eq!(fixed.len(), bytes.len());
    assert_eq!(photo_cruiser_core::meta::heif_without_gain_map_aux_refs(&fixed), None);
    let plain = std::fs::read(fixtures().join("previews/thumb.HEIC")).unwrap();
    assert_eq!(photo_cruiser_core::meta::heif_without_gain_map_aux_refs(&plain), None);

    let p = probe(&path).unwrap();
    assert_eq!((p.format, p.width, p.height), (Format::Heic, 320, 240));
    let d = decode(&path).unwrap();
    assert_eq!(d.image.dimensions(), (320, 240));
    let [r, g, b, _] = d.image.get_pixel(5, 5).0;
    assert!(r > 200 && g < 50 && b < 50, "red marker top-left: {r} {g} {b}");
    let t = embedded_preview(&path).unwrap().expect("heic thumbnail");
    assert_eq!(t.image.dimensions(), (80, 60));
    assert!(photo_cruiser_core::decode::metadata(&path).is_ok());
}

#[test]
fn downscale_keeps_source_size() {
    let d = decode(&fixtures().join("img5.HEIC")).unwrap().downscale(100);
    assert_eq!(d.image.dimensions(), (100, 75));
    assert_eq!(d.source_size(), (320, 240));
}

#[test]
fn embedded_previews() {
    let dir = fixtures().join("previews");
    // HEIF thumbnail item.
    let p = embedded_preview(&dir.join("thumb.HEIC")).unwrap().expect("heic thumbnail");
    assert_eq!((p.format, p.image.dimensions(), p.source_size()), (Format::Heic, (80, 60), (320, 240)));
    // EXIF IFD1 thumbnail, oriented like the photo (EXIF 6: marker ends up top-right).
    let p = embedded_preview(&dir.join("thumb-exif6.jpg")).unwrap().expect("exif thumbnail");
    assert_eq!((p.format, p.image.dimensions(), p.source_size()), (Format::Jpeg, (60, 80), (240, 320)));
    let px = p.image.get_pixel(56, 3).0;
    assert!(px[0] > 150 && px[1] < 100 && px[2] < 100, "marker pixel {px:?}");
    // 4:3 thumbnail of a 16:9 photo: rejected.
    assert!(embedded_preview(&dir.join("letterbox.jpg")).unwrap().is_none());
    // 80×64 thumbnail of a 4:3 photo (6.7% off): too far off for the photo view.
    assert!(embedded_preview(&dir.join("rounded.jpg")).unwrap().is_none());
    // No thumbnail, other formats: none. Broken: error.
    for name in ["img2.jpg", "img5.HEIC", "img1.png", "img9.webp"] {
        assert!(embedded_preview(&fixtures().join(name)).unwrap().is_none(), "{name}");
    }
    assert!(embedded_preview(&fixtures().join("img12-broken.jpg")).is_err());
}

#[test]
fn thumbnails() {
    let dir = fixtures().join("previews");
    // Big enough embedded preview (80×60 for a 100 px box): used as is.
    let t = thumbnail(&dir.join("thumb.HEIC"), 100).unwrap();
    assert_eq!((t.image.dimensions(), t.source_size()), ((80, 60), (320, 240)));
    // Too small for a 256 px box: full decode, downscaled; orientation applied.
    let t = thumbnail(&dir.join("thumb-exif6.jpg"), 256).unwrap();
    assert_eq!((t.image.dimensions(), t.source_size()), ((192, 256), (240, 320)));
    // Slightly off aspect ratio: still used for the grid, resized to the photo's 4:3.
    let t = thumbnail(&dir.join("rounded.jpg"), 100).unwrap();
    assert_eq!((t.image.dimensions(), t.source_size()), ((80, 60), (320, 240)));
    // Far off (letterboxed): full decode.
    let t = thumbnail(&dir.join("letterbox.jpg"), 100).unwrap();
    assert_eq!((t.image.dimensions(), t.source_size()), ((100, 56), (320, 180)));
    let t = thumbnail(&fixtures().join("img1.png"), 64).unwrap();
    assert_eq!(t.image.dimensions(), (64, 48));
    assert!(thumbnail(&fixtures().join("img12-broken.jpg"), 64).is_err());
}

#[test]
fn videos_list_among_photos_and_show_their_poster() {
    let dir = fixtures().join("video");
    let f = Folder::open(&dir).unwrap();
    let names: Vec<_> = f.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["clip.mp4", "photo.jpg", "portrait.MOV"]);

    let p = probe(&dir.join("clip.mp4")).unwrap();
    assert_eq!((p.format, p.width, p.height), (Format::Video, 160, 120));
    // Turned 90°: it stands upright, in the probe and the poster alike.
    let p = probe(&dir.join("portrait.MOV")).unwrap();
    assert_eq!((p.width, p.height), (120, 160));
    // 0.5 s long: the poster is its first frame.
    let d = decode(&dir.join("portrait.MOV")).unwrap();
    assert_eq!((d.format, d.image.dimensions(), d.source_size()), (Format::Video, (120, 160), (120, 160)));
    let d = decode(&dir.join("clip.mp4")).unwrap();
    assert_eq!(d.image.dimensions(), (160, 120));

    assert!(embedded_preview(&dir.join("clip.mp4")).unwrap().is_none());
    let t = thumbnail(&dir.join("portrait.MOV"), 80).unwrap();
    assert_eq!((t.image.dimensions(), t.source_size()), ((60, 80), (120, 160)));

    let fields = photo_cruiser_core::info::fields(&dir.join("clip.mp4")).unwrap();
    let get = |l: &str| fields.iter().find(|f| f.label == l).map(|f| f.value.clone());
    assert_eq!(get("Name").as_deref(), Some("clip.mp4"));
    assert_eq!(get("Length").as_deref(), Some("2.0 s"));
    assert_eq!(get("Frame rate").as_deref(), Some("10 fps"));
    assert!(get("Bit rate").is_some(), "{fields:?}");
    assert_eq!(get("Size").as_deref(), Some("160 × 120"));
    assert!(get("File").unwrap().starts_with("MP4 · H264 · "), "{fields:?}");

    let broken = tempfile::tempdir().unwrap();
    let fake = broken.path().join("fake.mp4");
    std::fs::write(&fake, b"not a video").unwrap();
    assert!(matches!(decode(&fake), Err(Error::Decode { .. })));
    assert!(matches!(probe(&broken.path().join("gone.mov")), Err(Error::Io { .. })));
}

#[test]
fn videos_are_never_edited_but_take_a_star() {
    use photo_cruiser_core::{EditStack, Op, rating, store};
    let dir = tempfile::tempdir().unwrap();
    let v = dir.path().join("clip.mp4");
    std::fs::copy(fixtures().join("video/clip.mp4"), &v).unwrap();
    let turned = EditStack { ops: vec![Op::Rotate { quarters: 1 }], ..EditStack::default() };
    assert!(matches!(store::store_stack(&v, &turned), Err(Error::Video { .. })));
    assert!(matches!(store::save(&v, &turned), Err(Error::Video { .. })));
    let before = std::fs::read(&v).unwrap();
    assert!(rating::star(&v, true).unwrap());
    assert_eq!(rating::read(&v).unwrap(), 1);
    assert!(rating::sidecar(&v).is_file(), "the star goes into clip.mp4.xmp");
    assert_eq!(std::fs::read(&v).unwrap(), before, "the video itself is untouched");
}
