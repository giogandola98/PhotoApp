// Le viste dell'app (cosa mostra l'area principale).
import type { FilterName } from "./api";

export type View =
  | { kind: "filter"; filter: FilterName }
  | { kind: "album"; id: number }
  | { kind: "map" }
  | { kind: "people" }
  | { kind: "person"; id: number }
  | { kind: "ids"; ids: number[]; title: string }
  | { kind: "search"; query: string };

/** Stessa vista (stesso filtro, album o persona), anche se è un oggetto diverso. */
export function sameView(a: View, b: View) {
  return a.kind === b.kind && (a.kind !== "filter" || a.filter === (b as typeof a).filter)
    && (a.kind !== "album" || a.id === (b as typeof a).id) && (a.kind !== "person" || a.id === (b as typeof a).id);
}

/** Chiave della voce della barra laterale che corrisponde a una vista. */
export function navKey(v: View): string {
  if (v.kind === "filter") return `f:${v.filter}`;
  if (v.kind === "album") return `a:${v.id}`;
  if (v.kind === "people" || v.kind === "person") return "people";
  if (v.kind === "map") return "map";
  return "";
}
