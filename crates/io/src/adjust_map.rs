//! Mapping between PSD adjustment-layer blocks and [`Adjustment`].
//!
//! Binary layouts follow the Adobe spec ("Adjustment layer" section). The
//! mapped subset keeps the master/composite parameters; other channels of
//! Levels/Curves/Hue-Sat are written back with defaults.
//!
//! Every [`Adjustment`] kind is written (`vibA`, `blnc`, `blwh`, `phfl` and `mixr` included);
//! a Color Lookup without a table is written as an identity cube and a Gradient Map with fewer
//! than two stops as the equivalent two-stop gradient, so nothing is dropped on save. Blocks
//! that cannot be read (noise gradients, profile lookups, CMYK channel mixers, unknown versions)
//! stay [`Adjustment::Unsupported`] and are written back verbatim.

use photosplice_doc::adjust::{CURVE_MAP_LEN, CurvePoint, HueRange, LevelsChannel, ToneSpace, curve_map, curve_map_outputs};
use photosplice_doc::{Adjustment, GradientColorStop, GradientForm, GradientNoise, GradientOpacityStop, GradientSource, GradientStopKind, NoiseModel};
use photosplice_psd::descriptor::{Descriptor, Value, VersionedDescriptor};

/// All PSD adjustment keys recognized as adjustment layers.
pub const ADJUSTMENT_KEYS: [&[u8; 4]; 16] =
    [b"levl", b"curv", b"hue2", b"brit", b"nvrt", b"thrs", b"post", b"expA", b"vibA", b"blnc", b"mixr", b"grdm", b"phfl", b"selc", b"blwh", b"clrL"];

fn be16(d: &[u8], at: usize) -> Option<u16> {
    d.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]))
}
fn bei16(d: &[u8], at: usize) -> Option<i16> {
    be16(d, at).map(|v| v as i16)
}
fn bef32(d: &[u8], at: usize) -> Option<f32> {
    d.get(at..at + 4).map(|b| f32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn unsupported(key: &[u8; 4], data: &[u8]) -> Adjustment {
    Adjustment::Unsupported { psd_key: String::from_utf8_lossy(key).into_owned(), raw: data.to_vec() }
}

fn levels_rec(d: &[u8], at: usize) -> Option<LevelsChannel> {
    Some(LevelsChannel {
        in_black: f32::from(be16(d, at)?) / 255.0,
        in_white: f32::from(be16(d, at + 2)?) / 255.0,
        out_black: f32::from(be16(d, at + 4)?) / 255.0,
        out_white: f32::from(be16(d, at + 6)?) / 255.0,
        gamma: f32::from(be16(d, at + 8)?) / 100.0,
    })
}

fn parse_curves(d: &[u8]) -> Option<Adjustment> {
    // map flag(1) version(2) bitmap(4). A map (Photoshop's pencil-drawn curves) stores 256 output
    // bytes per channel instead of a point list (psd-tools reads the flag as `is_map`).
    let pencil = *d.first()? != 0;
    let version = be16(d, 1)?;
    if version != 1 && version != 4 {
        return None;
    }
    let bits = u32::from_be_bytes(d.get(3..7)?.try_into().ok()?);
    let mut at = 7;
    let line = || vec![CurvePoint { input: 0.0, output: 0.0 }, CurvePoint { input: 1.0, output: 1.0 }];
    let mut curves: Vec<Vec<CurvePoint>> = vec![line(), line(), line(), line(), line()];
    for bit in 0..32usize {
        if bits & (1 << bit) == 0 {
            continue;
        }
        if pencil {
            let map = d.get(at..at + CURVE_MAP_LEN)?;
            at += CURVE_MAP_LEN;
            if let Some(slot) = curves.get_mut(bit) {
                *slot = curve_map(&map.iter().map(|&b| f32::from(b) / 255.0).collect::<Vec<_>>());
            }
            continue;
        }
        let n = usize::from(be16(d, at)?);
        at += 2;
        let mut pts = Vec::with_capacity(n.min(64));
        for _ in 0..n {
            let out = be16(d, at)?;
            let inp = be16(d, at + 2)?;
            at += 4;
            pts.push(CurvePoint { input: f32::from(inp) / 255.0, output: f32::from(out) / 255.0 });
        }
        if let Some(slot) = curves.get_mut(bit) {
            *slot = pts;
        }
    }
    let mut it = curves.into_iter();
    let master = it.next()?;
    let (r, g, b, k) = (it.next()?, it.next()?, it.next()?, it.next()?);
    Some(Adjustment::Curves { master, per_channel: [r, g, b], space: ToneSpace::Rgb, black: k, pencil })
}

fn desc_num(d: &Descriptor, key: &str) -> Option<f32> {
    match d.get(key)? {
        Value::Integer(v) => Some(*v as f32),
        Value::Double(v) => Some(*v as f32),
        Value::UnitFloat { value, .. } => Some(*value as f32),
        _ => None,
    }
}

fn desc_bool(d: &Descriptor, key: &str) -> Option<bool> {
    match d.get(key)? {
        Value::Boolean(b) => Some(*b),
        _ => None,
    }
}

/// Channel interpretation of per-channel Levels/Curves records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channels {
    /// Records 1..=3 are R, G, B.
    Rgb,
    /// Record 1 is the gray channel (applied to all three display channels).
    Gray,
    /// Records 1..=4 are cyan, magenta, yellow, black ([`ToneSpace::Cmyk`]).
    Cmyk,
    /// Records 1..=3 are lightness, a, b ([`ToneSpace::Lab`]).
    Lab,
    /// Channel records do not map to display channels (multichannel, indexed…); ignored.
    Other,
}

/// The menu name of the adjustment a PSD key holds (for messages).
pub fn label(key: &[u8; 4]) -> &'static str {
    match key {
        b"levl" => "Levels",
        b"curv" => "Curves",
        b"hue2" => "Hue/Saturation",
        b"brit" => "Brightness/Contrast",
        b"nvrt" => "Invert",
        b"thrs" => "Threshold",
        b"post" => "Posterize",
        b"expA" => "Exposure",
        b"vibA" => "Vibrance",
        b"blnc" => "Color Balance",
        b"mixr" => "Channel Mixer",
        b"grdm" => "Gradient Map",
        b"phfl" => "Photo Filter",
        b"selc" => "Selective Color",
        b"blwh" => "Black & White",
        b"clrL" => "Color Lookup",
        _ => "adjustment",
    }
}

/// Keys of a Brightness/Contrast `CgEd` descriptor: the ones [`write`] emits plus Reference's
/// preset bookkeeping.
const BRIT_CGED_KEYS: [&str; 9] = ["Vrsn", "Brgh", "Cntr", "means", "Lab ", "useLegacy", "Auto", "presetKind", "presetFileName"];

/// Whether a `brit` layer's `CgEd` descriptor holds settings Brightness/Contrast has no place
/// for. Reference 2026's Light adjustment (Exposure, Contrast, Highlights, Shadows, Whites,
/// Blacks) is stored under the `brit` key; read as Brightness/Contrast it kept only Contrast and
/// lost the rest without a word, so such a layer stays [`Adjustment::Unsupported`].
pub fn is_extended_brit(cged: Option<&[u8]>) -> bool {
    cged.and_then(|c| VersionedDescriptor::parse_prefix(c).ok())
        .is_some_and(|(v, _)| v.descriptor.items.iter().any(|(k, _)| !BRIT_CGED_KEYS.iter().any(|n| k.is(n))))
}

/// Why [`parse`] keeps a block as [`Adjustment::Unsupported`], when there is more to say than
/// "it could not be read" (so far: Color Lookup).
pub fn unreadable_reason(key: &[u8; 4], data: &[u8]) -> Option<String> {
    match key {
        b"clrL" => read_lookup(data).err(),
        _ => None,
    }
}

/// Parses an adjustment block. `cged` is the optional `CgEd` block data
/// (modern brightness/contrast parameters). Levels/Curves store the
/// composite record first, then one per document channel (see [`Channels`]).
pub fn parse(key: &[u8; 4], data: &[u8], cged: Option<&[u8]>, channels: Channels) -> Adjustment {
    // A CMYK Channel Mixer (any record using the fourth, black, source) has no RGB meaning in a
    // multichannel document: keep it raw there. A CMYK document reads its four records
    // (`cmyk_mixer`). Mixers written by `write` leave that source at 0 and map in every mode.
    if key == b"mixr" && channels == Channels::Other && (0..).map_while(|r| bei16(data, 4 + r * 10 + 6)).any(|k| k != 0) {
        return unsupported(key, data);
    }
    let mut a = parse_any(key, data, cged);
    match (&mut a, channels) {
        (Adjustment::Levels { space, black, .. }, Channels::Cmyk) | (Adjustment::Levels { space, black, .. }, Channels::Lab) => {
            *space = if channels == Channels::Cmyk { ToneSpace::Cmyk } else { ToneSpace::Lab };
            if channels == Channels::Lab {
                *black = LevelsChannel::default();
            }
        }
        (Adjustment::Curves { space, black, .. }, Channels::Cmyk) => {
            *space = ToneSpace::Cmyk;
            if photosplice_doc::adjust::is_identity_curve(black) {
                black.clear();
            }
        }
        (Adjustment::Curves { space, black, .. }, Channels::Lab) => {
            *space = ToneSpace::Lab;
            black.clear();
        }
        // Records an RGB-style matrix stands for read back as that matrix alone.
        (Adjustment::ChannelMixer { monochrome: false, cmyk, matrix }, Channels::Cmyk) => {
            *cmyk = cmyk_mixer(data).filter(|m| *m != photosplice_doc::adjust::cmyk_mixer_records(matrix));
        }
        (Adjustment::Levels { black, .. }, _) => *black = LevelsChannel::default(),
        (Adjustment::Curves { black, .. }, _) => black.clear(),
        _ => {}
    }
    match (&mut a, channels) {
        (_, Channels::Rgb | Channels::Cmyk | Channels::Lab) => {}
        (Adjustment::Levels { per_channel, .. }, Channels::Gray) => {
            let g = per_channel[0].clone();
            *per_channel = [g.clone(), g.clone(), g];
        }
        (Adjustment::Curves { per_channel, .. }, Channels::Gray) => {
            let g = per_channel[0].clone();
            *per_channel = [g.clone(), g.clone(), g];
        }
        (Adjustment::Levels { per_channel, .. }, Channels::Other) => *per_channel = Default::default(),
        (Adjustment::Curves { per_channel, .. }, Channels::Other) => {
            let line = || vec![CurvePoint { input: 0.0, output: 0.0 }, CurvePoint { input: 1.0, output: 1.0 }];
            *per_channel = [line(), line(), line()];
        }
        _ => {}
    }
    a
}

