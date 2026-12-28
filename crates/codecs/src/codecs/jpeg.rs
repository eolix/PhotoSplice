//! JPEG: decode via `zune-jpeg` (gray, YCbCr, CMYK, YCCK), encode via
//! `jpeg-encoder` (gray, RGB, CMYK). Metadata (APP0 JFIF density, APP1
//! EXIF/XMP, APP2 multi-segment ICC, APP13 Photoshop resources, APP14 Adobe) is
//! parsed by our own marker scanner so behaviour does not depend on decoder internals.
//!
//! **Resolution** (#1691) can be recorded four times; like Photoshop the first usable one of
//! these wins: the APP13 Photoshop ResolutionInfo, the XMP `tiff:` resolution, the EXIF IFD0
//! resolution, and last the JFIF density (a unit-0 JFIF density is only an aspect ratio and
//! never counts). Cameras record their resolution in EXIF only, and many tools write a default
//! 72 into JFIF, so JFIF can't outrank EXIF (see [`crate::resolution`]). On export the JFIF
//! density, the EXIF and the XMP resolution are all written as the image's resolution.

use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;

use crate::Format;
use crate::error::CodecError;
use crate::fidelity::Plan;
use crate::image::{ChannelLayout, DecodeWarning, Image, Metadata, SampleType};
use crate::options::{EncodeOptions, Limits};
use crate::resolution::{exif_resolution, export_exif, export_xmp, photoshop_resolution, xmp_resolution};

const F: Format = Format::Jpeg;
const EXIF_HEADER: &[u8] = b"Exif\0\0";
const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const ICC_HEADER: &[u8] = b"ICC_PROFILE\0";
const PHOTOSHOP_HEADER: &[u8] = b"Photoshop 3.0\0";

#[derive(Default, Debug)]
pub(crate) struct JpegMeta {
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
    pub xmp: Option<String>,
    pub dpi: Option<(f32, f32)>,
    /// The APP13 image resource blocks (`8BIM` ...), segments joined, without the header.
    pub photoshop: Option<Vec<u8>>,
    pub adobe_transform: Option<u8>,
    /// (width, height, components) from the first SOFn.
    pub frame: Option<(u32, u32, u8)>,
    /// Quantisation table 0 (luminance), as stored (zig-zag order).
    pub luma_quant: Option<[u16; 64]>,
}

/// Walk the marker segments up to SOS and collect metadata.
pub(crate) fn scan_metadata(b: &[u8]) -> JpegMeta {
    let mut m = JpegMeta::default();
    let mut icc_parts: Vec<(u8, u8, &[u8])> = Vec::new();
    // Photoshop splits a large resource block over consecutive APP13 segments.
    let mut photoshop: Vec<u8> = Vec::new();
    let mut jfif_dpi = None;
    let mut i = 2;
    while i + 4 <= b.len() {
        if b[i] != 0xFF {
            break;
        }
        let marker = b[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            i += 2;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if len < 2 || i + 2 + len > b.len() {
            break;
        }
        let seg = &b[i + 4..i + 2 + len];
        match marker {
            0xE0 if seg.len() >= 12 && seg.starts_with(b"JFIF\0") => {
                let unit = seg[7];
                let x = u16::from_be_bytes([seg[8], seg[9]]) as f32;
                let y = u16::from_be_bytes([seg[10], seg[11]]) as f32;
                if x > 0.0 && y > 0.0 {
                    jfif_dpi = match unit {
                        1 => Some((x, y)),
                        2 => Some((x * 2.54, y * 2.54)),
                        _ => None,
                    };
                }
            }
            0xE1 if seg.starts_with(EXIF_HEADER) && m.exif.is_none() => {
                m.exif = Some(seg[EXIF_HEADER.len()..].to_vec());
            }
            0xE1 if seg.starts_with(XMP_HEADER) && m.xmp.is_none() => {
                m.xmp = std::str::from_utf8(&seg[XMP_HEADER.len()..]).ok().map(|s| s.trim_end_matches('\0').to_owned());
            }
            0xED if seg.starts_with(PHOTOSHOP_HEADER) && photoshop.len() < 1 << 24 => {
                photoshop.extend_from_slice(&seg[PHOTOSHOP_HEADER.len()..]);
            }
            0xE2 if seg.len() >= 14 && seg.starts_with(ICC_HEADER) => {
                icc_parts.push((seg[12], seg[13], &seg[14..]));
            }
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) && seg.len() >= 6 && m.frame.is_none() => {
                let h = u16::from_be_bytes([seg[1], seg[2]]) as u32;
                let w = u16::from_be_bytes([seg[3], seg[4]]) as u32;
                m.frame = Some((w, h, seg[5]));
            }
            0xEE if seg.len() >= 12 && seg.starts_with(b"Adobe") => {
                m.adobe_transform = Some(seg[11]);
            }
            0xDB if m.luma_quant.is_none() => m.luma_quant = luma_table(seg),
            _ => {}
        }
        i += 2 + len;
    }
    m.dpi = photoshop_resolution(&photoshop)
        .or_else(|| m.xmp.as_deref().and_then(xmp_resolution))
        .or_else(|| m.exif.as_deref().and_then(exif_resolution))
        .or(jfif_dpi);
    m.photoshop = Some(photoshop).filter(|p| !p.is_empty());
    if !icc_parts.is_empty() {
        icc_parts.sort_by_key(|p| p.0);
        let total = icc_parts[0].1 as usize;
        let seqs_ok = icc_parts.len() == total && icc_parts.iter().enumerate().all(|(k, p)| p.0 as usize == k + 1 && p.1 as usize == total);
        if seqs_ok || icc_parts.len() == 1 {
            m.icc = Some(icc_parts.iter().flat_map(|p| p.2.iter().copied()).collect());
        }
    }
    m
}

