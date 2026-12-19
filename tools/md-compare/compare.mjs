// Compare shw's Markdown with GitHub's: see README.md.

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { chromium } from "playwright-core";
import { paint, replay } from "./terminal.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "../..");
const { values: opt, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    shw: { type: "string", default: join(root, "target/release/shw") },
    out: { type: "string", default: join(root, "target/md-compare") },
    theme: { type: "string", default: "dark,light" },
    cols: { type: "string", default: "108" },
    verbose: { type: "boolean", short: "v", default: false },
  },
});
const file = resolve(positionals[0] ?? join(here, "sample.md"));
const cols = +opt.cols;
const CELL = [14, 32]; // device pixels, like a 12 pt font on a HiDPI screen
const DPR = 2;
const PAGE = {
  dark: { fg: [240, 246, 252], bg: [13, 17, 23] },
  light: { fg: [31, 35, 40], bg: [255, 255, 255] },
};
mkdirSync(opt.out, { recursive: true });

/** GitHub's own HTML for the file, cached by content. */
function githubHtml() {
  const src = readFileSync(file, "utf8");
  const cache = join(opt.out, `github-${createHash("sha256").update(src).digest("hex").slice(0, 16)}.html`);
  if (!existsSync(cache)) {
    // Only `gfm` renders alerts and task lists, but like in comments every line
    // break becomes a <br>. In files only the hard ones do: mark and keep those.
    const mark = "\u2063";
    const text = src.replace(/( {2,}|\\)$/gm, `${mark}$1`);
    const html = execFileSync("gh", ["api", "/markdown", "--input", "-"], { input: JSON.stringify({ mode: "gfm", text }) }).toString();
    writeFileSync(cache, html.replace(/(\u2063?)<br>\n/g, (_, hard) => (hard ? "<br>\n" : "\n")).replaceAll(mark, ""));
  }
  return readFileSync(cache, "utf8");
}