fn parse_any(key: &[u8; 4], data: &[u8], cged: Option<&[u8]>) -> Adjustment {
    let parsed = match key {
        b"nvrt" => Some(Adjustment::Invert),
        b"thrs" => be16(data, 0).map(|v| Adjustment::Threshold { level: f32::from(v) / 255.0 }),
        b"post" => be16(data, 0).map(|v| Adjustment::Posterize { levels: u32::from(v) }),
        // Kept raw (with its `CgEd`, which the PSD writer keeps while the layer is unchanged).
        b"brit" if is_extended_brit(cged) => None,
        b"brit" => {
            let modern = cged.and_then(|c| VersionedDescriptor::parse_prefix(c).ok()).and_then(|(v, _)| {
                let d = v.descriptor;
                Some(Adjustment::BrightnessContrast {
                    brightness: desc_num(&d, "Brgh")?,
                    contrast: desc_num(&d, "Cntr")?,
                    legacy: desc_bool(&d, "useLegacy").unwrap_or(false),
                })
            });
            modern
                .or_else(|| Some(Adjustment::BrightnessContrast { brightness: f32::from(bei16(data, 0)?), contrast: f32::from(bei16(data, 2)?), legacy: true }))
        }
        b"hue2" => (|| {
            let colorize = *data.get(2)? != 0;
            let base = if colorize { 4 } else { 10 };
            // Six ranges from byte 16: four range values (degrees) then hue, saturation, lightness.
            let mut ranges = HueRange::defaults();
            for (i, r) in ranges.iter_mut().enumerate() {
                let at = 16 + i * 14;
                let v = |k: usize| bei16(data, at + 2 * k).map(f32::from);
                if let (Some(a), Some(b), Some(c), Some(d), Some(h), Some(s), Some(l)) = (v(0), v(1), v(2), v(3), v(4), v(5), v(6)) {
                    *r = HueRange { hue: h, saturation: s, lightness: l, bounds: HueRange::canonical_bounds([a, b, c, d]) };
                }
            }
            let hue = f32::from(bei16(data, base)?);
            Some(Adjustment::HueSaturation {
                // Reference stores the colorize hue signed (200 as -160); the model keeps 0..360.
                hue: if colorize { hue.rem_euclid(360.0) } else { hue },
                saturation: f32::from(bei16(data, base + 2)?),
                lightness: f32::from(bei16(data, base + 4)?),
                colorize,
                ranges,
            })
        })(),
        b"expA" => (|| Some(Adjustment::Exposure { exposure: bef32(data, 2)?, offset: bef32(data, 6)?, gamma: bef32(data, 10)? }))(),
        b"levl" => (|| {
            let m = levels_rec(data, 2)?;
            let r = levels_rec(data, 12)?;
            let g = levels_rec(data, 22)?;
            let b = levels_rec(data, 32)?;
            let k = levels_rec(data, 42).unwrap_or_default();
            Some(Adjustment::Levels { master: m, per_channel: [r, g, b], space: ToneSpace::Rgb, black: k })
        })(),
        b"curv" => parse_curves(data),
        b"selc" => parse_selective(data),
        b"clrL" => parse_lookup(data),
        b"grdm" => parse_gradient_map(data),
        b"vibA" => parse_vibrance(data),
        b"blnc" => parse_color_balance(data),
        b"blwh" => parse_black_white(data),
        b"phfl" => parse_photo_filter(data),
        b"mixr" => parse_channel_mixer(data),
        _ => None,
    };
    parsed.unwrap_or_else(|| unsupported(key, data))
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// `grdm` (Adobe spec, "Gradient settings"): version (1, or 3 with an interpolation method
/// key), reverse, dither, [method], name, colour stops (location /4096, midpoint %, colour
/// space + four u16 components, 2 bytes), transparency stops, then smoothness (/4096) among
/// noise-gradient fields. Smoothness, midpoints and the method are baked into dense stops like
/// gradient fills; noise gradients are generated (an approximation). Book colours stay
/// unsupported.
fn parse_gradient_map(d: &[u8]) -> Option<Adjustment> {
    let version = be16(d, 0)?;
    let reverse = *d.get(2)? != 0;
    let dither = d.get(3).is_some_and(|b| *b != 0);
    let (method, mut at) = match version {
        1 => (None, 4),
        3 => (Some(d.get(4..8)?), 8),
        _ => return None,
    };
    // The gradient's name (UTF-16 units); checked, as `len * 2` overflows a 32-bit `usize`.
    let name_units = be32(d, at)? as usize;
    let name_at = at + 4;
    at = name_units.checked_mul(2)?.checked_add(at + 4)?;
    let name: Vec<u16> = (0..name_units).map_while(|k| be16(d, name_at + 2 * k)).take_while(|u| *u != 0).collect();
    let mut source = GradientSource {
        name: String::from_utf16_lossy(&name),
        method: crate::gradient_source::method_from_code(method),
        form: GradientForm::Solid,
        ..GradientSource::default()
    };
    let n = usize::from(be16(d, at)?);
    at += 2;
    let mut stops = Vec::with_capacity(n);
    let mut mids = Vec::with_capacity(n);
    for _ in 0..n {
        let raw_loc = be32(d, at)? as f32 / 4096.0;
        let loc = raw_loc.clamp(0.0, 1.0);
        let mid = be32(d, at + 4)? as f32 / 100.0;
        let raw = [be16(d, at + 10)?, be16(d, at + 12)?, be16(d, at + 14)?, be16(d, at + 16)?];
        let n = |k: usize| f32::from(raw[k]) / 65535.0;
        // A colour structure in its own space: RGB, HSB, CMYK, Lab or Gray (Photoshop writes the
        // document's space in CMYK and Lab files; Photoshop corpus cmyk8/gradient-map.psd).
        let color = match be16(d, at + 8)? {
            1 => {
                let [r, g, b] = crate::blocks::hsb_to_rgb(n(0) * 360.0, n(1), n(2));
                photosplice_color::Color::rgb(r, g, b)
            }
            space @ (0 | 2 | 7 | 8) => crate::channel_map::decode_color(space, raw),
            _ => return None,
        };
        source.colors.push(GradientColorStop { location: raw_loc, midpoint: mid, color, kind: GradientStopKind::User });
        stops.push((loc, color));
        mids.push(mid);
        at += 20;
    }
    let nt = usize::from(be16(d, at)?);
    for k in 0..nt {
        let o = at + 2 + k * 10;
        let (Some(location), Some(midpoint), Some(opacity)) = (be32(d, o), be32(d, o + 4), be16(d, o + 8)) else { break };
        source.opacity.push(GradientOpacityStop { location: location as f32 / 4096.0, midpoint: midpoint as f32 / 100.0, opacity: f32::from(opacity) / 255.0 });
    }
    at += 2 + nt * 10 + 2; // transparency stops, expansion count
    // Then smoothness, a length (32), the form (1 = noise) and the noise settings (which a solid
    // gradient carries too: the dialog's last ones).
    source.smoothness = f32::from(be16(d, at).unwrap_or(0)) / 4096.0;
    source.noise = gradient_map_noise(d, at + 6);
    if be16(d, at + 4) == Some(1) {
        source.form = GradientForm::Noise;
        return parse_noise_gradient_map(d, at + 6, reverse, dither, source);
    }
    if stops.len() < 2 {
        return None;
    }
    let smooth = f32::from(be16(d, at)?) / 4096.0;
    // Midpoint k applies to the segment after stop k (in location order).
    let mut order: Vec<usize> = (0..stops.len()).collect();
    order.sort_by(|a, b| stops[*a].0.total_cmp(&stops[*b].0));
    let mids: Vec<f32> = order.iter().skip(1).map(|i| mids[*i]).collect();
    let method = crate::gradient_bake::Method::from_code(method);
    // CMYK stops (CMYK documents) also kept as inks, interpolated in inks.
    let ink_stops = crate::gradient_bake::bake_inks(&stops, &mids, smooth, method).unwrap_or_default();
    let baked = crate::gradient_bake::bake(stops, &mids, smooth, method);
    let mut stops: Vec<(f32, [f32; 3])> = baked.iter().map(|(t, c)| (*t, c.to_rgb())).collect();
    stops.sort_by(|a, b| a.0.total_cmp(&b.0));
    Some(Adjustment::GradientMap { stops, reverse, dither, ink_stops, source: Some(Box::new(source)) })
}

/// The noise settings of a `grdm` block at `at` (see [`parse_noise_gradient_map`]), as stored.
fn gradient_map_noise(d: &[u8], at: usize) -> Option<GradientNoise> {
    let bound = |k: usize| be16(d, k).map(|v| f64::from(v) / 32768.0 * 100.0);
    Some(GradientNoise {
        seed: be32(d, at)?,
        transparency: be16(d, at + 4)? != 0,
        restrict: be16(d, at + 6)? != 0,
        roughness: be32(d, at + 8)? as f32 / 4096.0,
        model: match be16(d, at + 12)? {
            4 => NoiseModel::Hsb,
            5 => NoiseModel::Lab,
            _ => NoiseModel::Rgb,
        },
        min: [bound(at + 14)?, bound(at + 16)?, bound(at + 18)?, bound(at + 20)?],
        max: [bound(at + 22)?, bound(at + 24)?, bound(at + 26)?, bound(at + 28)?],
    })
}

/// A noise gradient map's settings at `at` (Adobe spec: seed, add-transparency and
/// restrict-colours flags, roughness /4096, colour model, four minimums and four maximums on a
/// 0..32768 scale), generated as dense stops (`noise_gradient`). Colour model 4 is HSB
/// (Photoshop-verified 2026-10-13), 3 RGB; 5 is taken as Lab (next in the sequence, unverified).
fn parse_noise_gradient_map(d: &[u8], at: usize, reverse: bool, dither: bool, source: GradientSource) -> Option<Adjustment> {
    let flag = |k: usize| be16(d, k).map(|v| v != 0);
    let bound = |k: usize| be16(d, k).map(|v| (f32::from(v) / 32768.0).clamp(0.0, 1.0));
    let noise = crate::noise_gradient::Noise {
        seed: be32(d, at)?,
        transparency: flag(at + 4)?,
        restrict: flag(at + 6)?,
        roughness: (be32(d, at + 8)? as f32 / 4096.0).clamp(0.0, 1.0),
        model: match be16(d, at + 12)? {
            4 => crate::noise_gradient::Model::Hsb,
            5 => crate::noise_gradient::Model::Lab,
            _ => crate::noise_gradient::Model::Rgb,
        },
        min: [bound(at + 14)?, bound(at + 16)?, bound(at + 18)?, bound(at + 20)?],
        max: [bound(at + 22)?, bound(at + 24)?, bound(at + 26)?, bound(at + 28)?],
    };
    let (stops, _) = noise.stops();
    let stops = stops.into_iter().map(|(t, c)| (t, c.to_rgb())).collect();
    Some(Adjustment::GradientMap { stops, reverse, dither, ink_stops: Vec::new(), source: Some(Box::new(source)) })
}

/// `grdm` for a Gradient Map's definition (version 3 when it names a method, else 1), laid out
/// as Reference writes it: its stops in their own colour spaces, midpoints, opacity stops,
/// smoothness and noise settings.
fn write_gradient_map_source(src: &GradientSource, reverse: bool, dither: bool) -> Vec<u8> {
    let u32_of = |v: f32, scale: f32| if v.is_finite() { (v * scale).round().clamp(0.0, u32::MAX as f32) as u32 } else { 0 };
    let u16_of = |v: f32, scale: f32| if v.is_finite() { (v * scale).round().clamp(0.0, 65535.0) as u16 } else { 0 };
    let mut v = Vec::new();
    match src.method {
        Some(m) => {
            put16(&mut v, 3);
            v.push(u8::from(reverse));
            v.push(u8::from(dither));
            v.extend_from_slice(crate::gradient_source::method_code(m).as_bytes());
        }
        None => {
            put16(&mut v, 1);
            v.push(u8::from(reverse));
            v.push(u8::from(dither));
        }
    }
    let name: Vec<u16> = src.name.encode_utf16().take(usize::from(u16::MAX)).chain(std::iter::once(0)).collect();
    v.extend_from_slice(&(name.len() as u32).to_be_bytes());
    for u in name {
        put16(&mut v, u);
    }
    let colors = src.colors.get(..src.colors.len().min(usize::from(u16::MAX))).unwrap_or_default();
    put16(&mut v, colors.len() as u16);
    for s in colors {
        v.extend_from_slice(&u32_of(s.location, 4096.0).to_be_bytes());
        v.extend_from_slice(&u32_of(s.midpoint, 100.0).to_be_bytes());
        let (space, c) = crate::channel_map::encode_color(&s.color);
        put16(&mut v, space);
        for x in c {
            put16(&mut v, x);
        }
        put16(&mut v, 0);
    }
    let opacity = src.opacity.get(..src.opacity.len().min(usize::from(u16::MAX))).unwrap_or_default();
    put16(&mut v, opacity.len() as u16);
    for s in opacity {
        v.extend_from_slice(&u32_of(s.location, 4096.0).to_be_bytes());
        v.extend_from_slice(&u32_of(s.midpoint, 100.0).to_be_bytes());
        put16(&mut v, u16_of(s.opacity, 255.0));
    }
    put16(&mut v, 2); // expansion count
    put16(&mut v, u16_of(src.smoothness, 4096.0));
    put16(&mut v, 32); // length
    put16(&mut v, u16::from(src.form == GradientForm::Noise));
    let noise = src.noise.clone().unwrap_or(GradientNoise {
        seed: 0,
        roughness: 0.5,
        model: NoiseModel::Rgb,
        restrict: false,
        transparency: false,
        min: [0.0; 4],
        max: [100.0; 4],
    });
    v.extend_from_slice(&noise.seed.to_be_bytes());
    put16(&mut v, u16::from(noise.transparency));
    put16(&mut v, u16::from(noise.restrict));
    v.extend_from_slice(&u32_of(noise.roughness, 4096.0).to_be_bytes());
    put16(
        &mut v,
        match noise.model {
            NoiseModel::Rgb => 3,
            NoiseModel::Hsb => 4,
            NoiseModel::Lab => 5,
        },
    );
    for x in noise.min.iter().chain(&noise.max) {
        put16(&mut v, if x.is_finite() { (x / 100.0 * 32768.0).round().clamp(0.0, 65535.0) as u16 } else { 0 });
    }
    v.extend_from_slice(&0u32.to_be_bytes());
    v
}

/// The `grdm` block of a Gradient Map's definition ([`write_gradient_map_source`]) when reading
/// it back gives the map's stops (they weren't edited); `None` otherwise or without one.
fn gradient_map_from_source(adj: &Adjustment) -> Option<Vec<u8>> {
    let Adjustment::GradientMap { stops, reverse, dither, ink_stops, source: Some(src) } = adj else { return None };
    let data = write_gradient_map_source(src, *reverse, *dither);
    let Some(Adjustment::GradientMap { stops: s, ink_stops: k, .. }) = parse_gradient_map(&data) else { return None };
    let same = crate::gradient_source::same_stops(&s, stops, |a, b| crate::gradient_source::same_values(&[*a], &[*b]))
        && crate::gradient_source::same_stops(&k, ink_stops, |a, b| crate::gradient_source::same_values(&[*a], &[*b]));
    same.then_some(data)
}

/// `grdm` version 1 with CMYK stops (colour space 2, stored inverted: 65535 = no ink).
fn write_gradient_map_inks(stops: &[(f32, [f32; 4])], reverse: bool, dither: bool) -> Vec<u8> {
    let rgb: Vec<(f32, [f32; 3])> = stops.iter().map(|(t, _)| (*t, [0.0; 3])).collect();
    let mut v = write_gradient_map(&rgb, reverse, dither);
    // Same layout as the RGB writer: patch each stop's colour structure.
    let name_len = be32(&v, 4).unwrap_or(0) as usize;
    let mut at = 4 + 4 + name_len * 2 + 2;
    for (_, inks) in stops.iter().take(usize::from(u16::MAX)) {
        if let Some(rec) = v.get_mut(at + 8..at + 18) {
            rec[..2].copy_from_slice(&2u16.to_be_bytes());
            for (k, ink) in inks.iter().enumerate() {
                let x = ((1.0 - ink.clamp(0.0, 1.0)) * 65535.0).round() as u16;
                rec[2 + 2 * k..4 + 2 * k].copy_from_slice(&x.to_be_bytes());
            }
        }
        at += 20;
    }
    v
}

/// Rewrites the RGB colour structures of a version 1 `grdm` block as written by
/// [`write_gradient_map`] in a Grayscale (space 8, 10000 = black) or Lab (space 7, hundredths)
/// document's space.
fn patch_gradient_map_colors(v: &mut [u8], channels: Channels) {
    let name_len = be32(v, 4).unwrap_or(0) as usize;
    let count_at = 8 + name_len * 2;
    let n = usize::from(be16(v, count_at).unwrap_or(0));
    let mut at = count_at + 2;
    for _ in 0..n {
        let Some(rec) = v.get_mut(at + 8..at + 18) else { break };
        let rgb = [0, 1, 2].map(|k| f32::from(u16::from_be_bytes([rec[2 + 2 * k], rec[3 + 2 * k]])) / 65535.0);
        let (space, c): (u16, [u16; 4]) = match channels {
            Channels::Gray => (8, [((1.0 - photosplice_color::convert::rgb_to_gray(rgb)) * 10000.0).round().clamp(0.0, 10000.0) as u16, 0, 0, 0]),
            _ => {
                let lab = photosplice_color::convert::srgb_to_lab(rgb);
                let ab = |x: f32| (x * 100.0).round().clamp(-12800.0, 12700.0) as i16 as u16;
                (7, [(lab[0] * 100.0).round().clamp(0.0, 10000.0) as u16, ab(lab[1]), ab(lab[2]), 0])
            }
        };
        rec[..2].copy_from_slice(&space.to_be_bytes());
        for (k, x) in c.iter().enumerate() {
            rec[2 + 2 * k..4 + 2 * k].copy_from_slice(&x.to_be_bytes());
        }
        at += 20;
    }
}

/// Points an imported `grdm` block at `target` when only Reverse and/or Dither differ (the
/// stops parse unchanged): patches those two bytes and returns `true`, so the file's own stops
/// (in whatever colour space it stored them), smoothness and method survive the save. `false`
/// leaves `data` untouched.
pub(crate) fn retarget_gradient_map(data: &mut [u8], target: &Adjustment, channels: Channels) -> bool {
    let Adjustment::GradientMap { stops, reverse, dither, ink_stops, .. } = target else { return false };
    // An older build's unaligned block is regenerated, not patched.
    if is_unpadded_legacy_gradient_map(data) {
        return false;
    }
    // CMYK ink stops (a CMYK document's map) must be unchanged too: they are what is written.
    let same_stops = matches!(parse(b"grdm", data, None, channels), Adjustment::GradientMap { stops: s, ink_stops: k, .. } if s == *stops && k == *ink_stops);
    match (same_stops, data.get_mut(2..4)) {
        (true, Some(flags)) => {
            flags[0] = u8::from(*reverse);
            flags[1] = u8::from(*dither);
            true
        }
        _ => false,
    }
}

/// `true` for a `grdm` block exactly as older PhotoSplice builds wrote it: [`write_gradient_map`]'s
/// layout ending in two zero bytes after the colour limits instead of four, which makes Reference
/// refuse the file. Matched on the fixed name and tail, so blocks written in any document space
/// are found; Reference's own blocks (and other writers'), whatever their length, are not.
pub(crate) fn is_unpadded_legacy_gradient_map(data: &[u8]) -> bool {
    if data.len().is_multiple_of(4) || be16(data, 0) != Some(1) {
        return false;
    }
    // The fixed head ("Custom" and its NUL, 7 UTF-16 units), the stops, then the fixed tail.
    let empty = write_gradient_map(&[], false, false);
    let head = 4 + 4 + 7 * 2;
    let (Some(name), Some(tail)) = (empty.get(4..head), empty.get(head + 2..empty.len().saturating_sub(2))) else { return false };
    let Some(n) = be16(data, head) else { return false };
    let tail_at = head + 2 + usize::from(n) * 20;
    data.get(4..head) == Some(name) && data.get(tail_at..) == Some(tail)
}

/// `grdm` version 1 for [`Adjustment::GradientMap`] (Classic interpolation, Smoothness 0, so
/// the stops are reproduced exactly).
fn write_gradient_map(stops: &[(f32, [f32; 3])], reverse: bool, dither: bool) -> Vec<u8> {
    let mut v = Vec::new();
    put16(&mut v, 1);
    v.push(u8::from(reverse));
    v.push(u8::from(dither));
    let name: Vec<u16> = "Custom".encode_utf16().chain(std::iter::once(0)).collect();
    v.extend_from_slice(&(name.len() as u32).to_be_bytes());
    for u in name {
        put16(&mut v, u);
    }
    put16(&mut v, stops.len().min(usize::from(u16::MAX)) as u16);
    for (t, c) in stops.iter().take(usize::from(u16::MAX)) {
        v.extend_from_slice(&((t.clamp(0.0, 1.0) * 4096.0).round() as u32).to_be_bytes());
        v.extend_from_slice(&50u32.to_be_bytes());
        put16(&mut v, 0);
        for x in c {
            put16(&mut v, (x.clamp(0.0, 1.0) * 65535.0).round() as u16);
        }
        put16(&mut v, 0); // fourth component
        put16(&mut v, 0);
    }
    put16(&mut v, 2);
    for t in [0u32, 4096] {
        v.extend_from_slice(&t.to_be_bytes());
        v.extend_from_slice(&50u32.to_be_bytes());
        put16(&mut v, 255);
    }
    put16(&mut v, 2); // expansion count
    put16(&mut v, 0); // smoothness
    put16(&mut v, 32); // length
    put16(&mut v, 0); // mode
    v.extend_from_slice(&0u32.to_be_bytes()); // random seed
    put16(&mut v, 0); // showing transparency
    put16(&mut v, 0); // using vector colour
    v.extend_from_slice(&2048u32.to_be_bytes()); // roughness
    put16(&mut v, 3); // colour model
    for x in [0u16, 0, 0, 0, 0x8000, 0x8000, 0x8000, 0x8000] {
        put16(&mut v, x);
    }
    // Four bytes after the colour limits, as Reference writes them (its own version 1 and 3
    // blocks end in four zero bytes): with two, Reference refuses the whole file ("the open
    // options are incorrect"; round-trip kit 1, every Gradient Map PhotoSplice wrote).
    v.extend_from_slice(&0u32.to_be_bytes());
    v
}

/// `selc`: version, method (0 relative / 1 absolute), then 10 CMYK records of i16 percentages;
/// record 0 is reserved, records 1..=9 are reds … blacks.
fn parse_selective(d: &[u8]) -> Option<Adjustment> {
    if be16(d, 0)? != 1 || d.len() < 84 {
        return None;
    }
    let relative = be16(d, 2)? == 0;
    let mut adjustments = [[0.0f32; 4]; 9];
    for (r, rec) in adjustments.iter_mut().enumerate() {
        for (k, v) in rec.iter_mut().enumerate() {
            *v = f32::from(bei16(d, 4 + (r + 1) * 8 + k * 2)?);
        }
    }
    Some(Adjustment::SelectiveColor { relative, adjustments })
}

fn desc_text(d: &Descriptor, key: &str) -> Option<String> {
    match d.get(key)? {
        Value::Text(t) => Some(t.to_string_lossy()),
        _ => None,
    }
}

fn desc_enum<'a>(d: &'a Descriptor, key: &str) -> Option<&'a [u8]> {
    match d.get(key)? {
        Value::Enumerated { value, .. } => Some(value.as_bytes()),
        _ => None,
    }
}

