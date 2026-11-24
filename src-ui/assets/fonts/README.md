# Bundled fonts

Quark ships its typefaces so that the interface looks the same on every
machine and works offline. They are third-party works under their own
licences, which are compatible with Quark's GPL-3.0-or-later.

| File | Typeface | Licence |
| --- | --- | --- |
| `Recursive-*.woff2` | [Recursive](https://www.recursive.design/) by Arrow Type — one variable font for interface text (Sans), code (Mono) and display (Casual). Axes: `MONO`, `CASL`, `wght`, `slnt`, `CRSV`. Subsets as served by Google Fonts (v44). | SIL Open Font License 1.1 — see `Recursive-OFL.txt` |
| `MaterialSymbolsRounded.woff2` | [Material Symbols](https://fonts.google.com/icons) (Rounded) by Google — a subset holding only the icons named in `../icons.txt`. Axes: `FILL`, `wght`, `GRAD`, `opsz`. | Apache License 2.0 |

To add an icon, append its name to `src-ui/assets/icons.txt` and run
`cargo xtask icons`.
