// Overlay UI. The Rust side owns all state: it calls window.render(state)
// whenever something changes, and this page sends commands back through
// window.ipc.postMessage. The overlay never takes keyboard focus, so text
// for the pickers and the API-key box arrives through the keyboard hook and
// comes back here as part of the state.

interface Mark {
  start: number;
  end: number;
  kind: string;
  suggestion: string;
  note: string;
}

interface Settings {
  source: string;
  target: string;
  sourceName: string;
  targetName: string;
  backend: "google" | "deepl";
  split: boolean;
  autocorrect: boolean;
  flags: boolean;
  opacity: number;
  opacities: number[];
  llm: boolean;
  llmReady: boolean;
  llmModel: string;
  models: [string, string][];
  llmKey: string;
  deeplKey: string;
}

type Panel =
  | null
  | { kind: "settings" }
  | { kind: "picker"; side: "source" | "target"; filter: string; items: [string, string][]; index: number }
  | { kind: "key"; for: "llm" | "deepl"; masked: string; length: number };

interface State {
  active: boolean;
  source: string;
  target: string;
  marks: Mark[];
  info: string;
  latency: string;
  claude: string;
  status: null | { text: string; error: boolean };
  panel: Panel;
  settings: Settings;
}

interface Window {
  ipc: { postMessage(message: string): void };
  render(state: State): void;
}

const PLACEHOLDER_OFF = "Translation is off. Click ON or press Ctrl+Alt+T, then type.";
const PLACEHOLDER_ON = "Start typing. Enter = new line · Esc = finish · Ctrl+Alt+T = off";
const PLACEHOLDER_TARGET = "The translation shows here and is typed into the app you clicked last.";

function byId<T extends HTMLElement = HTMLElement>(id: string): T {
  const el = document.getElementById(id);
  if (!el) throw new Error(`missing #${id}`);
  return el as T;
}

const ui = {
  card: byId("card"),
  sourceLang: byId<HTMLButtonElement>("source-lang"),
  targetLang: byId<HTMLButtonElement>("target-lang"),
  toggle: byId<HTMLButtonElement>("toggle"),
  source: byId("source"),
  target: byId("target"),
  info: byId("info"),
  status: byId("status"),
  claude: byId("claude"),
  latency: byId("latency"),
  panel: byId("panel"),
  tip: byId("tip"),
};

function send(cmd: string, extra: Record<string, unknown> = {}): void {
  window.ipc.postMessage(JSON.stringify({ cmd, ...extra }));
}

/** Build an element: h("button", {class: "chip", onclick: ...}, "text", child). */
function h<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  props: Record<string, unknown> = {},
  ...children: (Node | string | null | false)[]
): HTMLElementTagNameMap[K] {
  const el = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (value === undefined || value === null || value === false) continue;
    if (key.startsWith("on") && typeof value === "function") {
      el.addEventListener(key.slice(2), value as EventListener);
    } else if (key === "class") {
      el.className = String(value);
    } else {
      el.setAttribute(key, value === true ? "" : String(value));
    }
  }
  for (const child of children) {
    if (child === null || child === false) continue;
    el.append(child);
  }
  return el;
}

// ---- text with underlined mistakes ------------------------------------------

/** Rust sends character offsets (code points); JS strings count UTF-16 units. */
function sliceChars(chars: string[], start: number, end: number): string {
  return chars.slice(start, end).join("");
}

function renderSource(el: HTMLElement, text: string, marks: Mark[], active: boolean): void {
  el.replaceChildren();
  if (!text) {
    el.append(h("span", { class: "placeholder" }, active ? PLACEHOLDER_ON : PLACEHOLDER_OFF));
    return;
  }
  const chars = Array.from(text);
  const line = h("span");
  let at = 0;
  for (const mark of marks) {
    if (mark.start < at || mark.end <= mark.start || mark.end > chars.length) continue;
    if (mark.start > at) line.append(sliceChars(chars, at, mark.start));
    const span = h("span", { class: `mark ${mark.kind.replace(/\s+/g, "-")}` }, sliceChars(chars, mark.start, mark.end));
    span.addEventListener("mouseenter", () => showTip(span, mark));
    span.addEventListener("mouseleave", hideTip);
    line.append(span);
    at = mark.end;
  }
  if (at < chars.length) line.append(sliceChars(chars, at, chars.length));
  if (active) line.append(h("span", { class: "caret" }, "▏"));
  el.append(line);
}