/// Table 0 of a DQT segment (which may hold several tables, 8- or 16-bit).
fn luma_table(seg: &[u8]) -> Option<[u16; 64]> {
    let mut at = 0usize;
    while let Some(&pq_tq) = seg.get(at) {
        let wide = pq_tq >> 4 == 1;
        let n = if wide { 128 } else { 64 };
        let data = seg.get(at + 1..at + 1 + n)?;
        if pq_tq & 0x0F == 0 {
            let mut t = [0u16; 64];
            for (k, v) in t.iter_mut().enumerate() {
                *v = if wide { u16::from_be_bytes([*data.get(2 * k)?, *data.get(2 * k + 1)?]) } else { u16::from(*data.get(k)?) };
            }
            return Some(t);
        }
        at += 1 + n;
    }
    None
}

/// A JPEG's EXIF block (the APP1 segment's TIFF data), without decoding the image.
pub fn exif(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.get(0..2) != Some(&[0xFF, 0xD8]) {
        return None;
    }
    scan_metadata(bytes).exif
}

/// How a JPEG's data ends, seen from its marker structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataEnd {
    /// An end-of-image marker follows the scans (or the structure is too odd to tell).
    Complete,
    /// The file ends inside the image data, before the end-of-image marker.
    Truncated,
    /// The file ends before the first scan holds any data: nothing can be decoded.
    Empty,
}

/// Walks the marker segments (skipped by their length) and the entropy-coded scan data
/// (skipped up to the next marker that isn't a stuffed `FF 00`, a restart or a fill byte),
/// so an embedded thumbnail's end marker or data after the end of the image don't count.
/// Also returns how many scan-data bytes the walk crossed: the frame-size budget is measured on
/// these, not on the file length, which APP padding can inflate without adding image data.
fn data_end(b: &[u8]) -> (DataEnd, u64) {
    // Where the bytes run out: inside the image data once a scan has held some.
    let cut = |scan_data: bool, scanned: u64| (if scan_data { DataEnd::Truncated } else { DataEnd::Empty }, scanned);
    let mut i = 2; // past SOI
    let mut scan_data = false;
    let mut scanned = 0u64;
    loop {
        let Some(&byte) = b.get(i) else { return cut(scan_data, scanned) };
        if byte != 0xFF {
            // Not where a marker should be: skip to the next one, as a lenient decoder does, so
            // segments after the stray bytes (padding among them) are still recognised. Stray
            // bytes are not scan data, so they never count (junk would buy budget as padding
            // did); with no marker left, the image data ends here.
            let Some(p) = b.get(i..).and_then(|r| r.iter().position(|&v| v == 0xFF)) else { return cut(scan_data, scanned) };
            i += p;
            continue;
        }
        let Some(&code) = b.get(i + 1) else { return cut(scan_data, scanned) };
        match code {
            0xD9 => return (DataEnd::Complete, scanned),
            0xFF => i += 1,
            0x01 | 0xD0..=0xD8 => i += 2,
            _ => {
                let Some(len) = b.get(i + 2..i + 4).and_then(|s| <[u8; 2]>::try_from(s).ok()).map(u16::from_be_bytes) else {
                    return cut(scan_data, scanned);
                };
                i = i.saturating_add(2 + usize::from(len));
                if code == 0xDA {
                    let start = i;
                    loop {
                        let Some(p) = b.get(i..).and_then(|r| r.iter().position(|&v| v == 0xFF)) else {
                            // EOF inside this scan: everything from the scan start to the end of
                            // the file is scan data (inside a declared segment it may not be, so
                            // only count what remains).
                            let rest = u64::try_from(b.len().saturating_sub(start)).unwrap_or(0);
                            return cut(scan_data || b.len() > start, scanned.saturating_add(rest));
                        };
                        i += p;
                        match b.get(i + 1) {
                            Some(0x00 | 0xD0..=0xD7) => i += 2,
                            Some(0xFF) => i += 1,
                            _ => break,
                        }
                    }
                    scan_data |= i > start;
                    scanned = scanned.saturating_add(u64::try_from(i - start).unwrap_or(0));
                }
            }
        }
    }
}

