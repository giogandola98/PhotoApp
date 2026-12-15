// The app's views (what the main area shows).
import type { FilterName } from "./api";

export type View =
  | { kind: "filter"; filter: FilterName }
  | { kind: "album"; id: number }
  | { kind: "map" }
  | { kind: "people" }
  | { kind: "person"; id: number }
  | { kind: "ids"; ids: number[]; title: string }
  | { kind: "search"; query: string };

/** Same view (same filter, album or person), even if a different object. */
export function sameView(a: View, b: View) {
  return a.kind === b.kind && (a.kind !== "filter" || a.filter === (b as typeof a).filter)
    && (a.kind !== "album" || a.id === (b as typeof a).id) && (a.kind !== "person" || a.id === (b as typeof a).id);
}

/** Key of the sidebar item that matches a view. */
export function navKey(v: View): string {
  if (v.kind === "filter") return `f:${v.filter}`;
  if (v.kind === "album") return `a:${v.id}`;
  if (v.kind === "people" || v.kind === "person") return "people";
  if (v.kind === "map") return "map";
  return "";
}
