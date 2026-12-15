//! Automatic enhancement ("magic wand"): ordinary light and color
//! adjustments are derived from the photo, which the user sees in the
//! sliders and can change. No new pixels: only the parameters are computed,
//! and the result is measured with the same math as the editor
//! (`edits::pixel`), so what is seen matches what was measured.
//!
//! The values stay conservative: a deliberately dark (night) or bright
//! (snow) scene is not brought all the way to average brightness, and the
//! white balance is corrected only if the photo has enough nearly gray areas
//! and the cast is slight (a strong colored light is intentional).

use crate::edits::{pixel, to_lin, Adjustments, Params};
use image::RgbImage;
use serde::Serialize;

/// Proposed adjustments: only light and color. Geometry, crop, saturation
/// and vignette stay as the user set them.
/// Each value is written with at most two decimals (an f32 like 0.85 would
/// become 0.8500000238 in the JSON and in the sliders).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Auto {
    #[serde(serialize_with = "round2")]
    pub exposure: f32,
    #[serde(serialize_with = "round2")]
    pub contrast: f32,
    #[serde(serialize_with = "round2")]
    pub highlights: f32,
    #[serde(serialize_with = "round2")]
    pub shadows: f32,
    #[serde(serialize_with = "round2")]
    pub whites: f32,
    #[serde(serialize_with = "round2")]
    pub blacks: f32,
    #[serde(serialize_with = "round2")]
    pub temp: f32,
    #[serde(serialize_with = "round2")]
    pub tint: f32,
    #[serde(serialize_with = "round2")]
    pub vibrance: f32,
}

fn round2<S: serde::Serializer>(v: &f32, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_f64((*v as f64 * 100.0).round() / 100.0)
}

impl Auto {
    fn adjustments(&self) -> Adjustments {
        // Destructured: a new field in `Auto` cannot be forgotten here.
        let Auto {
            exposure,
            contrast,
            highlights,
            shadows,
            whites,
            blacks,
            temp,
            tint,
            vibrance,
        } = *self;
        Adjustments {
            exposure,
            contrast,
            highlights,
            shadows,
            whites,
            blacks,
            temp,
            tint,
            vibrance,
            ..Default::default()
        }
    }

    /// Replaces light and color in the saved adjustments (editor JSON),
    /// leaving everything else as is (crop, rotation, saturation…).
    /// `None` if the saved ones cannot be read: they are not overwritten.
    pub fn merge_into(&self, json: Option<&str>) -> Option<String> {
        let mut obj = match json {
            None => serde_json::Map::new(),
            Some(j) => match serde_json::from_str::<serde_json::Value>(j).ok()? {
                serde_json::Value::Object(m) => m,
                _ => return None,
            },
        };
        let serde_json::Value::Object(mine) = serde_json::to_value(self).ok()? else {
            return None;
        };
        obj.extend(mine);
        Some(serde_json::Value::Object(obj).to_string())
    }
}

/// Only the geometry of `a` (rotation, flip, straightening, crop), to
/// measure the part of the photo that stays visible.
pub fn geometry_only(a: &Adjustments) -> Adjustments {
    Adjustments {
        rot: a.rot,
        flip: a.flip,
        angle: a.angle,
        crop: a.crop,
        ..Default::default()
    }
}

/// Samples the measurement is limited to: enough for stable percentiles.
const SAMPLES: u64 = 120_000;
/// Average brightness a dark photo is brought to (sRGB luma of the median).
const TARGET_MEDIAN: f32 = 0.45;
/// Median range within which brightness is already right and exposure does
/// not change; above the upper limit it is darkened only down to it (sky,
/// snow, intentional backlight stay bright).
const MEDIAN_OK: (f32, f32) = (0.36, 0.6);
const BINS: usize = 1024;

/// Luminance histogram of the result, with the average saturation.
struct Stats {
    hist: Vec<u32>,
    n: u32,
    chroma: f32,
}