/// `clrL`: version 1 + a versioned descriptor carrying the LUT file itself (`LUT3DFileData`, in
/// the format named by `LUTFormat`), or an abstract / device-link ICC profile (`profile`), which
/// is sampled into a [`PROFILE_LUT_SIZE`]³ table. A lookup with neither (none chosen yet, an empty
/// descriptor) is the identity.
fn parse_lookup(d: &[u8]) -> Option<Adjustment> {
    read_lookup(d).ok()
}

/// [`parse_lookup`] with the reason a block can't be read.
fn read_lookup(d: &[u8]) -> Result<Adjustment, String> {
    match be16(d, 0) {
        Some(1) => {}
        Some(v) => return Err(format!("unknown version {v}")),
        None => return Err("the block is truncated".into()),
    }
    let (v, _) = VersionedDescriptor::parse_prefix(d.get(2..).unwrap_or_default()).map_err(|e| format!("unreadable settings ({e})"))?;
    let desc = v.descriptor;
    let name = desc_text(&desc, "LUT3DFileName").or_else(|| desc_text(&desc, "NM  ")).unwrap_or_default();
    let dither = desc_bool(&desc, "Dthr").unwrap_or(false);
    let bytes = match desc.get("LUT3DFileData") {
        Some(Value::RawData(b)) if !b.is_empty() => b,
        Some(_) => return Err("its LUT data is empty".into()),
        None => {
            return match desc.get("profile") {
                Some(Value::RawData(icc)) if !icc.is_empty() => {
                    let lut = photosplice_cms::lutfile::from_icc(icc, PROFILE_LUT_SIZE).map_err(|e| format!("its colour profile can't be used ({e})"))?;
                    Ok(Adjustment::ColorLookup { name, size: lut.size as u32, lut: Some(std::sync::Arc::new(lut.data)), tetrahedral: false, dither })
                }
                _ => Ok(Adjustment::ColorLookup { name, size: 0, lut: None, tetrahedral: false, dither }),
            };
        }
    };
    let (ext, format) = match desc_enum(&desc, "LUTFormat") {
        Some(b"LUTFormat3DL") => ("x.3dl", "3DL"),
        Some(b"LUTFormatLOOK") => ("x.look", "LOOK"),
        _ => ("x.cube", "CUBE"),
    };
    let lut = photosplice_cms::lutfile::parse(ext, bytes).map_err(|e| format!("its {format} LUT can't be read ({e})"))?;
    // The model's table samples 0..1 inputs: a custom domain stays raw rather than render wrong
    // and be rewritten with the default domain.
    if !lut.domain_is_default() {
        return Err(format!(
            "its LUT has a non-default input domain (DOMAIN_MIN {:?}, DOMAIN_MAX {:?}), which is not supported yet",
            lut.domain_min, lut.domain_max
        ));
    }
    // Reference's defaults are data RGB and table BGR. BGR data swaps the output red and blue, RGB
    // table order the input axes (27.11, #9126); baked into the table, so saves write the defaults.
    let swap_out = desc_enum(&desc, "dataOrder") == Some(b"bgrOrder");
    let swap_in = desc_enum(&desc, "tableOrder") == Some(b"rgbOrder");
    let data = if swap_in || swap_out { reorder_lookup(&lut.data, lut.size, swap_in, swap_out) } else { lut.data };
    Ok(Adjustment::ColorLookup { name, size: lut.size as u32, lut: Some(std::sync::Arc::new(data)), tetrahedral: false, dither })
}

/// A red-fastest `n`³ table with red and blue swapped on its input axes and/or in its outputs.
fn reorder_lookup(data: &[f32], n: usize, swap_in: bool, swap_out: bool) -> Vec<f32> {
    let mut out = Vec::with_capacity(data.len());
    for b in 0..n {
        for g in 0..n {
            for r in 0..n {
                let node = if swap_in { (r * n + g) * n + b } else { (b * n + g) * n + r };
                let at = node.saturating_mul(3);
                let mut c: [f32; 3] = data.get(at..at.saturating_add(3)).and_then(|s| s.try_into().ok()).unwrap_or_default();
                if swap_out {
                    c.reverse();
                }
                out.extend(c);
            }
        }
    }
    out
}

/// Grid size an abstract / device-link Color Lookup profile is sampled at.
const PROFILE_LUT_SIZE: usize = 33;

/// The descriptor of a `vibA` / `blwh` block: a 4-byte descriptor version (16), then the descriptor.
fn versioned(d: &[u8]) -> Option<Descriptor> {
    VersionedDescriptor::parse_prefix(d).ok().map(|(v, _)| v.descriptor)
}

/// `vibA` (Adobe spec, "Vibrance"): a versioned descriptor with `vibrance` and `Strt`
/// (saturation), both integers in -100..=100. Photoshop omits a key whose value is 0.
fn parse_vibrance(d: &[u8]) -> Option<Adjustment> {
    let desc = versioned(d)?;
    let get = |k: &str| desc_num(&desc, k).unwrap_or(0.0).clamp(-100.0, 100.0);
    Some(Adjustment::Vibrance { vibrance: get("vibrance"), saturation: get("Strt") })
}

/// `blnc` (Adobe spec, "Color Balance"): shadows, midtones and highlights as three i16 each
/// (cyan-red, magenta-green, yellow-blue, -100..=100), then preserve luminosity (1 byte).
fn parse_color_balance(d: &[u8]) -> Option<Adjustment> {
    let tone = |k: usize| -> Option<[f32; 3]> {
        let mut out = [0.0; 3];
        for (i, v) in out.iter_mut().enumerate() {
            *v = f32::from(bei16(d, (k * 3 + i) * 2)?).clamp(-100.0, 100.0);
        }
        Some(out)
    };
    Some(Adjustment::ColorBalance { shadows: tone(0)?, midtones: tone(1)?, highlights: tone(2)?, preserve_luminosity: *d.get(18)? != 0 })
}

/// Photoshop's default Black & White mix (reds, yellows, greens, cyans, blues, magentas) and tint.
const BW_DEFAULT: [f32; 6] = [40.0, 60.0, 40.0, 60.0, 20.0, 80.0];
const BW_KEYS: [&str; 6] = ["Rd  ", "Yllw", "Grn ", "Cyn ", "Bl  ", "Mgnt"];
const BW_TINT: [f32; 3] = [225.0 / 255.0, 211.0 / 255.0, 179.0 / 255.0];

/// An `RGBC` colour (0..255 doubles) read in f64 so `write`'s encoding comes back bit-exact;
/// other colour classes go through [`crate::blocks::color_from_desc`].
fn desc_rgb(d: &Descriptor) -> Option<[f32; 3]> {
    let g = |k: &str| match d.get(k)? {
        Value::Double(v) => Some(*v),
        Value::Integer(v) => Some(f64::from(*v)),
        Value::UnitFloat { value, .. } => Some(*value),
        _ => None,
    };
    if d.class_id.as_bytes() == b"RGBC" && d.get("redFloat").is_none() {
        let c = [g("Rd  ")?, g("Grn ")?, g("Bl  ")?];
        return Some(c.map(|v| (v / 255.0).clamp(0.0, 1.0) as f32));
    }
    crate::blocks::color_from_desc(d).map(|c| c.to_rgb().map(|v| v.clamp(0.0, 1.0)))
}

fn rgb_desc(c: [f32; 3]) -> Descriptor {
    let d = |v: f32| Value::Double(f64::from(v.clamp(0.0, 1.0)) * 255.0);
    Descriptor::new("RGBC").with("Rd  ", d(c[0])).with("Grn ", d(c[1])).with("Bl  ", d(c[2]))
}

/// `blwh` (Adobe spec, "Black and White"): a versioned descriptor with the six colour weights
/// (`Rd  `, `Yllw`, `Grn `, `Cyn `, `Bl  `, `Mgnt`, percent), `useTint` and `tintColor`.
fn parse_black_white(d: &[u8]) -> Option<Adjustment> {
    let desc = versioned(d)?;
    let mut weights = BW_DEFAULT;
    for (w, k) in weights.iter_mut().zip(BW_KEYS) {
        if let Some(v) = desc_num(&desc, k) {
            *w = v.clamp(-200.0, 300.0);
        }
    }
    let tint = desc_bool(&desc, "useTint").unwrap_or(false).then(|| crate::blocks::get_desc(&desc, "tintColor").and_then(desc_rgb).unwrap_or(BW_TINT));
    Some(Adjustment::BlackWhite { weights, tint })
}

/// `phfl` (Adobe spec, "Photo Filter"): version (2 or 3); version 2 has a colour structure
/// (colour space + four u16), version 3 "4 bytes each for XYZ color"; then density (u32 percent)
/// and preserve luminosity (1 byte).
///
/// The spec gives no scale for the XYZ values. They are read as XYZ relative to the D50 white
/// (X / 0.9642, Y, Z / 0.8249) with 1.0 = 32768, so white is stored as (32768, 32768, 32768).
/// That is inferred, not documented: decoded this way, every version 3 colour in the Photoshop
/// CS2 files of #3777 and #4940 is exactly a Photoshop preset (the Yellow filter holds
/// (24191, 25002, 3827) and decodes to #F9E31C, Warming Filter (85) holds (15548, 12029, 0)
/// and decodes to #EC8A00); reading them as absolute XYZ gives #FFE03A and #F18600.
const PHFL_XYZ_ONE: f32 = 32768.0;

/// How far past 0..1 a Photo Filter colour may sit in extended sRGB: Lab's whole range lands
/// within about ±3 of it.
const PHFL_RGB_REACH: f32 = 4.0;

fn parse_photo_filter(d: &[u8]) -> Option<Adjustment> {
    let (color, at) = match be16(d, 0)? {
        2 => {
            let space = be16(d, 2)?;
            if !matches!(space, 0 | 2 | 7 | 8) {
                return None;
            }
            let c = [be16(d, 4)?, be16(d, 6)?, be16(d, 8)?, be16(d, 10)?];
            // A Lab colour stays as stored, outside sRGB if it is (Reference's Warming Filter (85)
            // is L 67.06, a 32, b 120): the compositors clip it, as Reference renders it, and the
            // writer gives the same Lab back. Clipped here, a re-save turned b 120 into 72.9.
            let rgb = if space == 7 {
                let lab = [f32::from(c[0]) / 100.0, f32::from(c[1] as i16) / 100.0, f32::from(c[2] as i16) / 100.0];
                photosplice_color::convert::lab_to_srgb_unclamped(lab)
            } else {
                crate::channel_map::decode_color(space, c).to_rgb()
            };
            (rgb, 12)
        }
        3 => {
            let rel = [be32(d, 2)?, be32(d, 6)?, be32(d, 10)?].map(|v| v as f32 / PHFL_XYZ_ONE);
            // Relative to the white, real colours stay below about 2.0 (Cooling Filter (82)
            // reaches 1.99 on Z); anything past that is not an XYZ colour.
            if rel.iter().any(|v| *v > 2.0) {
                return None;
            }
            // Relative to the D50 white: bring it back to absolute D50 XYZ before converting.
            let xyz = [rel[0] * photosplice_color::convert::D50[0], rel[1], rel[2] * photosplice_color::convert::D50[2]];
            let lin = photosplice_color::convert::mat3_mul(&photosplice_color::convert::XYZ_D50_TO_SRGB, xyz);
            (lin.map(|v| photosplice_color::convert::linear_to_srgb(v.clamp(0.0, 1.0))), 14)
        }
        _ => return None,
    };
    let density = (be32(d, at)? as f32 / 100.0).clamp(0.0, 1.0);
    let preserve_luminosity = *d.get(at + 4)? != 0;
    // Finite and within what a Lab colour reaches in extended sRGB; the compositors clip to 0..1.
    let color = color.map(|v| if v.is_finite() { v.clamp(-PHFL_RGB_REACH, 1.0 + PHFL_RGB_REACH) } else { 0.0 });
    Some(Adjustment::PhotoFilter { color, density, preserve_luminosity })
}

/// `mixr` (Adobe spec, "Channel Mixer"): version (1), monochrome (u16), then one 10-byte record
/// per output channel: four i16 source percentages (red, green, blue, and a fourth used only by
/// CMYK documents) and an i16 constant (percent). With monochrome on, the first record is the
/// gray mix (as ag-psd, MIT, documents).
/// A CMYK document's mixer: four records (C, M, Y, K out) of C, M, Y, K inputs and a constant,
/// in percent (Photoshop corpus cmyk8/channel-mixer.psd; mixed on ink amounts, exact).
fn cmyk_mixer(d: &[u8]) -> Option<[[f32; 5]; 4]> {
    let mut m = [[0.0f32; 5]; 4];
    for (r, row) in m.iter_mut().enumerate() {
        for (k, x) in row.iter_mut().enumerate() {
            *x = f32::from(bei16(d, 4 + r * 10 + k * 2)?).clamp(-200.0, 200.0) / 100.0;
        }
    }
    Some(m)
}

fn parse_channel_mixer(d: &[u8]) -> Option<Adjustment> {
    if be16(d, 0)? != 1 {
        return None;
    }
    let monochrome = be16(d, 2)? != 0;
    let cmyk = None;
    let rec = |r: usize| -> Option<[f32; 4]> {
        let at = 4 + r * 10;
        let v = |k: usize| bei16(d, at + k * 2).map(|x| f32::from(x).clamp(-200.0, 200.0) / 100.0);
        Some([v(0)?, v(1)?, v(2)?, v(4)?])
    };
    let first = rec(0)?;
    // A monochrome block may carry only the gray record.
    let (g, b) = if monochrome { (rec(1).unwrap_or([0.0; 4]), rec(2).unwrap_or([0.0; 4])) } else { (rec(1)?, rec(2)?) };
    Some(Adjustment::ChannelMixer { matrix: [first, g, b], monochrome, cmyk })
}

fn put16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn q255(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u16
}
fn clamp_i16(v: f32) -> i16 {
    v.round().clamp(-32768.0, 32767.0) as i16
}

fn levels_write(v: &mut Vec<u8>, c: &LevelsChannel) {
    put16(v, q255(c.in_black));
    put16(v, q255(c.in_white));
    put16(v, q255(c.out_black));
    put16(v, q255(c.out_white));
    put16(v, (c.gamma * 100.0).round().clamp(1.0, 999.0) as u16);
}

