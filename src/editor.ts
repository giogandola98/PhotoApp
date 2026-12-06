// Editing non distruttivo: le regolazioni sono parametri salvati nel catalogo
// e applicati in tempo reale con WebGL. L'originale non viene mai modificato.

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
}

export const DEFAULT_ADJ: Adjustments = {
  exposure: 0, contrast: 0, highlights: 0, shadows: 0, whites: 0, blacks: 0,
  temp: 0, tint: 0, saturation: 0, vibrance: 0, vignette: 0, rot: 0, flip: false,
};

/** Regolazioni numeriche (tutte tranne il ribaltamento). */
export type NumericKey = Exclude<keyof Adjustments, "flip">;

export const SLIDERS: { key: NumericKey; label: string; min: number; max: number; step: number; group: string }[] = [
  { key: "exposure", label: "Esposizione", min: -3, max: 3, step: 0.01, group: "Luce" },
  { key: "contrast", label: "Contrasto", min: -100, max: 100, step: 1, group: "Luce" },
  { key: "highlights", label: "Alte luci", min: -100, max: 100, step: 1, group: "Luce" },
  { key: "shadows", label: "Ombre", min: -100, max: 100, step: 1, group: "Luce" },
  { key: "whites", label: "Bianchi", min: -100, max: 100, step: 1, group: "Luce" },
  { key: "blacks", label: "Neri", min: -100, max: 100, step: 1, group: "Luce" },
  { key: "temp", label: "Temperatura", min: -100, max: 100, step: 1, group: "Colore" },
  { key: "tint", label: "Tinta", min: -100, max: 100, step: 1, group: "Colore" },
  { key: "saturation", label: "Saturazione", min: -100, max: 100, step: 1, group: "Colore" },
  { key: "vibrance", label: "Vividezza", min: -100, max: 100, step: 1, group: "Colore" },
  { key: "vignette", label: "Vignettatura", min: -100, max: 100, step: 1, group: "Effetti" },
];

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
  return a;
}

export function isIdentity(a: Adjustments): boolean {
  return (Object.keys(DEFAULT_ADJ) as (keyof Adjustments)[]).every((k) => a[k] === DEFAULT_ADJ[k]);
}

const VS = `#version 300 es
in vec2 pos;
uniform int rot;
uniform bool flip;
out vec2 uv;
void main() {
  vec2 t = pos * 0.5 + 0.5;
  t.y = 1.0 - t.y;
  if (flip) t.x = 1.0 - t.x;
  if (rot == 90) t = vec2(t.y, 1.0 - t.x);
  else if (rot == 180) t = vec2(1.0 - t.x, 1.0 - t.y);
  else if (rot == 270) t = vec2(1.0 - t.y, t.x);
  uv = t;
  gl_Position = vec4(pos, 0.0, 1.0);
}`;

const FS = `#version 300 es
precision highp float;
in vec2 uv;
out vec4 color;
uniform sampler2D img;
uniform float exposure, contrast, highlights, shadows, whites, blacks, temp, tint, saturation, vibrance, vignette;

vec3 toLin(vec3 c) { return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(0.04045, c)); }
vec3 toSrgb(vec3 c) { c = max(c, 0.0); return mix(c * 12.92, 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055, step(0.0031308, c)); }
float luma(vec3 c) { return dot(c, vec3(0.2126, 0.7152, 0.0722)); }

void main() {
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
  private imgW = 1;
  private imgH = 1;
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

  setImage(img: HTMLImageElement) {
    const gl = this.gl;
    let src: TexImageSource = img;
    this.imgW = img.naturalWidth;
    this.imgH = img.naturalHeight;
    // Oltre il limite della GPU la texture resterebbe nera: si riduce.
    const max = gl.getParameter(gl.MAX_TEXTURE_SIZE) as number;
    if (this.imgW > max || this.imgH > max) {
      const k = max / Math.max(this.imgW, this.imgH);
      this.imgW = Math.floor(this.imgW * k);
      this.imgH = Math.floor(this.imgH * k);
      const c = document.createElement("canvas");
      c.width = this.imgW;
      c.height = this.imgH;
      c.getContext("2d")!.drawImage(img, 0, 0, this.imgW, this.imgH);
      src = c;
    }
    gl.bindTexture(gl.TEXTURE_2D, this.tex);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  }

  render(a: Adjustments) {
    const gl = this.gl;
    const swap = a.rot === 90 || a.rot === 270;
    const w = swap ? this.imgH : this.imgW, hh = swap ? this.imgW : this.imgH;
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
    gl.uniform1f(u("exposure"), a.exposure);
    for (const s of SLIDERS) if (s.key !== "exposure") gl.uniform1f(u(s.key), a[s.key] / 100);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }

  /** Libera la memoria della foto (texture e buffer) quando non serve. */
  release() {
    const gl = this.gl;
    gl.bindTexture(gl.TEXTURE_2D, this.tex);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
    this.canvas.width = this.canvas.height = 1;
    this.imgW = this.imgH = 1;
  }

}
