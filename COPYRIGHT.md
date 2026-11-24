# Copyright

**Quark** — a batteries-included IDE written in Rust.

Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License, or
(at your option) any later version.

This program is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
GNU General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>.

The full text of the license is in [`LICENSE.md`](LICENSE.md).

## SPDX

Every crate in this repository declares

```toml
license = "GPL-3.0-or-later"
```

and source files carry the header

```rust
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>
```

## Origins

Quark was bootstrapped from
[TauriLeptosTemplate](https://github.com/JamesClarke7283/TauriLeptosTemplate),
which was dedicated to the public domain under CC0 1.0 Universal (with an
Apache-2.0 fallback) by Michal Vavra, James Clarke and Greg Johnston. The build
tooling under `xtask/` and the release workflow descend from that template.
Everything in this repository is now distributed under the GPL, version 3 or
(at your option) any later version.

Third-party components keep their own licenses; see [`README.md`](README.md)
for the list of bundled fonts, data files and libraries.