fn err(e: impl std::fmt::Display) -> CodecError {
    CodecError::malformed(F, e)
}

/// Most pixels one byte of a JPEG's scan data may account for. Every 8×8 block of a frame needs
/// at least a one-bit DC code (512 pixels a byte for a flat image under ideal Huffman tables), and
/// real files, truncated or not, are far above this.
const MAX_PIXELS_PER_BYTE: u64 = 2048;

pub(crate) fn decode(bytes: &[u8], limits: &Limits) -> Result<Image, CodecError> {
    let (end, scan_bytes) = data_end(bytes);
    if end == DataEnd::Empty {
        return Err(err("the file ends before any image data"));
    }
    let meta = scan_metadata(bytes);
    if let Some((w, h, nc)) = meta.frame {
        limits.check_bytes(w, h, u64::from(nc.max(1)))?;
    }
    let options = DecoderOptions::default().set_strict_mode(false).set_max_width(65535).set_max_height(65535);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    dec.decode_headers().map_err(err)?;
    let (w, h) = dec.dimensions().ok_or_else(|| err("no dimensions"))?;
    let (w, h) = (w as u32, h as u32);
    let input = dec.input_colorspace().ok_or_else(|| err("no colorspace"))?;
    let (out_cs, layout) = match input {
        ColorSpace::Luma | ColorSpace::LumaA => (ColorSpace::Luma, ChannelLayout::Gray),
        ColorSpace::CMYK => (ColorSpace::CMYK, ChannelLayout::Cmyk),
        ColorSpace::YCCK => (ColorSpace::YCCK, ChannelLayout::Cmyk),
        _ => (ColorSpace::RGB, ChannelLayout::Rgb),
    };
    limits.check(w, h, layout, SampleType::U8)?;
    // The backend fills whatever the scan no longer describes, and allocates the whole output
    // once a scan holds a byte, so a short scan under a large frame is a gigabyte of synthesized
    // output from a few kilobytes of file, truncated or not (storytold/photocraft@07f91c6d,
    // @8f782cab). The budget is the scan data itself, not `bytes.len()`, which APP padding or
    // stray bytes can inflate without describing one more pixel.
    if u64::from(w) * u64::from(h) / MAX_PIXELS_PER_BYTE > scan_bytes {
        let what = if end == DataEnd::Truncated { "the truncated scan" } else { "the scan data" };
        return Err(err(format!("{what} is too short for the frame it declares")));
    }
    dec.set_options(dec.options().jpeg_set_out_colorspace(out_cs));
    let mut px = dec.decode().map_err(err)?;
    let expected = w as usize * h as usize * layout.channels();
    if px.len() < expected {
        return Err(err("short pixel buffer"));
    }
    px.truncate(expected);
    match input {
        // Adobe-style CMYK is stored inverted (255 = no ink).
        ColorSpace::CMYK => px.iter_mut().for_each(|v| *v = 255 - *v),
        ColorSpace::YCCK => {
            for p in px.as_chunks_mut::<4>().0 {
                let (y, cb, cr) = (p[0] as f32, p[1] as f32 - 128.0, p[2] as f32 - 128.0);
                let c = y + 1.402 * cr;
                let m = y - 0.344_136 * cb - 0.714_136 * cr;
                let yy = y + 1.772 * cb;
                p[0] = c.round().clamp(0.0, 255.0) as u8;
                p[1] = m.round().clamp(0.0, 255.0) as u8;
                p[2] = yy.round().clamp(0.0, 255.0) as u8;
                p[3] = 255 - p[3];
            }
        }
        _ => {}
    }
    let mut img = Image::from_raw(w, h, layout, SampleType::U8, px)?;
    img.icc = meta.icc;
    img.meta = Metadata { exif: meta.exif, xmp: meta.xmp, dpi: meta.dpi, photoshop_resources: meta.photoshop, ..Default::default() };
    if end == DataEnd::Truncated {
        img.warnings.push(DecodeWarning::Truncated { format: F });
    }
    Ok(img)
}

