# Export template assets

Source: pi-mono 746d995, `packages/coding-agent/src/core/export-html/`.

The session HTML export template (`template.html`, `template.css`, `template.js`)
is copied verbatim, byte for byte, so exported files match the reference product,
including its wire-internal identifiers (`pi-url-params`, `pi-share-base-url`, and
the `pi-share:v1` storage key). Do not edit these three files here. To change them,
re-copy from the pinned pi-mono commit and check with `cmp`.

Vendored JavaScript, kept byte-identical and minified upstream:

- `vendor/marked.min.js`: marked v18.0.5, MIT License, https://github.com/markedjs/marked
- `vendor/highlight.min.js`: highlight.js v11.9.0, BSD-3-Clause License, https://highlightjs.org

Both are embedded into every exported HTML file by the exporter.

`theme-dark.json` is generated, not copied. `generate-theme.mjs` reads pi-mono
746d995's `packages/tui/src/colors.ts`, `packages/tui/src/oklab.ts`,
`packages/coding-agent/src/modes/interactive/theme/theme-tokens.ts` and
`theme/dark.json`, and writes the palette. Run it with `REFERENCE_CHECKOUT` pointing at that
checkout. Its licence is the pi-mono MIT licence (see `THIRD_PARTY_NOTICES.md`).
