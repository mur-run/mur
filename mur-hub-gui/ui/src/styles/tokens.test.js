// Guards on the stylesheets themselves. Plain JS because it reads files with
// node:fs, and this package has no @types/node (vitest empties CSS imports, so
// `?raw` cannot be used instead).
import { readdirSync, readFileSync } from "node:fs";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const SRC = fileURLToPath(new URL("..", import.meta.url));
const name = (f) => relative(SRC, f).replaceAll("\\", "/"); // same names on Windows
const files = readdirSync(SRC, { recursive: true, encoding: "utf8" }).map((f) => join(SRC, f));
const read = (f) => readFileSync(f, "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
const css = files.filter((f) => f.endsWith(".css")).map((f) => [name(f), read(f)]);
const code = files
  .filter((f) => /\.tsx?$/.test(f) && !/\.test\./.test(f))
  .map((f) => [name(f), read(f)]);

const DECL = /(?<![\w-])(--[\w-]+)\s*:\s*([^;}]+)/g;
const USE = /var\(\s*(--[\w-]+)/g;

describe("custom properties", () => {
  it("never refer to themselves: a cycle makes the token empty", () => {
    const cycles = css.flatMap(([f, s]) =>
      [...s.matchAll(DECL)]
        .filter(([, name, value]) => [...value.matchAll(USE)].some((m) => m[1] === name))
        .map(([, name]) => `${f}: ${name}`),
    );
    expect(cycles).toEqual([]);
  });

  it("are defined somewhere: a fallback only ever fits one theme", () => {
    const defined = new Set(css.flatMap(([, s]) => [...s.matchAll(DECL)].map((m) => m[1])));
    // Set from TSX as an inline style, e.g. { ["--cat" as string]: color }.
    for (const [, s] of code) for (const m of s.matchAll(/["'`](--[\w-]+)["'`]/g)) defined.add(m[1]);
    const missing = [...css, ...code].flatMap(([f, s]) =>
      [...s.matchAll(USE)].filter((m) => !defined.has(m[1])).map((m) => `${f}: ${m[1]}`),
    );
    expect([...new Set(missing)]).toEqual([]);
  });
});

describe("dialogs and layout", () => {
  it("every modal / wizard / overlay class used in TSX has a rule", () => {
    // An unstyled overlay is not an overlay: New Fleet and the first-run model
    // setup both rendered in the page flow because their classes had no CSS.
    const rules = css.map(([, s]) => s.replace(/\{[^{}]*\}/g, "{}")).join("\n");
    const missing = code.flatMap(([f, s]) =>
      [...s.matchAll(/className="([^"]+)"/g)]
        .flatMap((m) => m[1].split(/\s+/))
        .filter((c) => /^(modal|wizard)|overlay/.test(c) && !new RegExp(`\\.${c}(?![\\w-])`).test(rules))
        .map((c) => `${f}: ${c}`),
    );
    expect(missing).toEqual([]);
  });

  it("the narrow master-detail has one column", () => {
    // Below 960px the list and divider are `display: none`, so the detail pane
    // lands in the FIRST track. Extra leading 0-width tracks blank the page.
    const shell = css.find(([f]) => f.endsWith("shell.css"))[1];
    const [, value] = shell.match(/\.master-detail--overlay\s*\{\s*grid-template-columns:\s*([^;}]+)/);
    expect(value.trim()).toBe("minmax(0, 1fr)");
  });
});

// Spec §5.3: text contrast ≥ 4.5:1 on both themes, on every surface.
describe("text contrast", () => {
  const file = (path) => css.find(([f]) => f === path)[1];
  const decls = (s) => Object.fromEntries([...s.matchAll(DECL)].map((m) => [m[1], m[2].trim()]));
  const raw = decls(file("styles/tokens/primitives.css"));
  const semantic = file("styles/tokens/semantic.css");
  const theme = (name) => {
    const at = semantic.indexOf(`:root[data-theme="${name}"]`);
    const base = decls(semantic.slice(0, semantic.indexOf("@media")));
    return { ...raw, ...base, ...decls(semantic.slice(at, semantic.indexOf("}", at))) };
  };
  // A token or a CSS value as [r, g, b, alpha]; null for a form not used here.
  const rgba = (vars, value) => {
    let v = value.trim();
    for (let m; (m = /^var\((--[\w-]+)\)$/.exec(v)); ) v = vars[m[1]];
    let m = /^#([\da-f]{3}|[\da-f]{6})$/i.exec(v);
    if (m) {
      const h = m[1].length === 3 ? [...m[1]].map((c) => c + c).join("") : m[1];
      return [0, 2, 4].map((i) => parseInt(h.slice(i, i + 2), 16)).concat(1);
    }
    if ((m = /^rgba?\(([^)]+)\)$/.exec(v))) {
      const n = m[1].split(",").map(Number);
      return [n[0], n[1], n[2], n[3] ?? 1];
    }
    if ((m = /^color-mix\(in srgb,\s*(var\([^)]+\))\s+(\d+)%,\s*transparent\)$/.exec(v))) {
      const c = rgba(vars, m[1]);
      return [c[0], c[1], c[2], (c[3] * m[2]) / 100];
    }
    return null;
  };
  const over = (top, under) => [0, 1, 2].map((i) => top[i] * top[3] + under[i] * (1 - top[3]));
  const luminance = (rgb) => {
    const [r, g, b] = rgb.map((x) => {
      const c = x / 255;
      return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const ratio = (a, b) => {
    const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
  };
  const token = (vars, name) => rgba(vars, `var(${name})`);
  const rules = css.flatMap(([f, s]) => [...s.matchAll(/([^{}]+)\{([^{}]*)\}/g)].map((m) => [`${f}: ${m[1].trim().replace(/\s+/g, " ")}`, m[2]]));
  const prop = (body, name) => body.match(new RegExp(`(?<![\\w-])${name}\\s*:\\s*([^;]+)`))?.[1].trim();
  const SURFACES = ["window", "sidebar", "list", "detail", "card", "secondary", "hover"].map((s) => `--surface-${s}`);
  const TEXT = ["--text-primary", "--text-secondary", "--text-tertiary", "--text-success", "--text-warning", "--text-danger", "--color-brand-strong"];
  const ON_FILL = [["--text-on-brand", "--color-brand-fill"], ["--text-on-brand", "--color-danger-fill"], ["--text-on-accent", "--color-accent"], ["--text-on-attention", "--status-attention"]];

  it.each(["light", "dark"])("%s", (name) => {
    const vars = theme(name);
    const pairs = [...TEXT.flatMap((t) => SURFACES.map((s) => [t, s])), ...ON_FILL];
    const low = pairs
      .map(([fg, bg]) => [`${fg} on ${bg}`, ratio(token(vars, fg), token(vars, bg))])
      .filter(([, r]) => r < 4.5)
      .map(([pair, r]) => `${pair}: ${r.toFixed(2)}`);
    expect(low).toEqual([]);
  });

  // Avatars are coloured in TSX, one colour per category or provider.
  const FILL_FROM_TSX = /^styles\/components\/[\w-]+\.css: \.(ml-logo|mc-av|grid-card__avatar|drag-ghost-avatar|detail-page__initials)$/;

  const isWhite = (body) => /^(#fff(fff)?|white|var\(--text-on-brand\))$/i.test(prop(body, "color") ?? "");
  const selectors = (where) => where.replace(/^.*?: /, "").split(/,\s*/);

  it.each(["light", "dark"])("white text in %s has a fill dark enough for it, hovered or not", (name) => {
    const vars = theme(name);
    const white = new Set(rules.filter(([, body]) => isWhite(body)).flatMap(([where]) => selectors(where)));
    const bad = rules.flatMap(([where, body]) => {
      const fill = prop(body, "background(?:-color)?");
      // A hover rule that changes only the fill keeps the white text of its base.
      const hovered = fill && !prop(body, "color") && selectors(where).some((x) => /:hover/.test(x) && white.has(x.replace(/:hover.*$/, "")));
      if ((!isWhite(body) && !hovered) || FILL_FROM_TSX.test(where)) return [];
      if (!fill) return [`${where}: no fill`];
      const stops = /gradient/.test(fill) ? fill.match(/#[\da-f]{3,6}\b|var\([^)]+\)/gi) : [fill];
      const worst = Math.min(...stops.map((c) => ratio([255, 255, 255], rgba(vars, c) ?? [255, 255, 255])));
      return worst < 4.5 ? [`${where}: ${worst.toFixed(2)}`] : [];
    });
    expect(bad).toEqual([]);
  });

  it.each(["light", "dark"])("text on its own tint in %s", (name) => {
    const vars = theme(name);
    const bad = rules.flatMap(([where, body]) => {
      const [fg, bg] = [prop(body, "color"), prop(body, "background(?:-color)?")].map((v) => v && rgba(vars, v));
      if (!fg || !bg || bg[3] === 1 || bg[3] === 0 || /chat-window/.test(where)) return []; // the chat window is always dark
      const worst = Math.min(...["--surface-card", "--surface-secondary"].map((s) => { const b = over(bg, token(vars, s)); return ratio(over(fg, b), b); }));
      return worst < 4.5 ? [`${where}: ${worst.toFixed(2)}`] : [];
    });
    expect(bad).toEqual([]);
  });

  it("accent colours are for lines and fills, not for text", () => {
    // Coral is 2.9:1 on white, and brand blue 3.3:1.
    const bad = rules.filter(([, body]) => /^var\(--color-(accent(-strong)?|brand)[,)]/.test(prop(body, "color") ?? "")).map(([where]) => where);
    expect(bad).toEqual([]);
  });

  it("dark is the same whether the system or the setting chose it", () => {
    const at = semantic.indexOf("@media");
    const system = decls(semantic.slice(at, semantic.indexOf("}", at)));
    const chosen = semantic.indexOf(':root[data-theme="dark"]');
    expect(system).toEqual(decls(semantic.slice(chosen, semantic.indexOf("}", chosen))));
  });
});
