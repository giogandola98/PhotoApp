// Preferences saved in the webview, all under the "photoapp." prefix.
// Keys from previous versions are moved on first read.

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
  try { localStorage.setItem(`photoapp.${name}`, value); } catch { /* storage full: never mind */ }
}