/// Serializes an adjustment into its PSD blocks: `(key, data)` pairs
/// (Brightness/Contrast also writes a `CgEd` descriptor). Every evaluated kind has an
/// encoding; the result is empty only for an [`Adjustment::Unsupported`] with a malformed key.
/// [`write`] for a document whose channels are `channels`: a CMYK document's Channel Mixer is
/// written as CMYK records (Photoshop reads a CMYK file's mixer that way).
pub fn write_in(adj: &Adjustment, channels: Channels) -> Vec<([u8; 4], Vec<u8>)> {
    match adj {
        // Reference flags a Lab document's Brightness/Contrast as working on L (`Lab `, and the
        // `brit` block's last byte); unflagged, it reapplies it as an RGB one (Reference corpus
        // lab8/brightness-contrast.psd saved by us: every pixel off).
        Adjustment::BrightnessContrast { brightness, contrast, legacy } if channels == Channels::Lab => brightness_contrast_blocks(*brightness, *contrast, *legacy, true),
        // A Grayscale or Lab document's Gradient Map holds its stops in the document's space,
        // as Reference writes them: RGB stops it converts through its own profiles (Reference
        // corpus gray8/gradient-map.psd saved by us: every pixel 23/255 off; lab8 2.9/255).
        // A map read from a file is written as its definition while that still gives its stops:
        // its stops are in the space the file stored them in.
        Adjustment::GradientMap { .. } if let Some(data) = gradient_map_from_source(adj) => vec![(*b"grdm", data)],
        Adjustment::GradientMap { ink_stops, .. } if ink_stops.len() < 2 && matches!(channels, Channels::Gray | Channels::Lab) => {
            let mut blocks = write(adj);
            for (key, data) in &mut blocks {
                if key == b"grdm" {
                    patch_gradient_map_colors(data, channels);
                }
            }
            blocks
        }
        // A Grayscale document's Curves has one channel curve (the model copies it to all three).
        Adjustment::Curves { master, per_channel, space, black, pencil } if channels == Channels::Gray => {
            let line = vec![CurvePoint { input: 0.0, output: 0.0 }, CurvePoint { input: 1.0, output: 1.0 }];
            let [g, _, _] = per_channel;
            write(&Adjustment::Curves { master: master.clone(), per_channel: [g.clone(), line.clone(), line], space: *space, black: black.clone(), pencil: *pencil })
        }
        Adjustment::ChannelMixer { matrix, monochrome: false, cmyk: None } if channels == Channels::Cmyk => {
            write(&Adjustment::ChannelMixer { matrix: *matrix, monochrome: false, cmyk: Some(photosplice_doc::adjust::cmyk_mixer_records(matrix)) })
        }
        _ => write(adj),
    }
}

/// Brightness/Contrast as `brit` (the legacy fields) and its `CgEd` descriptor; `lab` marks a
/// Lab document's (applied to L).
fn brightness_contrast_blocks(brightness: f32, contrast: f32, legacy: bool, lab: bool) -> Vec<([u8; 4], Vec<u8>)> {
    let mut v = Vec::new();
    v.extend_from_slice(&clamp_i16(brightness).to_be_bytes());
    v.extend_from_slice(&clamp_i16(contrast).to_be_bytes());
    put16(&mut v, 127);
    v.push(u8::from(lab));
    let d = Descriptor::new("null")
        .with("Vrsn", Value::Integer(1))
        .with("Brgh", Value::Integer(brightness.round() as i32))
        .with("Cntr", Value::Integer(contrast.round() as i32))
        .with("means", Value::Integer(127))
        .with("Lab ", Value::Boolean(lab))
        .with("useLegacy", Value::Boolean(legacy))
        .with("Auto", Value::Boolean(false));
    vec![(*b"brit", v), (*b"CgEd", VersionedDescriptor::new(d).to_bytes())]
}