function renderTarget(el: HTMLElement, text: string): void {
  el.replaceChildren(text ? h("span", {}, text) : h("span", { class: "placeholder" }, PLACEHOLDER_TARGET));
}

function showTip(anchor: HTMLElement, mark: Mark): void {
  const original = anchor.textContent ?? "";
  const tip = ui.tip;
  tip.replaceChildren();
  if (mark.kind === "corrected") {
    tip.append(h("span", { class: "tip-kind" }, "Autocorrected"), " · ", mark.note || "", h("br"), "Backspace right after it puts your word back");
  } else {
    tip.append(h("span", { class: "tip-kind" }, mark.kind));
    if (mark.suggestion && mark.suggestion !== original) {
      tip.append(": ", h("b", {}, original), " → ", h("b", {}, mark.suggestion));
    }
    if (mark.note) tip.append(h("br"), mark.note);
  }
  tip.hidden = false;
  const card = ui.card.getBoundingClientRect();
  const box = anchor.getBoundingClientRect();
  const width = tip.offsetWidth;
  const left = Math.max(6, Math.min(box.left - card.left, card.width - width - 6));
  const above = box.top - card.top - tip.offsetHeight - 6;
  tip.style.left = `${left}px`;
  tip.style.top = `${above >= 4 ? above : box.bottom - card.top + 6}px`;
}

function hideTip(): void {
  ui.tip.hidden = true;
}

// ---- panels ---------------------------------------------------------------------

function sw(on: boolean, cmd: string, label: string): HTMLButtonElement {
  return h("button", {
    class: `switch${on ? " on" : ""}`,
    role: "switch",
    "aria-checked": String(on),
    "aria-label": label,
    title: on ? "On" : "Off",
    onclick: () => send(cmd, { on: !on }),
  });
}

function row(label: string, hint: string | null, ...controls: (Node | null)[]): HTMLDivElement {
  return h("div", { class: "row" }, h("div", { class: "row-label" }, label, hint ? h("small", {}, hint) : null), ...controls);
}

function chips(options: [string | number, string][], current: string | number, onPick: (value: string | number) => void): HTMLSpanElement {
  const box = h("span", { class: "chips" });
  for (const [value, label] of options) {
    box.append(h("button", { class: `chip${value === current ? " selected" : ""}`, onclick: () => onPick(value) }, label));
  }
  return box;
}

function panelHead(title: string): HTMLDivElement {
  return h(
    "div",
    { class: "panel-head" },
    h("span", { class: "panel-title" }, title),
    h("button", { class: "icon", title: "Close", "aria-label": "Close", onclick: () => send("panel", { name: "" }) }, "✕"),
  );
}