function shwScreen(theme) {
  const env = { ...process.env, COLORFGBG: theme === "dark" ? "15;0" : "0;15", TERM: "xterm-kitty" };
  for (const k of ["TMUX", "SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "FZF_PREVIEW_COLUMNS", "FZF_PREVIEW_LINES"]) delete env[k];
  const args = [join(here, "run_in_pty.py"), cols, 50, ...CELL, resolve(opt.shw), "-i", "--force", "--transfer", "direct", "--theme", theme, file];
  return replay(execFileSync("python3", args.map(String), { env, maxBuffer: 1 << 30 }));
}

/** Words of the GitHub page in reading order with their computed style. Runs in the browser. */
function domWords() {
  const rgba = (s) => s.match(/[\d.]+/g).map(Number);
  const over = ([r, g, b, a = 1], under) => [r, g, b].map((v, i) => Math.round(v * a + under[i] * (1 - a)));
  const words = [];
  const walk = document.createTreeWalker(document.querySelector("article"), NodeFilter.SHOW_TEXT);
  for (let n; (n = walk.nextNode()); ) {
    const el = n.parentElement;
    if (el.closest(".sr-only, h1, h2, h3")) continue; // headings are pictures in shw
    const cs = getComputedStyle(el);
    const chain = [];
    for (let e = el; e; e = e.parentElement) chain.unshift(e);
    let bg = [255, 255, 255];
    let [underline, strike] = [false, false];
    for (const e of chain) {
      const s = getComputedStyle(e);
      bg = over(rgba(s.backgroundColor), bg);
      underline ||= s.textDecorationLine.includes("underline");
      strike ||= s.textDecorationLine.includes("line-through");
    }
    const where = ["pre", "kbd", "code", ".markdown-alert-title", ".markdown-alert", "th", "td", "blockquote", "li", "h4,h5,h6", "summary", "p"].find((s) => el.closest(s));
    const lang = el.closest(".highlight")?.className.match(/highlight-(?:source|text)-(\S+)/)?.[1];
    for (const m of n.data.matchAll(/[\p{L}\p{N}]+/gu)) {
      words.push({
        text: m[0], where: lang ? `pre ${lang}` : where, fg: over(rgba(cs.color), bg), bg, underline, strike,
        bold: +cs.fontWeight === 500 ? null : +cs.fontWeight >= 600, // medium: either will do
         italic: cs.fontStyle === "italic",
      });
    }
  }
  return words;
}

/** The same for shw's screen. */
function shwWords({ rows }, page) {
  const words = [];
  rows.forEach((r) => {
    let word = null;
    for (const s of [...r, null]) {
      const style = s && { fg: s.fg ?? page.fg, bg: s.bg ?? page.bg, bold: !!s.bold, italic: !!s.italic, underline: !!s.underline, strike: !!s.strike };
      if (!s || !/[\p{L}\p{N}]/u.test(s.text)) word = null;
      else if (word && JSON.stringify(word.style) === JSON.stringify(style)) word.text += s.text;
      else words.push((word = { text: s.text, style }));
    }
  });
  return words.map(({ text, style }) => ({ text, ...style }));
}

/** Longest common subsequence of the two word lists, as index pairs. */
function align(a, b) {
  const w = b.length + 1;
  const len = new Uint16Array((a.length + 1) * w);
  for (let i = a.length - 1; i >= 0; i--) {
    for (let j = b.length - 1; j >= 0; j--) {
      len[i * w + j] = a[i].text === b[j].text ? len[(i + 1) * w + j + 1] + 1 : Math.max(len[(i + 1) * w + j], len[i * w + j + 1]);
    }
  }
  const pairs = [];
  for (let i = 0, j = 0; i < a.length && j < b.length; ) {
    if (a[i].text === b[j].text) pairs.push([a[i++], b[j++]]);
    else if (len[(i + 1) * w + j] >= len[i * w + j + 1]) i++;
    else j++;
  }
  return pairs;
}

const hex = (c) => "#" + c.map((v) => v.toString(16).padStart(2, "0")).join("");
const near = (a, b) => Math.hypot(...a.map((v, i) => v - b[i])) <= 24;

function score(theirs, ours) {
  const pairs = align(theirs, ours);
  const wrong = new Map();
  const totals = {};
  for (const prop of ["fg", "bg", "bold", "italic", "underline", "strike"]) {
    let ok = 0;
    for (const [a, b] of pairs) {
      if (a[prop] === null || (Array.isArray(a[prop]) ? near(a[prop], b[prop]) : a[prop] === b[prop])) {
        ok++;
        continue;
      }
      const show = (v) => (Array.isArray(v) ? hex(v) : v);
      const key = `${a.where}: ${prop} ${show(b[prop])}, GitHub ${show(a[prop])}`;
      wrong.set(key, [...(wrong.get(key) ?? []), a.text]);
    }
    totals[prop] = (100 * ok) / pairs.length;
  }
  return { matched: (100 * pairs.length) / theirs.length, totals, wrong };
}

const browser = await chromium.launch({ channel: "chrome" });
const html = githubHtml();
const woff = (f) => readFileSync(join(here, `node_modules/@fontsource/jetbrains-mono/files/jetbrains-mono-latin-${f}.woff2`)).toString("base64");
const faces = [["500-normal", 500, "normal"], ["700-normal", 700, "normal"], ["500-italic", 500, "italic"], ["700-italic", 700, "italic"]]
  .map(([f, w, s]) => `@font-face{font-family:"JetBrains Mono";font-weight:${w};font-style:${s};src:url(data:font/woff2;base64,${woff(f)})}`)
  .join("");

async function compare(theme) {
  const page = PAGE[theme];
  const screen = shwScreen(theme);
  const context = await browser.newContext({ deviceScaleFactor: DPR, viewport: { width: 864, height: 900 }, colorScheme: theme });
  const css = readFileSync(join(here, `node_modules/github-markdown-css/github-markdown-${theme}.css`), "utf8");
  const gh = await context.newPage();
  await gh.setContent(`<!doctype html><base href="file://${dirname(file)}/"><style>${css} body{margin:0} article{padding:16px} .markdown-body a{text-decoration:underline}</style><article class="markdown-body">${html}</article>`);
  const { matched, totals, wrong } = score(await gh.evaluate(domWords), shwWords(screen, page));
  const left = await gh.screenshot({ fullPage: true });

  const term = await browser.newPage();
  await term.setContent(`<style>${faces} body{margin:0;background:none} canvas{display:block}</style>`);
  await term.evaluate(`(${paint})(${JSON.stringify({ ...screen, cell: CELL, ...page, pad: 32 })})`);
  const right = await term.locator("canvas").screenshot();

  // both side by side, in slices that are easy to look at
  const both = await browser.newPage();
  const img = (b) => `<img src="data:image/png;base64,${b.toString("base64")}">`;
  await both.setContent(`<style>body{margin:0;background:#888;display:flex;gap:16px;align-items:start;width:max-content}</style>${img(left)}${img(right)}`);
  const box = await both.evaluate(() => [document.body.scrollWidth, document.body.scrollHeight]);
  await both.setViewportSize({ width: box[0], height: 1000 });
  await both.screenshot({ path: join(opt.out, `${theme}.png`), fullPage: true });
  writeFileSync(join(opt.out, `${theme}-github.png`), left);
  writeFileSync(join(opt.out, `${theme}-shw.png`), right);

  const all = Object.values(totals);
  const lines = [`${theme}: ${(all.reduce((a, b) => a + b) / all.length).toFixed(1)} % of word styles as on GitHub (${matched.toFixed(0)} % of words compared)`];
  lines.push("  " + Object.entries(totals).map(([k, v]) => `${k} ${v.toFixed(1)}`).join("  "));
  const worst = [...wrong].sort((a, b) => b[1].length - a[1].length);
  for (const [key, words] of worst.slice(0, opt.verbose ? undefined : 12)) {
    lines.push(`  ${String(words.length).padStart(4)}× ${key}  (${[...new Set(words)].slice(0, 6).join(" ")})`);
  }
  if (!opt.verbose && worst.length > 12) lines.push(`  … ${worst.length - 12} more with -v`);
  return lines.join("\n");
}

try {
  const reports = await Promise.all(opt.theme.split(",").map(compare));
  console.log(reports.join("\n\n"));
  console.log(`\npictures (GitHub left, shw right): ${opt.out}/{${opt.theme}}.png`);
} finally {
  await browser.close();
}
