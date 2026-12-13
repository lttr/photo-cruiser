//! Small parsers for what Save needs to keep a photo's quality and metadata: JPEG
//! markers (quantisation tables, sampling, density), EXIF (a TIFF structure; also read
//! for the info panel, [`Exif`]) and WebP chunks; and HEIF boxes libheif needs fixed
//! ([`heif_without_gain_map_aux_refs`]). They read and patch bytes; decoding pixels is
//! [`crate::decode`]'s job.

/// What a JPEG was encoded with, to encode it again without adding visible loss.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JpegSettings {
    /// Luma and chroma quantisation tables, natural (row-major) order. `None` if they
    /// couldn't be read.
    pub tables: Option<[[u16; 64]; 2]>,
    /// Luma sampling factors (h, v) relative to chroma: (2, 2) is 4:2:0, (1, 1) is 4:4:4.
    pub sampling: (u8, u8),
    /// JFIF density: unit (0 = aspect ratio only, 1 = dpi, 2 = dots per cm), x, y.
    pub density: Option<(u8, u16, u16)>,
}

impl Default for JpegSettings {
    fn default() -> Self {
        JpegSettings { tables: None, sampling: (1, 1), density: None }
    }
}

impl JpegSettings {
    /// Chroma has fewer samples than luma (4:2:0, 4:2:2, ...).
    pub fn subsampled(&self) -> bool {
        self.sampling != (1, 1)
    }
}

/// Zigzag position → natural index (`jpeg_natural_order` of libjpeg).
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7,
    14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39,
    46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// The example tables of ITU-T T.81 Annex K, natural order (what IJG libjpeg scales).
const ANNEX_K_LUMA: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17,
    22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78,
    87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const ANNEX_K_CHROMA: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// The IJG (libjpeg) luma and chroma tables at `quality` 1–100, natural order.
pub fn ijg_tables(quality: u8) -> [[u16; 64]; 2] {
    let q = quality.clamp(1, 100) as u32;
    let scale = if q < 50 { 5000 / q } else { 200 - q * 2 };
    let scaled = |t: &[u16; 64]| t.map(|v| ((v as u32 * scale + 50) / 100).clamp(1, 255) as u16);
    [scaled(&ANNEX_K_LUMA), scaled(&ANNEX_K_CHROMA)]
}

/// What a JPEG's markers up to its frame header tell: the stored size (before EXIF
/// orientation), the EXIF block (without the `Exif\0\0` header) and the XMP packet
/// (without its namespace header).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JpegHead<'a> {
    pub width: u32,
    pub height: u32,
    pub exif: Option<&'a [u8]>,
    pub xmp: Option<&'a [u8]>,
}

/// The header of a JPEG APP1 segment holding the (main) XMP packet.
pub const XMP_SIG: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

/// The result of parsing the start of a file with [`jpeg_head`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Head<'a> {
    Done(JpegHead<'a>),
    /// The first `n` bytes are needed (more than given).
    More(usize),
    /// Not a JPEG, or broken before its frame header.
    NotJpeg,
}

/// Parse a JPEG's markers up to the frame header (SOF), from the first bytes of the file.
/// A probe or embedded preview needs only these: a few kB to 64 kB, not the whole file.
pub fn jpeg_head(b: &[u8]) -> Head<'_> {
    match b.get(..2) {
        None => return Head::More(2),
        Some(m) if m != [0xFF, 0xD8] => return Head::NotJpeg,
        _ => {}
    }
    let (mut exif, mut xmp) = (None, None);
    let mut i = 2;
    loop {
        let Some(&[ff, marker]) = b.get(i..i + 2) else { return Head::More(i + 4) };
        if ff != 0xFF {
            return Head::NotJpeg;
        }
        if marker == 0xFF {
            i += 1; // fill byte
            continue;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            i += 2;
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return Head::NotJpeg; // end or scan before any frame header
        }
        let Some(&[hi, lo]) = b.get(i + 2..i + 4) else { return Head::More(i + 4) };
        let end = i + 2 + u16::from_be_bytes([hi, lo]) as usize;
        let Some(seg) = b.get(i + 4..end) else { return Head::More(end) };
        match marker {
            // Frame headers; C4 (DHT), C8 (JPG) and CC (DAC) share the range.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let Some(&[_, h1, h0, w1, w0]) = seg.get(..5) else { return Head::NotJpeg };
                let (height, width) = (u16::from_be_bytes([h1, h0]), u16::from_be_bytes([w1, w0]));
                return Head::Done(JpegHead { width: width as u32, height: height as u32, exif, xmp });
            }
            0xE1 if exif.is_none() && seg.starts_with(b"Exif\0\0") => exif = Some(&seg[6..]),
            0xE1 if xmp.is_none() && seg.starts_with(XMP_SIG) => xmp = Some(&seg[XMP_SIG.len()..]),
            _ => {}
        }
        i = end;
    }
}

