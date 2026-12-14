// Editing non distruttivo: le regolazioni sono parametri salvati nel catalogo
// e applicati in tempo reale con WebGL. L'originale non viene mai modificato.
import type { Key } from "./i18n";

export interface Adjustments {
  exposure: number;   // EV, -3..3
  contrast: number;   // -100..100
  highlights: number; // -100..100
  shadows: number;    // -100..100
  whites: number;     // -100..100
  blacks: number;     // -100..100
  temp: number;       // -100..100 (freddo..caldo)
  tint: number;       // -100..100 (verde..magenta)
  saturation: number; // -100..100
  vibrance: number;   // -100..100
  vignette: number;   // -100..100
  rot: number;        // 0, 90, 180, 270
  flip: boolean;
  /** Raddrizzamento in gradi (-45..45), dopo rotazione e ribaltamento. */
  angle: number;
  /** Ritaglio [x, y, larghezza, altezza] in frazioni dell'immagine raddrizzata. */
  crop: [number, number, number, number];
}

/** Lato lungo massimo della texture di modifica. */
const MAX_SIDE = 4096;

export const FULL_CROP: [number, number, number, number] = [0, 0, 1, 1];

export const DEFAULT_ADJ: Adjustments = {
  exposure: 0, contrast: 0, highlights: 0, shadows: 0, whites: 0, blacks: 0,
  temp: 0, tint: 0, saturation: 0, vibrance: 0, vignette: 0, rot: 0, flip: false,
  angle: 0, crop: FULL_CROP,
};

/** Regolazioni numeriche dei cursori. */
export type NumericKey = Exclude<keyof Adjustments, "flip" | "crop">;

/** `label` e `group` sono chiavi di traduzione. */
export const SLIDERS: { key: NumericKey; label: Key; min: number; max: number; step: number; group: Key }[] = [
  { key: "exposure", label: "edit.exposure", min: -3, max: 3, step: 0.01, group: "edit.light" },
  { key: "contrast", label: "edit.contrast", min: -100, max: 100, step: 1, group: "edit.light" },
  { key: "highlights", label: "edit.highlights", min: -100, max: 100, step: 1, group: "edit.light" },
  { key: "shadows", label: "edit.shadows", min: -100, max: 100, step: 1, group: "edit.light" },
  { key: "whites", label: "edit.whites", min: -100, max: 100, step: 1, group: "edit.light" },
  { key: "blacks", label: "edit.blacks", min: -100, max: 100, step: 1, group: "edit.light" },
  { key: "temp", label: "edit.temp", min: -100, max: 100, step: 1, group: "edit.color" },
  { key: "tint", label: "edit.tint", min: -100, max: 100, step: 1, group: "edit.color" },
  { key: "saturation", label: "edit.saturation", min: -100, max: 100, step: 1, group: "edit.color" },
  { key: "vibrance", label: "edit.vibrance", min: -100, max: 100, step: 1, group: "edit.color" },
  { key: "vignette", label: "edit.vignette", min: -100, max: 100, step: 1, group: "edit.effects" },
];

/** Cursori che il miglioramento automatico calcola (luce e colore). */
export const AUTO_KEYS = ["exposure", "contrast", "highlights", "shadows", "whites", "blacks", "temp", "tint", "vibrance"] as const satisfies readonly NumericKey[];

/** Legge le regolazioni salvate, scartando valori non validi o fuori scala. */
export function parseAdj(json: string | null): Adjustments | null {
  if (!json) return null;
  let raw: Record<string, unknown>;
  try { raw = JSON.parse(json); } catch { return null; }
  if (!raw || typeof raw !== "object") return null;
  const a: Adjustments = { ...DEFAULT_ADJ };
  for (const s of SLIDERS) {
    const v = raw[s.key];
    if (typeof v === "number" && Number.isFinite(v)) a[s.key] = Math.min(s.max, Math.max(s.min, v));
  }
  if (typeof raw.rot === "number" && [0, 90, 180, 270].includes(raw.rot)) a.rot = raw.rot;
  a.flip = raw.flip === true;
  if (typeof raw.angle === "number" && Number.isFinite(raw.angle)) a.angle = Math.max(-45, Math.min(45, raw.angle));
  a.crop = validCrop(raw.crop) ?? FULL_CROP;
  return a;
}

function validCrop(c: unknown): [number, number, number, number] | null {
  if (!Array.isArray(c) || c.length !== 4 || !c.every((v) => typeof v === "number" && Number.isFinite(v))) return null;
  const [x, y, w, h] = c as number[];
  if (w < 0.01 || h < 0.01 || x < 0 || y < 0 || x + w > 1.0001 || y + h > 1.0001) return null;
  return [x, y, w, h];
}

const isFullCrop = (c: readonly number[]) => c[0] === 0 && c[1] === 0 && c[2] === 1 && c[3] === 1;

export function isIdentity(a: Adjustments): boolean {
  return (Object.keys(DEFAULT_ADJ) as (keyof Adjustments)[]).every((k) =>
    k === "crop" ? isFullCrop(a.crop) : a[k] === DEFAULT_ADJ[k]);
}

