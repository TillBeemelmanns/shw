// A minimal terminal for the output of `shw -i`: text with SGR colours, OSC 8
// links, relative cursor movement and directly transmitted kitty images.

const wide = /\p{Emoji_Presentation}|[\u1100-\u115f\u2e80-\ua4cf\uac00-\ud7a3\uf900-\ufaff\ufe30-\ufe6f\uff00-\uff60]/u;
const graphemes = new Intl.Segmenter("en", { granularity: "grapheme" });

/** Replay `bytes`; returns { rows: [[cell]], images: [{row, col, ...}] }. */
export function replay(bytes) {
  const text = bytes.toString("utf8");
  const rows = [[]];
  const images = [];
  let [row, col] = [0, 0];
  let style = {};
  let link = null;
  let pending = null;

  const put = (g) => {
    const width = wide.test(g) || g.includes("\ufe0f") ? 2 : 1;
    while (rows.length <= row) rows.push([]);
    rows[row][col] = { text: g, width, link, ...style };
    if (width === 2) rows[row][col + 1] = { text: "", width: 0, link, ...style };
    col += width;
  };
  const sgr = (params) => {
    const p = params.split(";").map(Number);
    for (let i = 0; i < p.length; i++) {
      if (p[i] === 0) style = {};
      else if (p[i] === 1) style = { ...style, bold: true };
      else if (p[i] === 2) style = { ...style, dim: true };
      else if (p[i] === 3) style = { ...style, italic: true };
      else if (p[i] === 4) style = { ...style, underline: true };
      else if (p[i] === 9) style = { ...style, strike: true };
      else if ((p[i] === 38 || p[i] === 48) && p[i + 1] === 2) {
        style = { ...style, [p[i] === 38 ? "fg" : "bg"]: p.slice(i + 2, i + 5) };
        i += 4;
      } else throw new Error(`unsupported SGR ${params}`);
    }
  };
  const graphics = (body) => {
    const [ctrl, data = ""] = body.split(";");
    const keys = Object.fromEntries(ctrl.split(",").map((kv) => kv.split("=")));
    if (!pending) pending = { keys, data: "" };
    pending.data += data;
    if (keys.m === "1") return;
    const k = pending.keys;
    if (k.a !== "T" || !["24", "32", "100"].includes(k.f)) {
      throw new Error(`unsupported graphics command ${ctrl}`);
    }
    images.push({ row, col, format: +k.f, w: +k.s, h: +k.v, data: pending.data });
    pending = null;
  };

  const token = /\x1b\[([\d;?]*)([A-Za-z])|\x1b\]([^\x07\x1b]*)(?:\x07|\x1b\\)|\x1b_G([^\x1b]*)\x1b\\|([\r\n])|([^\x1b\r\n]+)/gy;
  for (let m; token.lastIndex < text.length; ) {
    const at = token.lastIndex;
    m = token.exec(text);
    if (!m) throw new Error(`unsupported output at ${at}: ${JSON.stringify(text.slice(at, at + 40))}`);
    const [, args, final, osc, apc, newline, plain] = m;
    if (plain) for (const { segment } of graphemes.segment(plain)) put(segment);
    else if (newline) [row, col] = newline === "\n" ? [row + 1, 0] : [row, 0];
    else if (apc !== undefined) graphics(apc);
    else if (osc !== undefined) {
      if (osc.startsWith("8;")) link = osc.split(";").slice(2).join(";") || null;
    } else if (final === "m") sgr(args || "0");
    else if (final === "A") row -= +args || 1;
    else if (final === "B") row += +args || 1;
    else if (final === "G") col = (+args || 1) - 1;
    else throw new Error(`unsupported CSI ${args}${final}`);
  }
  return { rows, images };
}

