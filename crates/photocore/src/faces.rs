//! Riconoscimento dei volti, tutto in locale e in Rust puro (tract).
//!
//! - rilevamento: YuNet (OpenCV Zoo, licenza MIT), ~230 KB;
//! - riconoscimento: SFace (OpenCV Zoo, Apache-2.0), vettore di 128 numeri
//!   per volto; due volti sono la stessa persona se i vettori sono simili.
//!
//! I modelli non sono inclusi nell'app: si scaricano quando l'utente attiva
//! la funzione (vedi [`MODELS`]).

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

/// Vero se i modelli sono presenti e integri nella cartella.
pub fn models_ready(dir: &Path) -> bool {
    MODELS.iter().all(|(name, _, hash)| {
        std::fs::read(dir.join(name)).is_ok_and(|b| blake3::hash(&b).to_hex().as_str() == *hash)
    })
}

/// Controlla i byte scaricati di un modello.
pub fn model_bytes_ok(name: &str, bytes: &[u8]) -> bool {
    MODELS.iter().any(|(n, _, h)| *n == name && blake3::hash(bytes).to_hex().as_str() == *h)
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
            .context("modello rilevamento volti")?
            .with_input_fact(0, f32::fact([1, 3, DET_SIZE, DET_SIZE]).into())?
            .into_optimized()?
            .into_runnable()?;
        let rec = tract_onnx::onnx()
            .model_for_path(dir.join(RECOGNIZER_FILE))
            .context("modello riconoscimento volti")?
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
        let (sw, sh) = (((w as f32 * scale).round() as u32).max(1), ((h as f32 * scale).round() as u32).max(1));
        let small = image::imageops::resize(img, sw, sh, FilterType::Triangle);
        // YuNet vuole BGR, valori 0..255.
        let input = tract_ndarray::Array4::<f32>::from_shape_fn((1, 3, DET_SIZE, DET_SIZE), |(_, c, y, x)| {
            if x < sw as usize && y < sh as usize {
                small.get_pixel(x as u32, y as u32)[2 - c] as f32
            } else {
                0.0
            }
        });
        let out = self.det.run(tvec!(Tensor::from(input).into()))?;
        let mut dets = decode_yunet(&out)?;
        dets.retain(|d| d.score >= SCORE_MIN && d.w >= MIN_FACE && d.h >= MIN_FACE);
        let dets = nms(dets);

        let mut faces = Vec::with_capacity(dets.len());
        for d in dets {
            // Punti di riferimento riportati sull'immagine originale.
            let pts: [(f32, f32); 5] = std::array::from_fn(|i| (d.kps[i].0 / scale, d.kps[i].1 / scale));
            let crop = align(img, &pts);
            let embedding = self.embed(&crop)?;
            let rect = [
                (d.x / scale / w as f32).clamp(0.0, 1.0),
                (d.y / scale / h as f32).clamp(0.0, 1.0),
                (d.w / scale / w as f32).min(1.0),
                (d.h / scale / h as f32).min(1.0),
            ];
            faces.push(Face { rect, score: d.score, embedding });
        }
        Ok(faces)
    }

    fn embed(&self, face: &RgbImage) -> Result<Vec<f32>> {
        // SFace: RGB, valori 0..255.
        let input = tract_ndarray::Array4::<f32>::from_shape_fn((1, 3, 112, 112), |(_, c, y, x)| {
            face.get_pixel(x as u32, y as u32)[c] as f32
        });
        let out = self.rec.run(tvec!(Tensor::from(input).into()))?;
        let mut v: Vec<f32> = out[0].to_plain_array_view::<f32>()?.iter().copied().collect();
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
        v.iter_mut().for_each(|x| *x /= n);
        Ok(v)
    }
}

pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

pub fn embedding_to_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