/** Copia indipendente (il ritaglio è un array). */
export const cloneAdj = (a: Adjustments): Adjustments => ({ ...a, crop: [...a.crop] as Adjustments["crop"] });

/**
 * Ingrandimento necessario perché l'immagine ruotata di `angle` gradi copra
 * ancora tutto il riquadro (niente angoli vuoti). `aspect` = larghezza/altezza.
 */
function fillScale(angle: number, aspect: number): number {
  const t = (Math.abs(angle) * Math.PI) / 180;
  const c = Math.cos(t), s = Math.sin(t);
  return Math.max(c + s / aspect, c + s * aspect);
}

const VS = `#version 300 es
in vec2 pos;
out vec2 q;
void main() {
  q = pos * 0.5 + 0.5;
  q.y = 1.0 - q.y;
  gl_Position = vec4(pos, 0.0, 1.0);
}`;

const FS = `#version 300 es
precision highp float;
in vec2 q;
out vec4 color;
uniform sampler2D img;
uniform int rot;
uniform bool flip;
uniform vec4 crop;     // x, y, w, h nello spazio raddrizzato
uniform float angle;   // radianti
uniform float aspect;  // larghezza/altezza dopo la rotazione a 90°
uniform float fill;    // ingrandimento per coprire il riquadro
uniform float exposure, contrast, highlights, shadows, whites, blacks, temp, tint, saturation, vibrance, vignette;

vec3 toLin(vec3 c) { return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(0.04045, c)); }
vec3 toSrgb(vec3 c) { c = max(c, 0.0); return mix(c * 12.92, 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055, step(0.0031308, c)); }
float luma(vec3 c) { return dot(c, vec3(0.2126, 0.7152, 0.0722)); }

// Stessa mappatura di edits.rs: ritaglio -> raddrizzamento -> orientamento.
vec2 sourceUv(vec2 q) {
  vec2 o = crop.xy + q * crop.zw;
  vec2 p = (o - 0.5) * vec2(aspect, 1.0);
  float c = cos(angle), s = sin(angle);
  p = vec2(c * p.x + s * p.y, -s * p.x + c * p.y) / fill;
  vec2 t = p / vec2(aspect, 1.0) + 0.5;
  if (flip) t.x = 1.0 - t.x;
  if (rot == 90) t = vec2(t.y, 1.0 - t.x);
  else if (rot == 180) t = vec2(1.0 - t.x, 1.0 - t.y);
  else if (rot == 270) t = vec2(1.0 - t.y, t.x);
  return t;
}

void main() {
  vec2 uv = sourceUv(q);
  vec3 c = toLin(texture(img, uv).rgb);
  // Bilanciamento del bianco (moltiplicatori sui canali, in lineare).
  c *= vec3(1.0 + temp * 0.25, 1.0 - tint * 0.2, 1.0 - temp * 0.25);
  c *= exp2(exposure);
  // Toni in spazio percettivo.
  vec3 p = toSrgb(c);
  float l = luma(p);
  float sh = 1.0 - smoothstep(0.0, 0.5, l);
  float hi = smoothstep(0.5, 1.0, l);
  float bl = 1.0 - smoothstep(0.0, 0.2, l);
  float wh = smoothstep(0.75, 1.0, l);
  p *= 1.0 + sh * shadows * 0.8;
  p += highlights < 0.0 ? p * hi * highlights * 0.5 : (1.0 - p) * hi * highlights * 0.4;
  p += whites > 0.0 ? (1.0 - p) * wh * whites * 0.6 : p * wh * whites * 0.4;
  p += bl * blacks * 0.08;
  p = (p - 0.5) * (1.0 + contrast * (contrast > 0.0 ? 0.6 : 0.5)) + 0.5;
  // Saturazione e vividezza (quest'ultima protegge i colori già saturi).
  float g = luma(p);
  float s = (max(p.r, max(p.g, p.b)) - min(p.r, min(p.g, p.b)));
  p = mix(vec3(g), p, 1.0 + saturation);
  p = mix(vec3(g), p, 1.0 + vibrance * (1.0 - s));
  // Vignettatura.
  vec2 d = uv - 0.5;
  float v = smoothstep(0.8, 0.2, length(d) * 1.2);
  p *= mix(1.0, v, max(-vignette, 0.0));
  p = mix(p, vec3(1.0), (1.0 - v) * max(vignette, 0.0) * 0.6);
  color = vec4(clamp(p, 0.0, 1.0), 1.0);
}`;

export class GlRenderer {
  readonly canvas: HTMLCanvasElement;
  private gl: WebGL2RenderingContext;
  private prog: WebGLProgram;
  private tex: WebGLTexture;
  /** Dimensioni della texture (eventualmente ridotte). */
  private imgW = 1;
  private imgH = 1;
  /** Dimensioni reali della foto. */
  private natW = 1;
  private natH = 1;
  private uniforms = new Map<string, WebGLUniformLocation | null>();