/// The JPEG with `packet` as its XMP: the APP1 segment holding the old packet is
/// replaced, or a new one goes after the leading JFIF and EXIF segments. Every other
/// byte is copied as it is. `None` if it isn't a JPEG, is broken before its frame header,
/// or the packet doesn't fit in a segment.
pub fn jpeg_with_xmp(b: &[u8], packet: &[u8]) -> Option<Vec<u8>> {
    if b.get(..2)? != [0xFF, 0xD8] || packet.len() + XMP_SIG.len() + 2 > 0xFFFF {
        return None;
    }
    // Where the new segment goes, and the old one's bytes.
    let (mut at, mut old) = (2, None);
    let mut leading = true;
    let mut i = 2;
    loop {
        let &[ff, marker] = b.get(i..i + 2)? else { return None };
        if ff != 0xFF {
            return None;
        }
        if marker == 0xFF {
            i += 1;
            continue;
        }
        // Up to the frame header, like [`jpeg_head`], which reads the packet.
        let frame = (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
        if frame || marker == 0xD9 || marker == 0xDA || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            break;
        }
        let end = i + 2 + u16::from_be_bytes(b.get(i + 2..i + 4)?.try_into().ok()?) as usize;
        let seg = b.get(i + 4..end)?;
        let is_xmp = marker == 0xE1 && seg.starts_with(XMP_SIG);
        if is_xmp && old.is_none() {
            old = Some(i..end);
        }
        leading &= marker == 0xE0 || (marker == 0xE1 && seg.starts_with(b"Exif\0\0"));
        if leading {
            at = end;
        }
        i = end;
    }
    let mut segment = vec![0xFF, 0xE1];
    segment.extend(((packet.len() + XMP_SIG.len() + 2) as u16).to_be_bytes());
    segment.extend(XMP_SIG);
    segment.extend(packet);
    let replace = old.unwrap_or(at..at);
    let mut out = Vec::with_capacity(b.len() + segment.len());
    out.extend(&b[..replace.start]);
    out.extend(segment);
    out.extend(&b[replace.end..]);
    Some(out)
}

