//! Riconoscimento dei volti, tutto in locale e in Rust puro (tract).
//!
//! - rilevamento: YuNet (OpenCV Zoo, licenza MIT), ~230 KB;
//! - riconoscimento: SFace (OpenCV Zoo, Apache-2.0), vettore di 128 numeri
//!   per volto; due volti sono la stessa persona se i vettori sono simili.
//!
//! I modelli non sono inclusi nell'app: si scaricano quando l'utente attiva
//! la funzione (vedi [`MODELS`]).

use crate::tr;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use image::{imageops::FilterType, RgbImage};
use tract_onnx::prelude::*;

/// Modelli da scaricare: (nome del file, indirizzi in ordine di preferenza,
/// hash BLAKE3). Il file viene accettato solo se l'hash corrisponde.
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
/// Dimensione totale approssimativa dei modelli (per l'interfaccia).
pub const MODELS_MB: u32 = 39;

/// Vero se i modelli sono presenti e integri nella cartella. L'hash (39 MB
/// da leggere) si calcola una volta: finché dimensione e data di modifica
/// del file non cambiano, l'esito resta valido.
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

/// Controlla i byte scaricati di un modello.
pub fn model_bytes_ok(name: &str, bytes: &[u8]) -> bool {
    MODELS
        .iter()
        .any(|(n, _, h)| *n == name && blake3::hash(bytes).to_hex().as_str() == *h)
}

/// Lato lungo dell'immagine analizzata (il ritaglio per il riconoscimento
/// viene da qui, il rilevamento la riduce a DET_SIZE).
pub const ANALYSIS_SIZE: u32 = 1280;
/// Lato dell'immagine su cui si cercano i volti.
const DET_SIZE: usize = 640;
const SCORE_MIN: f32 = 0.8;
const NMS_IOU: f32 = 0.3;
/// Volti più piccoli (in pixel, a DET_SIZE) non si riconoscono bene: si scartano.
const MIN_FACE: f32 = 20.0;
/// Somiglianza (coseno) oltre la quale due volti sono la stessa persona.
/// Più alta di quella suggerita per SFace (0.36): meglio due gruppi della
/// stessa persona (si uniscono con un clic) che due persone mescolate.
pub const SAME_PERSON: f32 = 0.5;
/// Volti necessari perché un gruppo diventi una persona.
pub const MIN_GROUP: usize = 3;
/// Versione dell'analisi: aumentandola le foto vengono rianalizzate.
pub const ANALYSIS_VERSION: i64 = 1;

type Plan = Arc<TypedRunnableModel>;

pub struct FaceModels {
    det: Plan,
    rec: Plan,
}

#[derive(Debug, Clone)]
pub struct Face {
    /// Riquadro in frazioni dell'immagine (0..1): x, y, larghezza, altezza.
    pub rect: [f32; 4],
    pub score: f32,
    /// Vettore normalizzato (lunghezza 1).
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

