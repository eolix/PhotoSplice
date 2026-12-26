//! Spot inks printed over an RGB or CMYK image, as Reference previews them (and as Merge Spot Channel
//! bakes them in), measured on Reference's Merge Spot Channel.
//!
//! A channel value `v` (1 = solid ink) is first taken through the Spot dot gain of the colour
//! settings: the ink covers `k = 1 − (1 − v)^γ` of the paper, where `γ` is the dot gain's gray
//! curve (Dot Gain 20 % ≈ 1.732, Dot Gain 15 % ≈ 1.515). The ink then lands in linear light: a
//! transparent ink (solidity 0) multiplies the colour below, a solid one replaces it, and
//! solidity mixes the two: `(1 − k)·p + k·(s·c + (1 − s)·p·c)`. Over the kit's six colour bands,
//! two inks and five solidities this is within 2 levels of Reference at 8 bits (mean 0.17).
//!
//! Over a CMYK image the same formula runs per ink channel, on the printed reflectance each
//! ink amount `a` leaves after the same dot gain, `(1 − a)^γ`, in place of linear light; the ink
//! is its colour separated into the document's CMYK. Over the kit's six CMYK bands, three inks
//! and three solidities this is within 1.6 levels of Reference (mean 0.17). Reference offers no
//! Merge Spot Channel in Grayscale.
//!
//! Reference keeps the inks out of the composite it stores in a PSD, so the compositor's
//! flatten never applies them; the canvas does, and Merge Spot Channel.

/// Reference's Dot Gain 20 % curve as a gamma (the default Spot dot gain of its North America
/// presets; the fit to kit 92 is 1.732–1.74).
pub const DOT_GAIN_20_GAMMA: f32 = 1.732;
/// Dot Gain 15 % (Reference's Europe presets).
pub const DOT_GAIN_15_GAMMA: f32 = 1.515;

/// The share of the paper channel value `v` (1 = solid ink) covers after dot gain `gamma`.
pub fn ink_coverage(v: f32, gamma: f32) -> f32 {
    let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    1.0 - (1.0 - v).powf(safe_gamma(gamma))
}

/// Ink `ink` (linear RGB) of `solidity` (0 = transparent, 1 = opaque) covering `k` of the linear
/// RGB colour `p`.
pub fn ink_over(p: [f32; 3], ink: [f32; 3], solidity: f32, k: f32) -> [f32; 3] {
    let s = if solidity.is_finite() { solidity.clamp(0.0, 1.0) } else { 0.0 };
    let k = if k.is_finite() { k.clamp(0.0, 1.0) } else { 0.0 };
    std::array::from_fn(|j| (1.0 - k) * p[j] + k * (s * ink[j] + (1.0 - s) * p[j] * ink[j]))
}

/// An ink amount `a` (1 = full ink) as the reflectance it prints after dot gain `gamma`, the
/// space spot inks land in over CMYK channels.
pub fn ink_reflectance(a: f32, gamma: f32) -> f32 {
    let a = if a.is_finite() { a.clamp(0.0, 1.0) } else { 0.0 };
    (1.0 - a).powf(safe_gamma(gamma))
}

/// Inverse of [`ink_reflectance`]: the ink amount printing reflectance `r`.
pub fn reflectance_ink(r: f32, gamma: f32) -> f32 {
    let r = if r.is_finite() { r.clamp(0.0, 1.0) } else { 1.0 };
    1.0 - r.powf(1.0 / safe_gamma(gamma))
}

fn safe_gamma(gamma: f32) -> f32 {
    if gamma.is_finite() && gamma > 0.0 { gamma } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kit 92's white band under the cyan ink: Reference's coverage at 1/8, 1/4, 1/2 and 3/4
    /// density, read off the red channel (the ink has no red) in linear light.
    #[test]
    fn coverage_follows_the_dot_gain_curve() {
        for (v, reference) in [(0.125, 0.209), (0.25, 0.396), (0.5, 0.704), (0.75, 0.911)] {
            assert!((ink_coverage(v, DOT_GAIN_20_GAMMA) - reference).abs() < 0.01, "{v}");
        }
        assert_eq!(ink_coverage(0.0, DOT_GAIN_20_GAMMA), 0.0);
        assert_eq!(ink_coverage(1.0, DOT_GAIN_20_GAMMA), 1.0);
        assert_eq!(ink_coverage(f32::NAN, f32::NAN), 0.0);
    }

    /// Transparent ink multiplies, opaque ink covers, and no coverage leaves the colour alone.
    #[test]
    fn solidity_runs_from_multiply_to_cover() {
        let (p, ink) = ([0.5, 0.2, 1.0], [0.0, 0.5, 1.0]);
        assert_eq!(ink_over(p, ink, 0.0, 1.0), [0.0, 0.1, 1.0]);
        assert_eq!(ink_over(p, ink, 1.0, 1.0), ink);
        assert_eq!(ink_over(p, ink, 0.5, 0.0), p);
        let half = ink_over(p, ink, 0.5, 1.0);
        assert!((half[1] - 0.3).abs() < 1e-6);
    }

    /// Kit 93, cyan ink (74.66 % C, 21.15 % M once separated) at 0 % solidity over paper at
    /// half density, and solid over 100 % cyan: Reference's merged ink amounts.
    #[test]
    fn cmyk_channels_print_in_dot_gained_reflectance() {
        let g = DOT_GAIN_20_GAMMA;
        let k = ink_coverage(128.0 / 255.0, g);
        let print = |p: f32, c: f32, s: f32| {
            let o = ink_over([ink_reflectance(p, g); 3], [ink_reflectance(c, g); 3], s, k);
            reflectance_ink(o[0], g) * 255.0
        };
        assert!((print(0.0, 0.7466, 0.0) - 113.0).abs() < 1.0);
        assert!((print(0.0, 0.2115, 0.0) - 37.0).abs() < 1.0);
        assert!((print(1.0, 0.7466, 1.0) - 202.0).abs() < 1.0);
        for a in [0.0, 0.3, 1.0] {
            assert!((reflectance_ink(ink_reflectance(a, g), g) - a).abs() < 1e-5);
        }
        assert_eq!(ink_reflectance(f32::NAN, f32::NAN), 1.0);
        assert_eq!(reflectance_ink(f32::NAN, 0.0), 0.0);
    }
}