impl Stats {
    /// Value below which the fraction `q` of the samples lies.
    fn pct(&self, q: f32) -> f32 {
        let target = (self.n as f32 * q) as u32;
        let mut acc = 0;
        for (i, &c) in self.hist.iter().enumerate() {
            acc += c;
            if acc > target {
                return (i as f32 + 0.5) / BINS as f32;
            }
        }
        1.0
    }
    /// Fraction of the samples above (`above`) or below the threshold `l`.
    fn frac(&self, l: f32, above: bool) -> f32 {
        let b = ((l * BINS as f32) as usize).min(BINS);
        let c: u32 = if above {
            self.hist[b..].iter().sum()
        } else {
            self.hist[..b].iter().sum()
        };
        c as f32 / self.n.max(1) as f32
    }
    fn std(&self) -> f32 {
        let n = self.n.max(1) as f32;
        let (mut s, mut s2) = (0.0f32, 0.0f32);
        for (i, &c) in self.hist.iter().enumerate() {
            let x = (i as f32 + 0.5) / BINS as f32;
            s += x * c as f32;
            s2 += x * x * c as f32;
        }
        let m = s / n;
        (s2 / n - m * m).max(0.0).sqrt()
    }
}

struct Sampler {
    px: Vec<[u8; 3]>,
    lut: [f32; 256],
}

impl Sampler {
    fn new(img: &RgbImage) -> Self {
        let total = img.width() as u64 * img.height() as u64;
        let step = (total / SAMPLES).max(1) as usize;
        let px = img.pixels().step_by(step).map(|p| p.0).collect();
        let mut lut = [0f32; 256];
        for (i, v) in lut.iter_mut().enumerate() {
            *v = to_lin(i as f32 / 255.0);
        }
        Sampler { px, lut }
    }

    fn measure(&self, a: &Adjustments) -> Stats {
        let k = Params::new(a);
        let mut hist = vec![0u32; BINS];
        let mut chroma = 0.0f32;
        for &p in &self.px {
            // Vignette always zero here: the position in the photo does not matter.
            let o = pixel(p, 0.5, 0.5, &k, &self.lut);
            let f = o.map(|c| c as f32 / 255.0);
            let l = 0.2126 * f[0] + 0.7152 * f[1] + 0.0722 * f[2];
            hist[((l * BINS as f32) as usize).min(BINS - 1)] += 1;
            chroma += f.iter().cloned().fold(0.0, f32::max) - f.iter().cloned().fold(1.0, f32::min);
        }
        let n = self.px.len() as u32;
        Stats {
            hist,
            n,
            chroma: chroma / n.max(1) as f32,
        }
    }