function settingsPanel(s: Settings): Node[] {
  const claudeNote =
    "Google still types instantly. With this on, Claude checks each finished sentence, " +
    "fixes the translation if it can do better and points out mistakes. It uses your " +
    "Anthropic API key (billed by Anthropic) and is only sent the sentence plus a little context.";
  return [
    panelHead("Settings"),
    row(
      "Translation service",
      null,
      chips(
        [
          ["google", "Google (free, fastest)"],
          ["deepl", "DeepL (API key)"],
        ],
        s.backend,
        (v) => send("backend", { value: v }),
      ),
    ),
    row(
      "DeepL API key",
      s.deeplKey ? null : "Not set",
      s.deeplKey ? h("span", { class: "keyval" }, s.deeplKey) : null,
      h("button", { onclick: () => send("panel", { name: "deeplKey" }) }, s.deeplKey ? "Change…" : "Set…"),
      s.deeplKey ? h("button", { class: "danger", onclick: () => send("keyClear", { for: "deepl" }) }, "Remove") : null,
    ),
    row("Split at sentence ends", "Each sentence is translated on its own: faster and steadier", sw(s.split, "split", "Split at sentence ends")),
    row("Autocorrect typos", "Fixes clear misspellings once you finish the word", sw(s.autocorrect, "autocorrect", "Autocorrect typos")),
    row("Underline mistakes", "Hover an underline to see the suggestion", sw(s.flags, "flags", "Underline mistakes")),
    h("div", { class: "section" }, "Claude add-on"),
    row("Polish with Claude", s.llm && !s.llmReady ? "Not working right now: see the message below the text" : null, sw(s.llm, "llm", "Polish with Claude")),
    row(
      "Model",
      null,
      chips(
        s.models.map(([id, label]) => [id, label.split(" (")[0]] as [string, string]),
        s.llmModel,
        (v) => send("llmModel", { value: v }),
      ),
    ),
    row(
      "Anthropic API key",
      s.llmKey ? null : "Not set",
      s.llmKey ? h("span", { class: "keyval" }, s.llmKey) : null,
      h("button", { onclick: () => send("panel", { name: "llmKey" }) }, s.llmKey ? "Change…" : "Set…"),
      s.llmKey ? h("button", { class: "danger", onclick: () => send("keyClear", { for: "llm" }) }, "Remove") : null,
    ),
    h("p", { class: "note" }, claudeNote),
    h("div", { class: "section" }, "Window"),
    row(
      "Opacity",
      null,
      chips(
        s.opacities.map((o) => [o, `${Math.round(o * 100)}%`] as [number, string]),
        s.opacities.reduce((best, o) => (Math.abs(o - s.opacity) < Math.abs(best - s.opacity) ? o : best), s.opacities[0]),
        (v) => send("opacity", { value: v }),
      ),
    ),
    h("div", { class: "actions" }, h("button", { class: "danger", onclick: () => send("quit") }, "Quit Live Translate")),
  ];
}

function pickerPanel(p: Extract<Panel, { kind: "picker" }>, s: Settings): Node[] {
  const current = p.side === "source" ? s.source : s.target;
  const list = h("div", { class: "items", role: "listbox" });
  p.items.forEach(([code, name], i) => {
    const item = h(
      "button",
      {
        class: `item${i === p.index ? " current" : ""}`,
        role: "option",
        "aria-selected": String(code === current),
        onclick: () => send("pick", { value: code }),
      },
      name,
      code === current ? h("span", { class: "code" }, "✓") : null,
    );
    list.append(item);
  });
  if (p.items.length === 0) list.append(h("div", { class: "empty" }, "No language matches. Backspace to edit."));
  return [
    panelHead(p.side === "source" ? "Translate from" : "Translate to"),
    h(
      "div",
      { class: "filter" },
      p.filter ? h("span", {}, p.filter) : h("span", { class: "hint" }, "Type to search · ↑↓ to move · Enter to pick · Esc to close"),
      p.filter ? h("span", { class: "caret" }, "▏") : null,
    ),
    list,
  ];
}

function keyPanel(p: Extract<Panel, { kind: "key" }>): Node[] {
  const llm = p.for === "llm";
  const where = llm ? "Anthropic" : "DeepL";
  return [
    panelHead(llm ? "Anthropic API key (Claude add-on)" : "DeepL API key"),
    h(
      "p",
      { class: "note" },
      llm
        ? "Create one at console.anthropic.com → API keys. "
        : "Find it in your DeepL account → API keys. Free keys end in “:fx”. ",
      `Type it or press Ctrl+V. It is stored encrypted for your Windows account and only sent to ${where}.`,
    ),
    h(
      "div",
      { class: "keybox" },
      p.length ? h("span", {}, p.masked) : h("span", { class: "hint" }, "Paste or type the key…"),
      p.length ? h("span", { class: "caret" }, "▏") : null,
    ),
    h(
      "div",
      { class: "actions" },
      h("button", { onclick: () => send("keyPaste") }, "Paste"),
      h("button", { onclick: () => send("panel", { name: "" }) }, "Cancel"),
      h("button", { class: "primary", disabled: p.length === 0, onclick: () => send("keySave") }, "Save"),
    ),
  ];
}

