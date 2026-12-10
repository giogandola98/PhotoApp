// Preferenze salvate nel webview, tutte sotto il prefisso "photoapp.".
// Le chiavi delle versioni precedenti si spostano alla prima lettura.

const LEGACY: Record<string, string> = {
  updateSkip: "update-skip",
  exportOptions: "export-options",
};

export function getPref(name: string): string | null {
  const key = `photoapp.${name}`;
  try {
    const v = localStorage.getItem(key);
    if (v !== null) return v;
    const old = LEGACY[name];
    const legacy = old ? localStorage.getItem(old) : null;
    if (legacy !== null) {
      localStorage.setItem(key, legacy);
      localStorage.removeItem(old);
    }
    return legacy;
  } catch {
    return null;
  }
}

export function setPref(name: string, value: string) {
  try { localStorage.setItem(`photoapp.${name}`, value); } catch { /* spazio esaurito: pazienza */ }
}
