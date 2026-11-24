// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Quark's colour system.
//!
//! Every colour in the interface is derived from one accent colour with
//! Material's dynamic colour algorithm: the scheme roles (`primary`,
//! `surface-container` …), the three surfaces the shell is built from, status
//! and source-control colours, the syntax palette and the terminal's sixteen
//! ANSI colours. The result is a list of design tokens that the interface
//! writes to CSS custom properties, and that Tailwind turns into utilities
//! (`bg-primary`, `text-on-surface-variant` …).
//!
//! The crate is pure computation: it runs in the webview as WebAssembly when
//! the user changes the theme, and natively in `cargo xtask theme`, which
//! writes the default tokens into `src-ui/styles/tokens.css` so the first
//! frame is already coloured.

use std::fmt::Write as _;

use material_colors::{
    blend::harmonize,
    color::Rgb,
    dynamic_color::{DynamicScheme, Platform, SpecVersion, Variant},
    hct::Hct,
    palette::TonalPalette,
    scheme::Scheme,
};
use quark_protocol::settings::{ColorStyle, Contrast, DEFAULT_ACCENT, ThemeMode, ThemeSettings};

pub mod color;

pub use color::{hsv_to_rgb, parse_hex, rgb_to_hsv, to_hex};

/// One of the accent presets offered in the settings. They are named after
/// the six flavours of quark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flavor {
    pub name: &'static str,
    /// `#RRGGBB`.
    pub hex: &'static str,
}

/// The accent presets, in the order the settings show them.
pub const FLAVORS: [Flavor; 6] = [
    Flavor {
        name: "Up",
        hex: "#2F7DF6",
    },
    Flavor {
        name: "Down",
        hex: "#0E9C8A",
    },
    Flavor {
        name: "Charm",
        hex: "#E0458B",
    },
    Flavor {
        name: "Strange",
        hex: "#6750F0",
    },
    Flavor {
        name: "Top",
        hex: "#E8A008",
    },
    Flavor {
        name: "Bottom",
        hex: "#E2572B",
    },
];

/// A complete set of design tokens for one appearance.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    /// Whether this is a dark theme.
    pub dark: bool,
    /// The accent the theme was generated from.
    pub accent: [u8; 3],
    tokens: Vec<(&'static str, String)>,
}

