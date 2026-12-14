//! Face recognition, fully local and in pure Rust (tract).
//!
//! - detection: YuNet (OpenCV Zoo, MIT license), ~230 KB;
//! - recognition: SFace (OpenCV Zoo, Apache-2.0), a vector of 128 numbers
//!   per face; two faces are the same person if their vectors are similar.
//!
//! The models are not bundled with the app: they are downloaded when the user
//! enables the feature (see [`MODELS`]).

use crate::tr;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use image::{imageops::FilterType, RgbImage};
use tract_onnx::prelude::*;

/// Models to download: (file name, URLs in order of preference, BLAKE3
/// hash). The file is accepted only if the hash matches.
pub const MODELS: [(&str, &[&str], &str); 2] = [
    (
        DETECTOR_FILE,
        &[
            "https://github.com/giogandola98/PhotoApp/releases/download/face-models-v1/face_detection_yunet_2023mar.onnx",
            "https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models/face_detection_yunet/face_detection_yunet_2023mar.onnx",
        ],
        "3d5938c4cd5a02dc416f1cd1f7fc1f662a22adc370477112c871954587e63431",
    ),
    (
        RECOGNIZER_FILE,
        &[
            "https://github.com/giogandola98/PhotoApp/releases/download/face-models-v1/face_recognition_sface_2021dec.onnx",
            "https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models/face_recognition_sface/face_recognition_sface_2021dec.onnx",
        ],
        "584d0f5792e9e776ab5e5bf3f559f2310ff8fdd3b39f94dd364751046592b512",
    ),
];
pub const DETECTOR_FILE: &str = "face_detection_yunet_2023mar.onnx";
pub const RECOGNIZER_FILE: &str = "face_recognition_sface_2021dec.onnx";
/// Approximate total size of the models (for the UI).
pub const MODELS_MB: u32 = 39;

/// True if the models are present and intact in the folder. The hash (39 MB
/// to read) is computed once: as long as the file's size and modification
/// time do not change, the result stays valid.
pub fn models_ready(dir: &Path) -> bool {
    use std::collections::HashMap;
    use std::sync::Mutex;
    type Stamp = (u64, Option<std::time::SystemTime>);
    static CHECKED: Mutex<Option<HashMap<std::path::PathBuf, Stamp>>> = Mutex::new(None);
    MODELS.iter().all(|(name, _, hash)| {
        let path = dir.join(name);
        let Ok(md) = std::fs::metadata(&path) else {
            return false;
        };
        let stamp = (md.len(), md.modified().ok());
        let mut cache = CHECKED.lock().unwrap_or_else(|e| e.into_inner());
        let cache = cache.get_or_insert_with(HashMap::new);
        if cache.get(&path) == Some(&stamp) {
            return true;
        }
        let ok = std::fs::read(&path).is_ok_and(|b| blake3::hash(&b).to_hex().as_str() == *hash);
        if ok {
            cache.insert(path, stamp);
        } else {
            cache.remove(&path);
        }
        ok
    })
}

/// Checks the downloaded bytes of a model.
pub fn model_bytes_ok(name: &str, bytes: &[u8]) -> bool {
    MODELS
        .iter()
        .any(|(n, _, h)| *n == name && blake3::hash(bytes).to_hex().as_str() == *h)
}

/// Long side of the analyzed image (the crop for recognition comes from
/// here, detection scales it down to DET_SIZE).
pub const ANALYSIS_SIZE: u32 = 1280;
/// Side of the image in which faces are searched for.
const DET_SIZE: usize = 640;
const SCORE_MIN: f32 = 0.8;
const NMS_IOU: f32 = 0.3;
/// Smaller faces (in pixels, at DET_SIZE) are not recognized well: they are discarded.
const MIN_FACE: f32 = 20.0;
/// Similarity (cosine) above which two faces are the same person.
/// Higher than the one suggested for SFace (0.36): better two groups of the
/// same person (merged with one click) than two people mixed together.
pub const SAME_PERSON: f32 = 0.5;
/// Faces needed for a group to become a person.
pub const MIN_GROUP: usize = 3;
/// Analysis version: increasing it makes photos be analyzed again.
pub const ANALYSIS_VERSION: i64 = 1;

type Plan = Arc<TypedRunnableModel>;

pub struct FaceModels {
    det: Plan,
    rec: Plan,
}

#[derive(Debug, Clone)]
pub struct Face {
    /// Box in fractions of the image (0..1): x, y, width, height.
    pub rect: [f32; 4],
    pub score: f32,
    /// Normalized vector (length 1).
    pub embedding: Vec<f32>,
}

impl FaceModels {
    pub fn load(dir: &Path) -> Result<Self> {
        let det = tract_onnx::onnx()
            .model_for_path(dir.join(DETECTOR_FILE))
            .context(tr!(FaceDetectionModel))?
            .with_input_fact(0, f32::fact([1, 3, DET_SIZE, DET_SIZE]).into())?
            .into_optimized()?
            .into_runnable()?;
        let rec = tract_onnx::onnx()
            .model_for_path(dir.join(RECOGNIZER_FILE))
            .context(tr!(FaceRecognitionModel))?
            .with_input_fact(0, f32::fact([1, 3, 112, 112]).into())?
            .into_optimized()?
            .into_runnable()?;
        Ok(Self { det, rec })
    }