/// Read quantisation tables, sampling factors and density from a JPEG's markers (up to
/// the first scan). `None` if it isn't a JPEG. 16-bit table entries are clamped to 255.
pub fn jpeg_settings(b: &[u8]) -> Option<JpegSettings> {
    if b.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut dqt: [Option<[u16; 64]>; 4] = [None; 4];
    let mut comps: Vec<(u8, u8)> = Vec::new(); // (sampling HV, table)
    let mut density = None;
    let mut i = 2;
    while i + 4 <= b.len() {
        if b[i] != 0xFF {
            return None;
        }
        let marker = b[i + 1];
        if marker == 0xFF {
            i += 1; // fill byte
            continue;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            i += 2;
            continue;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        let seg = b.get(i + 4..i + 2 + len)?;
        match marker {
            0xDB => {
                let mut j = 0;
                while j < seg.len() {
                    let (wide, id) = (seg[j] >> 4 != 0, (seg[j] & 0x0F) as usize);
                    j += 1;
                    let mut t = [0u16; 64];
                    for (k, natural) in ZIGZAG.iter().enumerate() {
                        t[*natural] = match wide {
                            true => {
                                u16::from_be_bytes([*seg.get(j + 2 * k)?, *seg.get(j + 2 * k + 1)?]).min(255)
                            }
                            false => *seg.get(j + k)? as u16,
                        };
                    }
                    j += if wide { 128 } else { 64 };
                    *dqt.get_mut(id)? = Some(t);
                }
            }
            0xC0..=0xC2 => {
                let n = *seg.get(5)? as usize;
                comps = (0..n)
                    .map(|c| Some((*seg.get(7 + 3 * c)?, *seg.get(8 + 3 * c)?)))
                    .collect::<Option<_>>()?;
            }
            0xE0 if seg.starts_with(b"JFIF\0") && seg.len() >= 12 => {
                let at = |o: usize| u16::from_be_bytes([seg[o], seg[o + 1]]);
                density = Some((seg[7], at(8), at(10)));
            }
            0xDA => break,
            _ => {}
        }
        i += 2 + len;
    }
    let luma = *comps.first()?;
    let chroma = comps.get(1).copied();
    let table = |c: (u8, u8)| dqt.get(c.1 as usize).copied().flatten();
    let tables = match chroma {
        Some(ch) => table(luma).zip(table(ch)).map(|(l, c)| [l, c]),
        None => table(luma).map(|l| [l, l]),
    };
    let sampling = match chroma {
        Some((hv, _)) => {
            let (lh, lv, ch, cv) = (luma.0 >> 4, luma.0 & 0x0F, (hv >> 4).max(1), (hv & 0x0F).max(1));
            if lh % ch == 0 && lv % cv == 0 { (lh / ch, lv / cv) } else { (1, 1) }
        }
        None => (1, 1),
    };
    Some(JpegSettings { tables, sampling, density })
}

/// An EXIF block (a TIFF structure, without the `Exif\0\0` header) to read and patch.
struct Tiff {
    b: Vec<u8>,
    le: bool,
}

impl Tiff {
    fn new(b: &[u8]) -> Option<Tiff> {
        let le = match b.get(..2)? {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        Some(Tiff { b: b.to_vec(), le })
    }

    fn u16(&self, o: usize) -> Option<u16> {
        let b: [u8; 2] = self.b.get(o..o + 2)?.try_into().ok()?;
        Some(if self.le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
    }

    fn u32(&self, o: usize) -> Option<u32> {
        let b: [u8; 4] = self.b.get(o..o + 4)?.try_into().ok()?;
        Some(if self.le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }

    fn set_u16(&mut self, o: usize, v: u16) -> Option<()> {
        let b = if self.le { v.to_le_bytes() } else { v.to_be_bytes() };
        self.b.get_mut(o..o + 2)?.copy_from_slice(&b);
        Some(())
    }

    fn set_u32(&mut self, o: usize, v: u32) -> Option<()> {
        let b = if self.le { v.to_le_bytes() } else { v.to_be_bytes() };
        self.b.get_mut(o..o + 4)?.copy_from_slice(&b);
        Some(())
    }

    fn ifd0(&self) -> Option<usize> {
        Some(self.u32(4)? as usize)
    }

    /// Offsets of the 12-byte entries of the IFD at `ifd`, with their tags.
    fn entries(&self, ifd: usize) -> Option<Vec<(u16, usize)>> {
        let n = self.u16(ifd)? as usize;
        (0..n).map(|i| ifd + 2 + 12 * i).map(|e| Some((self.u16(e)?, e))).collect()
    }

    /// Where the IFD at `ifd` stores the offset of the next one.
    fn next_pos(&self, ifd: usize) -> Option<usize> {
        Some(ifd + 2 + 12 * self.u16(ifd)? as usize)
    }

    /// A SHORT or LONG value (from the entry's value field).
    fn value(&self, entry: usize) -> Option<u32> {
        match self.u16(entry + 2)? {
            3 => self.u16(entry + 8).map(u32::from),
            _ => self.u32(entry + 8),
        }
    }

    /// Store one SHORT (if it fits and the entry is one) or LONG in an entry.
    fn set_value(&mut self, entry: usize, v: u32) -> Option<()> {
        self.set_u32(entry + 4, 1)?;
        self.set_u32(entry + 8, 0)?;
        match (self.u16(entry + 2)?, u16::try_from(v)) {
            (3, Ok(short)) => self.set_u16(entry + 8, short),
            _ => {
                self.set_u16(entry + 2, 4)?;
                self.set_u32(entry + 8, v)
            }
        }
    }
}

/// The JPEG thumbnail referenced by IFD1 of an EXIF block.
pub fn exif_thumbnail(exif: &[u8]) -> Option<&[u8]> {
    let t = Tiff::new(exif)?;
    let ifd1 = t.u32(t.next_pos(t.ifd0()?)?)? as usize;
    if ifd1 == 0 {
        return None;
    }
    let (mut offset, mut length) = (None, None);
    for (tag, e) in t.entries(ifd1)? {
        match tag {
            0x0201 => offset = Some(t.value(e)? as usize),
            0x0202 => length = Some(t.value(e)? as usize),
            _ => {}
        }
    }
    let (offset, length) = (offset?, length?);
    exif.get(offset..offset.checked_add(length)?)
}

/// EXIF for a saved photo of `width`×`height` whose pixels are already turned upright:
/// Orientation 1, no IFD1 thumbnail (it would show the photo as it was), and
/// PixelXDimension / PixelYDimension updated. Resolution tags (the print size) are kept.
/// `None` if the block can't be parsed: writing it unpatched could turn the photo twice.
pub fn patch_exif(exif: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut t = Tiff::new(exif)?;
    let ifd0 = t.ifd0()?;
    let mut sub = None;
    for (tag, e) in t.entries(ifd0)? {
        match tag {
            0x0112 => t.set_value(e, 1)?,
            0x8769 => sub = Some(t.value(e)? as usize),
            _ => {}
        }
    }
    let next = t.next_pos(ifd0)?;
    t.set_u32(next, 0)?;
    if let Some(sub) = sub {
        for (tag, e) in t.entries(sub)? {
            match tag {
                0xA002 => t.set_value(e, width)?,
                0xA003 => t.set_value(e, height)?,
                _ => {}
            }
        }
    }
    Some(t.b)
}

/// The EXIF Orientation of a block (1 if absent).
pub fn exif_orientation(exif: &[u8]) -> Option<u16> {
    let t = Tiff::new(exif)?;
    let e = t.entries(t.ifd0()?)?.into_iter().find(|(tag, _)| *tag == 0x0112);
    Some(e.and_then(|(_, e)| t.value(e)).unwrap_or(1) as u16)
}

/// Which IFD of an EXIF block a tag is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ifd {
    /// The main image (camera make and model, software, ...).
    Main,
    /// The Exif sub-IFD (exposure, lens, date taken, ...).
    Exif,
    Gps,
}

/// A tag's value, by its TIFF type.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// ASCII, up to the first NUL, trimmed.
    Text(String),
    /// BYTE, SHORT, LONG (and UNDEFINED, as bytes).
    Uint(Vec<u32>),
    /// SLONG.
    Int(Vec<i32>),
    /// RATIONAL and SRATIONAL, as numerator / denominator (`NaN` for 0 / 0).
    Ratio(Vec<f64>),
}

impl Value {
    /// The first number, whatever the type.
    pub fn number(&self) -> Option<f64> {
        match self {
            Value::Text(_) => None,
            Value::Uint(v) => v.first().map(|n| *n as f64),
            Value::Int(v) => v.first().map(|n| *n as f64),
            Value::Ratio(v) => v.first().copied().filter(|n| n.is_finite()),
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Value::Text(t) if !t.is_empty() => Some(t),
            _ => None,
        }
    }
}

/// The tags of an EXIF block's main, Exif and GPS IFDs (not IFD1, the thumbnail's).
/// Unreadable entries are skipped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exif {
    tags: Vec<(Ifd, u16, Value)>,
}

impl Exif {
    /// `None` if the block isn't a TIFF structure.
    pub fn parse(exif: &[u8]) -> Option<Exif> {
        let t = Tiff::new(exif)?;
        let mut tags = Vec::new();
        let mut ifds = vec![(Ifd::Main, t.ifd0()?)];
        while let Some((ifd, at)) = ifds.pop() {
            for (tag, e) in t.entries(at).unwrap_or_default() {
                match (ifd, tag) {
                    (Ifd::Main, 0x8769) => ifds.extend(t.value(e).map(|o| (Ifd::Exif, o as usize))),
                    (Ifd::Main, 0x8825) => ifds.extend(t.value(e).map(|o| (Ifd::Gps, o as usize))),
                    _ => tags.extend(t.read(e).map(|v| (ifd, tag, v))),
                }
            }
        }
        Some(Exif { tags })
    }

    pub fn get(&self, ifd: Ifd, tag: u16) -> Option<&Value> {
        self.tags.iter().find(|(i, t, _)| *i == ifd && *t == tag).map(|(_, _, v)| v)
    }

    pub fn text(&self, ifd: Ifd, tag: u16) -> Option<&str> {
        self.get(ifd, tag)?.text()
    }

    pub fn number(&self, ifd: Ifd, tag: u16) -> Option<f64> {
        self.get(ifd, tag)?.number()
    }
}

impl Tiff {
    /// An entry's value, inline or at its offset. Values over 64 KiB are skipped.
    fn read(&self, entry: usize) -> Option<Value> {
        let (typ, count) = (self.u16(entry + 2)?, self.u32(entry + 4)? as usize);
        let size = match typ {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 => 4,
            5 | 10 => 8,
            _ => return None,
        };
        let len = size * count;
        if len > 65536 {
            return None;
        }
        let at = if len <= 4 { entry + 8 } else { self.u32(entry + 8)? as usize };
        let bytes = self.b.get(at..at + len)?;
        let n = |i: usize| -> Option<u32> {
            match size {
                1 => bytes.get(i).map(|b| *b as u32),
                2 => self.u16(at + 2 * i).map(u32::from),
                _ => self.u32(at + size * i),
            }
        };
        Some(match typ {
            2 => {
                let text = bytes.split(|b| *b == 0).next().unwrap_or_default();
                Value::Text(String::from_utf8_lossy(text).trim().to_string())
            }
            5 => Value::Ratio(
                (0..count)
                    .map(|i| Some(self.u32(at + 8 * i)? as f64 / self.u32(at + 8 * i + 4)? as f64))
                    .collect::<Option<_>>()?,
            ),
            10 => Value::Ratio(
                (0..count)
                    .map(|i| {
                        Some(self.u32(at + 8 * i)? as i32 as f64 / self.u32(at + 8 * i + 4)? as i32 as f64)
                    })
                    .collect::<Option<_>>()?,
            ),
            6 | 8 | 9 => Value::Int(
                (0..count)
                    .map(|i| {
                        let v = n(i)?;
                        Some(match size {
                            1 => v as u8 as i8 as i32,
                            2 => v as u16 as i16 as i32,
                            _ => v as i32,
                        })
                    })
                    .collect::<Option<_>>()?,
            ),
            _ => Value::Uint((0..count).map(n).collect::<Option<_>>()?),
        })
    }
}

/// The ISOBMFF boxes in `b[from..to]`: type, start of the box, start of its payload and
/// end, as offsets into `b`. Stops at the first box that doesn't fit.
fn bmff_boxes(b: &[u8], from: usize, to: usize) -> impl Iterator<Item = ([u8; 4], usize, usize, usize)> + '_ {
    let mut i = from;
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?) as u64;
        let kind: [u8; 4] = b.get(i + 4..i + 8)?.try_into().ok()?;
        let (size, header) = match size {
            0 => ((to - i) as u64, 8usize),
            1 => (u64::from_be_bytes(b.get(i + 8..i + 16)?.try_into().ok()?), 16),
            s => (s, 8),
        };
        let end = i.checked_add(usize::try_from(size).ok()?).filter(|&e| e <= to && e >= i + header)?;
        let found = (kind, i, i + header, end);
        i = end;
        Some(found)
    })
}