let lastPanel = "";
let panelKind = "";

function renderPanel(panel: Panel, s: Settings): void {
  const key = JSON.stringify([panel, panel?.kind === "settings" ? s : null]);
  if (key === lastPanel) return;
  const keepScroll = lastPanel !== "" && panel?.kind === "settings" ? ui.panel.scrollTop : 0;
  lastPanel = key;
  panelKind = panel?.kind ?? "";
  ui.panel.classList.toggle("picker", panel?.kind === "picker");
  if (!panel) {
    ui.panel.hidden = true;
    ui.panel.replaceChildren();
    return;
  }
  const nodes = panel.kind === "settings" ? settingsPanel(s) : panel.kind === "picker" ? pickerPanel(panel, s) : keyPanel(panel);
  ui.panel.replaceChildren(...nodes);
  ui.panel.hidden = false;
  if (panel.kind === "picker") {
    ui.panel.querySelector(".item.current")?.scrollIntoView({ block: "nearest" });
  } else {
    ui.panel.scrollTop = keepScroll;
  }
}

// ---- render ---------------------------------------------------------------------

window.render = (state: State): void => {
  const s = state.settings;
  document.documentElement.style.opacity = String(s.opacity);
  ui.card.classList.toggle("active", state.active);
  ui.toggle.textContent = state.active ? "ON" : "OFF";
  ui.toggle.classList.toggle("on", state.active);
  ui.toggle.setAttribute("aria-pressed", String(state.active));
  (ui.sourceLang.firstElementChild as HTMLElement).textContent = s.sourceName;
  (ui.targetLang.firstElementChild as HTMLElement).textContent = s.targetName;
  hideTip();
  renderSource(ui.source, state.source, state.marks, state.active);
  renderTarget(ui.target, state.target);
  ui.info.textContent = state.info;
  ui.info.title = state.info;
  ui.status.textContent = state.status?.text ?? "";
  ui.status.title = state.status?.text ?? "";
  ui.status.classList.toggle("error", !!state.status?.error);
  ui.claude.textContent = state.claude;
  ui.latency.textContent = state.latency;
  renderPanel(state.panel, s);
};

// ---- input ----------------------------------------------------------------------

byId("swap").addEventListener("click", () => send("swap"));
ui.toggle.addEventListener("click", () => send("toggle"));
byId("settings").addEventListener("click", () => send("panel", { name: panelKind === "settings" ? "" : "settings" }));
byId("hide").addEventListener("click", () => send("hide"));
byId("quit").addEventListener("click", () => send("quit"));
ui.sourceLang.addEventListener("click", () => send("panel", { name: "source" }));
ui.targetLang.addEventListener("click", () => send("panel", { name: "target" }));

document.addEventListener("mousedown", (e) => {
  if (e.button !== 0) return;
  const el = e.target as HTMLElement;
  if (el.closest("#grip")) {
    e.preventDefault();
    send("resize");
  } else if (el.closest("[data-drag]") && !el.closest(".mark")) {
    e.preventDefault();
    send("drag");
  }
  // A click on the overlay outside an open panel closes it.
  if (!ui.panel.hidden && !el.closest("#panel") && !el.closest("button")) send("panel", { name: "" });
});

document.addEventListener("contextmenu", (e) => e.preventDefault());
document.addEventListener("keydown", (e) => e.preventDefault()); // keys come through the hook

send("ready");
