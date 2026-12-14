//! Applicazione delle regolazioni non distruttive ai pixel.
//!
//! È la stessa matematica dello shader WebGL dell'editor (src/editor.ts), così
//! miniature ed export coincidono con ciò che si vede nel visualizzatore.

use image::{DynamicImage, RgbImage};
use rayon::prelude::*;
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Adjustments {
    pub exposure: f32,
    pub contrast: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub whites: f32,
    pub blacks: f32,
    pub temp: f32,
    pub tint: f32,
    pub saturation: f32,
    pub vibrance: f32,
    pub vignette: f32,
    pub rot: u32,
    pub flip: bool,
    /// Raddrizzamento in gradi, dopo rotazione e ribaltamento.
    pub angle: f32,
    /// Ritaglio [x, y, w, h] in frazioni dell'immagine raddrizzata.
    pub crop: Option<[f32; 4]>,
}

impl Adjustments {
    pub fn parse(json: &str) -> Option<Self> {
        let mut a: Self = serde_json::from_str(json).ok()?;
        a.angle = if a.angle.is_finite() {
            a.angle.clamp(-45.0, 45.0)
        } else {
            0.0
        };
        a.crop = a.crop.filter(|&[x, y, w, h]| {
            [x, y, w, h].iter().all(|v| v.is_finite())
                && w >= 0.01
                && h >= 0.01
                && x >= 0.0
                && y >= 0.0
                && x + w <= 1.0001
                && y + h <= 1.0001
        });
        Some(a)
    }

    fn crop_rect(&self) -> [f32; 4] {
        self.crop.unwrap_or([0.0, 0.0, 1.0, 1.0])
    }
}

/// Ingrandimento perché l'immagine ruotata copra tutto il riquadro (come
/// `fillScale` in editor.ts).
pub fn fill_scale(angle_deg: f32, aspect: f32) -> f32 {
    let t = angle_deg.abs().to_radians();
    let (c, s) = (t.cos(), t.sin());
    (c + s / aspect).max(c + s * aspect)
}