/// A HEIC from an iPhone on iOS 18 or later, with the references from its auxiliary images
/// (depth, mattes) to its HDR gain map (a `tmap` item) renamed, so readers ignore them.
/// libheif 1.17 doesn't know `tmap` items and rejects such a photo ("Non-existing depth
/// image referenced"). The photo, its thumbnail and EXIF are unchanged; the depth and
/// matte images no longer belong to it. `None` when there is nothing to rename. Same
/// length as `b`.
pub fn heif_without_gain_map_aux_refs(b: &[u8]) -> Option<Vec<u8>> {
    let be16 = |i: usize| Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?) as u32);
    let be32 = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let (_, _, meta, meta_end) = bmff_boxes(b, 0, b.len()).find(|x| &x.0 == b"meta")?;
    // Full boxes (meta, iinf, iref, infe) start with a version byte and 3 bytes of flags.
    let child = |kind: &[u8; 4]| bmff_boxes(b, meta + 4, meta_end).find(|x| &x.0 == kind);
    let (_, _, iinf, iinf_end) = child(b"iinf")?;
    let entries = iinf + if *b.get(iinf)? == 0 { 6 } else { 8 };
    let mut tmaps = Vec::new();
    for (kind, _, infe, _) in bmff_boxes(b, entries, iinf_end) {
        let version = *b.get(infe)?;
        if &kind != b"infe" || version < 2 {
            continue;
        }
        let (id, item_type) = match version {
            2 => (be16(infe + 4)?, infe + 8),
            _ => (be32(infe + 4)?, infe + 10),
        };
        if b.get(item_type..item_type + 4)? == b"tmap" {
            tmaps.push(id);
        }
    }
    if tmaps.is_empty() {
        return None;
    }
    let (_, _, iref, iref_end) = child(b"iref")?;
    let (id_len, id): (usize, &dyn Fn(usize) -> Option<u32>) =
        if *b.get(iref)? == 0 { (2, &be16) } else { (4, &be32) };
    let mut out = None;
    // Each reference: from-ID, count, to-IDs.
    for (kind, at, refs, _) in bmff_boxes(b, iref + 4, iref_end) {
        let count = be16(refs + id_len)? as usize;
        let to = (0..count).map(|n| id(refs + id_len + 2 + n * id_len)).collect::<Option<Vec<_>>>()?;
        if &kind == b"auxl" && to.iter().any(|t| tmaps.contains(t)) {
            out.get_or_insert_with(|| b.to_vec())[at + 4..at + 8].copy_from_slice(b"xuxl");
        }
    }
    out
}

