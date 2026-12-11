// Vista Persone: elenco dei volti riconosciuti, attivazione del
// riconoscimento e menu della persona (nome, unione, nascondi).
import { api, h, media, type FacesStatus, type Person } from "./api";
import { dialog } from "./dialog";
import { errorText } from "./errors";
import { t } from "./i18n";
import { menu, type MenuEntry } from "./menu";
import type { View } from "./view";

/** Ciò che la vista usa dell'app. */
interface PeopleHost {
  readonly content: HTMLElement;
  readonly view: View;
  /** Cambia la vista attuale senza ricaricarla. */
  setView(v: View): void;
  go(v: View): Promise<void>;
  act(fn: () => Promise<unknown>): Promise<void>;
  renderToolbar(): void;
}

interface Tile { el: HTMLButtonElement; img: HTMLImageElement; name: HTMLElement; count: HTMLElement; p: Person; src: string; label: string; n: number }

export class People {
  persons: Person[] = [];
  private timer = 0;
  private tiles = new Map<number, Tile>();

  constructor(private host: PeopleHost) {}

  nameOf(id: number): string | null | undefined {
    return this.persons.find((p) => p.id === id)?.name;
  }

  /** Durante l'analisi: al massimo un aggiornamento ogni 3 secondi. */
  throttled() {
    if (this.timer) return;
    this.timer = window.setTimeout(() => {
      this.timer = 0;
      if (this.host.view.kind === "people") this.show().catch(() => {});
    }, 3000);
  }

  async reload() {
    this.persons = await api.persons().catch(() => this.persons);
  }

  /** Elenco delle persone, oppure la spiegazione per attivare il riconoscimento. */
  async show() {
    const host = this.host;
    const view = host.view;
    const [status, persons] = await Promise.all([api.facesStatus(), api.persons().catch(() => [] as Person[])]);
    if (host.view !== view) return;
    this.persons = persons;
    host.renderToolbar();
    if (!status.enabled) {
      host.content.replaceChildren(this.intro(status));
      return;
    }
    // Aggiornamento per chiave: durante l'analisi le persone cambiano di
    // continuo, ma le schede esistenti (e le loro immagini) restano.
    let people = host.content.querySelector<HTMLElement>(":scope > .people");
    if (!people) {
      this.tiles.clear();
      const head = h("div", { class: "people-head" }, h("span", { class: "people-progress muted" }),
        h("button", { class: "link", onclick: async () => {
          if (!(await dialog.confirm(t("people.disableQ"), t("people.disableMsg"), t("people.disableOk")))) return;
          await api.facesEnable(false).catch((e) => dialog.alert(t("common.opFailed"), errorText(e)));
          this.show().catch(() => {});
        } }, t("people.disable")));
      people = h("div", { class: "people" }, head, h("div", { class: "people-body" }));
      host.content.replaceChildren(people);
    }
    people.querySelector(".people-progress")!.textContent = status.total && status.done < status.total
      ? t("people.progress", { done: status.done, total: status.total }) : "";
    const body = people.querySelector<HTMLElement>(".people-body")!;
    if (!persons.length) {
      this.tiles.clear();
      body.replaceChildren(h("div", { class: "empty" }, h("h2", {}, status.running || (status.total && status.done < status.total) ? t("people.searching") : t("people.none")),
        h("p", {}, t("people.noneMsg"))));
      return;
    }
    let grid = body.querySelector<HTMLElement>(":scope > .people-grid");
    if (!grid) { grid = h("div", { class: "people-grid" }); body.replaceChildren(grid); }
    const seen = new Set<number>();
    persons.forEach((p, i) => {
      seen.add(p.id);
      let tile = this.tiles.get(p.id);
      if (!tile) {
        const img = h("img", { alt: "", loading: "lazy", decoding: "async" });
        const name = h("span", { class: "person-name" });
        const count = h("span", { class: "muted person-count" });
        const el = h("button", { class: "person" }, img, name, count);
        const tl: Tile = { el, img, name, count, p, src: "", label: "", n: -1 };
        el.addEventListener("click", () => host.go({ kind: "person", id: tl.p.id }));
        el.addEventListener("contextmenu", (e) => { e.preventDefault(); this.menu(e, tl.p); });
        this.tiles.set(p.id, (tile = tl));
      }
      tile.p = p;
      // Confronto sull'indirizzo: cambia anche quando si rinnova la cache.
      const src = media.face(p.face);
      if (tile.src !== src) { tile.src = src; tile.img.src = src; }
      const label = p.name ?? t("common.unnamed");
      if (tile.label !== label) { tile.label = label; tile.name.textContent = label; tile.name.classList.toggle("muted", !p.name); }
      if (tile.n !== p.count) { tile.n = p.count; tile.count.textContent = t("common.photos", { count: p.count }); }
      if (grid!.children[i] !== tile.el) grid!.insertBefore(tile.el, grid!.children[i] ?? null);
    });
    for (const [id, tile] of this.tiles) if (!seen.has(id)) { tile.el.remove(); this.tiles.delete(id); }
  }

  private intro(status: FacesStatus) {
    const btn = h("button", { class: "btn primary" }, t("faces.enable"));
    const note = h("p", { class: "muted" });
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      btn.textContent = status.ready ? t("faces.enabling") : t("faces.downloading");
      try {
        await api.facesEnable(true);
        await this.show();
      } catch (e) {
        btn.disabled = false;
        btn.textContent = t("common.retry");
        note.textContent = errorText(e);
      }
    });
    return h("div", { class: "empty" },
      h("h2", {}, t("faces.introTitle")),
      h("p", {}, t("faces.intro")),
      h("p", { class: "muted" }, status.ready
        ? t("faces.readyNote")
        : t("faces.downloadNote", { mb: status.models_mb })),
      h("div", { class: "row" }, btn), note);
  }

  menu(e: MouseEvent, p: Person) {
    const host = this.host;
    const others = this.persons.filter((x) => x.id !== p.id && x.name);
    const entries: MenuEntry[] = [
      [p.name ? t("common.rename") : t("person.name"), async () => {
        const n = await dialog.prompt(p.name ? t("person.renameTitle") : t("person.who"), p.name ?? "", { placeholder: t("common.namePlaceholder"), ok: t("common.save"),
          message: t("person.mergeHint") });
        if (n === null) return;
        try {
          const id = await api.namePerson(p.id, n.trim() || null);
          if (host.view.kind === "person" && id !== p.id) host.setView({ kind: "person", id });
        } catch (err) { void dialog.alert(t("common.opFailed"), errorText(err)); }
        await this.reload();
        void host.go(host.view);
      }],
    ];
    if (others.length) {
      entries.push("-");
      for (const o of others.slice(0, 15)) entries.push([t("person.merge", { name: o.name ?? "" }), () => host.act(async () => {
        await api.mergePersons(p.id, o.id);
        this.persons = await api.persons();
        if (host.view.kind === "person") host.setView({ kind: "person", id: o.id });
      })]);
    }
    entries.push("-", [t("person.hide"), () => host.act(async () => {
      await api.hidePerson(p.id, true);
      this.persons = await api.persons();
      if (host.view.kind === "person") host.setView({ kind: "people" });
    })]);
    menu(e, entries);
  }
}