/// Breve impronta delle regolazioni, per invalidare le miniature in cache.
pub fn version(json: &str) -> String {
    blake3::hash(json.as_bytes()).to_hex()[..10].to_string()
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
pub(crate) fn to_lin(c: f32) -> f32 {
    if c < 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}
fn to_srgb(c: f32) -> f32 {
    let c = c.max(0.0);
    if c < 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}
fn luma(p: [f32; 3]) -> f32 {
    0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
}

/// Parametri ricavati dalle regolazioni, calcolati una volta per immagine.
pub(crate) struct Params {
    wb_gain: [f32; 3],
    shadows: f32,
    highlights: f32,
    whites: f32,
    blacks: f32,
    contrast_k: f32,
    k1: f32,
    vib: f32,
    vig: f32,
}

impl Params {
    pub(crate) fn new(a: &Adjustments) -> Self {
        let (temp, tint) = (a.temp / 100.0, a.tint / 100.0);
        let gain = a.exposure.exp2();
        let contrast = a.contrast / 100.0;
        Params {
            wb_gain: [
                (1.0 + temp * 0.25) * gain,
                (1.0 - tint * 0.2) * gain,
                (1.0 - temp * 0.25) * gain,
            ],
            shadows: a.shadows / 100.0,
            highlights: a.highlights / 100.0,
            whites: a.whites / 100.0,
            blacks: a.blacks / 100.0,
            contrast_k: 1.0 + contrast * if contrast > 0.0 { 0.6 } else { 0.5 },
            k1: 1.0 + a.saturation / 100.0,
            vib: a.vibrance / 100.0,
            vig: a.vignette / 100.0,
        }
    }
}

/// Colore di un pixel; `u, v` in [0,1] servono per la vignettatura.
pub(crate) fn pixel(rgb: [u8; 3], u: f32, v: f32, k: &Params, lut: &[f32; 256]) -> [u8; 3] {
    let mut p = [0f32; 3];
    for i in 0..3 {
        p[i] = to_srgb(lut[rgb[i] as usize] * k.wb_gain[i]);
    }
    let l = luma(p);
    let sh = 1.0 - smoothstep(0.0, 0.5, l);
    let hi = smoothstep(0.5, 1.0, l);
    let bl = 1.0 - smoothstep(0.0, 0.2, l);
    let wh = smoothstep(0.75, 1.0, l);
    for c in p.iter_mut() {
        *c *= 1.0 + sh * k.shadows * 0.8;
        *c += if k.highlights < 0.0 {
            *c * hi * k.highlights * 0.5
        } else {
            (1.0 - *c) * hi * k.highlights * 0.4
        };
        *c += if k.whites > 0.0 {
            (1.0 - *c) * wh * k.whites * 0.6
        } else {
            *c * wh * k.whites * 0.4
        };
        *c += bl * k.blacks * 0.08;
        *c = (*c - 0.5) * k.contrast_k + 0.5;
    }
    let g = luma(p);
    let s = p.iter().cloned().fold(f32::MIN, f32::max) - p.iter().cloned().fold(f32::MAX, f32::min);
    let k2 = 1.0 + k.vib * (1.0 - s);
    let (du, dv) = (u - 0.5, v - 0.5);
    let vv = smoothstep(0.8, 0.2, (du * du + dv * dv).sqrt() * 1.2);
    let mut out = [0u8; 3];
    for i in 0..3 {
        let mut c = g + (p[i] - g) * k.k1;
        c = g + (c - g) * k2;
        c *= 1.0 + (vv - 1.0) * (-k.vig).max(0.0);
        c += (1.0 - c) * (1.0 - vv) * k.vig.max(0.0) * 0.6;
        out[i] = (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    }
    out
}

/// Campionamento bilineare in coordinate normalizzate [0,1].
fn sample(src: &RgbImage, u: f32, v: f32) -> [u8; 3] {
    let (w, h) = src.dimensions();
    let x = (u * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
    let y = (v * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (x.floor() as u32, y.floor() as u32);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let (a, b, c, d) = (
        src.get_pixel(x0, y0).0,
        src.get_pixel(x1, y0).0,
        src.get_pixel(x0, y1).0,
        src.get_pixel(x1, y1).0,
    );
    let mut o = [0u8; 3];
    for i in 0..3 {
        let top = a[i] as f32 * (1.0 - fx) + b[i] as f32 * fx;
        let bot = c[i] as f32 * (1.0 - fx) + d[i] as f32 * fx;
        o[i] = (top * (1.0 - fy) + bot * fy + 0.5) as u8;
    }
    o
}

/// Applica le regolazioni (colore, rotazione/ribaltamento, raddrizzamento,
/// ritaglio) e restituisce una nuova immagine RGB a 8 bit.
pub fn apply(img: &DynamicImage, a: &Adjustments) -> RgbImage {
    let src = img.to_rgb8();
    let (w, h) = src.dimensions();
    let swap = a.rot == 90 || a.rot == 270;
    let (ow, oh) = if swap { (h, w) } else { (w, h) };
    let [cx, cy, cw, ch] = a.crop_rect();
    let out_w = ((ow as f32 * cw).round() as u32).max(1);
    let out_h = ((oh as f32 * ch).round() as u32).max(1);
    let aspect = ow as f32 / oh as f32;
    let fill = fill_scale(a.angle, aspect);
    let (sin, cos) = a.angle.to_radians().sin_cos();
    let straight = a.angle != 0.0;
    let mut lut = [0f32; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = to_lin(i as f32 / 255.0);
    }
    let params = Params::new(a);
    let mut out = RgbImage::new(out_w, out_h);
    out.par_chunks_mut(out_w as usize * 3)
        .enumerate()
        .for_each(|(y, row)| {
            for x in 0..out_w as usize {
                // Stessa mappatura dello shader (sourceUv in editor.ts).
                let qu = (x as f32 + 0.5) / out_w as f32;
                let qv = (y as f32 + 0.5) / out_h as f32;
                let (mut tu, mut tv) = (cx + qu * cw, cy + qv * ch);
                if straight {
                    let (px, py) = ((tu - 0.5) * aspect, tv - 0.5);
                    let (rx, ry) = ((cos * px + sin * py) / fill, (-sin * px + cos * py) / fill);
                    tu = rx / aspect + 0.5;
                    tv = ry + 0.5;
                }
                if a.flip {
                    tu = 1.0 - tu;
                }
                let (su, sv) = match a.rot {
                    90 => (tv, 1.0 - tu),
                    180 => (1.0 - tu, 1.0 - tv),
                    270 => (1.0 - tv, tu),
                    _ => (tu, tv),
                };
                let px = if straight {
                    sample(&src, su, sv)
                } else {
                    let sx = ((su * w as f32) as u32).min(w - 1);
                    let sy = ((sv * h as f32) as u32).min(h - 1);
                    src.get_pixel(sx, sy).0
                };
                let o = pixel(px, su, sv, &params, &lut);
                row[x * 3..x * 3 + 3].copy_from_slice(&o);
            }
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_keeps_pixels() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 4, |x, y| {
            image::Rgb([x as u8 * 30, y as u8 * 60, 128])
        }));
        let out = apply(&img, &Adjustments::default());
        for (a, b) in out.pixels().zip(img.to_rgb8().pixels()) {
            for i in 0..3 {
                assert!((a.0[i] as i32 - b.0[i] as i32).abs() <= 1);
            }
        }
    }

    #[test]
    fn rotation_swaps_dimensions_and_exposure_brightens() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(6, 3, image::Rgb([100, 100, 100])));
        let a = Adjustments {
            rot: 90,
            exposure: 1.0,
            ..Default::default()
        };
        let out = apply(&img, &a);
        assert_eq!(out.dimensions(), (3, 6));
        assert!(out.get_pixel(1, 1).0[0] > 120);
    }

    #[test]
    fn crop_and_straighten() {
        // Metà sinistra nera, metà destra bianca.
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(200, 100, |x, _| {
            image::Rgb(if x < 100 { [0; 3] } else { [255; 3] })
        }));
        let a = Adjustments {
            crop: Some([0.5, 0.0, 0.5, 1.0]),
            ..Default::default()
        };
        let out = apply(&img, &a);
        assert_eq!(out.dimensions(), (100, 100));
        assert!(
            out.pixels().all(|p| p.0[0] > 200),
            "resta solo la metà bianca"
        );
        // Raddrizzando, nessun angolo vuoto: i bordi hanno ancora contenuto.
        let a = Adjustments {
            angle: 10.0,
            ..Default::default()
        };
        let out = apply(&img, &a);
        assert_eq!(out.dimensions(), (200, 100));
        assert!(out.get_pixel(0, 0).0[0] < 50 && out.get_pixel(199, 99).0[0] > 200);
        // JSON dell'editor.
        let p = Adjustments::parse(r#"{"angle":3.5,"crop":[0.1,0.1,0.8,0.8]}"#).unwrap();
        assert_eq!(p.crop, Some([0.1, 0.1, 0.8, 0.8]));
        assert!(
            Adjustments::parse(r#"{"crop":[0.5,0.5,0.9,0.9]}"#)
                .unwrap()
                .crop
                .is_none(),
            "ritaglio fuori dai bordi scartato"
        );
    }
}