pub(crate) fn encode(src: &Image, plan: Plan, opts: &EncodeOptions) -> Result<Vec<u8>, CodecError> {
    let img = src.converted(plan.layout, plan.sample);
    let (w, h) = img.dimensions();
    let (w16, h16) = match (u16::try_from(w), u16::try_from(h)) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            return Err(CodecError::encode(F, "JPEG dimensions are limited to 65535"));
        }
    };
    let ct = match img.layout() {
        ChannelLayout::Gray => jpeg_encoder::ColorType::Luma,
        ChannelLayout::Rgb => jpeg_encoder::ColorType::Rgb,
        ChannelLayout::Cmyk => jpeg_encoder::ColorType::Cmyk,
        l => return Err(CodecError::encode(F, format!("unsupported layout {l:?}"))),
    };
    let mut out = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut out, opts.jpeg_quality.clamp(1, 100));
    // CMYK is always written 4:4:4: subsampled 4-component JPEGs are not
    // decoded consistently across implementations.
    let sampling = if opts.jpeg_chroma_subsampling && img.layout() == ChannelLayout::Rgb {
        jpeg_encoder::SamplingFactor::R_4_2_0
    } else {
        jpeg_encoder::SamplingFactor::R_4_4_4
    };
    enc.set_sampling_factor(sampling);
    if let Some(scans) = opts.jpeg_progressive_scans {
        enc.set_progressive_scans(scans.clamp(2, 64));
    }
    enc.set_optimized_huffman_tables(opts.jpeg_optimized || opts.jpeg_progressive_scans.is_some());
    let e = |e: jpeg_encoder::EncodingError| CodecError::encode(F, e);
    if opts.embed_metadata {
        if let Some((x, y)) = img.meta.dpi
            && x >= 1.0
            && y >= 1.0
        {
            enc.set_density(jpeg_encoder::Density::Inch { x: x.round().min(65535.0) as u16, y: y.round().min(65535.0) as u16 });
        }
        // Metadata too large for its one segment is left out (and reported by the fidelity
        // warnings) rather than failing the whole export.
        if let Some(seg) = img.meta.exif.as_deref().and_then(|x| exif_segment(x, img.meta.dpi)) {
            enc.add_app_segment(1, &seg).map_err(e)?;
        }
        if let Some(seg) = img.meta.xmp.as_deref().and_then(|x| xmp_segment(x, img.meta.dpi)) {
            enc.add_app_segment(1, &seg).map_err(e)?;
        }
    }
    if opts.embed_icc
        && let Some(icc) = &img.icc
    {
        enc.add_icc_profile(icc).map_err(e)?;
    }
    enc.encode(img.data(), w16, h16, ct).map_err(e)?;
    Ok(out)
}

/// The most data one APP segment holds (its 16-bit length counts its own two bytes).
const MAX_SEGMENT: usize = 65533;

/// XMP properties (local names, any namespace prefix) that only describe the layered document:
/// every document ever placed in it, the text of every type layer. A flat image doesn't need them,
/// and they alone can outgrow a segment.
const LAYERED_ONLY_XMP: [&str; 2] = ["DocumentAncestors", "TextLayers"];

/// The EXIF APP1 segment, or `None` when it doesn't fit in one segment.
pub(crate) fn exif_segment(exif: &[u8], dpi: Option<(f32, f32)>) -> Option<Vec<u8>> {
    // The pixels are written as they are shown: never let a viewer rotate them again; and the
    // resolution is the one written to JFIF, not the source's (#1691).
    let seg = [EXIF_HEADER, export_exif(exif, dpi).as_ref()].concat();
    (seg.len() <= MAX_SEGMENT).then_some(seg)
}

