// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The demo workspace: a small project whose files exist only in memory.

/// Root of the demo folder.
pub const ROOT: &str = "/home/ada/hadron";

/// `(path relative to the root, content)`. Directories are implied.
pub const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = \"hadron\"\nversion = \"0.3.0\"\nedition = \"2024\"\ndescription = \"Count the quarks in a hadron\"\n\n[dependencies]\n",
    ),
    (
        "src/main.rs",
        r#"//! Count the quarks in a hadron.

use std::collections::HashMap;

mod flavor;

use flavor::Flavor;

/// A particle made of quarks, held together by the strong force.
#[derive(Debug, Clone)]
struct Hadron {
    name: &'static str,
    quarks: Vec<Flavor>,
}

impl Hadron {
    fn proton() -> Self {
        Self { name: "proton", quarks: vec![Flavor::Up, Flavor::Up, Flavor::Down] }
    }

    /// Electric charge in units of e, times three.
    fn charge_thirds(&self) -> i32 {
        self.quarks.iter().map(|quark| quark.charge_thirds()).sum()
    }

    fn census(&self) -> HashMap<Flavor, usize> {
        let mut counts = HashMap::new();
        for quark in &self.quarks {
            *counts.entry(*quark).or_insert(0) += 1;
        }
        counts
    }
}

fn main() {
    let proton = Hadron::proton();
    let total: usize = proton.census().values().sum();
    println!("A {} has {total} quarks and charge {}/3", proton.name, proton.charge_thirds());
    let unused = 42;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proton_has_charge_one() {
        assert_eq!(Hadron::proton().charge_thirds(), 3);
    }
}
"#,
    ),
    (
        "src/flavor.rs",
        r#"/// The six flavours of quark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Flavor {
    Up,
    Down,
    Charm,
    Strange,
    Top,
    Bottom,
}

impl Flavor {
    /// Electric charge in thirds of the elementary charge.
    pub fn charge_thirds(self) -> i32 {
        match self {
            Flavor::Up | Flavor::Charm | Flavor::Top => 2,
            Flavor::Down | Flavor::Strange | Flavor::Bottom => -1,
        }
    }
}
"#,
    ),
    (
        "scripts/plot.py",
        r##""""Plot quark masses on a log scale."""

from dataclasses import dataclass


@dataclass
class Quark:
    name: str
    mass_mev: float

    def heavier_than(self, other: "Quark") -> bool:
        return self.mass_mev > other.mass_mev


QUARKS = [
    Quark("up", 2.2),
    Quark("down", 4.7),
    Quark("strange", 95.0),
    Quark("charm", 1275.0),
    Quark("bottom", 4180.0),
    Quark("top", 173_000.0),
]


def main() -> None:
    for quark in sorted(QUARKS, key=lambda q: q.mass_mev):
        bar = "#" * int(len(str(int(quark.mass_mev))) * 4)
        print(f"{quark.name:>8} {bar} {quark.mass_mev:g} MeV")


if __name__ == "__main__":
    main()
"##,
    ),
    (
        "web/app.tsx",
        r#"import { useState } from "react";

type Flavor = "up" | "down" | "charm" | "strange" | "top" | "bottom";

interface Props {
  flavors: Flavor[];
  onPick?: (flavor: Flavor) => void;
}

export function FlavorPicker({ flavors, onPick }: Props) {
  const [picked, setPicked] = useState<Flavor | null>(null);
  const label = picked ? `You picked ${picked}` : "Pick a flavour";

  return (
    <section className="picker">
      <h2>{label}</h2>
      {flavors.map((flavor) => (
        <button key={flavor} onClick={() => { setPicked(flavor); onPick?.(flavor); }}>
          {flavor}
        </button>
      ))}
    </section>
  );
}
"#,
    ),
    (
        "web/package.json",
        "{\n  \"name\": \"hadron-web\",\n  \"private\": true,\n  \"scripts\": {\n    \"dev\": \"bun run --hot app.tsx\",\n    \"build\": \"bun build app.tsx --outdir dist\",\n    \"test\": \"bun test\"\n  }\n}\n",
    ),
    (
        "README.md",
        "# Hadron\n\nCount the quarks in a hadron, three ways.\n\n![The logo](assets/logo.svg)\n\n## Run it\n\n```sh\ncargo run\n```\n\nA proton is two **up** quarks and one *down* quark:\n\n| Quark | Charge |\n| ----- | ------ |\n| up    | +2/3   |\n| down  | -1/3   |\n\n- [x] Rust\n- [x] Python\n- [ ] TypeScript\n\n> Three quarks for Muster Mark!\n",
    ),
    (".gitignore", "target/\nnode_modules/\ndist/\n"),
    (
        ".quark/tasks.toml",
        "# Tasks for the Run and Build buttons.\n\n[run]\ncommand = \"cargo run\"\n\n[[task]]\nname = \"Plot masses\"\ncommand = \"python scripts/plot.py\"\n",
    ),
    ("assets/logo.svg", ""),
];

/// The image served for `assets/logo.svg`.
pub const LOGO_SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 512 512'><rect width='512' height='512' rx='118' fill='#1e1250'/><g fill='none' stroke='#cfc4ff' stroke-width='36' stroke-linecap='round'><circle cx='252' cy='244' r='146'/><path d='M316 308 416 408'/></g><circle cx='246' cy='183' r='27' fill='#ff6b81'/><circle cx='200' cy='262' r='27' fill='#3fdca0'/><circle cx='292' cy='262' r='27' fill='#5c9dff'/></svg>";

/// What the fake `cargo run` prints.
pub const RUN_OUTPUT: &str = "\x1b[1m\x1b[32m   Compiling\x1b[0m hadron v0.3.0 (/home/ada/hadron)\r\n\x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: unused variable: `unused`\x1b[0m\r\n  \x1b[1m\x1b[34m-->\x1b[0m src/main.rs:41:9\r\n\x1b[1m\x1b[32m    Finished\x1b[0m `dev` profile [unoptimized + debuginfo] target(s) in 0.42s\r\n\x1b[1m\x1b[32m     Running\x1b[0m `target/debug/hadron`\r\nA proton has 3 quarks and charge 3/3\r\n";

/// What a new demo terminal shows.
pub const SHELL_BANNER: &str = "\x1b[1;35mada\x1b[0m in \x1b[1;36m~/hadron\x1b[0m on \x1b[1;33m main\x1b[0m\r\n\x1b[1;32m❯\x1b[0m cargo test\r\n\x1b[1m\x1b[32m    Finished\x1b[0m `test` profile [unoptimized + debuginfo] target(s) in 0.31s\r\n\x1b[1m\x1b[32m     Running\x1b[0m unittests src/main.rs\r\n\r\nrunning 1 test\r\ntest tests::a_proton_has_charge_one ... \x1b[32mok\x1b[0m\r\n\r\ntest result: \x1b[32mok\x1b[0m. 1 passed; 0 failed; 0 ignored; finished in 0.00s\r\n\r\n\x1b[1;32m❯\x1b[0m ";