    /// Conservative white balance. The average cast of the mid-to-light tones
    /// (max channel 25–245) must stay within red/green and blue/green ratios
    /// of 0.55–1.8 (otherwise the scene is colored on its own: sunset, room
    /// lights); then it is measured only on points with a max channel of at
    /// least 60 that are already
    /// nearly gray as they are (not after a correction taken from the mean,
    /// which would make a single-color scene "neutral"). Without enough such
    /// points (lawn, foliage, sea) nothing is corrected, and the correction
    /// fades to zero as the cast approaches the "nearly gray" limit (cream
    /// walls, light skin, bluish clouds must not be pushed to the maximum).
    fn white_balance(&self) -> (f32, f32) {
        // Spread between channels, in linear, above which a point is not "nearly gray".
        const NEUTRAL: f64 = 0.15;
        // Spread of the estimated cast up to which the correction is full.
        const FULL: f64 = 0.08;
        let spread = |c: [f64; 3]| {
            let (hi, lo) = (c[0].max(c[1]).max(c[2]), c[0].min(c[1]).min(c[2]));
            if hi > 0.0 {
                (hi - lo) / hi
            } else {
                1.0
            }
        };
        let mean = |neutral_only: bool| {
            let (mut sum, mut n) = ([0.0f64; 3], 0usize);
            for p in &self.px {
                let mx = p[0].max(p[1]).max(p[2]);
                // For gray points only bright tones: in the shadows noise
                // and compression distort the color.
                let lo = if neutral_only { 60 } else { 25 };
                if mx < lo || mx > 245 {
                    continue;
                }
                let c = p.map(|c| self.lut[c as usize] as f64);
                if neutral_only && spread(c) > NEUTRAL {
                    continue;
                }
                for i in 0..3 {
                    sum[i] += c[i];
                }
                n += 1;
            }
            (sum, n)
        };
        let ([r, g, b], n) = mean(false);
        if n < self.px.len() / 20 || r <= 0.0 || g <= 0.0 || b <= 0.0 {
            return (0.0, 0.0);
        }
        let ok = |x: f64| (0.55..=1.8).contains(&x);
        if !ok(r / g) || !ok(b / g) {
            return (0.0, 0.0);
        }
        let (r, g, b) = match mean(true) {
            ([r, g, b], n) if n >= self.px.len() / 50 && r > 0.0 && g > 0.0 && b > 0.0 => (r, g, b),
            _ => return (0.0, 0.0),
        };
        // Full up to FULL, then down continuously to zero at NEUTRAL:
        // no jump at the threshold.
        let k = ((NEUTRAL - spread([r, g, b])) / (NEUTRAL - FULL)).clamp(0.0, 1.0);
        // Editor gains: red 1+0.25·T, blue 1−0.25·T, green 1−0.2·N.
        let t = 4.0 * (b - r) / (r + b);
        let m = (r * (1.0 + 0.25 * t) + b * (1.0 - 0.25 * t)) / 2.0;
        let tn = 5.0 * (1.0 - m / g);
        // Partial, bounded correction: some of the light's color remains.
        let temp = (t * 100.0 * 0.7 * k).clamp(-20.0, 20.0) as f32;
        let tint = (tn * 100.0 * 0.7 * k).clamp(-15.0, 15.0) as f32;
        (temp.round(), tint.round())
    }
}