    /// Trova i volti in un'immagine e calcola il vettore di ciascuno.
    pub fn analyze(&self, img: &RgbImage) -> Result<Vec<Face>> {
        let (w, h) = img.dimensions();
        if w < 32 || h < 32 {
            return Ok(Vec::new());
        }
        // Lato lungo a DET_SIZE, il resto nero (le coordinate restano in scala).
        let scale = DET_SIZE as f32 / w.max(h) as f32;
        let (sw, sh) = (
            ((w as f32 * scale).round() as u32).max(1),
            ((h as f32 * scale).round() as u32).max(1),
        );
        let small = image::imageops::resize(img, sw, sh, FilterType::Triangle);
        // YuNet vuole BGR, valori 0..255.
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
            // Punti di riferimento riportati sull'immagine originale.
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
        // SFace: RGB, valori 0..255.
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

/// Somiglianza (prodotto scalare di vettori normalizzati). Otto somme
/// parziali indipendenti: il compilatore le traduce in istruzioni SIMD.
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

/// Vettore di un volto come salvato nel catalogo: numeri a 16 bit (IEEE 754
/// "half"), little-endian. Metà dello spazio dei 32 bit; i vettori sono
/// normalizzati (valori entro ±1), dove l'errore relativo è ~0,05%.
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

/// f32 → f16, arrotondando al più vicino (pari in caso di parità).
fn f32_to_f16(x: f32) -> u16 {
    let b = x.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32;
    let man = b & 0x7f_ffff;
    if exp == 0xff {
        // Infinito o NaN.
        return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        // Subnormale (o zero) in f16.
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
    // Un riporto che passa nell'esponente è l'arrotondamento corretto.
    if rem > 0x1000 || (rem == 0x1000 && r & 1 == 1) {
        r += 1;
    }
    sign | r as u16
}

/// f16 → f32 (esatto).
fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h & 0x8000) as u32) << 16;
    let exp = ((h >> 10) & 0x1f) as u32;
    let man = (h & 0x3ff) as u32;
    let bits = match exp {
        0 if man == 0 => sign,
        0 => {
            // Subnormale: si normalizza.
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

/// Decodifica le uscite di YuNet (2023mar): per ogni passo 8/16/32 ci sono
/// cls, obj, bbox, kps, una riga per cella della griglia.
fn decode_yunet(out: &TVec<TValue>) -> Result<Vec<Det>> {
    // Ordine delle uscite: cls_8, cls_16, cls_32, obj_8.., bbox_8.., kps_8..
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

/// Posizione standard dei 5 punti (occhi, naso, angoli della bocca) in un
/// volto 112x112, quella con cui è stato addestrato SFace.
const TEMPLATE: [(f32, f32); 5] = [
    (38.2946, 51.6963),
    (73.5318, 51.5014),
    (56.0252, 71.7366),
    (41.5493, 92.3655),
    (70.7299, 92.2041),
];

/// Ritaglia il volto raddrizzato a 112x112 con una similitudine
/// (rotazione + scala + traslazione) che porta i punti sul modello.
fn align(img: &RgbImage, pts: &[(f32, f32); 5]) -> RgbImage {
    // Stima ai minimi quadrati di dst = [a -b; b a] * src + t (Umeyama 2D).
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
    // Trasformazione inversa: per ogni pixel del ritaglio, dove leggere.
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

/// Esito di un raggruppamento: volti da aggiungere a persone esistenti e
/// gruppi di volti che diventano nuove persone.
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

/// Indice del vettore più simile tra quelli contigui in `centers` (`dim`
/// numeri ciascuno), con la somiglianza.
fn best_match(centers: &[f32], dim: usize, v: &[f32]) -> Option<(usize, f32)> {
    centers
        .chunks_exact(dim)
        .map(|c| similarity(c, v))
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

/// Gruppo pronto a diventare una persona: volti e somma dei loro vettori.
pub type ReadyGroup = (Vec<i64>, Vec<f32>);

/// Raggruppamento incrementale dei volti. Tiene in memoria i centri delle
/// persone e i gruppi in attesa: durante l'analisi gli si danno solo i volti
/// nuovi, senza rileggere tutti i vettori a ogni blocco. Ogni volto senza
/// persona va alla persona più simile (oltre la soglia), altrimenti al gruppo
/// in attesa più simile, altrimenti apre un gruppo nuovo. Un gruppo con
/// almeno `min_group` volti diventa una persona (vedi [`take`](Self::take)).
pub struct Clusterer {
    dim: usize,
    threshold: f32,
    min_group: usize,
    /// Persone: id, somme dei vettori e centri normalizzati, contigui.
    person_ids: Vec<i64>,
    person_sums: Vec<f32>,
    person_centers: Vec<f32>,
    /// Gruppi in attesa: somme e centri contigui, volti di ciascuno.
    group_sums: Vec<f32>,
    group_centers: Vec<f32>,
    group_faces: Vec<Vec<i64>>,
    /// Assegnazioni a persone esistenti non ancora consegnate.
    assign: Vec<(i64, i64)>,
}

impl Clusterer {
    /// `persons`: (persona, somma dei vettori dei suoi volti).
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

    /// Aggiunge una persona (es. appena creata da un gruppo) con la somma dei
    /// vettori dei suoi volti.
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

    /// Un volto senza persona.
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
                // Il centro segue i volti che la persona acquista.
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

    /// Gruppi in attesa (volti senza persona non ancora abbastanza simili
    /// ad altri).
    pub fn pending_groups(&self) -> usize {
        self.group_faces.len()
    }

    /// Memoria occupata dal raggruppamento (byte, approssimata): vettori di
    /// persone e gruppi, id dei volti in attesa e assegnazioni non ancora
    /// consegnate.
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

    /// Dimentica volti eliminati dal catalogo (rianalisi di una foto,
    /// eliminazione definitiva, import annullato), con il loro vettore: non
    /// devono finire in una persona nuova, e il loro vettore esce dalla somma
    /// e dal centro del gruppo o della persona in cui stavano (assegnazione
    /// ancora da consegnare, o persona registrata nel catalogo). Un gruppo
    /// rimasto senza volti sparisce.
    pub fn forget(&mut self, gone: &[crate::db::RemovedFace]) {
        if gone.is_empty() {
            return;
        }
        let vecs: std::collections::HashMap<i64, &crate::db::RemovedFace> =
            gone.iter().map(|f| (f.id, f)).collect();
        // Persona da cui togliere ciascun volto: quella dell'assegnazione in
        // attesa (nel catalogo il volto non ne ha ancora una), altrimenti
        // quella del catalogo.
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
                    // Somma senza i volti tolti, centro ricalcolato.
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

    /// Centro (normalizzato) di una persona, per i test.
    #[cfg(test)]
    pub(crate) fn person_center(&self, id: i64) -> Option<&[f32]> {
        let i = self.person_ids.iter().position(|&p| p == id)?;
        Some(&self.person_centers[i * self.dim..(i + 1) * self.dim])
    }

    /// Toglie i vettori dalla somma delle persone indicate e ne ricalcola
    /// il centro. Una persona sconosciuta (creata fuori da questo
    /// raggruppamento) o un vettore di un'altra dimensione si ignorano.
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

    /// Consegna le assegnazioni accumulate e i gruppi diventati abbastanza
    /// grandi (tolti dall'attesa), ciascuno con la somma dei suoi vettori:
    /// una volta create, le persone vanno registrate con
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
            // Rimozione per scambio con l'ultimo, anche nei vettori contigui.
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

/// Raggruppa in un colpo solo (vedi [`Clusterer`]): `faces` contiene sia i
/// volti con persona (danno i centri) sia quelli da raggruppare. I volti tolti
/// a mano da una persona non vengono toccati.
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

/// Ritaglio quadrato attorno a un volto (un po' più largo del riquadro).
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
            (1, Some(10), true, v(1.0, 0.0)), // persona esistente
            (2, None, false, v(0.98, 0.1)),   // simile a lei
            (3, None, false, v(0.0, 1.0)),    // nuovo gruppo
            (4, None, false, v(0.1, 0.99)),
            (5, None, false, v(0.05, 1.0)),
            (6, None, true, v(1.0, 0.01)), // tolto a mano: resta fuori
            (7, None, false, vec![0.0, 0.0, 1.0]), // da solo: niente persona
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
        // Primo blocco: uno va alla persona 10, due aprono un gruppo.
        cl.add(1, &v(0.95, 0.1, 0.0));
        cl.add(2, &v(0.0, 1.0, 0.0));
        cl.add(3, &v(0.1, 0.98, 0.0));
        let (assign, ready) = cl.take();
        assert_eq!(assign, vec![(1, 10)]);
        assert!(ready.is_empty(), "due volti non bastano per una persona");
        // Secondo blocco: il terzo volto completa il gruppo, che diventa persona.
        cl.add(4, &v(0.05, 1.0, 0.02));
        cl.add(5, &v(0.0, 0.0, 1.0));
        assert_eq!(cl.pending_groups(), 2, "gruppo [2,3,4] e volto isolato 5");
        let (assign, ready) = cl.take();
        assert!(assign.is_empty());
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, vec![2, 3, 4]);
        assert_eq!(
            cl.pending_groups(),
            1,
            "il gruppo diventato persona lascia l'attesa"
        );
        cl.add_person(20, &ready[0].1);
        // I volti successivi vanno alla nuova persona; quello isolato resta in attesa.
        cl.add(6, &v(0.0, 0.97, 0.1));
        let (assign, ready) = cl.take();
        assert_eq!(assign, vec![(6, 20)]);
        assert!(ready.is_empty());
        // Due volti simili a quello isolato completano un altro gruppo.
        cl.add(8, &v(0.0, 0.1, 1.0));
        cl.add(9, &v(0.05, 0.0, 1.0));
        let (_, ready) = cl.take();
        assert_eq!(
            ready.iter().map(|g| g.0.clone()).collect::<Vec<_>>(),
            vec![vec![5, 8, 9]]
        );
        // Vettori di lunghezza diversa vengono ignorati, senza panico.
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
        // Tutti i valori f16 finiti tornano identici.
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
        // Vettori di 128 numeri normalizzati, come quelli di SFace.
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
                // Stessa persona: il vettore di base più un po' di rumore.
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
            "2 byte per numero"
        );
        let mut worst = 0f32;
        for i in 0..faces.len() {
            for j in 0..faces.len() {
                worst = worst.max(
                    (similarity(&faces[i].1, &faces[j].1) - similarity(&back[i], &back[j])).abs(),
                );
            }
        }
        assert!(worst < 2e-3, "differenza di somiglianza {worst}");
        // Lo stesso raggruppamento con la soglia reale.
        let group = |vs: &[Vec<f32>]| {
            let fv: Vec<crate::db::FaceVec> = vs
                .iter()
                .enumerate()
                .map(|(i, v)| (i as i64, None, false, v.clone()))
                .collect();
            cluster(&fv, SAME_PERSON, MIN_GROUP).new_groups
        };
        let a = group(&faces.iter().map(|f| f.1.clone()).collect::<Vec<_>>());
        assert_eq!(a.len(), 4, "quattro persone");
        assert_eq!(a, group(&back));
    }

    #[test]
    fn similarity_matches_naive_dot_product() {
        let a: Vec<f32> = (0..131).map(|i| (i as f32 * 0.37).sin()).collect();
        let b: Vec<f32> = (0..131).map(|i| (i as f32 * 0.11).cos()).collect();
        let naive: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!((similarity(&a, &b) - naive).abs() < 1e-4);
    }

    /// Richiede i modelli e alcune foto: PHOTOAPP_FACE_MODELS e PHOTOAPP_FACE_SAMPLES.
    #[test]
    fn recognizes_same_person() {
        let (Ok(models), Ok(samples)) = (
            std::env::var("PHOTOAPP_FACE_MODELS"),
            std::env::var("PHOTOAPP_FACE_SAMPLES"),
        ) else {
            eprintln!("modelli non disponibili, test saltato");
            return;
        };
        assert!(models_ready(Path::new(&models)));
        let t = std::time::Instant::now();
        let m = FaceModels::load(Path::new(&models)).unwrap();
        eprintln!("caricamento {:?}", t.elapsed());
        let mut all = Vec::new();
        for e in std::fs::read_dir(&samples).unwrap().flatten() {
            let img = image::open(e.path()).unwrap().to_rgb8();
            let t = std::time::Instant::now();
            let faces = m.analyze(&img).unwrap();
            eprintln!(
                "{}: {} volti in {:?}",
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

    /// Il vettore di un volto dimenticato esce anche dal centro della
    /// persona: sia per un'assegnazione ancora da consegnare sia per un
    /// volto che nel catalogo aveva già la persona.
    #[test]
    fn forgotten_faces_leave_the_person_center() {
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![0.8, 0.6, 0.0];
        let close = |x: &[f32], y: &[f32]| x.iter().zip(y).all(|(p, q)| (p - q).abs() < 1e-5);
        // Persona 7 con un volto `a` nel catalogo; arriva `b` (assegnato).
        let mut cl = Clusterer::new(vec![(7, a.clone())], 0.5, 9);
        cl.add(3, &b);
        assert_eq!(cl.assign, vec![(3, 7)]);
        cl.forget(&[rf(3, b.clone())]);
        assert!(cl.assign.is_empty(), "assegnazione tolta");
        assert!(close(&cl.person_sums, &a), "{:?}", cl.person_sums);
        assert!(close(&cl.person_centers, &a));
        // Volto già della persona nel catalogo: esce dalla somma una volta.
        let mut cl = Clusterer::new(vec![(7, vec![1.8, 0.6, 0.0])], 0.5, 9);
        cl.forget(&[crate::db::RemovedFace {
            id: 4,
            person: Some(7),
            embedding: b.clone(),
        }]);
        assert!(close(&cl.person_sums, &a), "{:?}", cl.person_sums);
        assert!(close(&cl.person_centers, &a));
        // Persona sconosciuta: nulla cambia.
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
        assert_eq!(cl.pending_groups(), 1, "il gruppo rimasto vuoto sparisce");
        assert!(cl.memory_bytes() < before);
        let (_, ready) = cl.take();
        assert!(ready.is_empty(), "un volto solo non fa una persona");
        cl.add(4, &v(0.0));
        let (_, ready) = cl.take();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, [2, 4]);
    }

    /// Il vettore di un volto dimenticato esce dalla somma del suo gruppo:
    /// il centro torna quello dei volti rimasti.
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
            assert!((x - y).abs() < 1e-6, "somma {:?}", cl.group_sums);
        }
        for (x, y) in cl.group_centers.iter().zip(&a) {
            assert!((x - y).abs() < 1e-6, "centro {:?}", cl.group_centers);
        }
        // Le assegnazioni in attesa contano nella memoria.
        let mut cl = Clusterer::new(vec![(7, a.clone())], 0.5, 9);
        let before = cl.memory_bytes();
        cl.add(3, &a);
        assert!(cl.memory_bytes() > before);
    }
}