  constructor() {
    this.canvas = document.createElement("canvas");
    const gl = this.canvas.getContext("webgl2");
    if (!gl) throw new Error("WebGL2 non disponibile");
    this.gl = gl;
    const sh = (type: number, src: string) => {
      const s = gl.createShader(type)!;
      gl.shaderSource(s, src);
      gl.compileShader(s);
      if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s) ?? "shader");
      return s;
    };
    const prog = gl.createProgram()!;
    gl.attachShader(prog, sh(gl.VERTEX_SHADER, VS));
    gl.attachShader(prog, sh(gl.FRAGMENT_SHADER, FS));
    gl.linkProgram(prog);
    if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(prog) ?? "link");
    this.prog = prog;
    const buf = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, buf);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
    const loc = gl.getAttribLocation(prog, "pos");
    gl.enableVertexAttribArray(loc);
    gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);
    this.tex = gl.createTexture()!;
  }

  /**
   * Carica la foto come texture. `limit`: lato lungo massimo (di solito la
   * scena × DPR × margine per lo zoom): una foto da 48 MP non occupa 200 MB
   * di GPU per essere mostrata a 2000 px. Le proporzioni restano esatte,
   * quindi il ritaglio (in frazioni) non cambia.
   */
  setImage(img: HTMLImageElement, limit = MAX_SIDE) {
    const gl = this.gl;
    let src: TexImageSource = img;
    this.natW = img.naturalWidth;
    this.natH = img.naturalHeight;
    this.imgW = this.natW;
    this.imgH = this.natH;
    // Oltre il limite (o quello della GPU, dove la texture resterebbe nera) si riduce.
    const max = Math.min(gl.getParameter(gl.MAX_TEXTURE_SIZE) as number, MAX_SIDE, Math.max(1024, Math.ceil(limit)));
    let tmp: HTMLCanvasElement | null = null;
    if (this.imgW > max || this.imgH > max) {
      const k = max / Math.max(this.imgW, this.imgH);
      this.imgW = Math.max(1, Math.round(this.imgW * k));
      this.imgH = Math.max(1, Math.round(this.imgH * k));
      tmp = document.createElement("canvas");
      tmp.width = this.imgW;
      tmp.height = this.imgH;
      const ctx = tmp.getContext("2d")!;
      ctx.imageSmoothingQuality = "high";
      ctx.drawImage(img, 0, 0, this.imgW, this.imgH);
      src = tmp;
    }
    gl.bindTexture(gl.TEXTURE_2D, this.tex);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    // La copia ridotta non serve più: libera subito la memoria.
    if (tmp) tmp.width = tmp.height = 0;
  }

  /** Dimensioni reali della foto dopo rotazione a 90° (per proporzioni e ritaglio). */
  orientedSize(a: Adjustments): [number, number] {
    const swap = a.rot === 90 || a.rot === 270;
    return swap ? [this.natH, this.natW] : [this.natW, this.natH];
  }

  /** Come `orientedSize`, ma della texture: è la risoluzione del canvas. */
  private textureSize(a: Adjustments): [number, number] {
    const swap = a.rot === 90 || a.rot === 270;
    return swap ? [this.imgH, this.imgW] : [this.imgW, this.imgH];
  }

  /** `crop` = null per disegnare tutto (mentre si sceglie il ritaglio). */
  render(a: Adjustments, crop: readonly number[] | null = a.crop) {
    const gl = this.gl;
    const [ow, oh] = this.textureSize(a);
    const c = crop ?? FULL_CROP;
    const w = Math.max(1, Math.round(ow * c[2])), hh = Math.max(1, Math.round(oh * c[3]));
    // Riassegnare le dimensioni rialloca il buffer: solo se cambiano.
    if (this.canvas.width !== w) this.canvas.width = w;
    if (this.canvas.height !== hh) this.canvas.height = hh;
    gl.viewport(0, 0, w, hh);
    gl.useProgram(this.prog);
    const u = (n: string) => {
      if (!this.uniforms.has(n)) this.uniforms.set(n, gl.getUniformLocation(this.prog, n));
      return this.uniforms.get(n)!;
    };
    gl.uniform1i(u("rot"), a.rot);
    gl.uniform1i(u("flip"), a.flip ? 1 : 0);
    gl.uniform4f(u("crop"), c[0], c[1], c[2], c[3]);
    gl.uniform1f(u("angle"), (a.angle * Math.PI) / 180);
    const [lw, lh] = this.orientedSize(a);
    gl.uniform1f(u("aspect"), lw / lh);
    gl.uniform1f(u("fill"), fillScale(a.angle, lw / lh));
    gl.uniform1f(u("exposure"), a.exposure);
    for (const s of SLIDERS) if (s.key !== "exposure" && s.key !== "angle") gl.uniform1f(u(s.key), a[s.key] / 100);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }

  /** Libera la memoria della foto (texture e buffer) quando non serve. */
  release() {
    const gl = this.gl;
    gl.bindTexture(gl.TEXTURE_2D, this.tex);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
    this.canvas.width = this.canvas.height = 1;
    this.imgW = this.imgH = this.natW = this.natH = 1;
  }

}