/// Binary search for the threshold of `f` (false below, true above) in `[lo, hi]`.
fn solve(mut lo: f32, mut hi: f32, f: impl Fn(f32) -> bool) -> f32 {
    for _ in 0..14 {
        let mid = (lo + hi) / 2.0;
        if f(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    (lo + hi) / 2.0
}

/// Automatic adjustments for an image (usually the editor's working
/// preview, already downscaled); `None` if it has no pixels to measure.
pub fn auto(img: &RgbImage) -> Option<Auto> {
    let s = Sampler::new(img);
    if s.px.is_empty() {
        return None;
    }
    let mut a = Auto::default();
    (a.temp, a.tint) = s.white_balance();

    // Exposure: the median towards average brightness, without clipping more
    // highlights than are already clipped (at least 1%).
    let with_ev = |ev: f32| Auto { exposure: ev, ..a }.adjustments();
    let st0 = s.measure(&with_ev(0.0));
    let clipped0 = st0.frac(0.97, true).max(0.01);
    let m0 = st0.pct(0.5);
    let target = if m0 < MEDIAN_OK.0 {
        TARGET_MEDIAN
    } else if m0 > MEDIAN_OK.1 {
        MEDIAN_OK.1
    } else {
        m0
    };
    let mut ev = if target == m0 {
        0.0
    } else {
        solve(-2.5, 2.5, |ev| s.measure(&with_ev(ev)).pct(0.5) >= target)
    };
    if ev > 0.0 {
        let ev_clip = solve(0.0, 2.5, |ev| {
            s.measure(&with_ev(ev)).frac(0.97, true) > clipped0
        });
        ev = ev.min(ev_clip);
    }
    // Low-key or high-key scenes: only part of the correction, within two stops.
    a.exposure = ((ev * 0.85).clamp(-2.0, 2.0) * 100.0).round() / 100.0;

    // Highlights and shadows: recover what is clipped or crushed.
    let st = s.measure(&a.adjustments());
    let hi = st.frac(0.95, true);
    if hi > 0.005 {
        a.highlights = -(hi * 500.0).clamp(0.0, 50.0).round();
    }
    let lo = st.frac(0.08, false);
    if lo > 0.02 {
        a.shadows = (lo * 200.0).clamp(0.0, 40.0).round();
    }

    // Whites and blacks: the tone goes from nearly black to nearly white.
    let st = s.measure(&a.adjustments());
    let (p_hi, p_lo) = (st.pct(0.995), st.pct(0.005));
    if p_hi < 0.93 {
        a.whites = ((0.97 - p_hi) * 200.0).clamp(0.0, 25.0).round();
    }
    if p_lo > 0.03 {
        a.blacks = -((p_lo - 0.01) * 250.0).clamp(0.0, 20.0).round();
    }

    // Contrast and vibrance for flat or dull photos.
    let st = s.measure(&a.adjustments());
    a.contrast = ((0.21 - st.std()) * 150.0).clamp(-10.0, 20.0).round();
    a.vibrance = ((0.28 - st.chroma) * 120.0).clamp(0.0, 30.0).round();
    // No "-0" in the sliders.
    for v in [
        &mut a.exposure,
        &mut a.contrast,
        &mut a.highlights,
        &mut a.shadows,
        &mut a.whites,
        &mut a.blacks,
        &mut a.temp,
        &mut a.tint,
        &mut a.vibrance,
    ] {
        if *v == 0.0 {
            *v = 0.0;
        }
    }
    Some(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edits::apply;
    use image::{DynamicImage, Rgb};

    fn run(img: &RgbImage) -> Auto {
        auto(img).expect("measurable image")
    }

    /// "Natural" scene: a gradient with a bit of color, to darken or tint.
    fn scene(gain: f32, cast: [f32; 3]) -> RgbImage {
        RgbImage::from_fn(300, 200, |x, y| {
            let l = (x as f32 / 299.0) * 0.8 + (y as f32 / 199.0) * 0.2;
            // Slightly brighter rows: a little texture, same color.
            let l = l * (0.95 + 0.05 * ((y / 20) % 2) as f32);
            let base = [l, l, l];
            Rgb(std::array::from_fn(|i| {
                ((base[i] * gain * cast[i]).clamp(0.0, 1.0) * 255.0) as u8
            }))
        })
    }

    fn median_luma(img: &RgbImage) -> f32 {
        let mut l: Vec<f32> = img
            .pixels()
            .map(|p| {
                (0.2126 * p.0[0] as f32 + 0.7152 * p.0[1] as f32 + 0.0722 * p.0[2] as f32) / 255.0
            })
            .collect();
        l.sort_by(f32::total_cmp);
        l[l.len() / 2]
    }

    #[test]
    fn dark_photo_gets_brighter_bright_photo_darker() {
        let dark = run(&scene(0.4, [1.0; 3]));
        assert!(dark.exposure > 0.5, "{dark:?}");
        let bright = run(&scene(1.6, [1.0; 3]));
        assert!(bright.exposure < -0.1, "{bright:?}");
        // Already right: exposure does not change.
        let fine = run(&scene(0.9, [1.0; 3]));
        assert_eq!(fine.exposure, 0.0, "{fine:?}");
    }

    #[test]
    fn the_result_is_brighter_and_closer_to_the_target() {
        let img = scene(0.5, [1.0; 3]);
        let a = run(&img);
        let out = apply(&DynamicImage::ImageRgb8(img.clone()), &a.adjustments());
        let (before, after) = (median_luma(&img), median_luma(&out));
        assert!(after > before + 0.1, "{before} → {after}");
        assert!((after - TARGET_MEDIAN).abs() < (before - TARGET_MEDIAN).abs());
    }

    #[test]
    fn a_blue_cast_is_warmed_a_neutral_photo_is_left_alone() {
        // Slight cast (camera with a slightly wrong white balance).
        let blue = run(&scene(0.9, [0.985, 1.0, 1.015]));
        assert!(blue.temp > 4.0, "{blue:?}");
        // Near the nearly-gray limit: almost no correction, not the maximum
        // (no jump at the threshold).
        let near = run(&scene(0.9, [0.97, 1.0, 1.03]));
        assert!(near.temp.abs() < blue.temp.abs(), "{near:?} {blue:?}");
        // Strong cast: intentional colored light, it stays.
        let strong = run(&scene(0.9, [0.8, 0.95, 1.15]));
        assert_eq!(strong.temp, 0.0, "{strong:?}");
        // Uniform cream wall: not pushed towards blue.
        let cream = run(&RgbImage::from_fn(100, 100, |x, _| {
            Rgb([225, 215, 200 + (x % 3) as u8])
        }));
        assert!(
            cream.temp.abs() <= 3.0 && cream.tint.abs() <= 3.0,
            "{cream:?}"
        );
        let neutral = run(&scene(0.9, [1.0, 1.0, 1.0]));
        assert!(
            neutral.temp.abs() <= 1.0 && neutral.tint.abs() <= 1.0,
            "{neutral:?}"
        );
    }

    #[test]
    fn a_strongly_colored_scene_keeps_its_color() {
        // Sunset: all orange, no neutral area.
        let img = RgbImage::from_fn(100, 100, |x, _| Rgb([200, 90 + (x % 40) as u8, 20]));
        let a = run(&img);
        assert_eq!((a.temp, a.tint), (0.0, 0.0), "{a:?}");
    }

    #[test]
    fn foliage_without_grays_is_not_turned_magenta() {
        // Lawn or foliage: green in all tones, within the 0.55–1.8 limits
        // but without any gray point. It is not a cast to remove.
        let img = scene(0.9, [0.7, 1.0, 0.6]);
        let a = run(&img);
        assert_eq!((a.temp, a.tint), (0.0, 0.0), "{a:?}");
    }

    #[test]
    fn running_it_again_on_the_result_changes_little() {
        let img = scene(0.6, [0.985, 1.0, 1.015]);
        let a = run(&img);
        let out = apply(&DynamicImage::ImageRgb8(img), &a.adjustments());
        let again = run(&out);
        assert!(again.exposure.abs() < 0.35, "{a:?} then {again:?}");
        // The cast is partly corrected: the second pass removes less of it.
        assert!(again.temp.abs() < a.temp.abs(), "{a:?} then {again:?}");
    }

    #[test]
    fn degenerate_images_give_finite_values_in_range() {
        for img in [
            RgbImage::new(1, 1),
            RgbImage::from_pixel(10, 10, Rgb([255; 3])),
            RgbImage::from_pixel(10, 10, Rgb([0, 0, 255])),
        ] {
            let a = run(&img);
            for v in [
                a.exposure,
                a.contrast,
                a.highlights,
                a.shadows,
                a.whites,
                a.blacks,
                a.temp,
                a.tint,
                a.vibrance,
            ] {
                assert!(v.is_finite() && v.abs() <= 100.0, "{a:?}");
            }
            assert!(a.exposure.abs() <= 2.0);
        }
        // Nothing to measure: no values at all (never zeros that would be saved).
        assert_eq!(auto(&RgbImage::new(0, 0)), None);
    }

    #[test]
    fn a_warm_cast_is_cooled() {
        let warm = run(&scene(0.9, [1.015, 1.0, 0.985]));
        assert!(warm.temp < -4.0, "{warm:?}");
    }

    #[test]
    fn merging_keeps_geometry_and_other_settings() {
        let a = Auto {
            exposure: 0.5,
            temp: 10.0,
            ..Default::default()
        };
        let json = a
            .merge_into(Some(
                r#"{"rot":90,"crop":[0,0,0.5,1],"saturation":20,"exposure":-1}"#,
            ))
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["rot"], 90);
        assert_eq!(v["saturation"], 20);
        assert_eq!(v["crop"][2], 0.5);
        assert_eq!(v["exposure"], 0.5);
        // Two decimals, not the widened f32 value.
        let j = Auto {
            exposure: 0.85,
            ..Default::default()
        }
        .merge_into(None)
        .unwrap();
        assert!(j.contains("\"exposure\":0.85"), "{j}");
        assert_eq!(v["temp"], 10.0);
        // No adjustments: only light and color.
        assert!(Adjustments::parse(&a.merge_into(None).unwrap()).is_some());
        // Unreadable adjustments: not overwritten.
        assert_eq!(a.merge_into(Some("not json")), None);
        assert_eq!(a.merge_into(Some("[1,2]")), None);
    }
}
