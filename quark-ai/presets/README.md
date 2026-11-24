# Provider presets

The two JSON files in this directory are **generated**. Do not edit them by
hand; change the generator (`xtask/src/presets.rs`) and run it again:

```sh
cargo xtask import-presets <path to an opencode checkout, or to its snapshot.txt>
```

| File                  | Content                                                             |
| --------------------- | ------------------------------------------------------------------- |
| `providers.json`      | An array of `quark_protocol::ai::ProviderPreset`: the ready-made entries of the "Add provider" list. |
| `chatgpt-models.json` | An array of `quark_protocol::ai::ModelInfo`: the models "Sign in with ChatGPT" can use, with their limits. |

Both are embedded in the `quark-ai` crate with `include_str!` and parsed once.
Fields that hold the default of their protocol type are left out, and every
model occupies one line, so that refreshing the catalogue produces a small
diff. The same snapshot always produces the same bytes.

## Provenance

The data comes from [opencode](https://github.com/anomalyco/opencode), which embeds a
snapshot of the [models.dev](https://models.dev) catalogue in
`packages/core/src/models-dev/snapshot.txt`. The files here were generated from
opencode commit `adc958a7d7976e0b89d4678f0364eaf972411108` (2026-11-24).

What the generator keeps and why is documented at the top of
`xtask/src/presets.rs`. In short: providers that speak the OpenAI
chat-completions protocol with a plain API key and a fixed base URL, up to
forty chat models each (newest first, deprecated ones dropped), plus a
hand-written entry for a local Ollama server. Providers that need OAuth, cloud
SDK credentials or per-account URLs are left out, as are opencode's own
gateways.

## Licence of the source data

opencode is distributed under the MIT licence, which is compatible with
Quark's GPL-3.0-or-later. Its notice is reproduced here as that licence
requires:

```text
MIT License

Copyright (c) 2025 opencode

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

The "Sign in with ChatGPT" flow in `quark-ai/src/oauth` is a port of opencode's
`packages/core/src/plugin/provider/chatgpt.ts` and is covered by the same
notice.