impl Theme {
    /// Token names (without the leading `--`) and their `#rrggbb` values, in
    /// a stable order.
    pub fn tokens(&self) -> &[(&'static str, String)] {
        &self.tokens
    }

    /// The value of one token.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.tokens
            .iter()
            .find(|(token, _)| *token == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Whether `mode` means a dark interface, given what the system prefers.
pub fn resolve_dark(mode: ThemeMode, system_dark: bool) -> bool {
    match mode {
        ThemeMode::System => system_dark,
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    }
}

/// Generate the theme for the user's appearance settings.
pub fn theme(settings: &ThemeSettings, system_dark: bool) -> Theme {
    let dark = resolve_dark(settings.mode, system_dark);
    let accent = parse_hex(&settings.accent)
        .or_else(|| parse_hex(DEFAULT_ACCENT))
        .unwrap_or([0x67, 0x50, 0xF0]);
    generate(accent, settings.style, settings.contrast, dark)
}

/// Generate a theme from its four inputs.
pub fn generate(accent: [u8; 3], style: ColorStyle, contrast: Contrast, dark: bool) -> Theme {
    let seed = Rgb::new(accent[0], accent[1], accent[2]);
    let variant = match style {
        ColorStyle::Vibrant => Variant::Vibrant,
        ColorStyle::Tonal => Variant::TonalSpot,
        ColorStyle::Expressive => Variant::Expressive,
        ColorStyle::Neutral => Variant::Neutral,
    };
    let scheme: Scheme = DynamicScheme::from_spec(
        seed.into(),
        variant,
        dark,
        Some(contrast.level()),
        Platform::Phone,
        SpecVersion::Spec2026,
    )
    .into();

    let mut tokens: Vec<(&'static str, String)> = Vec::with_capacity(128);
    let mut put = |name: &'static str, value: Rgb| tokens.push((name, hex(value)));

    // --- Material roles -----------------------------------------------------
    put("color-primary", scheme.primary);
    put("color-on-primary", scheme.on_primary);
    put("color-primary-container", scheme.primary_container);
    put("color-on-primary-container", scheme.on_primary_container);
    put("color-inverse-primary", scheme.inverse_primary);
    put("color-secondary", scheme.secondary);
    put("color-on-secondary", scheme.on_secondary);
    put("color-secondary-container", scheme.secondary_container);
    put(
        "color-on-secondary-container",
        scheme.on_secondary_container,
    );
    put("color-tertiary", scheme.tertiary);
    put("color-on-tertiary", scheme.on_tertiary);
    put("color-tertiary-container", scheme.tertiary_container);
    put("color-on-tertiary-container", scheme.on_tertiary_container);
    put("color-error", scheme.error);
    put("color-on-error", scheme.on_error);
    put("color-error-container", scheme.error_container);
    put("color-on-error-container", scheme.on_error_container);
    put("color-surface", scheme.surface);
    put("color-surface-dim", scheme.surface_dim);
    put("color-surface-bright", scheme.surface_bright);
    put(
        "color-surface-container-lowest",
        scheme.surface_container_lowest,
    );
    put("color-surface-container-low", scheme.surface_container_low);
    put("color-surface-container", scheme.surface_container);
    put(
        "color-surface-container-high",
        scheme.surface_container_high,
    );
    put(
        "color-surface-container-highest",
        scheme.surface_container_highest,
    );
    put("color-on-surface", scheme.on_surface);
    put("color-on-surface-variant", scheme.on_surface_variant);
    put("color-outline", scheme.outline);
    put("color-outline-variant", scheme.outline_variant);
    put("color-inverse-surface", scheme.inverse_surface);
    put("color-inverse-on-surface", scheme.inverse_on_surface);
    put("color-shadow", scheme.shadow);
    put("color-scrim", scheme.scrim);

    // --- The three surfaces of the shell ---------------------------------------
    // The window is a tinted field on which rounded "islands" sit. The editor
    // island is the calmest surface there is, so code has the most contrast;
    // the panes around it are one step off.
    if dark {
        put("color-field", scheme.surface_container_lowest);
        put("color-pane", scheme.surface_container_low);
        put("color-editor", scheme.surface);
    } else {
        put("color-field", scheme.surface_container);
        put("color-pane", scheme.surface_container_lowest);
        put("color-editor", scheme.surface_container_lowest);
    }

    // --- Status colours, pulled towards the accent so they belong ----------------
    let boost = match contrast {
        Contrast::Standard => 0,
        Contrast::Medium => 1,
        Contrast::High => 2,
    };
    let fg = |tone_dark: i32, tone_light: i32| {
        if dark {
            (tone_dark + 4 * boost).min(96)
        } else {
            (tone_light - 6 * boost).max(12)
        }
    };
    let family = |design: &str, chroma: f64| -> TonalPalette {
        let design = Rgb::new_from_hex(design);
        let hue = Hct::new(harmonize(design, seed)).get_hue();
        TonalPalette::of(hue, chroma)
    };
    let status = |put: &mut dyn FnMut(&'static str, Rgb),
                  names: [&'static str; 4],
                  palette: &TonalPalette| {
        if dark {
            put(names[0], palette.tone(fg(80, 0)));
            put(names[1], palette.tone(20));
            put(names[2], palette.tone(26));
            put(names[3], palette.tone(90));
        } else {
            put(names[0], palette.tone(fg(0, 40)));
            put(names[1], palette.tone(100));
            put(names[2], palette.tone(92));
            put(names[3], palette.tone(18));
        }
    };
    let green = family("#35A35F", 48.0);
    let amber = family("#E0A030", 56.0);
    let blue = family("#3D8BF2", 48.0);
    let red = family("#E5484D", 60.0);
    let teal = family("#1FA39A", 40.0);
    let magenta = family("#D94FB5", 52.0);
    status(
        &mut put,
        [
            "color-success",
            "color-on-success",
            "color-success-container",
            "color-on-success-container",
        ],
        &green,
    );
    status(
        &mut put,
        [
            "color-warning",
            "color-on-warning",
            "color-warning-container",
            "color-on-warning-container",
        ],
        &amber,
    );
    status(
        &mut put,
        [
            "color-info",
            "color-on-info",
            "color-info-container",
            "color-on-info-container",
        ],
        &blue,
    );

    // --- Source control ----------------------------------------------------------
    put("color-git-added", green.tone(fg(76, 40)));
    put("color-git-modified", amber.tone(fg(78, 44)));
    put("color-git-deleted", red.tone(fg(74, 46)));
    put("color-git-renamed", teal.tone(fg(78, 38)));
    put("color-git-untracked", teal.tone(fg(72, 44)));
    put("color-git-conflict", magenta.tone(fg(76, 44)));

    // --- Syntax -------------------------------------------------------------------
    let seed_hue = Hct::new(seed).get_hue();
    let quiet = TonalPalette::of(seed_hue, 10.0);
    let syntax = |design: &str, chroma: f64, tone_dark: i32, tone_light: i32| -> Rgb {
        family(design, chroma).tone(fg(tone_dark, tone_light))
    };
    put(
        "color-tok-comment",
        quiet.tone(if dark { 58 + 4 * boost } else { 52 - 5 * boost }),
    );
    put(
        "color-tok-doc-comment",
        TonalPalette::of(seed_hue, 22.0).tone(if dark { 66 + 4 * boost } else { 46 - 5 * boost }),
    );
    put("color-tok-keyword", syntax("#B48CFF", 54.0, 78, 42));
    put("color-tok-control-keyword", syntax("#FF6FB1", 58.0, 76, 44));
    put("color-tok-operator", quiet.tone(fg(78, 38)));
    put("color-tok-punctuation", quiet.tone(fg(72, 44)));
    put("color-tok-string", syntax("#6FD28B", 46.0, 80, 38));
    put("color-tok-string-escape", syntax("#45D6C8", 46.0, 84, 34));
    put("color-tok-regex", syntax("#FF9F6B", 52.0, 78, 42));
    put("color-tok-number", syntax("#FFB14A", 54.0, 80, 42));
    put("color-tok-constant", syntax("#FF9E57", 54.0, 80, 42));
    put("color-tok-type", syntax("#4FD0E0", 42.0, 82, 38));
    put("color-tok-function", syntax("#6AA8FF", 50.0, 80, 40));
    put("color-tok-macro", syntax("#FF8FA3", 50.0, 80, 42));
    put("color-tok-attribute", syntax("#C9C060", 38.0, 80, 40));
    put("color-tok-property", syntax("#9DB4E8", 18.0, 86, 30));
    put("color-tok-namespace", syntax("#7FC4D8", 16.0, 80, 36));
    put("color-tok-variable", syntax("#FF8A65", 44.0, 80, 40));
    put("color-tok-lifetime", syntax("#FFB14A", 44.0, 78, 42));
    put("color-tok-label", syntax("#FFB14A", 44.0, 78, 42));
    put("color-tok-tag", syntax("#FF6F91", 54.0, 78, 42));
    put("color-tok-attribute-name", syntax("#E0B050", 46.0, 82, 40));
    put("color-tok-heading", scheme.primary);
    put("color-tok-link", syntax("#6AA8FF", 50.0, 80, 40));
    put("color-tok-inline-code", syntax("#6FD28B", 46.0, 80, 38));
    put("color-tok-quote", quiet.tone(fg(66, 46)));
    put("color-tok-list-marker", syntax("#B48CFF", 54.0, 78, 42));
    put("color-tok-inserted", green.tone(fg(78, 38)));
    put("color-tok-deleted", red.tone(fg(76, 44)));
    put("color-tok-meta", quiet.tone(fg(64, 48)));
    put("color-tok-invalid", scheme.error);

    // --- Terminal -------------------------------------------------------------------
    let grey = TonalPalette::of(seed_hue, 6.0);
    let ansi = |design: &str, bright: bool| -> Rgb {
        let palette = family(design, 50.0);
        match (dark, bright) {
            (true, false) => palette.tone(fg(72, 0)),
            (true, true) => palette.tone(fg(84, 0)),
            (false, false) => palette.tone(fg(0, 42)),
            (false, true) => palette.tone(fg(0, 32)),
        }
    };
    put("color-ansi-black", grey.tone(if dark { 24 } else { 16 }));
    put("color-ansi-red", ansi("#E5484D", false));
    put("color-ansi-green", ansi("#35A35F", false));
    put("color-ansi-yellow", ansi("#D9A514", false));
    put("color-ansi-blue", ansi("#3D8BF2", false));
    put("color-ansi-magenta", ansi("#C65FD6", false));
    put("color-ansi-cyan", ansi("#1FA3B8", false));
    put("color-ansi-white", grey.tone(if dark { 84 } else { 56 }));
    put(
        "color-ansi-bright-black",
        grey.tone(if dark { 48 } else { 40 }),
    );
    put("color-ansi-bright-red", ansi("#E5484D", true));
    put("color-ansi-bright-green", ansi("#35A35F", true));
    put("color-ansi-bright-yellow", ansi("#D9A514", true));
    put("color-ansi-bright-blue", ansi("#3D8BF2", true));
    put("color-ansi-bright-magenta", ansi("#C65FD6", true));
    put("color-ansi-bright-cyan", ansi("#1FA3B8", true));
    put(
        "color-ansi-bright-white",
        grey.tone(if dark { 98 } else { 72 }),
    );

    Theme {
        dark,
        accent,
        tokens,
    }
}

/// The stylesheet with the default tokens: the light theme as Tailwind theme
/// variables (which also makes Tailwind generate a utility per token), and
/// the dark theme for systems that prefer it. The interface replaces both at
/// run time as soon as it has read the user's settings.
pub fn default_css() -> String {
    let accent = parse_hex(DEFAULT_ACCENT).unwrap_or([0x67, 0x50, 0xF0]);
    let light = generate(accent, ColorStyle::default(), Contrast::default(), false);
    let dark = generate(accent, ColorStyle::default(), Contrast::default(), true);

    let mut css = String::with_capacity(8 * 1024);
    css.push_str(
        "/* SPDX-License-Identifier: GPL-3.0-or-later */\n\
         /* Generated by `cargo xtask theme` from the quark-theme crate. Do not edit by hand. */\n\n\
         @theme {\n  --color-*: initial;\n  --color-black: #000000;\n  --color-white: #ffffff;\n",
    );
    for (name, value) in light.tokens() {
        _ = writeln!(css, "  --{name}: {value};");
    }
    css.push_str("}\n\n@media (prefers-color-scheme: dark) {\n  :root {\n");
    for (name, value) in dark.tokens() {
        _ = writeln!(css, "    --{name}: {value};");
    }
    css.push_str("  }\n}\n");
    css
}

fn hex(color: Rgb) -> String {
    to_hex([color.red, color.green, color.blue])
}

/// Private constructor for the design colours hard-coded above.
trait FromHexLiteral {
    fn new_from_hex(hex: &str) -> Self;
}

impl FromHexLiteral for Rgb {
    fn new_from_hex(hex: &str) -> Self {
        // Only called with literals from this file; a typo falls back to grey
        // rather than panicking in the interface.
        let [red, green, blue] = parse_hex(hex).unwrap_or([0x80, 0x80, 0x80]);
        Rgb::new(red, green, blue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(hex: &str) -> f64 {
        let [r, g, b] = parse_hex(hex).unwrap();
        let channel = |c: u8| {
            let c = f64::from(c) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }

    fn contrast(a: &str, b: &str) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        let (hi, lo) = if a > b { (a, b) } else { (b, a) };
        (hi + 0.05) / (lo + 0.05)
    }

    fn every_theme() -> Vec<Theme> {
        let mut themes = Vec::new();
        for flavor in FLAVORS {
            for style in ColorStyle::ALL {
                for contrast in [Contrast::Standard, Contrast::Medium, Contrast::High] {
                    for dark in [false, true] {
                        themes.push(generate(
                            parse_hex(flavor.hex).unwrap(),
                            style,
                            contrast,
                            dark,
                        ));
                    }
                }
            }
        }
        themes
    }

    #[test]
    fn tokens_are_unique_and_well_formed() {
        for theme in every_theme() {
            let mut names: Vec<_> = theme.tokens().iter().map(|(name, _)| *name).collect();
            let count = names.len();
            names.sort_unstable();
            names.dedup();
            assert_eq!(names.len(), count, "duplicate token");
            for (name, value) in theme.tokens() {
                assert!(name.starts_with("color-"), "{name}");
                assert_eq!(value.len(), 7, "{name}: {value}");
                assert!(parse_hex(value).is_some(), "{name}: {value}");
            }
        }
    }

    #[test]
    fn every_theme_has_the_same_tokens() {
        let themes = every_theme();
        let names: Vec<_> = themes[0].tokens().iter().map(|(name, _)| *name).collect();
        for theme in &themes {
            let other: Vec<_> = theme.tokens().iter().map(|(name, _)| *name).collect();
            assert_eq!(names, other);
        }
    }

    #[test]
    fn text_is_readable_on_its_surface() {
        for theme in every_theme() {
            let get = |name: &str| theme.get(name).unwrap().to_owned();
            // Body text on every surface the shell uses.
            for surface in [
                "color-field",
                "color-pane",
                "color-editor",
                "color-surface-container-high",
            ] {
                let ratio = contrast(&get("color-on-surface"), &get(surface));
                assert!(
                    ratio >= 7.0,
                    "on-surface on {surface}: {ratio:.2} ({theme:?})"
                );
                let ratio = contrast(&get("color-on-surface-variant"), &get(surface));
                assert!(ratio >= 4.5, "on-surface-variant on {surface}: {ratio:.2}");
            }
            // Role pairs.
            for (fg, bg) in [
                ("color-on-primary", "color-primary"),
                ("color-on-primary-container", "color-primary-container"),
                ("color-on-secondary-container", "color-secondary-container"),
                ("color-on-tertiary-container", "color-tertiary-container"),
                ("color-on-error", "color-error"),
                ("color-on-success-container", "color-success-container"),
                ("color-on-warning-container", "color-warning-container"),
                ("color-on-info-container", "color-info-container"),
            ] {
                let ratio = contrast(&get(fg), &get(bg));
                assert!(ratio >= 4.5, "{fg} on {bg}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn code_is_readable_in_the_editor() {
        for theme in every_theme() {
            let editor = theme.get("color-editor").unwrap();
            for (name, value) in theme.tokens() {
                if !name.starts_with("color-tok-") {
                    continue;
                }
                let ratio = contrast(value, editor);
                // Comments and punctuation are deliberately quieter.
                let floor = match *name {
                    "color-tok-comment"
                    | "color-tok-meta"
                    | "color-tok-quote"
                    | "color-tok-punctuation" => 3.0,
                    _ => 4.5,
                };
                assert!(
                    ratio >= floor,
                    "{name} {value} on {editor}: {ratio:.2} (dark: {}, accent {:?})",
                    theme.dark,
                    theme.accent
                );
            }
        }
    }

    #[test]
    fn terminal_colours_are_visible() {
        for theme in every_theme() {
            let pane = theme.get("color-pane").unwrap();
            for (name, value) in theme.tokens() {
                if !name.starts_with("color-ansi-") || name.ends_with("-black") {
                    continue;
                }
                let floor = if name.ends_with("white") && !theme.dark {
                    2.0
                } else {
                    3.0
                };
                let ratio = contrast(value, pane);
                assert!(ratio >= floor, "{name} {value} on {pane}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn dark_and_light_differ_and_follow_the_mode() {
        let settings = ThemeSettings::default();
        let light = theme(&settings, false);
        let dark = theme(&settings, true);
        assert!(!light.dark && dark.dark);
        assert!(luminance(light.get("color-editor").unwrap()) > 0.8);
        assert!(luminance(dark.get("color-editor").unwrap()) < 0.05);

        let forced = ThemeSettings {
            mode: ThemeMode::Dark,
            ..ThemeSettings::default()
        };
        assert!(theme(&forced, false).dark);
        let forced = ThemeSettings {
            mode: ThemeMode::Light,
            ..ThemeSettings::default()
        };
        assert!(!theme(&forced, true).dark);
    }

    #[test]
    fn the_accent_decides_the_hue() {
        let blue = generate(
            parse_hex("#2F7DF6").unwrap(),
            ColorStyle::Vibrant,
            Contrast::Standard,
            false,
        );
        let pink = generate(
            parse_hex("#E0458B").unwrap(),
            ColorStyle::Vibrant,
            Contrast::Standard,
            false,
        );
        assert_ne!(blue.get("color-primary"), pink.get("color-primary"));
        let [r, _, b] = parse_hex(blue.get("color-primary").unwrap()).unwrap();
        assert!(b > r, "a blue accent gives a blue primary");
        let [r, _, b] = parse_hex(pink.get("color-primary").unwrap()).unwrap();
        assert!(r > b, "a pink accent gives a pink primary");
    }

    #[test]
    fn an_invalid_accent_falls_back_to_the_default() {
        let broken = ThemeSettings {
            accent: "not a colour".into(),
            ..ThemeSettings::default()
        };
        assert_eq!(
            theme(&broken, false),
            theme(&ThemeSettings::default(), false)
        );
    }

    #[test]
    fn the_committed_stylesheet_is_current() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../src-ui/styles/tokens.css");
        let committed = std::fs::read_to_string(path).unwrap_or_default();
        assert!(
            committed == default_css(),
            "src-ui/styles/tokens.css is out of date: run `cargo xtask theme`"
        );
    }

    #[test]
    fn the_default_stylesheet_declares_every_token_twice() {
        let css = default_css();
        let theme = theme(&ThemeSettings::default(), false);
        for (name, _) in theme.tokens() {
            assert_eq!(css.matches(&format!("--{name}:")).count(), 2, "{name}");
        }
        assert!(css.contains("--color-*: initial;"));
    }
}
