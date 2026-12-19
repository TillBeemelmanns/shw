# md-compare

Compares shw's Markdown with GitHub's. Both are drawn in headless Chrome:

- **GitHub**: the HTML that GitHub's Markdown API returns for the file, with GitHub's CSS.
- **shw**: the output of `shw -i`, replayed by a small terminal emulator (`terminal.mjs`) that draws text cells and
  kitty images.

```sh
npm install                          # once, in this directory
cargo build --release
node tools/md-compare/compare.mjs    # sample.md, dark and light
node tools/md-compare/compare.mjs --theme dark -v path/to/file.md
```

This prints how many words have the same colour, background, weight, slant, underline and strikethrough on both sides,
and which kinds of words differ. It writes side-by-side pictures to `target/md-compare/`: look at them for what the
score does not cover, which is layout, spacing and everything shw draws as a picture (headings, icons).

It needs Node, Python 3, Chrome and a logged-in `gh`. **The Markdown file is sent to GitHub's API** (the answer is cached
by content), so do not use it on private files you would not upload there.

`--shw` compares another binary, `--cols` sets the width in cells, `--out` the output directory.