/// The chunks of a WebP file (RIFF): FourCC and payload.
fn webp_chunks(b: &[u8]) -> Option<Vec<([u8; 4], &[u8])>> {
    if b.get(..4)? != b"RIFF" || b.get(8..12)? != b"WEBP" {
        return None;
    }
    let mut chunks = Vec::new();
    let mut i = 12;
    while i + 8 <= b.len() {
        let id: [u8; 4] = b[i..i + 4].try_into().ok()?;
        let len = u32::from_le_bytes(b[i + 4..i + 8].try_into().ok()?) as usize;
        chunks.push((id, b.get(i + 8..i + 8 + len)?));
        i += 8 + len + len % 2;
    }
    Some(chunks)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebpInfo {
    pub lossless: bool,
    pub animated: bool,
}

/// Lossless (`VP8L`) or lossy (`VP8 `), and animated (the `VP8X` flag). `None` if it
/// isn't a WebP.
pub fn webp_info(b: &[u8]) -> Option<WebpInfo> {
    let chunks = webp_chunks(b)?;
    let animated = chunks.iter().any(|(id, d)| id == b"VP8X" && d.first().is_some_and(|f| f & 0x02 != 0));
    let lossless = chunks.iter().any(|(id, _)| id == b"VP8L");
    Some(WebpInfo { lossless, animated })
}

/// Add an ICC profile and EXIF to an encoded still WebP (libwebp's simple encoder writes
/// neither): an extended (`VP8X`) header, `ICCP` before the image, `EXIF` after it.
pub fn webp_with_metadata(
    webp: &[u8],
    icc: Option<&[u8]>,
    exif: Option<&[u8]>,
    alpha: bool,
    (width, height): (u32, u32),
) -> Option<Vec<u8>> {
    if icc.is_none() && exif.is_none() {
        return Some(webp.to_vec());
    }
    let chunks = webp_chunks(webp)?;
    let alpha = alpha || chunks.iter().any(|(id, _)| id == b"ALPH");
    let mut flags = 0u8;
    for (on, bit) in [(icc.is_some(), 0x20), (alpha, 0x10), (exif.is_some(), 0x08)] {
        if on {
            flags |= bit;
        }
    }
    let mut vp8x = vec![flags, 0, 0, 0];
    vp8x.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
    vp8x.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
    let image = chunks.iter().filter(|(id, _)| !matches!(id, b"VP8X" | b"ICCP" | b"EXIF")).copied();
    let all: Vec<([u8; 4], &[u8])> = std::iter::once((*b"VP8X", vp8x.as_slice()))
        .chain(icc.map(|d| (*b"ICCP", d)))
        .chain(image)
        .chain(exif.map(|d| (*b"EXIF", d)))
        .collect();
    let mut body = b"WEBP".to_vec();
    for (id, data) in all {
        body.extend_from_slice(&id);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

/// The ICC profile and EXIF of a WebP.
pub fn webp_metadata(b: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let chunks = webp_chunks(b).unwrap_or_default();
    let find = |want: &[u8; 4]| chunks.iter().find(|(id, _)| id == want).map(|(_, d)| d.to_vec());
    (find(b"ICCP"), find(b"EXIF"))
}

/// The XMP packet of a WebP.
pub fn webp_xmp(b: &[u8]) -> Option<&[u8]> {
    webp_chunks(b)?.into_iter().find(|(id, _)| id == b"XMP ").map(|(_, d)| d)
}

/// The WebP with `packet` as its XMP (`XMP ` chunk, the `VP8X` flag). A simple file
/// (no `VP8X`) gets the extended header, with the size and alpha read from its
/// bitstream. The image chunks are copied as they are. `None` if it isn't a WebP.
pub fn webp_with_xmp(b: &[u8], packet: &[u8]) -> Option<Vec<u8>> {
    let mut chunks: Vec<([u8; 4], Vec<u8>)> =
        webp_chunks(b)?.into_iter().map(|(id, d)| (id, d.to_vec())).collect();
    if !chunks.iter().any(|(id, _)| id == b"VP8X") {
        let (width, height, alpha) = chunks.iter().find_map(|(id, d)| webp_bitstream_size(id, d))?;
        let mut vp8x = vec![if alpha { 0x10 } else { 0 }, 0, 0, 0];
        vp8x.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        vp8x.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        chunks.insert(0, (*b"VP8X", vp8x));
    }
    let vp8x = &mut chunks.iter_mut().find(|(id, _)| id == b"VP8X")?.1;
    *vp8x.first_mut()? |= 0x04;
    match chunks.iter().position(|(id, _)| id == b"XMP ") {
        Some(i) => chunks[i].1 = packet.to_vec(),
        None => {
            // After the image and its EXIF, before unknown chunks.
            let known = |id: &[u8; 4]| {
                matches!(id, b"VP8X" | b"ICCP" | b"ANIM" | b"ANMF" | b"ALPH" | b"VP8 " | b"VP8L" | b"EXIF")
            };
            let at = chunks.iter().rposition(|(id, _)| known(id)).map_or(chunks.len(), |i| i + 1);
            chunks.insert(at, (*b"XMP ", packet.to_vec()));
        }
    }
    let mut body = b"WEBP".to_vec();
    for (id, data) in &chunks {
        body.extend_from_slice(id);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

/// Width, height and alpha of a simple WebP's `VP8 ` or `VP8L` bitstream.
fn webp_bitstream_size(id: &[u8; 4], d: &[u8]) -> Option<(u32, u32, bool)> {
    match id {
        b"VP8 " if d.get(3..6)? == [0x9D, 0x01, 0x2A] => {
            let w = u16::from_le_bytes(d.get(6..8)?.try_into().ok()?) & 0x3FFF;
            let h = u16::from_le_bytes(d.get(8..10)?.try_into().ok()?) & 0x3FFF;
            Some((w as u32, h as u32, false))
        }
        b"VP8L" if *d.first()? == 0x2F => {
            let bits = u32::from_le_bytes(d.get(1..5)?.try_into().ok()?);
            Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1, (bits >> 28) & 1 == 1))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Little-endian EXIF: IFD0 with Orientation 6 and an Exif IFD pointer; Exif IFD with
    /// PixelX/YDimension (SHORT); IFD1 with a thumbnail.
    fn exif() -> Vec<u8> {
        let mut b = b"II*\0".to_vec();
        b.extend(8u32.to_le_bytes());
        let entry = |tag: u16, typ: u16, v: u32| {
            let mut e = tag.to_le_bytes().to_vec();
            e.extend(typ.to_le_bytes());
            e.extend(1u32.to_le_bytes());
            e.extend(v.to_le_bytes());
            e
        };
        // IFD0 at 8: 2 entries (8 + 2 + 24 + 4 = 38).
        b.extend(2u16.to_le_bytes());
        b.extend(entry(0x0112, 3, 6));
        b.extend(entry(0x8769, 4, 38));
        b.extend(64u32.to_le_bytes()); // IFD1 at 64
        // Exif IFD at 38: 2 entries (38 + 2 + 24 = 64), no next.
        b.extend(2u16.to_le_bytes());
        b.extend(entry(0xA002, 3, 320));
        b.extend(entry(0xA003, 3, 240));
        // (next pointer of the Exif IFD overlaps IFD1's count: unused)
        // IFD1 at 64: offset/length of 3 bytes at 94.
        b.extend(2u16.to_le_bytes());
        b.extend(entry(0x0201, 4, 94));
        b.extend(entry(0x0202, 4, 3));
        b.extend(0u32.to_le_bytes());
        b.extend(b"JPG");
        b
    }

    #[test]
    fn patch_exif_orientation_ifd1_dimensions() {
        let e = exif();
        assert_eq!(exif_thumbnail(&e), Some(&b"JPG"[..]));
        assert_eq!(exif_orientation(&e), Some(6));
        let p = patch_exif(&e, 70000, 50).unwrap();
        assert_eq!(exif_orientation(&p), Some(1));
        assert_eq!(exif_thumbnail(&p), None);
        let t = Tiff::new(&p).unwrap();
        let dims: Vec<_> = t.entries(38).unwrap().iter().map(|(_, e)| t.value(*e).unwrap()).collect();
        assert_eq!(dims, [70000, 50], "a width over 65535 becomes a LONG");
        assert_eq!(patch_exif(b"nonsense", 1, 1), None);
    }

    #[test]
    fn jpeg_head_reads_markers_up_to_the_frame() {
        let e = exif();
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend(&e);
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE1];
        j.extend((app1.len() as u16 + 2).to_be_bytes());
        j.extend(&app1);
        // SOF0: precision 8, height 240, width 320, 3 components.
        j.extend([0xFF, 0xC0, 0, 17, 8, 0, 240, 1, 64, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        j.extend([0xFF, 0xDA, 0, 2, 1, 2, 3]);
        let done = Head::Done(JpegHead { width: 320, height: 240, exif: Some(&e), xmp: None });
        assert_eq!(jpeg_head(&j), done);
        // Cut short: asks for exactly the bytes it needs next.
        let mut n = 0;
        while let Head::More(need) = jpeg_head(&j[..n]) {
            assert!(need > n && need <= j.len(), "{need} after {n}");
            n = need;
        }
        assert_eq!(jpeg_head(&j[..n]), done);
        assert_eq!(jpeg_head(b"\x89PNG\r\n"), Head::NotJpeg);
        assert_eq!(jpeg_head(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]), Head::NotJpeg);
    }

    #[test]
    fn ijg_quality_tables() {
        let [l, c] = ijg_tables(50);
        assert_eq!((l, c), (ANNEX_K_LUMA, ANNEX_K_CHROMA));
        let [l, _] = ijg_tables(95);
        assert_eq!(&l[..4], [2, 1, 1, 2]);
        assert!(ijg_tables(100)[1].iter().all(|v| *v == 1));
    }

    #[test]
    fn webp_metadata_round_trip() {
        // A minimal lossy WebP: RIFF header and one (fake) VP8 chunk of 3 bytes (padded).
        let mut w = b"RIFF".to_vec();
        w.extend(16u32.to_le_bytes());
        w.extend(b"WEBPVP8 ");
        w.extend(3u32.to_le_bytes());
        w.extend([1, 2, 3, 0]);
        assert_eq!(webp_info(&w), Some(WebpInfo { lossless: false, animated: false }));
        let out = webp_with_metadata(&w, Some(b"icc"), Some(b"II*\0"), false, (5, 4)).unwrap();
        let ids: Vec<_> = webp_chunks(&out).unwrap().iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, [*b"VP8X", *b"ICCP", *b"VP8 ", *b"EXIF"]);
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()) as usize, out.len() - 8);
        assert_eq!(webp_metadata(&out), (Some(b"icc".to_vec()), Some(b"II*\0".to_vec())));
        assert_eq!(out[20], 0x28, "ICC and EXIF flags");
    }
}