    /// Finds the faces in an image and computes the vector of each one.
    pub fn analyze(&self, img: &RgbImage) -> Result<Vec<Face>> {
        let (w, h) = img.dimensions();
        if w < 32 || h < 32 {
            return Ok(Vec::new());
        }
        // Long side at DET_SIZE, the rest black (coordinates stay in scale).
        let scale = DET_SIZE as f32 / w.max(h) as f32;
        let (sw, sh) = (
            ((w as f32 * scale).round() as u32).max(1),
            ((h as f32 * scale).round() as u32).max(1),
        );
        let small = image::imageops::resize(img, sw, sh, FilterType::Triangle);
        // YuNet wants BGR, values 0..255.
        let input = tract_ndarray::Array4::<f32>::from_shape_fn(
            (1, 3, DET_SIZE, DET_SIZE),
            |(_, c, y, x)| {
                if x < sw as usize && y < sh as usize {
                    small.get_pixel(x as u32, y as u32)[2 - c] as f32
                } else {
                    0.0
                }
            },
        );
        let out = self.det.run(tvec!(Tensor::from(input).into()))?;
        let mut dets = decode_yunet(&out)?;
        dets.retain(|d| d.score >= SCORE_MIN && d.w >= MIN_FACE && d.h >= MIN_FACE);
        let dets = nms(dets);

        let mut faces = Vec::with_capacity(dets.len());
        for d in dets {
            // Landmarks mapped back onto the original image.
            let pts: [(f32, f32); 5] =
                std::array::from_fn(|i| (d.kps[i].0 / scale, d.kps[i].1 / scale));
            let crop = align(img, &pts);
            let embedding = self.embed(&crop)?;
            let rect = [
                (d.x / scale / w as f32).clamp(0.0, 1.0),
                (d.y / scale / h as f32).clamp(0.0, 1.0),
                (d.w / scale / w as f32).min(1.0),
                (d.h / scale / h as f32).min(1.0),
            ];
            faces.push(Face {
                rect,
                score: d.score,
                embedding,
            });
        }
        Ok(faces)
    }

    fn embed(&self, face: &RgbImage) -> Result<Vec<f32>> {
        // SFace: RGB, values 0..255.
        let input =
            tract_ndarray::Array4::<f32>::from_shape_fn((1, 3, 112, 112), |(_, c, y, x)| {
                face.get_pixel(x as u32, y as u32)[c] as f32
            });
        let out = self.rec.run(tvec!(Tensor::from(input).into()))?;
        let mut v: Vec<f32> = out[0]
            .to_plain_array_view::<f32>()?
            .iter()
            .copied()
            .collect();
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
        v.iter_mut().for_each(|x| *x /= n);
        Ok(v)
    }
}

/// Similarity (dot product of normalized vectors). Eight independent
/// partial sums: the compiler turns them into SIMD instructions.
pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0f32; 8];
    let (ca, ra) = a.as_chunks::<8>();
    let (cb, rb) = b.as_chunks::<8>();
    for (x, y) in ca.iter().zip(cb) {
        for k in 0..8 {
            acc[k] += x[k] * y[k];
        }
    }
    let tail: f32 = ra.iter().zip(rb).map(|(x, y)| x * y).sum();
    acc.iter().sum::<f32>() + tail
}

/// A face vector as stored in the catalog: 16-bit numbers (IEEE 754
/// "half"), little-endian. Half the space of 32 bits; the vectors are
/// normalized (values within ±1), where the relative error is ~0.05%.
pub fn embedding_to_bytes(v: &[f32]) -> Vec<u8> {
    v.iter()
        .flat_map(|x| f32_to_f16(*x).to_le_bytes())
        .collect()
}

pub fn embedding_from_bytes(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<2>()
        .0
        .iter()
        .map(|c| f16_to_f32(u16::from_le_bytes(*c)))
        .collect()
}

/// f32 → f16, rounding to nearest (ties to even).
fn f32_to_f16(x: f32) -> u16 {
    let b = x.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32;
    let man = b & 0x7f_ffff;
    if exp == 0xff {
        // Infinity or NaN.
        return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        // Subnormal (or zero) in f16.
        if e < -10 {
            return sign;
        }
        let m = man | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = 1u32 << (shift - 1);
        let rem = m & ((1 << shift) - 1);
        let mut r = m >> shift;
        if rem > half || (rem == half && r & 1 == 1) {
            r += 1;
        }
        return sign | r as u16;
    }
    let mut r = ((e as u32) << 10) | (man >> 13);
    let rem = man & 0x1fff;
    // A carry that spills into the exponent is the correct rounding.
    if rem > 0x1000 || (rem == 0x1000 && r & 1 == 1) {
        r += 1;
    }
    sign | r as u16
}