/// The XMP APP1 segment. When the packet doesn't fit in one segment, the layered-document
/// properties are left out; `None` when it still doesn't fit.
pub(crate) fn xmp_segment(xmp: &str, dpi: Option<(f32, f32)>) -> Option<Vec<u8>> {
    let xmp = export_xmp(xmp, dpi);
    let seg = |x: &str| [XMP_HEADER, x.as_bytes()].concat();
    if XMP_HEADER.len() + xmp.len() <= MAX_SEGMENT {
        return Some(seg(&xmp));
    }
    let trimmed = LAYERED_ONLY_XMP.iter().fold(xmp.into_owned(), |x, name| remove_element(&x, name));
    (XMP_HEADER.len() + trimmed.len() <= MAX_SEGMENT).then(|| seg(&trimmed))
}

/// `xmp` without its `<prefix:name …>…</prefix:name>` and `<prefix:name …/>` elements. Unbalanced
/// markup is kept as is.
fn remove_element(xmp: &str, name: &str) -> String {
    let local = format!(":{name}");
    let mut out = String::with_capacity(xmp.len());
    let mut rest = xmp;
    while let Some(j) = rest.find(&local) {
        let head = rest.get(..j).unwrap_or_default();
        let prefix_len = head.bytes().rev().take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')).count();
        let lt = j - prefix_len;
        let after = rest.get(j + local.len()..).unwrap_or_default();
        // An opening tag of exactly this name (not a closing tag, an attribute or a longer name).
        let opening = prefix_len > 0 && lt > 0 && rest.get(lt - 1..lt) == Some("<");
        if !opening || !after.starts_with(['>', '/', ' ', '\t', '\r', '\n']) {
            out.push_str(rest.get(..j + local.len()).unwrap_or_default());
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let end = if after.get(..gt).is_some_and(|s| s.ends_with('/')) {
            gt + 1
        } else {
            let close = format!("</{}{local}>", rest.get(lt..j).unwrap_or_default());
            let Some(c) = after.find(&close) else { break };
            c + close.len()
        };
        out.push_str(rest.get(..lt - 1).unwrap_or_default());
        rest = after.get(end..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_jpeg() -> Vec<u8> {
        let img = Image::from_raw(16, 16, ChannelLayout::Rgb, SampleType::U8, vec![128; 16 * 16 * 3]).unwrap();
        crate::encode(&img, Format::Jpeg, &EncodeOptions::default()).unwrap()
    }

    /// Four full-length COMMENT segments (~256 KiB) where APP padding would stand, right after SOI.
    fn padded(b: &[u8]) -> Vec<u8> {
        let fill = [b'p'; 65533];
        let mut padded = b[..2].to_vec();
        for _ in 0..4 {
            padded.extend_from_slice(&[0xFF, 0xFE]);
            padded.extend_from_slice(&0xFFFFu16.to_be_bytes());
            padded.extend_from_slice(&fill);
        }
        padded.extend_from_slice(&b[2..]);
        padded
    }

    /// The file with its frame patched to 20000×20000.
    fn huge_frame(b: &[u8]) -> Vec<u8> {
        let sof = b.windows(2).position(|w| w == [0xFF, 0xC0] || w == [0xFF, 0xC2]).unwrap();
        let mut huge = b.to_vec();
        huge[sof + 5..sof + 9].copy_from_slice(&[0x4E, 0x20, 0x4E, 0x20]);
        huge
    }

    fn too_short(b: &[u8]) {
        let e = crate::decode_as(Format::Jpeg, b).unwrap_err();
        assert!(e.to_string().contains("too short"), "{e}");
    }

    /// Reference's JPEG Options formats: Progressive writes a progressive frame (SOF2) in the
    /// scans asked for, Baseline Optimized a baseline one; both decode. Scan counts outside
    /// 2..=64 are held to it instead of panicking in the encoder.
    #[test]
    fn progressive_and_optimized_jpegs_encode_and_decode() {
        let img = Image::from_raw(16, 16, ChannelLayout::Rgb, SampleType::U8, (0..16 * 16 * 3).map(|i| (i * 7 % 251) as u8).collect()).unwrap();
        let has = |b: &[u8], m: u8| b.windows(2).any(|w| w == [0xFF, m]);
        for scans in [0u8, 1, 3, 5, 200] {
            let b = crate::encode(&img, Format::Jpeg, &EncodeOptions { jpeg_progressive_scans: Some(scans), ..EncodeOptions::default() }).unwrap();
            assert!(has(&b, 0xC2) && !has(&b, 0xC0), "scans {scans}: progressive frame");
            assert!(crate::decode_as(Format::Jpeg, &b).is_ok(), "scans {scans}");
        }
        let b = crate::encode(&img, Format::Jpeg, &EncodeOptions { jpeg_optimized: true, ..EncodeOptions::default() }).unwrap();
        assert!(has(&b, 0xC0) && !has(&b, 0xC2));
        assert!(crate::decode_as(Format::Jpeg, &b).is_ok());
    }

    /// A tiny truncated scan under a frame patched to 20000×20000 is refused before the backend
    /// fills 400 million pixels from it; the same file with its real size still recovers.
    #[test]
    fn a_short_truncated_scan_cannot_declare_a_huge_frame() {
        let full = flat_jpeg();
        let cut = &full[..full.len() - 4];
        assert_eq!(data_end(cut).0, DataEnd::Truncated);
        assert!(crate::decode_as(Format::Jpeg, cut).is_ok());
        too_short(&huge_frame(cut));
    }

    /// The budget counts scan data, not the file length: APP padding cannot admit an oversized
    /// truncated frame. The same padded file with its real size still decodes.
    #[test]
    fn app_padding_cannot_admit_an_oversized_truncated_frame() {
        let full = flat_jpeg();
        let padded = padded(&full[..full.len() - 4]);
        assert_eq!(data_end(&padded).0, DataEnd::Truncated);
        assert!(padded.len() > (u64::from(20_000u32) * u64::from(20_000u32) / MAX_PIXELS_PER_BYTE) as usize, "padding too small");
        assert!(crate::decode_as(Format::Jpeg, &padded).is_ok());
        too_short(&huge_frame(&padded));
    }

    /// A complete file is measured on its scan data too (storytold/photocraft@8f782cab), stray
    /// bytes are skipped rather than ending the walk (@d03c23e1), and never count as scan data
    /// (@f98983ff).
    #[test]
    fn app_padding_and_stray_bytes_cannot_admit_an_oversized_complete_frame() {
        let padded = padded(&flat_jpeg());
        let (end, scanned) = data_end(&padded);
        assert_eq!(end, DataEnd::Complete);
        assert!(scanned < 1024, "the padding isn't scan data: {scanned}");
        assert!(padded.len() as u64 > u64::from(20_000u32) * 20_000 / MAX_PIXELS_PER_BYTE, "padding too small");
        assert!(crate::decode_as(Format::Jpeg, &padded).is_ok());
        let huge = huge_frame(&padded);
        too_short(&huge);
        // A stray byte where a marker should be, before the padding: the walk skips it and still
        // recognises the padding, so an oversized frame is refused there too.
        let mut odd = huge.clone();
        odd.insert(2, 0x00);
        let (end, scanned) = data_end(&odd);
        assert_eq!(end, DataEnd::Complete);
        assert!(scanned < 1024, "the padding after a stray byte isn't scan data: {scanned}");
        too_short(&odd);
        // 256 KiB of junk where a marker should be (the decoder skips it), then the oversized
        // frame's segments, is refused. (Bytes after a scan starts are entropy-coded data, any
        // value, and count as such.)
        let mut junk = huge[..2].to_vec();
        junk.extend(std::iter::repeat_n(0x00u8, 4 * 65536));
        junk.extend_from_slice(&huge[2..]);
        let (end, scanned) = data_end(&junk);
        assert_eq!(end, DataEnd::Complete);
        assert!(scanned < 1024, "junk isn't scan data: {scanned}");
        too_short(&junk);
        // Junk with no marker after it: no image data at all.
        let mut tail = vec![0xFF, 0xD8];
        tail.extend(std::iter::repeat_n(0x00u8, 4096));
        assert_eq!(data_end(&tail), (DataEnd::Empty, 0));
        // A stray byte in a real-size file still decodes.
        let mut stray = flat_jpeg();
        stray.insert(2, 0x00);
        assert!(crate::decode_as(Format::Jpeg, &stray).is_ok());
    }
}