/** Draw a replayed screen on a canvas. Runs in the browser. */
export async function paint({ rows, images, cell, fg, bg, pad }) {
  const [cw, ch] = cell;
  const cols = Math.max(...rows.map((r) => r.length));
  const canvas = document.createElement("canvas");
  canvas.width = cols * cw + 2 * pad;
  canvas.height = rows.length * ch + 2 * pad;
  document.body.append(canvas);
  const c = canvas.getContext("2d");
  const css = (rgb) => `rgb(${rgb.join(",")})`;
  c.fillStyle = css(bg);
  c.fillRect(0, 0, canvas.width, canvas.height);
  c.translate(pad, pad);
  const size = ch / 1.32; // line height of JetBrains Mono
  const font = (s) => `${s.italic ? "italic " : ""}${s.bold ? 700 : 500} ${size}px "JetBrains Mono", Menlo, monospace`;
  await Promise.all([{}, { bold: true }, { italic: true }, { bold: true, italic: true }].map((s) => document.fonts.load(font(s))));
  const each = (f) => rows.forEach((r, y) => r.forEach((s, x) => s && f(s, x * cw, y * ch)));
  each((s, x, y) => {
    if (!s.bg) return;
    c.fillStyle = css(s.bg);
    c.fillRect(x, y, cw, ch);
  });
  // Terminals draw lines and blocks themselves so that cells connect:
  // [left, right, up, down] arms in units of a light line
  const arms = {
    "─": [1, 1, 0, 0], "━": [2, 2, 0, 0], "│": [0, 0, 1, 1], "┌": [0, 1, 0, 1], "┐": [1, 0, 0, 1],
    "└": [0, 1, 1, 0], "┘": [1, 0, 1, 0], "╭": [0, 1, 0, 1], "╮": [1, 0, 0, 1], "╰": [0, 1, 1, 0],
    "╯": [1, 0, 1, 0], "├": [0, 1, 1, 1], "┤": [1, 0, 1, 1], "┬": [1, 1, 0, 1], "┴": [1, 1, 1, 0], "┼": [1, 1, 1, 1],
  };
  const left = { "▏": 1 / 8, "▎": 1 / 4, "▍": 3 / 8, "▌": 1 / 2, "█": 1 };
  each((s, x, y) => {
    if (!s.text.trim()) {
      if (!s.underline) return;
    }
    c.fillStyle = css(s.fg ?? fg);
    c.globalAlpha = s.dim ? 0.5 : 1;
    const t = Math.max(1, Math.round(ch / 16));
    if (arms[s.text]) {
      const [l, r, u, d] = arms[s.text];
      const [mx, my] = [x + Math.floor((cw - t) / 2), y + Math.floor((ch - t) / 2)];
      const h = (n) => [my - ((n - 1) * t) / 2, n * t];
      if (l) c.fillRect(x, h(l)[0], mx + t - x, h(l)[1]);
      if (r) c.fillRect(mx, h(r)[0], x + cw - mx, h(r)[1]);
      if (u) c.fillRect(mx, y, t, my + t - y);
      if (d) c.fillRect(mx, my, t, y + ch - my);
    } else if (left[s.text]) {
      c.fillRect(x, y, Math.round(cw * left[s.text]), ch);
    } else {
      c.font = font(s);
      c.fillText(s.text, x, y + ch / 2 + size * 0.36);
    }
    const w = s.width * cw;
    if (s.underline) c.fillRect(x, y + Math.round(ch / 2 + size * 0.36 + size * 0.15), w, t);
    if (s.strike) c.fillRect(x, y + Math.round(ch / 2 + size * 0.07), w, t);
    c.globalAlpha = 1;
  });
  for (const im of images) {
    const raw = Uint8Array.from(atob(im.data), (b) => b.charCodeAt(0));
    let source;
    if (im.format === 100) {
      source = await createImageBitmap(new Blob([raw], { type: "image/png" }));
    } else {
      const px = new ImageData(im.w, im.h);
      const n = im.format / 8;
      for (let i = 0; i < im.w * im.h; i++) {
        for (let k = 0; k < 4; k++) px.data[4 * i + k] = k < n ? raw[n * i + k] : 255;
      }
      source = await createImageBitmap(px);
    }
    c.drawImage(source, im.col * cw, im.row * ch);
  }
}