/// f16 → f32 (exact).
fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h & 0x8000) as u32) << 16;
    let exp = ((h >> 10) & 0x1f) as u32;
    let man = (h & 0x3ff) as u32;
    let bits = match exp {
        0 if man == 0 => sign,
        0 => {
            // Subnormal: normalize it.
            let mut e = 127 - 15 + 1;
            let mut m = man;
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x3ff) << 13)
        }
        0x1f => sign | 0x7f80_0000 | (man << 13),
        _ => sign | ((exp + 127 - 15) << 23) | (man << 13),
    };
    f32::from_bits(bits)
}

#[derive(Debug, Clone)]
struct Det {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    score: f32,
    kps: [(f32, f32); 5],
}

/// Decodes the YuNet (2023mar) outputs: for each stride 8/16/32 there are
/// cls, obj, bbox, kps, one row per grid cell.
fn decode_yunet(out: &TVec<TValue>) -> Result<Vec<Det>> {
    // Output order: cls_8, cls_16, cls_32, obj_8.., bbox_8.., kps_8..
    let mut dets = Vec::new();
    for (i, stride) in [8usize, 16, 32].into_iter().enumerate() {
        let cls = out[i].to_plain_array_view::<f32>()?;
        let obj = out[3 + i].to_plain_array_view::<f32>()?;
        let bbox = out[6 + i].to_plain_array_view::<f32>()?;
        let kps = out[9 + i].to_plain_array_view::<f32>()?;
        let (cls, obj, bbox, kps) = (
            cls.as_slice().context("cls")?,
            obj.as_slice().context("obj")?,
            bbox.as_slice().context("bbox")?,
            kps.as_slice().context("kps")?,
        );
        let cols = DET_SIZE / stride;
        let s = stride as f32;
        for idx in 0..cls.len() {
            let score = (cls[idx].clamp(0.0, 1.0) * obj[idx].clamp(0.0, 1.0)).sqrt();
            if score < SCORE_MIN {
                continue;
            }
            let (r, c) = ((idx / cols) as f32, (idx % cols) as f32);
            let b = &bbox[idx * 4..idx * 4 + 4];
            let (cx, cy) = ((c + b[0]) * s, (r + b[1]) * s);
            let (w, h) = (b[2].exp() * s, b[3].exp() * s);
            let k = &kps[idx * 10..idx * 10 + 10];
            let kps = std::array::from_fn(|n| ((k[2 * n] + c) * s, (k[2 * n + 1] + r) * s));
            dets.push(Det {
                x: cx - w / 2.0,
                y: cy - h / 2.0,
                w,
                h,
                score,
                kps,
            });
        }
    }
    Ok(dets)
}

fn iou(a: &Det, b: &Det) -> f32 {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.w).min(b.x + b.w);
    let y2 = (a.y + a.h).min(b.y + b.h);
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    inter / (a.w * a.h + b.w * b.h - inter).max(1e-6)
}

fn nms(mut dets: Vec<Det>) -> Vec<Det> {
    dets.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<Det> = Vec::new();
    for d in dets {
        if keep.iter().all(|k| iou(k, &d) < NMS_IOU) {
            keep.push(d);
        }
    }
    keep
}

/// Standard position of the 5 points (eyes, nose, mouth corners) in a
/// 112x112 face, the one SFace was trained with.
const TEMPLATE: [(f32, f32); 5] = [
    (38.2946, 51.6963),
    (73.5318, 51.5014),
    (56.0252, 71.7366),
    (41.5493, 92.3655),
    (70.7299, 92.2041),
];

/// Crops the straightened face to 112x112 with a similarity transform
/// (rotation + scale + translation) that maps the points onto the template.
fn align(img: &RgbImage, pts: &[(f32, f32); 5]) -> RgbImage {
    // Least-squares estimate of dst = [a -b; b a] * src + t (2D Umeyama).
    let n = 5.0;
    let (mut sx, mut sy, mut dx, mut dy) = (0.0, 0.0, 0.0, 0.0);
    for i in 0..5 {
        sx += pts[i].0;
        sy += pts[i].1;
        dx += TEMPLATE[i].0;
        dy += TEMPLATE[i].1;
    }
    let (sx, sy, dx, dy) = (sx / n, sy / n, dx / n, dy / n);
    let (mut num_a, mut num_b, mut den) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..5 {
        let (px, py) = (pts[i].0 - sx, pts[i].1 - sy);
        let (qx, qy) = (TEMPLATE[i].0 - dx, TEMPLATE[i].1 - dy);
        num_a += px * qx + py * qy;
        num_b += px * qy - py * qx;
        den += px * px + py * py;
    }
    let (a, b) = (num_a / den.max(1e-6), num_b / den.max(1e-6));
    // Inverse transform: for each pixel of the crop, where to read.
    let det = a * a + b * b;
    let (ia, ib) = (a / det, -b / det);
    let (w, h) = (img.width() as f32, img.height() as f32);
    RgbImage::from_fn(112, 112, |x, y| {
        let (qx, qy) = (x as f32 - dx, y as f32 - dy);
        let px = ia * qx - ib * qy + sx;
        let py = ib * qx + ia * qy + sy;
        if px < 0.0 || py < 0.0 || px > w - 1.0 || py > h - 1.0 {
            return image::Rgb([0, 0, 0]);
        }
        bilinear(img, px, py)
    })
}