pub fn embedding_from_bytes(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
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
            dets.push(Det { x: cx - w / 2.0, y: cy - h / 2.0, w, h, score, kps });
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
const TEMPLATE: [(f32, f32); 5] =
    [(38.2946, 51.6963), (73.5318, 51.5014), (56.0252, 71.7366), (41.5493, 92.3655), (70.7299, 92.2041)];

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
    let (x1, y1) = ((x0 + 1).min(img.width() - 1), (y0 + 1).min(img.height() - 1));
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
#[derive(Debug, Default)]
pub struct Clusters {
    pub assign: Vec<(i64, i64)>,
    pub new_groups: Vec<Vec<i64>>,
}

/// Raggruppa i volti senza persona: prima prova ad aggiungerli alle persone
/// esistenti, poi forma nuovi gruppi tra loro. Un gruppo diventa una persona
/// solo se ha almeno `min_group` volti (gli altri restano in attesa di
/// altre foto). I volti tolti a mano da una persona non vengono toccati.
pub fn cluster(faces: &[crate::db::FaceVec], threshold: f32, min_group: usize) -> Clusters {
    let dim = faces.first().map_or(0, |f| f.3.len());
    let mut out = Clusters::default();
    if dim == 0 {
        return out;
    }
    // Centro (somma dei vettori) di ogni persona esistente.
    let mut persons: Vec<(i64, Vec<f32>)> = Vec::new();
    let mut index = std::collections::HashMap::new();
    for (_, p, _, v) in faces {
        if let Some(p) = p {
            let i = *index.entry(*p).or_insert_with(|| {
                persons.push((*p, vec![0.0; dim]));
                persons.len() - 1
            });
            persons[i].1.iter_mut().zip(v).for_each(|(a, b)| *a += b);
        }
    }
    let normalize = |v: &[f32]| {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
        v.iter().map(|x| x / n).collect::<Vec<f32>>()
    };
    let centers: Vec<(i64, Vec<f32>)> = persons.iter().map(|(p, s)| (*p, normalize(s))).collect();

    // Gruppi nuovi: somma dei vettori, centro normalizzato, volti.
    type Group = (Vec<f32>, Vec<f32>, Vec<i64>);
    let mut groups: Vec<Group> = Vec::new();
    for (id, p, manual, v) in faces {
        if p.is_some() || *manual || v.len() != dim {
            continue;
        }
        let best = centers.iter().map(|(p, c)| (*p, similarity(c, v))).max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((p, s)) = best {
            if s >= threshold {
                out.assign.push((*id, p));
                continue;
            }
        }
        let best = groups.iter().enumerate().map(|(i, g)| (i, similarity(&g.1, v))).max_by(|a, b| a.1.total_cmp(&b.1));
        match best {
            Some((i, s)) if s >= threshold => {
                let g = &mut groups[i];
                g.0.iter_mut().zip(v).for_each(|(a, b)| *a += b);
                g.1 = normalize(&g.0);
                g.2.push(*id);
            }
            _ => groups.push((v.clone(), v.clone(), vec![*id])),
        }
    }
    out.new_groups = groups.into_iter().filter(|g| g.2.len() >= min_group).map(|g| g.2).collect();
    out
}

/// Ritaglio quadrato attorno a un volto (un po' più largo del riquadro).
pub fn crop_face(img: &RgbImage, rect: [f64; 4], size: u32) -> RgbImage {
    let (w, h) = (img.width() as f64, img.height() as f64);
    let (cx, cy) = ((rect[0] + rect[2] / 2.0) * w, (rect[1] + rect[3] / 2.0) * h);
    let side = ((rect[2] * w).max(rect[3] * h) * 1.5).min(w).min(h).max(1.0);
    let x = (cx - side / 2.0).clamp(0.0, w - side);
    let y = (cy - side / 2.0).clamp(0.0, h - side);
    let sub = image::imageops::crop_imm(img, x as u32, y as u32, side as u32, side as u32).to_image();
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
            (1, Some(10), true, v(1.0, 0.0)),       // persona esistente
            (2, None, false, v(0.98, 0.1)),         // simile a lei
            (3, None, false, v(0.0, 1.0)),          // nuovo gruppo
            (4, None, false, v(0.1, 0.99)),
            (5, None, false, v(0.05, 1.0)),
            (6, None, true, v(1.0, 0.01)),          // tolto a mano: resta fuori
            (7, None, false, vec![0.0, 0.0, 1.0]),  // da solo: niente persona
        ];
        let c = cluster(&faces, 0.5, 3);
        assert_eq!(c.assign, vec![(2, 10)]);
        assert_eq!(c.new_groups, vec![vec![3, 4, 5]]);
    }

    /// Richiede i modelli e alcune foto: PHOTOAPP_FACE_MODELS e PHOTOAPP_FACE_SAMPLES.
    #[test]
    fn recognizes_same_person() {
        let (Ok(models), Ok(samples)) = (std::env::var("PHOTOAPP_FACE_MODELS"), std::env::var("PHOTOAPP_FACE_SAMPLES")) else {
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
            eprintln!("{}: {} volti in {:?}", e.file_name().to_string_lossy(), faces.len(), t.elapsed());
            for f in faces {
                eprintln!("   {:?} {:.2}", f.rect, f.score);
                all.push((e.file_name().to_string_lossy().to_string(), f.embedding));
            }
        }
        for i in 0..all.len() {
            for j in i + 1..all.len() {
                eprintln!("{:.3}  {} / {}", similarity(&all[i].1, &all[j].1), all[i].0, all[j].0);
            }
        }
    }
}