pub fn write(adj: &Adjustment) -> Vec<([u8; 4], Vec<u8>)> {
    let mut v = Vec::new();
    match adj {
        Adjustment::Invert => return vec![(*b"nvrt", Vec::new())],
        Adjustment::Threshold { level } => {
            put16(&mut v, q255(*level).max(1));
            put16(&mut v, 0);
            return vec![(*b"thrs", v)];
        }
        Adjustment::Posterize { levels } => {
            put16(&mut v, (*levels).clamp(2, 255) as u16);
            put16(&mut v, 0);
            return vec![(*b"post", v)];
        }
        Adjustment::BrightnessContrast { brightness, contrast, legacy } => return brightness_contrast_blocks(*brightness, *contrast, *legacy, false),
        Adjustment::HueSaturation { hue, saturation, lightness, colorize, ranges } => {
            put16(&mut v, 2);
            v.push(u8::from(*colorize));
            v.push(0);
            // The colorize triplet, then the master triplet. The inactive one gets Reference's
            // defaults; the colorize hue (0..360 in the model) is stored signed, -180..180.
            let (colorize_hsl, master) = if *colorize {
                let h = hue.rem_euclid(360.0);
                ([if h > 180.0 { h - 360.0 } else { h }, *saturation, *lightness], [0.0; 3])
            } else {
                ([30.0, 25.0, 0.0], [*hue, *saturation, *lightness])
            };
            for x in colorize_hsl.into_iter().chain(master) {
                v.extend_from_slice(&clamp_i16(x).to_be_bytes());
            }
            // Six hue ranges (reds, yellows, greens, cyans, blues, magentas): range values in
            // 0..360, then the range's hue, saturation and lightness.
            for r in ranges {
                for x in r.bounds {
                    put16(&mut v, x.rem_euclid(360.0).round() as u16 % 360);
                }
                for x in [r.hue, r.saturation, r.lightness] {
                    v.extend_from_slice(&clamp_i16(x).to_be_bytes());
                }
            }
            return vec![(*b"hue2", v)];
        }
        Adjustment::Exposure { exposure, offset, gamma } => {
            put16(&mut v, 1);
            for x in [exposure, offset, gamma] {
                v.extend_from_slice(&x.to_be_bytes());
            }
            v.push(1); // color space flag (spec: "1 byte")
            return vec![(*b"expA", v)];
        }
        Adjustment::Levels { master, per_channel, space, black } => {
            put16(&mut v, 2);
            levels_write(&mut v, master);
            for c in per_channel {
                levels_write(&mut v, c);
            }
            let ident = LevelsChannel::default();
            levels_write(&mut v, if *space == ToneSpace::Cmyk { black } else { &ident });
            for _ in 5..29 {
                levels_write(&mut v, &LevelsChannel::default());
            }
            return vec![(*b"levl", v)];
        }
        Adjustment::Curves { master, per_channel, space, black, pencil } => {
            v.push(u8::from(*pencil));
            put16(&mut v, 1);
            let ink = *space == ToneSpace::Cmyk && black.len() >= 2;
            let all: Vec<&Vec<CurvePoint>> = std::iter::once(master).chain(per_channel.iter()).chain(ink.then_some(black)).collect();
            if *pencil {
                v.extend_from_slice(&(if ink { 0b11111u32 } else { 0b1111 }).to_be_bytes());
                for c in all {
                    v.extend(curve_map_outputs(c).iter().map(|&o| u8::try_from(q255(o)).unwrap_or(u8::MAX)));
                }
                return vec![(*b"curv", v)];
            }
            // As Reference writes them: only the curves that do something, flagged in the bitmap,
            // then the same curves again in a 'Crv ' section keyed by channel. It refuses a CMYK
            // block of all five curves, with or without that section, or a minimal one without it.
            let identity = |c: &[CurvePoint]| c.len() == 2 && c.iter().zip([0, 255]).all(|(p, e)| q255(p.input) == e && q255(p.output) == e);
            let edited: Vec<(u16, &Vec<CurvePoint>)> = (0u16..).zip(all).filter(|(_, c)| !identity(c)).collect();
            let points = |v: &mut Vec<u8>, c: &[CurvePoint]| {
                put16(v, c.len().min(19) as u16);
                for p in c.iter().take(19) {
                    put16(v, q255(p.output));
                    put16(v, q255(p.input));
                }
            };
            v.extend_from_slice(&edited.iter().fold(0u32, |bits, (i, _)| bits | 1 << i).to_be_bytes());
            for (_, c) in &edited {
                points(&mut v, c);
            }
            v.extend_from_slice(b"Crv ");
            put16(&mut v, 4);
            v.extend_from_slice(&(edited.len() as u32).to_be_bytes());
            for (i, c) in &edited {
                put16(&mut v, *i);
                points(&mut v, c);
            }
            // Zero-padded to four bytes, as Reference writes it; it refuses the block padded to
            // two (psd-tools curves_rgb and curves_grayscale saved by us).
            v.resize(v.len().next_multiple_of(4), 0);
            return vec![(*b"curv", v)];
        }
        Adjustment::SelectiveColor { relative, adjustments } => {
            put16(&mut v, 1);
            put16(&mut v, u16::from(!*relative));
            v.extend_from_slice(&[0; 8]);
            for rec in adjustments {
                for x in rec {
                    v.extend_from_slice(&clamp_i16(x.clamp(-100.0, 100.0)).to_be_bytes());
                }
            }
            return vec![(*b"selc", v)];
        }
        Adjustment::ColorLookup { name, lut, size, dither, .. } => {
            put16(&mut v, 1);
            // No table chosen yet: the empty descriptor Reference writes for a fresh Color
            // Lookup layer (it refuses one with a stand-in cube and an empty profile).
            if lut.is_none() || *size == 0 {
                let mut d = Descriptor::new("null");
                d.name = photosplice_psd::descriptor::UnicodeString::new_nul("");
                v.extend_from_slice(&VersionedDescriptor::new(d).to_bytes());
                return vec![(*b"clrL", v)];
            }
            // A table with a bad size renders as the identity, so it is written as a 2³
            // identity cube rather than dropped.
            let n = *size as usize;
            let cube = lut.as_deref().zip(photosplice_doc::adjust::lut3d_len(*size)).and_then(|(table, len)| table.get(..len)).filter(|_| n <= 256);
            let (file, dither) = match cube {
                Some(cube) => (
                    photosplice_cms::lutfile::LutFile { title: String::new(), size: n, data: cube.to_vec(), domain_min: [0.0; 3], domain_max: [1.0; 3] },
                    *dither,
                ),
                _ => (photosplice_cms::lutfile::LutFile { title: String::new(), ..photosplice_cms::lutfile::LutFile::identity(2) }, false),
            };
            let en =
                |t: &str, val: &str| Value::Enumerated { type_id: photosplice_psd::descriptor::Id::new(t), value: photosplice_psd::descriptor::Id::new(val) };
            let text = |t: &str| Value::Text(photosplice_psd::descriptor::UnicodeString::new_nul(t));
            let d = Descriptor::new("null")
                .with("lookupType", en("colorLookupType", "3DLUT"))
                .with("NM  ", text(name))
                .with("Dthr", Value::Boolean(dither))
                .with("profile", Value::RawData(Vec::new()))
                .with("LUTFormat", en("LUTFormatType", "LUTFormatCUBE"))
                .with("dataOrder", en("colorLookupOrder", "rgbOrder"))
                .with("tableOrder", en("colorLookupOrder", "bgrOrder"))
                .with("LUT3DFileData", Value::RawData(photosplice_cms::lutfile::write_cube(&file).into_bytes()))
                .with("LUT3DFileName", text(name));
            v.extend_from_slice(&VersionedDescriptor::new(d).to_bytes());
            return vec![(*b"clrL", v)];
        }
        Adjustment::GradientMap { .. } if let Some(data) = gradient_map_from_source(adj) => return vec![(*b"grdm", data)],
        Adjustment::GradientMap { ink_stops, reverse, dither, .. } if ink_stops.len() >= 2 => {
            let inks = crate::blocks::thin_stops(ink_stops, crate::blocks::MAX_GRADIENT_STOPS, |c| *c);
            return vec![(*b"grdm", write_gradient_map_inks(&inks, *reverse, *dither))];
        }
        Adjustment::GradientMap { stops, reverse, dither, .. } => {
            // Photoshop needs two stops; fewer are written as the gradient they render as
            // (none: black to white, i.e. the gray value itself; one: that colour throughout).
            let stops = match stops.as_slice() {
                [] => vec![(0.0, [0.0; 3]), (1.0, [1.0; 3])],
                [(_, c)] => vec![(0.0, *c), (1.0, *c)],
                // More than Reference takes (it trims a Gradient Map's): thinned.
                s => crate::blocks::thin_stops(s, crate::blocks::MAX_GRADIENT_STOPS, |c| [c[0], c[1], c[2], 0.0]),
            };
            return vec![(*b"grdm", write_gradient_map(&stops, *reverse, *dither))];
        }
        Adjustment::Vibrance { vibrance, saturation } => {
            let d = Descriptor::new("null")
                .with("vibrance", Value::Integer(i32::from(clamp_i16(vibrance.clamp(-100.0, 100.0)))))
                .with("Strt", Value::Integer(i32::from(clamp_i16(saturation.clamp(-100.0, 100.0)))));
            return vec![(*b"vibA", VersionedDescriptor::new(d).to_bytes())];
        }
        Adjustment::ColorBalance { shadows, midtones, highlights, preserve_luminosity } => {
            for x in shadows.iter().chain(midtones).chain(highlights) {
                v.extend_from_slice(&clamp_i16(x.clamp(-100.0, 100.0)).to_be_bytes());
            }
            v.push(u8::from(*preserve_luminosity));
            v.push(0);
            return vec![(*b"blnc", v)];
        }
        Adjustment::BlackWhite { weights, tint } => {
            let mut d = Descriptor::new("null");
            for (w, k) in weights.iter().zip(BW_KEYS) {
                d = d.with(k, Value::Integer(i32::from(clamp_i16(w.clamp(-200.0, 300.0)))));
            }
            let d = d
                .with("useTint", Value::Boolean(tint.is_some()))
                .with("tintColor", Value::Descriptor(rgb_desc(tint.unwrap_or(BW_TINT))))
                .with("bwPresetKind", Value::Integer(1))
                .with("blackAndWhitePresetFileName", Value::Text(photosplice_psd::descriptor::UnicodeString::new_nul("")));
            return vec![(*b"blwh", VersionedDescriptor::new(d).to_bytes())];
        }
        Adjustment::PhotoFilter { color, density, preserve_luminosity } => {
            // Version 2 with a Lab colour structure (L and a, b in hundredths), as Reference
            // writes it: an RGB one is read in the document's RGB, which a 32-bit document
            // keeps linear (Reference corpus rgb32/photo-filter.psd saved by us: the warming
            // filter came back yellower, 93 % of pixels up to 17/255 off).
            put16(&mut v, 2);
            put16(&mut v, 7);
            // Unclipped: a Lab colour read outside sRGB is written back as it was.
            let lab = photosplice_color::convert::srgb_to_lab(color.map(|x| if x.is_finite() { x.clamp(-PHFL_RGB_REACH, 1.0 + PHFL_RGB_REACH) } else { 0.0 }));
            put16(&mut v, (lab[0] * 100.0).round().clamp(0.0, 10000.0) as u16);
            for x in [lab[1], lab[2]] {
                put16(&mut v, (x * 100.0).round().clamp(-12800.0, 12700.0) as i16 as u16);
            }
            put16(&mut v, 0);
            v.extend_from_slice(&((density.clamp(0.0, 1.0) * 100.0).round() as u32).to_be_bytes());
            v.push(u8::from(*preserve_luminosity));
            // Padded to 20 bytes inside the block: Reference refuses a file with the 18-byte
            // form ("not compatible"; storytold/photocraft@0d058f4c).
            v.extend_from_slice(&[0, 0, 0]);
            return vec![(*b"phfl", v)];
        }
        Adjustment::ChannelMixer { cmyk: Some(m), monochrome: false, .. } => {
            put16(&mut v, 1);
            put16(&mut v, 0);
            for row in m {
                for x in row {
                    v.extend_from_slice(&clamp_i16((x * 100.0).clamp(-200.0, 200.0)).to_be_bytes());
                }
            }
            return vec![(*b"mixr", v)];
        }
        Adjustment::ChannelMixer { matrix, monochrome, .. } => {
            put16(&mut v, 1);
            put16(&mut v, u16::from(*monochrome));
            // Red, green, blue, then the gray record (the first row, which monochrome uses).
            for row in matrix.iter().chain(std::iter::once(&matrix[0])) {
                let pct = |x: f32| clamp_i16((x * 100.0).clamp(-200.0, 200.0)).to_be_bytes();
                for x in &row[..3] {
                    v.extend_from_slice(&pct(*x));
                }
                v.extend_from_slice(&[0, 0]);
                v.extend_from_slice(&pct(row[3]));
            }
            return vec![(*b"mixr", v)];
        }
        Adjustment::Unsupported { psd_key, raw } => {
            let k = psd_key.as_bytes();
            if k.len() == 4 {
                return vec![([k[0], k[1], k[2], k[3]], raw.clone())];
            }
        }
    }
    // Only an `Unsupported` block whose key is not four bytes has no encoding.
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Grayscale or Lab document's Gradient Map is written with its stops in the document's
    /// space (Gray 8, Lab 7), and they read back as the colours they were.
    #[test]
    fn gradient_map_stops_take_the_document_space() {
        let stops = vec![(0.0, [0.0; 3]), (0.5, [0.6; 3]), (1.0, [1.0; 3])];
        let a = Adjustment::GradientMap { stops: stops.clone(), reverse: false, dither: false, ink_stops: Vec::new(), source: None };
        for (channels, space) in [(Channels::Gray, 8u16), (Channels::Lab, 7)] {
            let [(key, data)] = write_in(&a, channels).try_into().unwrap();
            assert_eq!(&key, b"grdm");
            let first = 8 + be32(&data, 4).unwrap() as usize * 2 + 2;
            for k in 0..3 {
                assert_eq!(be16(&data, first + k * 20 + 8), Some(space), "{channels:?} stop {k}");
            }
            let Adjustment::GradientMap { stops: back, .. } = parse(b"grdm", &data, None, channels) else { panic!("{channels:?}") };
            let at = |s: &[(f32, [f32; 3])], t: f32| s.iter().min_by(|x, y| (x.0 - t).abs().total_cmp(&(y.0 - t).abs())).unwrap().1;
            for (t, c) in &stops {
                let b = at(&back, *t);
                assert!(b.iter().zip(c).all(|(x, y)| (x - y).abs() < 0.5 / 255.0), "{channels:?} at {t}: {b:?} vs {c:?}");
            }
        }
        // An RGB document keeps RGB stops.
        let [(_, rgb)] = write_in(&a, Channels::Rgb).try_into().unwrap();
        assert_eq!(be16(&rgb, 8 + be32(&rgb, 4).unwrap() as usize * 2 + 2 + 8), Some(0));
    }

    /// A Lab document's Brightness/Contrast is written flagged as Lab, in its descriptor and its
    /// `brit` block, and reads back as written; an RGB one isn't flagged.
    #[test]
    fn lab_brightness_contrast_is_flagged() {
        let a = Adjustment::BrightnessContrast { brightness: 25.0, contrast: 30.0, legacy: false };
        let lab_flag = |blocks: &[([u8; 4], Vec<u8>)]| {
            let brit = blocks.iter().find(|(k, _)| k == b"brit").map(|(_, d)| d.clone()).unwrap();
            let cged = blocks.iter().find(|(k, _)| k == b"CgEd").map(|(_, d)| d.clone()).unwrap();
            let d = VersionedDescriptor::from_bytes(&cged).unwrap().descriptor;
            (brit[6], d.get("Lab ").cloned(), cged)
        };
        let blocks = write_in(&a, Channels::Lab);
        let (byte, flag, cged) = lab_flag(&blocks);
        assert_eq!((byte, flag), (1, Some(Value::Boolean(true))));
        let brit = &blocks.iter().find(|(k, _)| k == b"brit").unwrap().1;
        assert_eq!(parse(b"brit", brit, Some(&cged), Channels::Lab), a);
        let (byte, flag, _) = lab_flag(&write_in(&a, Channels::Rgb));
        assert_eq!((byte, flag), (0, Some(Value::Boolean(false))));
    }

    /// A CMYK document's Channel Mixer keeps its four records (C, M, Y, K out, each from C, M,
    /// Y, K and a constant) and writes them back as they were.
    #[test]
    fn cmyk_channel_mixer_keeps_its_records() {
        // Photoshop corpus cmyk8/channel-mixer.psd's block.
        let d: Vec<u8> = [1i16, 0, 80, 30, -10, 0, 0, 10, 90, 0, 0, 5, 0, 20, 70, 0, 0, 0, 0, 0, 0, 0].iter().flat_map(|v| v.to_be_bytes()).collect();
        let a = parse(b"mixr", &d, None, Channels::Cmyk);
        let Adjustment::ChannelMixer { cmyk: Some(m), .. } = &a else { panic!("{a:?}") };
        assert_eq!(m[0], [0.8, 0.3, -0.1, 0.0, 0.0]);
        assert_eq!(m[1][4], 0.05);
        assert_eq!(m[3], [0.0; 5]);
        let [(key, data)] = write(&a).try_into().unwrap();
        assert_eq!((&key, &data), (b"mixr", &d));
        // In an RGB document the same block is the RGB mix it always was.
        assert!(matches!(parse(b"mixr", &d, None, Channels::Rgb), Adjustment::ChannelMixer { cmyk: None, .. }));
    }

    /// Stops in another colour space (CMYK here, as Photoshop writes them in CMYK documents)
    /// import; they made the whole layer Unsupported (Photoshop corpus cmyk8/gradient-map.psd).
    #[test]
    fn gradient_map_with_cmyk_stops_imports() {
        let mut v = write_gradient_map(&[(0.0, [0.0; 3]), (1.0, [1.0; 3])], false, false);
        // First stop: colour space 2 (CMYK), stored inverted: full black ink only.
        let first = 4 + 4 + 2 * 7 + 2;
        v[first + 8..first + 10].copy_from_slice(&2u16.to_be_bytes());
        for (k, x) in [0xffffu16, 0xffff, 0xffff, 0].into_iter().enumerate() {
            v[first + 10 + 2 * k..first + 12 + 2 * k].copy_from_slice(&x.to_be_bytes());
        }
        let parsed = parse(b"grdm", &v, None, Channels::Rgb);
        let Adjustment::GradientMap { stops, .. } = &parsed else { panic!("unsupported") };
        let dark = stops.first().unwrap().1;
        assert!(dark.iter().all(|c| *c < 0.3), "black ink reads dark: {dark:?}");
        assert!(stops.last().unwrap().1.iter().all(|c| *c > 0.99));
        // A map with only CMYK stops keeps them as inks (black: K only) and writes them back.
        let mut all = v.clone();
        let second = first + 20;
        all[second + 8..second + 10].copy_from_slice(&2u16.to_be_bytes());
        for k in 0..4 {
            all[second + 10 + 2 * k..second + 12 + 2 * k].copy_from_slice(&0xffffu16.to_be_bytes());
        }
        let cmyk = parse(b"grdm", &all, None, Channels::Cmyk);
        let Adjustment::GradientMap { ink_stops, .. } = &cmyk else { panic!("{cmyk:?}") };
        let (k0, k1) = (ink_stops.first().unwrap().1, ink_stops.last().unwrap().1);
        assert!(k0[..3].iter().all(|v| *v < 1e-4) && (k0[3] - 1.0).abs() < 1e-4, "{k0:?}");
        assert!(k1.iter().all(|v| *v < 1e-4), "{k1:?}");
        // Written back as CMYK stops (dense, so they read back to within rounding).
        let [(key, data)] = write(&cmyk).try_into().unwrap();
        let Adjustment::GradientMap { ink_stops: back, .. } = parse(&key, &data, None, Channels::Cmyk) else { panic!() };
        for t in [0.0, 0.3, 0.5, 1.0] {
            let at = |s: &[(f32, [f32; 4])]| s.iter().min_by(|a, b| (a.0 - t).abs().total_cmp(&(b.0 - t).abs())).unwrap().1;
            let (a, b) = (at(ink_stops), at(&back));
            assert!(a.iter().zip(b).all(|(x, y)| (x - y).abs() < 2e-3), "{t}: {a:?} vs {b:?}");
        }
        // An unknown colour space still leaves the layer unsupported.
        v[first + 8..first + 10].copy_from_slice(&3u16.to_be_bytes());
        assert!(matches!(parse(b"grdm", &v, None, Channels::Rgb), Adjustment::Unsupported { .. }));
    }

    #[test]
    fn gradient_map_v3_methods_and_smoothness() {
        let classic = vec![(0.0, [0.0, 0.0, 1.0]), (1.0, [1.0, 1.0, 0.0])];
        let v1 = write_gradient_map(&classic, false, false);
        // Version 3 inserts the interpolation method after reverse/dither.
        let v3 = |m: &[u8; 4]| {
            let mut v = v1.clone();
            v[1] = 3;
            v.splice(4..4, m.iter().copied());
            v
        };
        let at_t = |data: &[u8], t: f32| match parse(b"grdm", data, None, Channels::Rgb) {
            Adjustment::GradientMap { stops, .. } => {
                let i = stops.windows(2).position(|w| w[0].0 <= t && t <= w[1].0).unwrap();
                let (x, y) = (stops[i], stops[i + 1]);
                let u = (t - x.0) / (y.0 - x.0).max(1e-6);
                std::array::from_fn::<f32, 3, _>(|k| x.1[k] + (y.1[k] - x.1[k]) * u)
            }
            other => panic!("{other:?}"),
        };
        let mid = |data: &[u8]| at_t(data, 0.5);
        let c = mid(&v3(b"Gcls"));
        assert!((c[0] - 0.5).abs() < 1e-3 && (c[2] - 0.5).abs() < 1e-3, "classic = sRGB lerp {c:?}");
        let p = mid(&v3(b"Perc"));
        assert!((p[0] - c[0]).abs() > 0.02, "perceptual differs from classic {p:?}");
        // Smoothness 100 % (4096) bends a three-stop ramp.
        let three = vec![(0.0, [0.0; 3]), (0.25, [1.0, 0.0, 0.0]), (0.75, [0.0, 0.0, 1.0]), (1.0, [1.0; 3])];
        let mut smooth = write_gradient_map(&three, false, false);
        // Smoothness, counted back from the end: the 4-byte tail, colour limits, colour model,
        // roughness, vector colour, transparency, seed, mode, length.
        let at = smooth.len() - 4 - 16 - 2 - 4 - 2 - 2 - 4 - 2 - 2 - 2;
        smooth[at..at + 2].copy_from_slice(&4096u16.to_be_bytes());
        let (a, b) = (at_t(&write_gradient_map(&three, false, false), 0.4), at_t(&smooth, 0.4));
        assert!((0..3).any(|k| (a[k] - b[k]).abs() > 1e-3), "{a:?} {b:?}");
        // A truncated block (no colour stops, no noise settings) stays unsupported.
        assert!(matches!(parse(b"grdm", &[0, 1, 0, 0, 0, 0, 0, 0, 0, 0], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        // A noise gradient map: no colour stops, form 1, then the noise settings.
        let mut noise = vec![0, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2];
        noise.extend_from_slice(&[0, 0, 0, 32, 0, 1]); // smoothness, length, form = noise
        noise.extend_from_slice(&632_413_682u32.to_be_bytes());
        noise.extend_from_slice(&[0, 0, 0, 0]); // no transparency, no restrict
        noise.extend_from_slice(&2048u32.to_be_bytes());
        noise.extend_from_slice(&[0, 3]);
        noise.extend_from_slice(&[0; 8]);
        for _ in 0..4 {
            noise.extend_from_slice(&32768u16.to_be_bytes());
        }
        noise.extend_from_slice(&[0, 0]);
        let Adjustment::GradientMap { stops, .. } = parse(b"grdm", &noise, None, Channels::Rgb) else { panic!("noise gradient map") };
        assert_eq!(stops.len(), crate::noise_gradient::ENTRIES);
        assert!(stops.windows(2).any(|w| w[0].1 != w[1].1));
        // Colour model 4 (HSB, as Photoshop writes it) walks in HSB: another ramp.
        let model_at = noise.len() - 2 - 16 - 2;
        noise[model_at..model_at + 2].copy_from_slice(&4u16.to_be_bytes());
        let Adjustment::GradientMap { stops: hsb, .. } = parse(b"grdm", &noise, None, Channels::Rgb) else { panic!("noise gradient map") };
        assert_ne!(hsb, stops);
    }

    #[test]
    fn pencil_curves_read_and_write_the_map_form() {
        // Photoshop's pencil-drawn curves: map flag 1, then 256 output bytes per channel.
        let mut block = vec![1, 0, 1, 0, 0, 0, 0b1111];
        let maps: [Vec<u8>; 4] = [
            (0..=255u8).rev().collect(),
            (0..=255u8).map(|k| if k < 128 { 0 } else { 255 }).collect(),
            (0..=255u8).collect(),
            (0..=255u8).map(|k| k / 2).collect(),
        ];
        for m in &maps {
            block.extend_from_slice(m);
        }
        let a = parse(b"curv", &block, None, Channels::Rgb);
        let Adjustment::Curves { master, per_channel, pencil, .. } = &a else { panic!("{a:?}") };
        assert!(*pencil);
        assert_eq!(master.len(), CURVE_MAP_LEN);
        assert_eq!((master[0].output, master[255].output), (1.0, 0.0));
        assert_eq!((per_channel[0][127].output, per_channel[0][128].output), (0.0, 1.0));
        assert_eq!(write(&a)[0].1, block);
    }

    /// A two-stop `grdm` (version 1) whose stops are the colour structures `a` and `b`.
    fn grdm_with(a: (u16, [u16; 4]), b: (u16, [u16; 4])) -> Vec<u8> {
        let mut v = write_gradient_map(&[(0.0, [0.0; 3]), (1.0, [1.0; 3])], false, false);
        // Header 4 + name length 4 + "Custom\0" 14 + stop count 2; 20 bytes per stop.
        for (i, (space, c)) in [a, b].into_iter().enumerate() {
            let at = 24 + 20 * i + 8;
            v[at..at + 2].copy_from_slice(&space.to_be_bytes());
            for (k, x) in c.iter().enumerate() {
                v[at + 2 + 2 * k..at + 4 + 2 * k].copy_from_slice(&x.to_be_bytes());
            }
        }
        v
    }

    fn ends(a: &Adjustment) -> ([f32; 3], [f32; 3]) {
        match a {
            Adjustment::GradientMap { stops, .. } => (stops[0].1, stops[stops.len() - 1].1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gradient_map_stops_in_every_colour_space() {
        use photosplice_color::{Color, ColorMode};
        let white_rgb = (0, [65535, 65535, 65535, 0]);
        // CMYK, stored inverted: 65535 = no ink. Full K only.
        let k_only = grdm_with((2, [65535, 65535, 65535, 0]), white_rgb);
        let expected = Color { mode: ColorMode::Cmyk, c: [0.0, 0.0, 0.0, 1.0], alpha: 1.0 }.to_rgb();
        for channels in [Channels::Cmyk, Channels::Rgb, Channels::Lab] {
            let a = parse(b"grdm", &k_only, None, channels);
            let (first, last) = ends(&a);
            assert!(first.iter().zip(expected).all(|(x, y)| (x - y).abs() < 1e-5), "{first:?} vs {expected:?}");
            assert!(first[0] < 0.4 && (first[0] - first[2]).abs() < 0.05, "K-only black is a dark neutral: {first:?}");
            assert_eq!(last, [1.0; 3]);
        }
        // Lab: L 50, a 0, b 0 is a neutral mid grey; L 100 white.
        let lab = parse(b"grdm", &grdm_with((7, [5000, 0, 0, 0]), (7, [10000, 0, 0, 0])), None, Channels::Lab);
        let (first, last) = ends(&lab);
        assert!(first.iter().all(|v| (v - 0.466).abs() < 0.01), "{first:?}");
        assert!(last.iter().all(|v| *v > 0.99), "{last:?}");
        // Lab with chroma: a = +60 is reddish (a and b are signed hundredths).
        let red = parse(b"grdm", &grdm_with((7, [5000, 6000, 0, 0]), white_rgb), None, Channels::Lab);
        let (first, _) = ends(&red);
        assert!(first[0] > first[1] + 0.2, "{first:?}");
        // Grayscale: 0..10000 is ink coverage (10000 = black).
        let gray = parse(b"grdm", &grdm_with((8, [10000, 0, 0, 0]), (8, [0, 0, 0, 0])), None, Channels::Gray);
        assert_eq!(ends(&gray), ([0.0; 3], [1.0; 3]));
        // HSB: hue 240 degrees (2/3 of 65535), full saturation and brightness = blue.
        let hsb = parse(b"grdm", &grdm_with((1, [43690, 65535, 65535, 0]), white_rgb), None, Channels::Rgb);
        let (first, _) = ends(&hsb);
        assert!(first[0] < 1e-3 && first[1] < 1e-3 && (first[2] - 1.0).abs() < 1e-3, "{first:?}");
        // Book colours and unknown ids are not guessed: the block stays raw.
        for space in [3u16, 9, 0xFFFF] {
            let d = grdm_with((space, [1, 2, 3, 4]), white_rgb);
            assert!(matches!(parse(b"grdm", &d, None, Channels::Rgb), Adjustment::Unsupported { .. }), "space {space}");
        }
        // Truncated stops never panic.
        for n in 0..k_only.len() {
            let _ = parse(b"grdm", &k_only[..n], None, Channels::Cmyk);
        }
    }

    #[test]
    fn gradient_map_reverse_and_dither_keep_the_stops_block() {
        let original = grdm_with((2, [65535, 65535, 65535, 0]), (7, [10000, 0, 0, 0]));
        let Adjustment::GradientMap { stops, .. } = parse(b"grdm", &original, None, Channels::Cmyk) else { panic!() };
        let mut data = original.clone();
        let target = Adjustment::GradientMap { stops: stops.clone(), reverse: true, dither: true, ink_stops: Vec::new(), source: None };
        assert!(retarget_gradient_map(&mut data, &target, Channels::Cmyk));
        assert_eq!(&data[2..4], &[1, 1]);
        assert_eq!(data[4..], original[4..], "the stops keep their colour spaces");
        assert_eq!(without_source(parse(b"grdm", &data, None, Channels::Cmyk)), target);
        // Edited stops are not patched in.
        let mut edited = stops;
        edited[0].1 = [0.5; 3];
        let mut data2 = original.clone();
        let target = Adjustment::GradientMap { stops: edited, reverse: false, dither: false, ink_stops: Vec::new(), source: None };
        assert!(!retarget_gradient_map(&mut data2, &target, Channels::Cmyk));
        assert_eq!(data2, original);
        assert!(!retarget_gradient_map(&mut [], &target, Channels::Cmyk));
        assert!(!retarget_gradient_map(&mut data2, &Adjustment::Invert, Channels::Cmyk));
    }

    /// `a` without the definition a Gradient Map read from a block carries.
    fn without_source(mut a: Adjustment) -> Adjustment {
        if let Adjustment::GradientMap { source, .. } = &mut a {
            *source = None;
        }
        a
    }

    fn rt(a: Adjustment) {
        let blocks = write(&a);
        assert!(!blocks.is_empty(), "{a:?}");
        let cged = blocks.iter().find(|b| &b.0 == b"CgEd").map(|b| &b.1[..]);
        let back = parse(&blocks[0].0, &blocks[0].1, cged, Channels::Rgb);
        assert_eq!(without_source(back), a);
    }

    /// Reference keeps the colorize triplet at byte 4 and the master triplet at byte 10, and fills
    /// the inactive one with its defaults: colorize (30, 25, 0), master (0, 0, 0). The colorize hue
    /// is stored signed (200 -> -160).
    #[test]
    fn hue2_writes_each_triplet_in_its_own_slot() {
        let triplets = |a: &Adjustment| -> Vec<i16> {
            let blocks = write(a);
            (0..6).map(|i| bei16(&blocks[0].1, 4 + 2 * i).unwrap_or(i16::MIN)).collect()
        };
        let on = Adjustment::HueSaturation { hue: 200.0, saturation: 40.0, lightness: 10.0, colorize: true, ranges: HueRange::defaults() };
        assert_eq!(triplets(&on), [-160, 40, 10, 0, 0, 0]);
        let off = Adjustment::HueSaturation { hue: -30.0, saturation: 20.0, lightness: 5.0, colorize: false, ranges: HueRange::defaults() };
        assert_eq!(triplets(&off), [30, 25, 0, -30, 20, 5]);
    }

    /// Reference 2026's Light layer is a `brit` block whose `CgEd` descriptor carries more than
    /// Brightness/Contrast: it stays unsupported and both blocks are saved back byte for byte.
    /// Synthetic block: the extra key names are placeholders.
    #[test]
    fn light_adjustment_is_kept_verbatim() {
        use photosplice_doc::{ColorMode, Document, Layer, LayerContent, SampleType};
        use photosplice_psd::PsdFile;
        let brit = vec![0, 0, 0xff, 0xfe, 0, 127, 0, 0];
        let d = Descriptor::new("null")
            .with("Vrsn", Value::Integer(1))
            .with("Brgh", Value::Integer(0))
            .with("Cntr", Value::Integer(-2))
            .with("Exps", Value::Double(-2.3))
            .with("Hghl", Value::Integer(-64))
            .with("useLegacy", Value::Boolean(false));
        // Padded to 4 inside its length, as Reference writes layer blocks.
        let mut cged = VersionedDescriptor::new(d).to_bytes();
        cged.resize(cged.len().next_multiple_of(4), 0);
        let adjustment = parse(b"brit", &brit, Some(&cged), Channels::Rgb);
        assert_eq!(adjustment, Adjustment::Unsupported { psd_key: "brit".into(), raw: brit.clone() });
        let mut doc = Document::with_background("Light", photosplice_geom::Size::new(8, 8), ColorMode::Rgb, SampleType::U8, photosplice_doc::Color::WHITE);
        let mut layer = Layer::new("Light 1", LayerContent::Adjustment(adjustment));
        layer.psd_blocks = vec![(*b"brit", std::sync::Arc::new(brit.clone())), (*b"CgEd", std::sync::Arc::new(cged.clone()))];
        doc.layers.push(layer);
        let block = |file: &PsdFile, key: &[u8; 4]| {
            let records = &file.layer_info.as_ref().unwrap().layers;
            records.iter().flat_map(|r| r.blocks.iter()).find(|b| b.key == *key).map(|b| b.data.clone())
        };
        let file = PsdFile::from_bytes(&crate::psd_export::document_to_psd(&doc).to_bytes().unwrap()).unwrap();
        let (restored, warnings) = crate::psd_import::psd_to_document(&file);
        assert!(warnings.iter().any(|w| w.contains("\"Light 1\"") && w.contains("Light settings")), "{warnings:?}");
        // Saved again unchanged, both blocks are written back byte for byte.
        let again = PsdFile::from_bytes(&crate::psd_export::document_to_psd(&restored).to_bytes().unwrap()).unwrap();
        assert_eq!(block(&again, b"brit").as_deref(), Some(&brit[..]));
        assert_eq!(block(&again, b"CgEd").as_deref(), Some(&cged[..]));
        // A plain Brightness/Contrast descriptor (ours, Lab or not) still reads as Brightness/Contrast.
        for lab in [false, true] {
            let plain = brightness_contrast_blocks(5.0, -2.0, false, lab);
            assert!(!is_extended_brit(Some(&plain[1].1)));
        }
    }

    fn cube_lookup_block(cube: &[u8]) -> Vec<u8> {
        let en = |t: &str, val: &str| Value::Enumerated { type_id: photosplice_psd::descriptor::Id::new(t), value: photosplice_psd::descriptor::Id::new(val) };
        let desc = Descriptor::new("null")
            .with("LUTFormat", en("LUTFormatType", "LUTFormatCUBE"))
            .with("LUT3DFileName", Value::Text(photosplice_psd::descriptor::UnicodeString::new_nul("domain.cube")))
            .with("LUT3DFileData", Value::RawData(cube.to_vec()));
        let mut block = vec![0, 1];
        block.extend(VersionedDescriptor::new(desc).to_bytes());
        block
    }

    fn identity_cube(domain: &str) -> Vec<u8> {
        format!("{domain}LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n").into_bytes()
    }

    /// Reference 27.11 with F(r,g,b) = (r, 0.25 + 0.5g, 0.125 + 0.25b): BGR data swaps the
    /// output red and blue, RGB table order the input axes (#9126).
    #[test]
    fn color_lookup_data_and_table_order_are_baked_in() {
        let f = |r: f32, g: f32, b: f32| [r, 0.25 + 0.5 * g, 0.125 + 0.25 * b];
        let mut cube = String::from("LUT_3D_SIZE 2\n");
        for i in 0..8 {
            let [r, g, b] = f((i & 1) as f32, (i >> 1 & 1) as f32, (i >> 2 & 1) as f32);
            cube.push_str(&format!("{r} {g} {b}\n"));
        }
        let en = |t: &str, val: &str| Value::Enumerated { type_id: photosplice_psd::descriptor::Id::new(t), value: photosplice_psd::descriptor::Id::new(val) };
        // The node at input (1, 0, 0) for each order.
        let cases = [
            ("rgbOrder", "bgrOrder", f(1.0, 0.0, 0.0)),
            ("bgrOrder", "bgrOrder", [0.125, 0.25, 1.0]),
            ("rgbOrder", "rgbOrder", f(0.0, 0.0, 1.0)),
            ("bgrOrder", "rgbOrder", [0.375, 0.25, 0.0]),
        ];
        for (data, table, want) in cases {
            let desc = Descriptor::new("null")
                .with("LUTFormat", en("LUTFormatType", "LUTFormatCUBE"))
                .with("dataOrder", en("colorLookupOrder", data))
                .with("tableOrder", en("colorLookupOrder", table))
                .with("LUT3DFileData", Value::RawData(cube.clone().into_bytes()));
            let mut block = vec![0, 1];
            block.extend(VersionedDescriptor::new(desc).to_bytes());
            let a = parse(b"clrL", &block, None, Channels::Rgb);
            let Adjustment::ColorLookup { lut: Some(t), size: 2, .. } = &a else { panic!("{a:?}") };
            assert_eq!(&t[3..6], &want, "data {data}, table {table}");
            // Saved with the default orders, the baked table reads back unchanged.
            let back = parse(b"clrL", &write(&a)[0].1, None, Channels::Rgb);
            let Adjustment::ColorLookup { lut: Some(b), .. } = &back else { panic!("{back:?}") };
            assert_eq!(b, t, "data {data}, table {table}");
        }
    }

    #[test]
    fn color_lookup_custom_domains_are_kept_unsupported() {
        let domains = ["DOMAIN_MIN 0 0 0\nDOMAIN_MAX 0.5 0.5 0.5\n", "DOMAIN_MIN 0 0.25 0\nDOMAIN_MAX 1 0.75 1\n", "LUT_3D_INPUT_RANGE 0 0.5\n"];
        for domain in domains {
            let raw = cube_lookup_block(&identity_cube(domain));
            let Adjustment::Unsupported { psd_key, raw: kept } = parse(b"clrL", &raw, None, Channels::Rgb) else {
                panic!("custom LUT domain was applied instead of kept unsupported: {domain}")
            };
            assert_eq!(psd_key, "clrL");
            assert_eq!(kept, raw);
            let reason = unreadable_reason(b"clrL", &raw).expect("custom domain has an explanation");
            assert!(reason.contains("DOMAIN_MIN") && reason.contains("DOMAIN_MAX"), "{reason}");
            assert!(reason.to_ascii_lowercase().contains("not supported"), "{reason}");
        }
    }

    #[test]
    fn color_lookup_default_domains_stay_supported() {
        for domain in ["", "DOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n"] {
            let raw = cube_lookup_block(&identity_cube(domain));
            assert!(matches!(parse(b"clrL", &raw, None, Channels::Rgb), Adjustment::ColorLookup { size: 2, .. }));
            assert_eq!(unreadable_reason(b"clrL", &raw), None);
        }
    }

    /// Only an older build's own unaligned `grdm` is matched: not today's block, nor one with
    /// another tail or name, in any document space.
    #[test]
    fn legacy_gradient_map_detection_matches_only_old_output() {
        let stops = vec![(0.0, [0.1, 0.2, 0.3]), (1.0, [1.0; 3])];
        let a = Adjustment::GradientMap { stops, reverse: true, dither: false, ink_stops: Vec::new(), source: None };
        for channels in [Channels::Rgb, Channels::Gray, Channels::Lab] {
            let [(_, data)] = write_in(&a, channels).try_into().unwrap();
            assert!(!is_unpadded_legacy_gradient_map(&data), "{channels:?}");
            let old = &data[..data.len() - 2];
            assert!(is_unpadded_legacy_gradient_map(old), "{channels:?}");
            let mut renamed = old.to_vec();
            renamed[9] = b'D';
            assert!(!is_unpadded_legacy_gradient_map(&renamed), "{channels:?}");
            let mut tail = old.to_vec();
            *tail.last_mut().unwrap() = 1;
            assert!(!is_unpadded_legacy_gradient_map(&tail), "{channels:?}");
        }
        assert!(!is_unpadded_legacy_gradient_map(&[0, 1, 0]));
        assert!(!is_unpadded_legacy_gradient_map(&[]));
    }

    #[test]
    fn roundtrips() {
        rt(Adjustment::Invert);
        rt(Adjustment::Threshold { level: 128.0 / 255.0 });
        rt(Adjustment::Posterize { levels: 4 });
        rt(Adjustment::BrightnessContrast { brightness: 20.0, contrast: -10.0, legacy: false });
        rt(Adjustment::BrightnessContrast { brightness: -150.0, contrast: 100.0, legacy: true });
        rt(Adjustment::HueSaturation { hue: 30.0, saturation: -20.0, lightness: 5.0, colorize: false, ranges: HueRange::defaults() });
        rt(Adjustment::HueSaturation { hue: 200.0, saturation: 50.0, lightness: 0.0, colorize: true, ranges: HueRange::defaults() });
        let mut ranges = HueRange::defaults();
        ranges[0] = HueRange { hue: 15.0, saturation: -40.0, lightness: 10.0, bounds: [-60.0, -20.0, 10.0, 30.0] };
        ranges[4].saturation = 25.0;
        rt(Adjustment::HueSaturation { hue: -10.0, saturation: 0.0, lightness: 0.0, colorize: false, ranges });
        rt(Adjustment::Exposure { exposure: 1.5, offset: -0.01, gamma: 0.9 });
        let lc = |a: u16, b: u16| LevelsChannel { in_black: f32::from(a) / 255.0, in_white: f32::from(b) / 255.0, gamma: 1.2, out_black: 0.0, out_white: 1.0 };
        rt(Adjustment::Levels {
            master: lc(10, 240),
            per_channel: [lc(0, 255), lc(5, 250), lc(20, 200)],
            space: ToneSpace::Rgb,
            black: LevelsChannel::default(),
        });
        let pts = |v: &[(u8, u8)]| v.iter().map(|&(i, o)| CurvePoint { input: f32::from(i) / 255.0, output: f32::from(o) / 255.0 }).collect::<Vec<_>>();
        rt(Adjustment::Curves {
            master: pts(&[(0, 0), (128, 150), (255, 255)]),
            per_channel: [pts(&[(0, 10), (255, 255)]), pts(&[(0, 0), (255, 245)]), pts(&[(0, 0), (64, 32), (255, 255)])],
            space: ToneSpace::Rgb,
            black: Vec::new(),
            pencil: false,
        });
        // CMYK ink curves and levels keep their black record.
        let ink = Adjustment::Curves {
            master: pts(&[(0, 0), (255, 255)]),
            per_channel: [pts(&[(0, 0), (255, 255)]), pts(&[(0, 30), (255, 255)]), pts(&[(0, 0), (255, 255)])],
            space: ToneSpace::Cmyk,
            black: pts(&[(0, 0), (128, 100), (255, 255)]),
            pencil: false,
        };
        let b = write(&ink);
        assert_eq!(parse(&b[0].0, &b[0].1, None, Channels::Cmyk), ink);
        let inkl = Adjustment::Levels { master: lc(0, 255), per_channel: [lc(0, 255), lc(5, 250), lc(0, 255)], space: ToneSpace::Cmyk, black: lc(30, 255) };
        let b = write(&inkl);
        assert_eq!(parse(&b[0].0, &b[0].1, None, Channels::Cmyk), inkl);
        rt(Adjustment::Unsupported { psd_key: "selc".into(), raw: vec![1, 2, 3] });
        rt(Adjustment::GradientMap {
            stops: vec![(0.0, [0.0, 0.0, 0.0]), (0.5, [1.0, 0.0, 0.0]), (1.0, [1.0, 1.0, 1.0])],
            reverse: true,
            dither: false,
            ink_stops: Vec::new(),
            source: None,
        });
        rt(Adjustment::GradientMap {
            stops: vec![(0.0, [0.0, 0.0, 0.0]), (1.0, [1.0, 1.0, 1.0])],
            reverse: false,
            dither: true,
            ink_stops: Vec::new(),
            source: None,
        });
        rt(Adjustment::SelectiveColor { relative: true, adjustments: std::array::from_fn(|r| [r as f32 * 10.0 - 40.0, 5.0, -100.0, 100.0]) });
        rt(Adjustment::SelectiveColor { relative: false, adjustments: [[0.0; 4]; 9] });
        rt(Adjustment::Vibrance { vibrance: 35.0, saturation: -12.0 });
        rt(Adjustment::Vibrance { vibrance: 0.0, saturation: 0.0 });
        rt(Adjustment::ColorBalance { shadows: [20.0, -10.0, 5.0], midtones: [-15.0, 10.0, 30.0], highlights: [0.0, 5.0, -100.0], preserve_luminosity: true });
        rt(Adjustment::ColorBalance { shadows: [0.0; 3], midtones: [100.0, 0.0, 0.0], highlights: [0.0; 3], preserve_luminosity: false });
        rt(Adjustment::BlackWhite { weights: [40.0, 60.0, 40.0, 60.0, 20.0, 80.0], tint: None });
        rt(Adjustment::BlackWhite { weights: [-200.0, 300.0, 0.0, 10.0, 90.0, 30.0], tint: Some([0.9, 0.7, 0.5]) });
        let q = |v: u16| f32::from(v) / 65535.0;
        // Photo Filter colours go through a Lab colour structure (hundredths): back within
        // half a level, the rest exact.
        for (color, density, preserve_luminosity) in [([q(60000), q(30000), q(0)], 0.25, true), ([q(0), q(40000), q(65535)], 1.0, false)] {
            let a = Adjustment::PhotoFilter { color, density, preserve_luminosity };
            let [(key, data)] = write(&a).try_into().unwrap();
            let Adjustment::PhotoFilter { color: c, density: d, preserve_luminosity: p } = parse(&key, &data, None, Channels::Rgb) else { panic!("{a:?}") };
            assert!(c.iter().zip(color).all(|(x, y)| (x - y).abs() < 0.5 / 255.0), "{c:?} vs {color:?}");
            assert_eq!((d, p), (density, preserve_luminosity));
        }
        rt(Adjustment::ChannelMixer { matrix: [[0.5, 0.3, 0.2, 0.0], [0.1, 0.8, 0.1, 0.05], [0.0, 0.2, 0.9, -0.05]], monochrome: false, cmyk: None });
        rt(Adjustment::ChannelMixer { matrix: [[0.4, 0.4, 0.2, 0.1], [0.0, 1.0, 0.0, 0.0], [-2.0, 0.0, 2.0, 0.0]], monochrome: true, cmyk: None });
        let id = photosplice_cms::lutfile::LutFile::identity(5);
        rt(Adjustment::ColorLookup { name: "Look.cube".into(), lut: Some(std::sync::Arc::new(id.data)), size: 5, tetrahedral: false, dither: true });
    }

    #[test]
    fn selective_color_synthetic_block() {
        // Absolute; reds = (+10, -20, +30, -40), blacks = (0, 0, 0, 25).
        let mut d = vec![0, 1, 0, 1];
        d.extend([0u8; 8]);
        for r in 0..9 {
            let rec: [i16; 4] = match r {
                0 => [10, -20, 30, -40],
                8 => [0, 0, 0, 25],
                _ => [0; 4],
            };
            for x in rec {
                d.extend(x.to_be_bytes());
            }
        }
        let a = parse(b"selc", &d, None, Channels::Rgb);
        let Adjustment::SelectiveColor { relative, adjustments } = &a else { panic!("{a:?}") };
        assert!(!relative);
        assert_eq!(adjustments[0], [10.0, -20.0, 30.0, -40.0]);
        assert_eq!(adjustments[8], [0.0, 0.0, 0.0, 25.0]);
        // Written back byte-exact.
        assert_eq!(write(&a)[0].1, d);
    }

    #[test]
    fn color_lookup_synthetic_block() {
        let cube = b"TITLE \"t\"\nLUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
        let en = |t: &str, val: &str| Value::Enumerated { type_id: photosplice_psd::descriptor::Id::new(t), value: photosplice_psd::descriptor::Id::new(val) };
        let desc = Descriptor::new("null")
            .with("lookupType", en("colorLookupType", "3DLUT"))
            .with("NM  ", Value::Text(photosplice_psd::descriptor::UnicodeString::new_nul("Id")))
            .with("Dthr", Value::Boolean(true))
            .with("LUTFormat", en("LUTFormatType", "LUTFormatCUBE"))
            .with("LUT3DFileData", Value::RawData(cube.to_vec()));
        let mut d = vec![0, 1];
        d.extend(VersionedDescriptor::new(desc).to_bytes());
        let a = parse(b"clrL", &d, None, Channels::Rgb);
        let Adjustment::ColorLookup { name, lut: Some(t), size: 2, dither: true, .. } = &a else { panic!("{a:?}") };
        assert_eq!(name, "Id");
        assert_eq!(&t[..6], &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        // A lookup with no table and no profile (none chosen yet) is the identity, not unreadable.
        let mut p = vec![0, 1];
        p.extend(VersionedDescriptor::new(Descriptor::new("null").with("lookupType", en("colorLookupType", "abstractProfile"))).to_bytes());
        assert!(matches!(parse(b"clrL", &p, None, Channels::Rgb), Adjustment::ColorLookup { lut: None, size: 0, .. }));
        assert_eq!(unreadable_reason(b"clrL", &p), None);
        let mut empty = vec![0, 1];
        empty.extend(VersionedDescriptor::new(Descriptor::new("null")).to_bytes());
        assert!(matches!(parse(b"clrL", &empty, None, Channels::Rgb), Adjustment::ColorLookup { lut: None, .. }));
        // A device-link profile is sampled into a table.
        let mut link = photosplice_cms::Builtin::Srgb.profile().clone();
        link.class = photosplice_cms::ProfileClass::DeviceLink;
        link.description = "Swap".into();
        let id = || photosplice_cms::pipeline::Stage::Curves(vec![photosplice_cms::Curve::Identity; 3]);
        let swap = photosplice_cms::pipeline::Stage::Matrix { rows: 3, cols: 3, m: vec![0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0], offset: vec![0.0; 3] };
        link.a2b = [Some(photosplice_cms::profile::Lut { kind: photosplice_cms::profile::LutKind::Ab, inputs: 3, outputs: 3, stages: vec![id(), swap, id()] }), None, None];
        let icc = link.with_encoded_bytes().to_bytes();
        let with_profile = |icc: Vec<u8>| {
            let mut v = vec![0, 1];
            v.extend(VersionedDescriptor::new(Descriptor::new("null").with("lookupType", en("colorLookupType", "deviceLinkProfile")).with("profile", Value::RawData(icc))).to_bytes());
            v
        };
        let a = parse(b"clrL", &with_profile(icc.to_vec()), None, Channels::Rgb);
        let Adjustment::ColorLookup { lut: Some(t), size: 33, .. } = &a else { panic!("{a:?}") };
        let red = &t[32 * 3..][..3];
        assert!((red[0]).abs() < 1e-3 && (red[2] - 1.0).abs() < 1e-3, "{red:?}");
        // Each way a lookup can't be read has a reason for the import warning (#1763).
        assert_eq!(unreadable_reason(b"clrL", &d), None);
        let display = with_profile(photosplice_cms::Builtin::Srgb.profile().to_bytes().to_vec());
        assert!(matches!(parse(b"clrL", &display, None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(unreadable_reason(b"clrL", &display).unwrap().contains("colour profile"));
        assert!(unreadable_reason(b"clrL", &[0]).unwrap().contains("truncated"));
        assert!(unreadable_reason(b"clrL", &[0, 2, 0, 0]).unwrap().contains("version 2"));
        assert!(unreadable_reason(b"clrL", &[0, 1, 9]).unwrap().contains("unreadable settings"));
        let bad = Descriptor::new("null").with("LUTFormat", en("LUTFormatType", "LUTFormat3DL")).with("LUT3DFileData", Value::RawData(b"not a lut".to_vec()));
        let mut b = vec![0, 1];
        b.extend(VersionedDescriptor::new(bad).to_bytes());
        assert!(matches!(parse(b"clrL", &b, None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(unreadable_reason(b"clrL", &b).unwrap().contains("3DL LUT can't be read"), "{:?}", unreadable_reason(b"clrL", &b));
        assert_eq!(label(b"clrL"), "Color Lookup");
        assert!(matches!(parse(b"clrL", &[0, 1, 9], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(matches!(parse(b"selc", &[0, 1, 0, 0], None, Channels::Rgb), Adjustment::Unsupported { .. }));
    }

    #[test]
    fn malformed_falls_back_to_unsupported() {
        assert!(matches!(parse(b"levl", &[0, 2, 1], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(matches!(parse(b"curv", &[0, 0, 9], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(matches!(parse(b"thrs", &[], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(matches!(parse(b"blnc", &[0; 18], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(matches!(parse(b"vibA", &[0, 0, 0, 15, 0], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(matches!(parse(b"blwh", &[], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(matches!(parse(b"mixr", &[0, 2, 0, 0], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        // A CMYK mixer (black source used) reads as CMYK records in CMYK documents and stays raw
        // in multichannel ones; our own RGB layout maps.
        let mut cmyk = i16s(&[1, 0]);
        for r in 0..4 {
            cmyk.extend(i16s(&std::array::from_fn::<i16, 5, _>(|k| if k == r { 100 } else { 0 })));
        }
        assert!(matches!(parse(b"mixr", &cmyk, None, Channels::Cmyk), Adjustment::ChannelMixer { .. }));
        assert!(matches!(parse(b"mixr", &cmyk, None, Channels::Other), Adjustment::Unsupported { .. }));
        let ours = write(&Adjustment::ChannelMixer { matrix: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]], monochrome: false, cmyk: None });
        assert!(matches!(parse(b"mixr", &ours[0].1, None, Channels::Cmyk), Adjustment::ChannelMixer { .. }));
        assert!(matches!(parse(b"mixr", &ours[0].1, None, Channels::Other), Adjustment::ChannelMixer { .. }));
        assert!(matches!(parse(b"mixr", &[0, 1, 0, 0, 0, 100], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        // Photo Filter: unknown version, HSB colour space, out-of-range version-3 XYZ, truncated.
        assert!(matches!(parse(b"phfl", &[0, 4, 0, 0], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        assert!(matches!(parse(b"phfl", &[0, 2, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 25, 1], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        for bad in [[200_000u32, 0, 0], [0, u32::MAX, 0]] {
            let mut xyz = vec![0, 3];
            for x in bad {
                xyz.extend(x.to_be_bytes());
            }
            xyz.extend([0, 0, 0, 25, 1]);
            assert!(matches!(parse(b"phfl", &xyz, None, Channels::Rgb), Adjustment::Unsupported { .. }));
        }
        assert!(matches!(parse(b"phfl", &[0, 2, 0, 0, 0, 0], None, Channels::Rgb), Adjustment::Unsupported { .. }));
        // Arbitrary bytes never panic, whatever the key.
        for key in ADJUSTMENT_KEYS {
            for len in 0..64usize {
                let d: Vec<u8> = (0..len).map(|i| (i * 37 + len) as u8).collect();
                let _ = parse(key, &d, Some(&d), Channels::Rgb);
                let _ = parse(key, &d, None, Channels::Other);
            }
        }
    }

    fn i16s(v: &[i16]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_be_bytes()).collect()
    }

    /// Hand-built blocks laid out per the Adobe spec (no file written by Photoshop involved).
    #[test]
    fn color_balance_golden_block() {
        let mut d = i16s(&[-30, 20, 0, 10, -5, 100, 0, 0, -100]);
        d.extend([1, 0]);
        let a = parse(b"blnc", &d, None, Channels::Rgb);
        assert_eq!(
            a,
            Adjustment::ColorBalance { shadows: [-30.0, 20.0, 0.0], midtones: [10.0, -5.0, 100.0], highlights: [0.0, 0.0, -100.0], preserve_luminosity: true }
        );
        assert_eq!(write(&a), vec![(*b"blnc", d.clone())]);
        // The 19-byte form (no trailing pad) parses the same.
        assert_eq!(parse(b"blnc", &d[..19], None, Channels::Rgb), a);
    }

    #[test]
    fn photo_filter_golden_blocks() {
        // Version 2, RGB colour structure (65535, 32768, 0), density 40 %, preserve luminosity.
        let mut v2 = i16s(&[2, 0]);
        v2.extend([0xff, 0xff, 0x80, 0x00, 0, 0, 0, 0]);
        v2.extend(40u32.to_be_bytes());
        v2.extend([1, 0, 0, 0]);
        assert_eq!(v2.len(), 20, "Photo Filter must occupy 20 bytes");
        assert_eq!(&v2[17..], &[0, 0, 0], "padding is included inside the block length");
        let a = parse(b"phfl", &v2, None, Channels::Rgb);
        let Adjustment::PhotoFilter { color, density, preserve_luminosity: true } = a else { panic!("{a:?}") };
        assert_eq!(color, [1.0, 32768.0 / 65535.0, 0.0]);
        assert_eq!(density, 0.4);
        // Written back as Reference writes it: version 2 with a Lab colour structure.
        let w = &write(&a)[0].1;
        assert_eq!((&w[..4], &w[12..]), (&[0u8, 2, 0, 7][..], &v2[12..]), "{w:?}");
        let Adjustment::PhotoFilter { color: back, .. } = parse(b"phfl", w, None, Channels::Rgb) else { panic!() };
        assert!(back.iter().zip(color).all(|(b, c)| (b - c).abs() < 0.5 / 255.0), "{back:?}");
        // Older PhotoSplice files used only one padding byte (18 bytes); keep importing them,
        // but never produce that Photoshop-incompatible length again.
        assert_eq!(parse(b"phfl", &v2[..18], None, Channels::Rgb), a);
        for preserve_luminosity in [false, true] {
            for density in [0.0, 0.14, 1.0] {
                let adjustment = Adjustment::PhotoFilter { color: [0.8, 0.4, 0.2], density, preserve_luminosity };
                let blocks = write(&adjustment);
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].0, *b"phfl");
                assert_eq!(blocks[0].1.len(), 20);
                assert_eq!(&blocks[0].1[17..], &[0, 0, 0]);
                let Adjustment::PhotoFilter { color, density: read_density, preserve_luminosity: read_preserve } =
                    parse(b"phfl", &blocks[0].1, None, Channels::Rgb)
                else {
                    panic!("written phfl must parse")
                };
                assert!(color.iter().zip([0.8, 0.4, 0.2]).all(|(got, expected)| (got - expected).abs() <= 0.5 / 255.0), "{color:?}");
                assert!((read_density - density).abs() < 0.00001);
                assert_eq!(read_preserve, preserve_luminosity);
            }
        }
        // Version 2, Lab colour structure: L 50, a 0, b 0 is mid gray.
        let mut lab = i16s(&[2, 7, 5000, 0, 0, 0]);
        lab.extend(25u32.to_be_bytes());
        lab.push(0);
        let Adjustment::PhotoFilter { color, density, preserve_luminosity: false } = parse(b"phfl", &lab, None, Channels::Rgb) else { panic!() };
        assert!(color.iter().all(|c| (c - 0.466).abs() < 0.01), "{color:?}");
        assert_eq!(density, 0.25);
        // Version 3: XYZ relative to the D50 white, 1.0 = 32768. White is (32768, 32768, 32768).
        let v3 = phfl_v3([32768, 32768, 32768], 100, true);
        let Adjustment::PhotoFilter { color, density, preserve_luminosity: true } = parse(b"phfl", &v3, None, Channels::Rgb) else { panic!() };
        assert!(color.iter().all(|c| (c - 1.0).abs() < 0.005), "{color:?}");
        assert_eq!(density, 1.0);
        // Photoshop's Warming Filter (85) preset, sRGB #EC8A00: the CS2 file of #4940 stores it
        // relative to the D50 white as (15548, 12029, 0).
        let Adjustment::PhotoFilter { color, density, preserve_luminosity: false } =
            parse(b"phfl", &phfl_v3([15548, 12029, 0], 25, false), None, Channels::Rgb)
        else {
            panic!()
        };
        let expected = [0xecu8, 0x8a, 0x00].map(|v| f32::from(v) / 255.0);
        assert!(color.iter().zip(expected).all(|(got, want)| (got - want).abs() < 1.5 / 255.0), "{color:?}");
        assert_eq!(density, 0.25);
        // The block from #3777 (Photoshop CS2): the Yellow filter preset, #F9E31C, density 63 %.
        let issue = [0, 3, 0, 0, 0x5e, 0x7f, 0, 0, 0x61, 0xaa, 0, 0, 0x0e, 0xf3, 0, 0, 0, 0x3f, 1, 0];
        let Adjustment::PhotoFilter { color, density, preserve_luminosity: true } = parse(b"phfl", &issue, None, Channels::Rgb) else { panic!() };
        let expected = [0xf9u8, 0xe3, 0x1c].map(|v| f32::from(v) / 255.0);
        assert!(color.iter().zip(expected).all(|(got, want)| (got - want).abs() < 1.5 / 255.0), "{color:?}");
        assert_eq!(density, 0.63);
        // Cooling Filter (82) from #4940: a deep blue outside sRGB; its Z stays under the 2.0
        // garbage guard and the colour clamps to (0, 181, 255).
        let Adjustment::PhotoFilter { color: cooling, density, preserve_luminosity: true } =
            parse(b"phfl", &phfl_v3([5327, 9584, 65357], 72, true), None, Channels::Rgb)
        else {
            panic!("Cooling Filter (82) must parse")
        };
        let expected = [0u8, 181, 255].map(|v| f32::from(v) / 255.0);
        assert!(cooling.iter().zip(expected).all(|(got, want)| (got - want).abs() < 1.5 / 255.0), "{cooling:?}");
        assert_eq!(density, 0.72);
        // The 19-byte form (no trailing pad) parses the same.
        assert_eq!(parse(b"phfl", &issue[..19], None, Channels::Rgb), parse(b"phfl", &issue, None, Channels::Rgb));
        // Version 3 is read, never written: an edited filter is saved as version 2 and keeps its colour.
        let a = parse(b"phfl", &issue, None, Channels::Rgb);
        let w = write(&a);
        assert_eq!(&w[0].1[..2], &[0, 2]);
        let Adjustment::PhotoFilter { color: back, .. } = parse(b"phfl", &w[0].1, None, Channels::Rgb) else { panic!() };
        assert!(back.iter().zip(color).all(|(b, c)| (b - c).abs() <= 0.5 / 255.0), "{back:?}");
    }

    /// A version 3 Photo Filter block: version, three u32 XYZ components, density, flag, pad.
    fn phfl_v3(xyz: [u32; 3], density: u32, preserve_luminosity: bool) -> Vec<u8> {
        let mut d = vec![0, 3];
        for x in xyz {
            d.extend(x.to_be_bytes());
        }
        d.extend(density.to_be_bytes());
        d.extend([u8::from(preserve_luminosity), 0]);
        d
    }

    #[test]
    fn channel_mixer_golden_blocks() {
        // RGB: red = 100 % R + 20 % const; green = 50 % R + 50 % G; blue = -50 % G + 150 % B - 10 % const.
        let mut d = i16s(&[1, 0]);
        d.extend(i16s(&[100, 0, 0, 0, 20, 50, 50, 0, 0, 0, 0, -50, 150, 0, -10]));
        let a = parse(b"mixr", &d, None, Channels::Rgb);
        assert_eq!(a, Adjustment::ChannelMixer { matrix: [[1.0, 0.0, 0.0, 0.2], [0.5, 0.5, 0.0, 0.0], [0.0, -0.5, 1.5, -0.1]], monochrome: false, cmyk: None });
        // Written with the trailing gray record (a copy of the first row).
        let w = write(&a);
        assert_eq!(w[0].1[..d.len()], d[..]);
        assert_eq!(w[0].1[d.len()..], i16s(&[100, 0, 0, 0, 20])[..]);
        // Monochrome with only the gray record: 30/59/11.
        let mut m = i16s(&[1, 1]);
        m.extend(i16s(&[30, 59, 11, 0, 0]));
        let Adjustment::ChannelMixer { matrix, monochrome: true, .. } = parse(b"mixr", &m, None, Channels::Rgb) else { panic!() };
        assert_eq!(matrix[0], [0.3, 0.59, 0.11, 0.0]);
    }

    fn vdesc(d: Descriptor) -> Vec<u8> {
        VersionedDescriptor::new(d).to_bytes()
    }

    /// psd-tools fill_adjustments.psd: Reference's Warming Filter (85) stores Lab 67.06 / 32 / 120,
    /// outside sRGB. It reads back as the same block, and renders clipped as Reference draws it.
    #[test]
    fn photo_filter_lab_outside_srgb_round_trips() {
        let block = [0, 2, 0, 7, 0x1a, 0x32, 0x0c, 0x80, 0x2e, 0xe0, 0, 0, 0, 0, 0, 0x19, 1, 0, 0, 0];
        let a = parse(b"phfl", &block, None, Channels::Rgb);
        let Adjustment::PhotoFilter { color, density, preserve_luminosity: true } = &a else { panic!("{a:?}") };
        assert!(color[2] < 0.0 && (density - 0.25).abs() < 1e-6, "{color:?}");
        let [(key, data)] = &write(&a)[..] else { panic!() };
        assert_eq!((key, &data[..]), (b"phfl", &block[..]));
    }

    /// psd-tools curves_rgb / curves_cmyk / curves_grayscale: Reference's blocks (only the edited
    /// curves, then the 'Crv ' section, zero-padded to four bytes) come back byte for byte.
    /// Reference refuses a CMYK block of all five curves, and one padded to two bytes.
    #[test]
    fn curves_golden_blocks() {
        let hex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
        for (channels, block) in [
            (Channels::Rgb, "0000010000000900040003001a0054003700aa00ab00ff00ff000300000000006e00a700a600ff43727620000400000002000000040003001a0054003700aa00ab00ff00ff0003000300000000006e00a700a600ff000000"),
            (Channels::Cmyk, "0000010000000b00020000000000ff009f0003000000000064008200ff00ff0004000000000036005800dd00c600ff00ff43727620000400000003000000020000000000ff009f00010003000000000064008200ff00ff00030004000000000036005800dd00c600ff00ff00"),
            (Channels::Cmyk, "0000010000000e00020000009500ff00ff00040000000000ff0078003600a700ff00ff00040000000000410038007800aa00ff00ff43727620000400000003000100020000009500ff00ff000200040000000000ff0078003600a700ff00ff000300040000000000410038007800aa00ff00ff00"),
            (Channels::Gray, "0000010000000200020000000000ff009f43727620000400000001000100020000000000ff009f00"),
            (Channels::Gray, "0000010000000043727620000400000000000000"),
        ] {
            let block = hex(block);
            let a = parse(b"curv", &block, None, channels);
            let out = write_in(&a, channels);
            let [(key, data)] = &out[..] else { panic!("{out:?}") };
            assert_eq!(key, b"curv");
            assert_eq!(*data, block, "{a:?}");
        }
    }

    #[test]
    fn vibrance_golden_block() {
        let d = vdesc(Descriptor::new("null").with("vibrance", Value::Integer(-40)).with("Strt", Value::Integer(25)));
        assert_eq!(&d[..4], &[0, 0, 0, 16], "descriptor version 16");
        assert_eq!(parse(b"vibA", &d, None, Channels::Rgb), Adjustment::Vibrance { vibrance: -40.0, saturation: 25.0 });
        // Photoshop omits zero values.
        let only = vdesc(Descriptor::new("null").with("Strt", Value::Integer(10)));
        assert_eq!(parse(b"vibA", &only, None, Channels::Rgb), Adjustment::Vibrance { vibrance: 0.0, saturation: 10.0 });
        // Other descriptor versions are rejected (kept raw).
        let mut v = d.clone();
        v[3] = 17;
        assert!(matches!(parse(b"vibA", &v, None, Channels::Rgb), Adjustment::Unsupported { .. }));
    }

    #[test]
    fn black_white_golden_block() {
        let tint = Descriptor::new("RGBC").with("Rd  ", Value::Double(255.0)).with("Grn ", Value::Double(127.5)).with("Bl  ", Value::Double(0.0));
        let mut desc = Descriptor::new("null");
        for (k, w) in BW_KEYS.iter().zip([10, 20, 30, 40, 50, 60]) {
            desc = desc.with(k, Value::Integer(w));
        }
        let d = vdesc(
            desc.clone().with("useTint", Value::Boolean(true)).with("tintColor", Value::Descriptor(tint.clone())).with("bwPresetKind", Value::Integer(1)),
        );
        let a = parse(b"blwh", &d, None, Channels::Rgb);
        assert_eq!(a, Adjustment::BlackWhite { weights: [10.0, 20.0, 30.0, 40.0, 50.0, 60.0], tint: Some([1.0, 0.5, 0.0]) });
        // useTint off: no tint, even with a stored colour.
        let off = vdesc(desc.with("useTint", Value::Boolean(false)).with("tintColor", Value::Descriptor(tint)));
        assert!(matches!(parse(b"blwh", &off, None, Channels::Rgb), Adjustment::BlackWhite { tint: None, .. }));
        // Missing weights take Photoshop's defaults.
        let empty = vdesc(Descriptor::new("null"));
        assert_eq!(parse(b"blwh", &empty, None, Channels::Rgb), Adjustment::BlackWhite { weights: BW_DEFAULT, tint: None });
    }

    #[test]
    fn degenerate_adjustments_still_get_an_encoding() {
        // Gradient maps with fewer than two stops render as gray (none) or one colour.
        for (stops, want) in
            [(vec![], vec![(0.0, [0.0; 3]), (1.0, [1.0; 3])]), (vec![(0.3, [0.2, 0.4, 0.6])], vec![(0.0, [0.2, 0.4, 0.6]), (1.0, [0.2, 0.4, 0.6])])]
        {
            let b = write(&Adjustment::GradientMap { stops, reverse: true, dither: false, ink_stops: Vec::new(), source: None });
            let back = parse(&b[0].0, &b[0].1, None, Channels::Rgb);
            let Adjustment::GradientMap { stops, reverse: true, .. } = back else { panic!("{back:?}") };
            assert_eq!(stops.len(), want.len());
            for (s, w) in stops.iter().zip(&want) {
                assert!((s.0 - w.0).abs() < 1e-6 && (0..3).all(|k| (s.1[k] - w.1[k]).abs() < 1e-4), "{s:?} vs {w:?}");
            }
        }
        // A colour lookup with a bad table becomes an identity cube, without dither.
        {
            let lut = Some(std::sync::Arc::new(vec![0.5; 7]));
            let b = write(&Adjustment::ColorLookup { name: "L".into(), lut, size: 3, tetrahedral: false, dither: true });
            let back = parse(&b[0].0, &b[0].1, None, Channels::Rgb);
            let Adjustment::ColorLookup { lut: Some(t), size: 2, dither: false, name, .. } = back else { panic!("{back:?}") };
            assert_eq!(name, "L");
            assert_eq!(*t, photosplice_cms::lutfile::LutFile::identity(2).data);
        }
        // One without a table is written as Reference writes a fresh Color Lookup layer.
        for (lut, size) in [(None, 3), (Some(std::sync::Arc::new(vec![0.5; 81])), 0)] {
            let b = write(&Adjustment::ColorLookup { name: "L".into(), lut, size, tetrahedral: false, dither: true });
            let fresh = [0, 1, 0, 0, 0, 16, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, b'n', b'u', b'l', b'l', 0, 0, 0, 0];
            assert_eq!(b, vec![(*b"clrL", fresh.to_vec())]);
            assert!(matches!(parse(b"clrL", &b[0].1, None, Channels::Rgb), Adjustment::ColorLookup { lut: None, size: 0, .. }));
        }
        // Every kind except a malformed Unsupported key has an encoding.
        assert!(write(&Adjustment::Unsupported { psd_key: "abc".into(), raw: vec![] }).is_empty());
    }

    #[test]
    fn non_rgb_ignores_channel_records() {
        let lc = LevelsChannel { in_black: 0.1, ..Default::default() };
        let a = Adjustment::Levels {
            master: LevelsChannel::default(),
            per_channel: [lc.clone(), lc.clone(), lc],
            space: ToneSpace::Rgb,
            black: LevelsChannel::default(),
        };
        let b = write(&a);
        match parse(&b[0].0, &b[0].1, None, Channels::Other) {
            Adjustment::Levels { per_channel, .. } => assert_eq!(per_channel, <[LevelsChannel; 3]>::default()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gray_uses_first_channel_record_for_all() {
        let lc = LevelsChannel { in_black: 44.0 / 255.0, ..Default::default() };
        let a = Adjustment::Levels {
            master: LevelsChannel::default(),
            per_channel: [lc.clone(), Default::default(), Default::default()],
            space: ToneSpace::Rgb,
            black: LevelsChannel::default(),
        };
        let b = write(&a);
        match parse(&b[0].0, &b[0].1, None, Channels::Gray) {
            Adjustment::Levels { per_channel, .. } => assert_eq!(per_channel, [lc.clone(), lc.clone(), lc]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn legacy_brit_without_cged() {
        let a = parse(b"brit", &[0, 10, 0xff, 0xf6, 0, 127, 0], None, Channels::Rgb);
        assert_eq!(a, Adjustment::BrightnessContrast { brightness: 10.0, contrast: -10.0, legacy: true });
    }

    /// A Gradient Map read from Reference's block (version 3, Perceptual, smoothness, CMYK and
    /// Lab stops, noise settings kept from the dialog) is written back as that block; edited
    /// stops are written as stops.
    #[test]
    fn gradient_map_is_written_as_its_definition() {
        let mut v = Vec::new();
        put16(&mut v, 3);
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(b"Perc");
        let name: Vec<u16> = "oracle".encode_utf16().chain(std::iter::once(0)).collect();
        v.extend_from_slice(&(name.len() as u32).to_be_bytes());
        name.iter().for_each(|u| put16(&mut v, *u));
        put16(&mut v, 3);
        for (loc, mid, space, c) in
            [(0u32, 50u32, 2u16, [0u16, 0, 0xb717, 0x97a7]), (2048, 30, 7, [5000, 2000, 0xf830, 0]), (4096, 50, 0, [0xffff, 0xf0ef, 0xa09f, 0])]
        {
            v.extend_from_slice(&loc.to_be_bytes());
            v.extend_from_slice(&mid.to_be_bytes());
            put16(&mut v, space);
            c.iter().for_each(|x| put16(&mut v, *x));
            put16(&mut v, 0);
        }
        put16(&mut v, 2);
        for (loc, mid, op) in [(0u32, 50u32, 255u16), (4096, 40, 128)] {
            v.extend_from_slice(&loc.to_be_bytes());
            v.extend_from_slice(&mid.to_be_bytes());
            put16(&mut v, op);
        }
        for x in [2u16, 3072, 32, 0] {
            put16(&mut v, x);
        }
        v.extend_from_slice(&0x2600_9a2eu32.to_be_bytes());
        for x in [0u16, 1] {
            put16(&mut v, x);
        }
        v.extend_from_slice(&2048u32.to_be_bytes());
        put16(&mut v, 3);
        for x in [0u16, 0, 0, 0, 0x8000, 0x8000, 0x8000, 0x8000] {
            put16(&mut v, x);
        }
        v.extend_from_slice(&0u32.to_be_bytes());
        for channels in [Channels::Rgb, Channels::Cmyk, Channels::Gray, Channels::Lab] {
            let a = parse(b"grdm", &v, None, channels);
            let Adjustment::GradientMap { source: Some(_), stops, .. } = &a else { panic!("{a:?}") };
            assert!(stops.len() > 3, "baked");
            assert_eq!(write_in(&a, channels), vec![(*b"grdm", v.clone())], "{channels:?}");
        }
        // Reverse and Dither are the map's own.
        let Adjustment::GradientMap { stops, ink_stops, source, .. } = parse(b"grdm", &v, None, Channels::Cmyk) else { panic!() };
        let flipped = Adjustment::GradientMap { stops: stops.clone(), reverse: true, dither: true, ink_stops: ink_stops.clone(), source: source.clone() };
        let written = write(&flipped);
        assert_eq!(written[0].1.get(2..4), Some(&[1u8, 1][..]));
        assert_eq!(written[0].1.get(4..), v.get(4..));
        // Edited: the stops, version 1 (Classic, no smoothness).
        let mut edited = stops;
        edited[0].1 = [1.0, 0.0, 0.0];
        let a = Adjustment::GradientMap { stops: edited, reverse: false, dither: false, ink_stops: Vec::new(), source };
        let w = write(&a);
        assert_eq!(be16(&w[0].1, 0), Some(1));
        assert_ne!(w[0].1, v);
    }

    /// A noise Gradient Map is written back with its noise settings.
    #[test]
    fn noise_gradient_map_is_written_as_its_definition() {
        let mut v = write_gradient_map(&[], false, false);
        // Form 1 (noise), seed, transparency and restrict flags, roughness, HSB.
        let tail = v.len() - 4 - 16 - 2 - 4 - 2 - 2 - 4 - 2;
        v[tail..tail + 2].copy_from_slice(&1u16.to_be_bytes());
        v[tail + 2..tail + 6].copy_from_slice(&1_234_567u32.to_be_bytes());
        v[tail + 6..tail + 8].copy_from_slice(&1u16.to_be_bytes());
        v[tail + 10..tail + 14].copy_from_slice(&3000u32.to_be_bytes());
        v[tail + 14..tail + 16].copy_from_slice(&4u16.to_be_bytes());
        let a = parse(b"grdm", &v, None, Channels::Rgb);
        let Adjustment::GradientMap { source: Some(src), stops, .. } = &a else { panic!("{a:?}") };
        assert_eq!(src.form, GradientForm::Noise);
        assert_eq!(stops.len(), crate::noise_gradient::ENTRIES);
        assert_eq!(write(&a), vec![(*b"grdm", v)]);
    }
}