fn bilinear(img: &RgbImage, x: f32, y: f32) -> image::Rgb<u8> {
    let (x0, y0) = (x.floor() as u32, y.floor() as u32);
    let (x1, y1) = (
        (x0 + 1).min(img.width() - 1),
        (y0 + 1).min(img.height() - 1),
    );
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let p = |x, y| img.get_pixel(x, y).0;
    let (a, b, c, d) = (p(x0, y0), p(x1, y0), p(x0, y1), p(x1, y1));
    image::Rgb(std::array::from_fn(|i| {
        let top = a[i] as f32 * (1.0 - fx) + b[i] as f32 * fx;
        let bot = c[i] as f32 * (1.0 - fx) + d[i] as f32 * fx;
        (top * (1.0 - fy) + bot * fy).round() as u8
    }))
}

/// Result of a clustering: faces to add to existing people and groups of
/// faces that become new people.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct Clusters {
    pub assign: Vec<(i64, i64)>,
    pub new_groups: Vec<Vec<i64>>,
}

fn normalize_into(sum: &[f32], out: &mut [f32]) {
    let n = sum.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    out.iter_mut().zip(sum).for_each(|(o, s)| *o = s / n);
}

/// Index of the most similar vector among the contiguous ones in `centers`
/// (`dim` numbers each), with the similarity.
fn best_match(centers: &[f32], dim: usize, v: &[f32]) -> Option<(usize, f32)> {
    centers
        .chunks_exact(dim)
        .map(|c| similarity(c, v))
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

/// Group ready to become a person: faces and the sum of their vectors.
pub type ReadyGroup = (Vec<i64>, Vec<f32>);

/// Incremental face clustering. Keeps the people's centers and the pending
/// groups in memory: during analysis it is fed only the new faces, without
/// re-reading all the vectors at every batch. Each face without a person
/// goes to the most similar person (above the threshold), otherwise to the
/// most similar pending group, otherwise it opens a new group. A group with
/// at least `min_group` faces becomes a person (see [`take`](Self::take)).
pub struct Clusterer {
    dim: usize,
    threshold: f32,
    min_group: usize,
    /// People: ids, vector sums and normalized centers, contiguous.
    person_ids: Vec<i64>,
    person_sums: Vec<f32>,
    person_centers: Vec<f32>,
    /// Pending groups: contiguous sums and centers, faces of each.
    group_sums: Vec<f32>,
    group_centers: Vec<f32>,
    group_faces: Vec<Vec<i64>>,
    /// Assignments to existing people not yet handed over.
    assign: Vec<(i64, i64)>,
}

impl Clusterer {
    /// `persons`: (person, sum of the vectors of their faces).
    pub fn new(persons: Vec<(i64, Vec<f32>)>, threshold: f32, min_group: usize) -> Self {
        let mut c = Self {
            dim: 0,
            threshold,
            min_group,
            person_ids: Vec::new(),
            person_sums: Vec::new(),
            person_centers: Vec::new(),
            group_sums: Vec::new(),
            group_centers: Vec::new(),
            group_faces: Vec::new(),
            assign: Vec::new(),
        };
        for (p, sum) in persons {
            c.add_person(p, &sum);
        }
        c
    }

    /// Adds a person (e.g. just created from a group) with the sum of the
    /// vectors of their faces.
    pub fn add_person(&mut self, id: i64, sum: &[f32]) {
        if self.dim == 0 {
            self.dim = sum.len();
        }
        if sum.len() != self.dim || self.dim == 0 {
            return;
        }
        self.person_ids.push(id);
        self.person_sums.extend_from_slice(sum);
        let start = self.person_centers.len();
        self.person_centers.resize(start + self.dim, 0.0);
        normalize_into(sum, &mut self.person_centers[start..]);
    }

    /// A face without a person.
    pub fn add(&mut self, face: i64, v: &[f32]) {
        if self.dim == 0 {
            self.dim = v.len();
        }
        let dim = self.dim;
        if v.len() != dim || dim == 0 {
            return;
        }
        if let Some((i, s)) = best_match(&self.person_centers, dim, v) {
            if s >= self.threshold {
                self.assign.push((face, self.person_ids[i]));
                // The center follows the faces the person gains.
                let r = i * dim..(i + 1) * dim;
                self.person_sums[r.clone()]
                    .iter_mut()
                    .zip(v)
                    .for_each(|(a, b)| *a += b);
                normalize_into(&self.person_sums[r.clone()], &mut self.person_centers[r]);
                return;
            }
        }
        match best_match(&self.group_centers, dim, v) {
            Some((i, s)) if s >= self.threshold => {
                let r = i * dim..(i + 1) * dim;
                self.group_sums[r.clone()]
                    .iter_mut()
                    .zip(v)
                    .for_each(|(a, b)| *a += b);
                normalize_into(&self.group_sums[r.clone()], &mut self.group_centers[r]);
                self.group_faces[i].push(face);
            }
            _ => {
                self.group_sums.extend_from_slice(v);
                self.group_centers.extend_from_slice(v);
                self.group_faces.push(vec![face]);
            }
        }
    }

    /// Pending groups (faces without a person not yet similar enough to
    /// others).
    pub fn pending_groups(&self) -> usize {
        self.group_faces.len()
    }

    /// Memory used by the clustering (bytes, approximate): vectors of people
    /// and groups, ids of pending faces and assignments not yet handed over.
    pub fn memory_bytes(&self) -> usize {
        let floats = self.person_sums.len()
            + self.person_centers.len()
            + self.group_sums.len()
            + self.group_centers.len();
        let faces: usize = self.group_faces.iter().map(|g| g.len()).sum();
        floats * std::mem::size_of::<f32>()
            + (faces + self.person_ids.len()) * std::mem::size_of::<i64>()
            + self.assign.len() * std::mem::size_of::<(i64, i64)>()
    }

    /// Forgets faces deleted from the catalog (re-analysis of a photo,
    /// permanent deletion, cancelled import), with their vector: they must not
    /// end up in a new person, and their vector leaves the sum and the center
    /// of the group or person they were in (assignment not yet handed over, or
    /// person recorded in the catalog). A group left without faces disappears.
    pub fn forget(&mut self, gone: &[crate::db::RemovedFace]) {
        if gone.is_empty() {
            return;
        }
        let vecs: std::collections::HashMap<i64, &crate::db::RemovedFace> =
            gone.iter().map(|f| (f.id, f)).collect();
        // Person to remove each face from: the one of the pending assignment
        // (in the catalog the face does not have one yet), otherwise the one
        // in the catalog.
        let mut from_person: Vec<(i64, &[f32])> = Vec::new();
        let mut in_assign: std::collections::HashSet<i64> = std::collections::HashSet::new();
        self.assign.retain(|(f, p)| match vecs.get(f) {
            Some(g) => {
                from_person.push((*p, g.embedding.as_slice()));
                in_assign.insert(*f);
                false
            }
            None => true,
        });
        for g in gone.iter().filter(|g| !in_assign.contains(&g.id)) {
            if let Some(p) = g.person {
                from_person.push((p, g.embedding.as_slice()));
            }
        }
        self.subtract_from_persons(&from_person);
        let dim = self.dim;
        let mut i = 0;
        while i < self.group_faces.len() {
            let before = self.group_faces[i].len();
            let mut removed: Vec<&[f32]> = Vec::new();
            self.group_faces[i].retain(|f| match vecs.get(f) {
                Some(g) => {
                    removed.push(g.embedding.as_slice());
                    false
                }
                None => true,
            });
            if !self.group_faces[i].is_empty() {
                if self.group_faces[i].len() != before && dim > 0 {
                    // Sum without the removed faces, center recomputed.
                    let r = i * dim..(i + 1) * dim;
                    for v in removed.iter().filter(|v| v.len() == dim) {
                        self.group_sums[r.clone()]
                            .iter_mut()
                            .zip(*v)
                            .for_each(|(a, b)| *a -= b);
                    }
                    normalize_into(&self.group_sums[r.clone()], &mut self.group_centers[r]);
                }
                i += 1;
                continue;
            }
            let last = self.group_faces.len() - 1;
            if i != last {
                self.group_sums
                    .copy_within(last * dim..(last + 1) * dim, i * dim);
                self.group_centers
                    .copy_within(last * dim..(last + 1) * dim, i * dim);
            }
            self.group_sums.truncate(last * dim);
            self.group_centers.truncate(last * dim);
            self.group_faces.swap_remove(i);
        }
    }

    /// (Normalized) center of a person, for tests.
    #[cfg(test)]
    pub(crate) fn person_center(&self, id: i64) -> Option<&[f32]> {
        let i = self.person_ids.iter().position(|&p| p == id)?;
        Some(&self.person_centers[i * self.dim..(i + 1) * self.dim])
    }

    /// Subtracts the vectors from the sum of the given people and recomputes
    /// their center. An unknown person (created outside this clustering) or
    /// a vector of another dimension is ignored.
    fn subtract_from_persons(&mut self, gone: &[(i64, &[f32])]) {
        let dim = self.dim;
        if dim == 0 {
            return;
        }
        let mut touched: Vec<usize> = Vec::new();
        for (p, v) in gone.iter().filter(|(_, v)| v.len() == dim) {
            let Some(i) = self.person_ids.iter().position(|x| x == p) else {
                continue;
            };
            self.person_sums[i * dim..(i + 1) * dim]
                .iter_mut()
                .zip(*v)
                .for_each(|(a, b)| *a -= b);
            if !touched.contains(&i) {
                touched.push(i);
            }
        }
        for i in touched {
            let r = i * dim..(i + 1) * dim;
            normalize_into(&self.person_sums[r.clone()], &mut self.person_centers[r]);
        }
    }

    /// Hands over the accumulated assignments and the groups that became
    /// large enough (removed from pending), each with the sum of its vectors:
    /// once created, the people must be registered with
    /// [`add_person`](Self::add_person).
    pub fn take(&mut self) -> (Vec<(i64, i64)>, Vec<ReadyGroup>) {
        let dim = self.dim;
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.group_faces.len() {
            if self.group_faces[i].len() < self.min_group {
                i += 1;
                continue;
            }
            // Removal by swapping with the last one, in the contiguous vectors too.
            let last = self.group_faces.len() - 1;
            let sum = self.group_sums[i * dim..(i + 1) * dim].to_vec();
            if i != last {
                self.group_sums
                    .copy_within(last * dim..(last + 1) * dim, i * dim);
                self.group_centers
                    .copy_within(last * dim..(last + 1) * dim, i * dim);
            }
            self.group_sums.truncate(last * dim);
            self.group_centers.truncate(last * dim);
            ready.push((self.group_faces.swap_remove(i), sum));
        }
        (std::mem::take(&mut self.assign), ready)
    }
}

/// Clusters in one go (see [`Clusterer`]): `faces` contains both the faces
/// with a person (they give the centers) and those to cluster. Faces removed
/// by hand from a person are not touched.
#[cfg(test)]
pub fn cluster(faces: &[crate::db::FaceVec], threshold: f32, min_group: usize) -> Clusters {
    let mut sums: Vec<(i64, Vec<f32>)> = Vec::new();
    for (_, p, _, v) in faces {
        if let Some(p) = p {
            match sums.iter_mut().find(|(q, _)| q == p) {
                Some((_, s)) => s.iter_mut().zip(v).for_each(|(a, b)| *a += b),
                None => sums.push((*p, v.clone())),
            }
        }
    }
    let mut c = Clusterer::new(sums, threshold, min_group);
    for (id, p, manual, v) in faces {
        if p.is_none() && !manual {
            c.add(*id, v);
        }
    }
    let (assign, groups) = c.take();
    let mut new_groups: Vec<Vec<i64>> = groups.into_iter().map(|g| g.0).collect();
    new_groups.sort();
    Clusters { assign, new_groups }
}

/// Square crop around a face (a bit wider than the box).
pub fn crop_face(img: &RgbImage, rect: [f64; 4], size: u32) -> RgbImage {
    let (w, h) = (img.width() as f64, img.height() as f64);
    let (cx, cy) = ((rect[0] + rect[2] / 2.0) * w, (rect[1] + rect[3] / 2.0) * h);
    let side = ((rect[2] * w).max(rect[3] * h) * 1.5)
        .min(w)
        .min(h)
        .max(1.0);
    let x = (cx - side / 2.0).clamp(0.0, w - side);
    let y = (cy - side / 2.0).clamp(0.0, h - side);
    let sub =
        image::imageops::crop_imm(img, x as u32, y as u32, side as u32, side as u32).to_image();
    image::imageops::resize(&sub, size, size, FilterType::CatmullRom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clustering_groups_similar_faces_and_respects_choices() {
        let v = |a: f32, b: f32| {
            let n = (a * a + b * b).sqrt();
            vec![a / n, b / n, 0.0]
        };
        let faces: Vec<crate::db::FaceVec> = vec![
            (1, Some(10), true, v(1.0, 0.0)), // existing person
            (2, None, false, v(0.98, 0.1)),   // similar to them
            (3, None, false, v(0.0, 1.0)),    // new group
            (4, None, false, v(0.1, 0.99)),
            (5, None, false, v(0.05, 1.0)),
            (6, None, true, v(1.0, 0.01)), // removed by hand: stays out
            (7, None, false, vec![0.0, 0.0, 1.0]), // alone: no person
        ];
        let c = cluster(&faces, 0.5, 3);
        assert_eq!(c.assign, vec![(2, 10)]);
        assert_eq!(c.new_groups, vec![vec![3, 4, 5]]);
    }

    #[test]
    fn incremental_clustering_promotes_groups_across_batches() {
        let v = |a: f32, b: f32, c: f32| {
            let n = (a * a + b * b + c * c).sqrt();
            vec![a / n, b / n, c / n]
        };
        let mut cl = Clusterer::new(vec![(10, v(1.0, 0.0, 0.0))], 0.5, 3);
        // First batch: one goes to person 10, two open a group.
        cl.add(1, &v(0.95, 0.1, 0.0));
        cl.add(2, &v(0.0, 1.0, 0.0));
        cl.add(3, &v(0.1, 0.98, 0.0));
        let (assign, ready) = cl.take();
        assert_eq!(assign, vec![(1, 10)]);
        assert!(ready.is_empty(), "two faces are not enough for a person");
        // Second batch: the third face completes the group, which becomes a person.
        cl.add(4, &v(0.05, 1.0, 0.02));
        cl.add(5, &v(0.0, 0.0, 1.0));
        assert_eq!(cl.pending_groups(), 2, "group [2,3,4] and isolated face 5");
        let (assign, ready) = cl.take();
        assert!(assign.is_empty());
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, vec![2, 3, 4]);
        assert_eq!(
            cl.pending_groups(),
            1,
            "the group that became a person leaves pending"
        );
        cl.add_person(20, &ready[0].1);
        // Later faces go to the new person; the isolated one stays pending.
        cl.add(6, &v(0.0, 0.97, 0.1));
        let (assign, ready) = cl.take();
        assert_eq!(assign, vec![(6, 20)]);
        assert!(ready.is_empty());
        // Two faces similar to the isolated one complete another group.
        cl.add(8, &v(0.0, 0.1, 1.0));
        cl.add(9, &v(0.05, 0.0, 1.0));
        let (_, ready) = cl.take();
        assert_eq!(
            ready.iter().map(|g| g.0.clone()).collect::<Vec<_>>(),
            vec![vec![5, 8, 9]]
        );
        // Vectors of a different length are ignored, without panicking.
        cl.add(7, &[1.0, 0.0]);
        assert_eq!(cl.take(), (vec![], vec![]));
    }

    #[test]
    fn f16_roundtrip_is_close_and_exact_on_halves() {
        for x in [
            0.0f32, -0.0, 1.0, -1.0, 0.5, 0.333_333, -0.123_456, 6.1e-5, 3.0e-7, 65504.0, 1e9,
            -1e-9,
        ] {
            let back = f16_to_f32(f32_to_f16(x));
            let tol = (x.abs() * 1e-3).max(6e-8);
            if x.abs() < 65520.0 {
                assert!((back - x).abs() <= tol, "{x} -> {back}");
            } else {
                assert!(back.is_infinite());
            }
        }
        // All finite f16 values come back identical.
        for h in 0u16..=0xffff {
            if (h >> 10) & 0x1f == 0x1f {
                continue;
            }
            assert_eq!(f32_to_f16(f16_to_f32(h)), h, "{h:#06x}");
        }
        assert!(f16_to_f32(f32_to_f16(f32::NAN)).is_nan());
    }

    #[test]
    fn f16_embeddings_keep_similarities_and_clusters() {
        // Normalized vectors of 128 numbers, like SFace's.
        let mut seed = 12345u64;
        let mut rnd = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        let norm = |v: Vec<f32>| {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.into_iter().map(|x| x / n).collect::<Vec<f32>>()
        };
        let base: Vec<Vec<f32>> = (0..4)
            .map(|_| norm((0..128).map(|_| rnd()).collect()))
            .collect();
        let mut faces = Vec::new();
        for (p, b) in base.iter().enumerate() {
            for _ in 0..5 {
                // Same person: the base vector plus a bit of noise.
                faces.push((p, norm(b.iter().map(|x| x + 0.06 * rnd()).collect())));
            }
        }
        let back: Vec<Vec<f32>> = faces
            .iter()
            .map(|(_, v)| embedding_from_bytes(&embedding_to_bytes(v)))
            .collect();
        assert_eq!(
            embedding_to_bytes(&faces[0].1).len(),
            256,
            "2 bytes per number"
        );
        let mut worst = 0f32;
        for i in 0..faces.len() {
            for j in 0..faces.len() {
                worst = worst.max(
                    (similarity(&faces[i].1, &faces[j].1) - similarity(&back[i], &back[j])).abs(),
                );
            }
        }
        assert!(worst < 2e-3, "similarity difference {worst}");
        // The same clustering with the real threshold.
        let group = |vs: &[Vec<f32>]| {
            let fv: Vec<crate::db::FaceVec> = vs
                .iter()
                .enumerate()
                .map(|(i, v)| (i as i64, None, false, v.clone()))
                .collect();
            cluster(&fv, SAME_PERSON, MIN_GROUP).new_groups
        };
        let a = group(&faces.iter().map(|f| f.1.clone()).collect::<Vec<_>>());
        assert_eq!(a.len(), 4, "four people");
        assert_eq!(a, group(&back));
    }

    #[test]
    fn similarity_matches_naive_dot_product() {
        let a: Vec<f32> = (0..131).map(|i| (i as f32 * 0.37).sin()).collect();
        let b: Vec<f32> = (0..131).map(|i| (i as f32 * 0.11).cos()).collect();
        let naive: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!((similarity(&a, &b) - naive).abs() < 1e-4);
    }

    /// Requires the models and some photos: PHOTOAPP_FACE_MODELS and PHOTOAPP_FACE_SAMPLES.
    #[test]
    fn recognizes_same_person() {
        let (Ok(models), Ok(samples)) = (
            std::env::var("PHOTOAPP_FACE_MODELS"),
            std::env::var("PHOTOAPP_FACE_SAMPLES"),
        ) else {
            eprintln!("models not available, test skipped");
            return;
        };
        assert!(models_ready(Path::new(&models)));
        let t = std::time::Instant::now();
        let m = FaceModels::load(Path::new(&models)).unwrap();
        eprintln!("loading {:?}", t.elapsed());
        let mut all = Vec::new();
        for e in std::fs::read_dir(&samples).unwrap().flatten() {
            let img = image::open(e.path()).unwrap().to_rgb8();
            let t = std::time::Instant::now();
            let faces = m.analyze(&img).unwrap();
            eprintln!(
                "{}: {} faces in {:?}",
                e.file_name().to_string_lossy(),
                faces.len(),
                t.elapsed()
            );
            for f in faces {
                eprintln!("   {:?} {:.2}", f.rect, f.score);
                all.push((e.file_name().to_string_lossy().to_string(), f.embedding));
            }
        }
        for i in 0..all.len() {
            for j in i + 1..all.len() {
                eprintln!(
                    "{:.3}  {} / {}",
                    similarity(&all[i].1, &all[j].1),
                    all[i].0,
                    all[j].0
                );
            }
        }
    }

    fn rf(id: i64, embedding: Vec<f32>) -> crate::db::RemovedFace {
        crate::db::RemovedFace {
            id,
            person: None,
            embedding,
        }
    }

    /// The vector of a forgotten face also leaves the person's center: both
    /// for an assignment not yet handed over and for a face that already had
    /// the person in the catalog.
    #[test]
    fn forgotten_faces_leave_the_person_center() {
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![0.8, 0.6, 0.0];
        let close = |x: &[f32], y: &[f32]| x.iter().zip(y).all(|(p, q)| (p - q).abs() < 1e-5);
        // Person 7 with a face `a` in the catalog; `b` arrives (assigned).
        let mut cl = Clusterer::new(vec![(7, a.clone())], 0.5, 9);
        cl.add(3, &b);
        assert_eq!(cl.assign, vec![(3, 7)]);
        cl.forget(&[rf(3, b.clone())]);
        assert!(cl.assign.is_empty(), "assignment removed");
        assert!(close(&cl.person_sums, &a), "{:?}", cl.person_sums);
        assert!(close(&cl.person_centers, &a));
        // Face already of the person in the catalog: leaves the sum once.
        let mut cl = Clusterer::new(vec![(7, vec![1.8, 0.6, 0.0])], 0.5, 9);
        cl.forget(&[crate::db::RemovedFace {
            id: 4,
            person: Some(7),
            embedding: b.clone(),
        }]);
        assert!(close(&cl.person_sums, &a), "{:?}", cl.person_sums);
        assert!(close(&cl.person_centers, &a));
        // Unknown person: nothing changes.
        cl.forget(&[crate::db::RemovedFace {
            id: 5,
            person: Some(99),
            embedding: b,
        }]);
        assert!(close(&cl.person_sums, &a));
    }

    #[test]
    fn forgotten_faces_never_reach_a_person() {
        let v = |x: f32| vec![x, 1.0 - x, 0.0];
        let mut cl = Clusterer::new(vec![], 0.9, 2);
        cl.add(1, &v(1.0));
        cl.add(2, &v(0.0));
        cl.add(3, &v(0.0));
        let before = cl.memory_bytes();
        cl.forget(&[rf(1, v(1.0)), rf(3, v(0.0))]);
        assert_eq!(cl.pending_groups(), 1, "the group left empty disappears");
        assert!(cl.memory_bytes() < before);
        let (_, ready) = cl.take();
        assert!(ready.is_empty(), "a single face does not make a person");
        cl.add(4, &v(0.0));
        let (_, ready) = cl.take();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, [2, 4]);
    }

    /// The vector of a forgotten face leaves the sum of its group: the
    /// center goes back to that of the remaining faces.
    #[test]
    fn forgotten_faces_leave_the_group_center() {
        let mut cl = Clusterer::new(vec![], 0.5, 9);
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![0.8, 0.6, 0.0];
        cl.add(1, &a);
        cl.add(2, &b);
        assert_eq!(cl.pending_groups(), 1);
        cl.forget(&[rf(2, b.clone())]);
        assert_eq!(cl.group_faces, vec![vec![1]]);
        for (x, y) in cl.group_sums.iter().zip(&a) {
            assert!((x - y).abs() < 1e-6, "sum {:?}", cl.group_sums);
        }
        for (x, y) in cl.group_centers.iter().zip(&a) {
            assert!((x - y).abs() < 1e-6, "center {:?}", cl.group_centers);
        }
        // Pending assignments count toward memory.
        let mut cl = Clusterer::new(vec![(7, a.clone())], 0.5, 9);
        let before = cl.memory_bytes();
        cl.add(3, &a);
        assert!(cl.memory_bytes() > before);
    }
}
