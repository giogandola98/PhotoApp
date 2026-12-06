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
}

impl Adjustments {
    pub fn parse(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }
}

/// Breve impronta delle regolazioni, per invalidare le miniature in cache.
pub fn version(json: &str) -> String {
    blake3::hash(json.as_bytes()).to_hex()[..10].to_string()
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
fn to_lin(c: f32) -> f32 {
    if c < 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}
fn to_srgb(c: f32) -> f32 {
    let c = c.max(0.0);
    if c < 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
}
fn luma(p: [f32; 3]) -> f32 {
    0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
}

/// Parametri ricavati dalle regolazioni, calcolati una volta per immagine.
struct Params {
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
    fn new(a: &Adjustments) -> Self {
        let (temp, tint) = (a.temp / 100.0, a.tint / 100.0);
        let gain = a.exposure.exp2();
        let contrast = a.contrast / 100.0;
        Params {
            wb_gain: [(1.0 + temp * 0.25) * gain, (1.0 - tint * 0.2) * gain, (1.0 - temp * 0.25) * gain],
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
fn pixel(rgb: [u8; 3], u: f32, v: f32, k: &Params, lut: &[f32; 256]) -> [u8; 3] {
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
        *c += if k.highlights < 0.0 { *c * hi * k.highlights * 0.5 } else { (1.0 - *c) * hi * k.highlights * 0.4 };
        *c += if k.whites > 0.0 { (1.0 - *c) * wh * k.whites * 0.6 } else { *c * wh * k.whites * 0.4 };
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

/// Applica le regolazioni (colore + rotazione/ribaltamento) e restituisce
/// una nuova immagine RGB a 8 bit.
pub fn apply(img: &DynamicImage, a: &Adjustments) -> RgbImage {
    let src = img.to_rgb8();
    let (w, h) = src.dimensions();
    let swap = a.rot == 90 || a.rot == 270;
    let (ow, oh) = if swap { (h, w) } else { (w, h) };
    let mut lut = [0f32; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = to_lin(i as f32 / 255.0);
    }
    let params = Params::new(a);
    let mut out = RgbImage::new(ow, oh);
    out.par_chunks_mut(ow as usize * 3).enumerate().for_each(|(y, row)| {
        for x in 0..ow as usize {
            // Stessa mappatura delle coordinate del vertex shader.
            let mut tu = (x as f32 + 0.5) / ow as f32;
            let tv = (y as f32 + 0.5) / oh as f32;
            if a.flip {
                tu = 1.0 - tu;
            }
            let (su, sv) = match a.rot {
                90 => (tv, 1.0 - tu),
                180 => (1.0 - tu, 1.0 - tv),
                270 => (1.0 - tv, tu),
                _ => (tu, tv),
            };
            let sx = ((su * w as f32) as u32).min(w - 1);
            let sy = ((sv * h as f32) as u32).min(h - 1);
            let px = src.get_pixel(sx, sy).0;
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
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 4, |x, y| image::Rgb([x as u8 * 30, y as u8 * 60, 128])));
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
        let a = Adjustments { rot: 90, exposure: 1.0, ..Default::default() };
        let out = apply(&img, &a);
        assert_eq!(out.dimensions(), (3, 6));
        assert!(out.get_pixel(1, 1).0[0] > 120);
    }
}
