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

describe("solid buttons", () => {
  it("white text sits on a fill token, hovered or not", () => {
    // White is 3.3:1 on `--color-brand`, and 1.9:1 on `--color-brand-strong` in
    // dark, where that token is a pale blue meant for text.
    const rules = css.flatMap(([f, s]) =>
      [...s.matchAll(/([^{}]+)\{([^{}]*)\}/g)].flatMap((m) => m[1].split(",").map((sel) => [f, sel.trim(), m[2]])),
    );
    const white = new Set(
      rules.filter(([, , body]) => /(?<![\w-])color\s*:\s*(#fff\b|var\(--text-on-brand\))/.test(body)).map(([, sel]) => sel),
    );
    const bad = rules
      .filter(([, sel, body]) => white.has(sel.replace(/:hover.*$/, "")) && /background(-color)?\s*:[^;]*var\(--color-brand(-strong)?[,)]/.test(body))
      .map(([f, sel]) => `${f}: ${sel}`);
    expect(bad).toEqual([]);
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
  const hex = (vars, name) => {
    let v = vars[name];
    for (let m; (m = /^var\((--[\w-]+)\)$/.exec(v)); ) v = vars[m[1]];
    const h = v.slice(1);
    return h.length === 3 ? [...h].map((c) => c + c).join("") : h;
  };
  const luminance = (h) => {
    const [r, g, b] = [0, 2, 4].map((i) => {
      const c = parseInt(h.slice(i, i + 2), 16) / 255;
      return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const ratio = (a, b) => {
    const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
  };
  const SURFACES = ["window", "sidebar", "list", "detail", "card", "secondary", "hover"].map((s) => `--surface-${s}`);
  const TEXT = ["--text-primary", "--text-secondary", "--text-tertiary", "--text-success", "--text-warning", "--text-danger", "--color-brand-strong"];
  const ON_FILL = [["--text-on-brand", "--color-brand-fill"], ["--text-on-brand", "--color-danger-fill"], ["--text-on-accent", "--color-accent"], ["--text-on-attention", "--status-attention"]];

  it.each(["light", "dark"])("%s", (name) => {
    const vars = theme(name);
    const pairs = [...TEXT.flatMap((t) => SURFACES.map((s) => [t, s])), ...ON_FILL];
    const low = pairs
      .map(([fg, bg]) => [`${fg} on ${bg}`, ratio(hex(vars, fg), hex(vars, bg))])
      .filter(([, r]) => r < 4.5)
      .map(([pair, r]) => `${pair}: ${r.toFixed(2)}`);
    expect(low).toEqual([]);
  });
});
