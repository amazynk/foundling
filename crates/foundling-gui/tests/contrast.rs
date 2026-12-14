//! Every pair of theme colours that the window draws text or controls with
//! has enough contrast, in light and in dark (WCAG 2.2: 4.5:1 for text,
//! 3:1 for large text and for the parts of controls, focus rings included).
//!
//! The colours are read from `ui/theme.slint` itself, so changing a token
//! there is checked here. Run alone with
//! `cargo test -p foundling-gui --test contrast -- --nocapture` to see the
//! whole table.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;

/// Text, including the small and tiny sizes.
const TEXT: f64 = 4.5;
/// Focus rings, tick box edges, progress bars, and text 24 px and larger.
const PART: f64 = 3.0;
const AAA_TEXT: f64 = 7.0;
const AAA_PART: f64 = 4.5;

/// (foreground, background, minimum, where).
const PAIRS: &[(&str, &str, f64, &str)] = &[
    // Body text, hints and headings on every surface they appear on.
    ("ink", "window", TEXT, "text"),
    ("ink", "surface", TEXT, "text on panels, the path box, hover"),
    ("ink", "accent-soft", TEXT, "text on a chosen card"),
    ("ink", "found-soft", TEXT, "text in a warning banner"),
    ("ink", "bad-soft", TEXT, "text in an error banner"),
    ("ink", "ok-soft", TEXT, "text on green"),
    ("ink", "desk", TEXT, "text on the desk"),
    ("muted", "window", TEXT, "hints"),
    ("muted", "surface", TEXT, "hints on panels, quiet buttons on hover, neutral tags"),
    ("muted", "desk", TEXT, "secondary controls when pressed"),
    ("muted", "accent-soft", TEXT, "hints on a chosen card"),
    ("muted", "found-soft", TEXT, "hints in a warning banner"),
    ("muted", "bad-soft", TEXT, "quiet buttons in an error banner"),
    ("muted", "ok-soft", TEXT, "hints on green"),
    // Links and the current step in the sidebar.
    ("accent", "window", TEXT, "links"),
    ("accent", "surface", TEXT, "links on panels"),
    ("accent", "accent-soft", TEXT, "links and the current step on blue"),
    ("accent", "found-soft", TEXT, "links in a warning banner"),
    ("accent", "bad-soft", TEXT, "links in an error banner"),
    // Primary buttons, including the hover and pressed states.
    ("accent-ink", "accent", TEXT, "primary button"),
    ("accent-ink", "accent+8%", TEXT, "primary button, hovered"),
    ("accent-ink", "accent-8%", TEXT, "primary button, pressed"),
    // Tags and coloured text.
    ("found", "found-soft", TEXT, "amber tags"),
    ("bad", "bad-soft", TEXT, "red tags and error titles"),
    ("ok", "ok-soft", TEXT, "green tags"),
    ("found", "window", TEXT, "RECOMMENDED, worn-drive notes"),
    ("bad", "window", TEXT, "failing-drive notes"),
    ("ok", "window", TEXT, "protection ticks"),
    ("found", "surface", TEXT, "amber marks on panels"),
    ("bad", "surface", TEXT, "red marks on panels"),
    ("ok", "surface", TEXT, "green marks on panels"),
    // The toast: window-coloured text on an ink box.
    ("window", "ink", TEXT, "toast"),
    // Parts of controls.
    ("accent", "window", PART, "focus ring"),
    ("accent", "surface", PART, "focus ring on panels"),
    ("accent", "accent-soft", PART, "focus ring on a chosen card"),
    ("accent", "found-soft", PART, "focus ring in a warning banner"),
    ("accent", "bad-soft", PART, "focus ring in an error banner"),
    ("accent", "desk", PART, "focus ring on the desk"),
    ("muted", "window", PART, "an empty tick box's edge"),
    ("accent", "surface", PART, "progress bar"),
    ("accent", "window", PART, "a chosen card's edge, question progress"),
    ("found", "window", PART, "the preview's edge in the results grid"),
];

type Rgb = (f64, f64, f64);

fn hex(s: &str) -> Rgb {
    let s = s.trim_start_matches('#');
    assert!(s.len() == 6, "{s}: only opaque #RRGGBB colours are checked");
    let c = |i: usize| f64::from(u8::from_str_radix(&s[i..i + 2], 16).unwrap()) / 255.0;
    (c(0), c(2), c(4))
}

#[derive(Clone, Copy)]
struct TokenPalette {
    light: Rgb,
    dark: Rgb,
    hc_light: Rgb,
    hc_dark: Rgb,
}

fn split_pair(expr: &str) -> (Rgb, Rgb) {
    let inner = expr.trim().trim_start_matches('(').trim_end_matches(')');
    let (dark, light) = inner.strip_prefix("dark ?").unwrap().split_once(':').unwrap();
    (hex(light.trim()), hex(dark.trim()))
}

/// `name: ...` lines of `theme.slint`, as standard & high-contrast `(light, dark)`.
fn tokens() -> HashMap<String, TokenPalette> {
    let theme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/ui/theme.slint")).unwrap();
    let mut out = HashMap::new();
    for line in theme.lines() {
        let Some(rest) = line.trim().strip_prefix("out property <color> ") else { continue };
        let (name, value) = rest.split_once(':').unwrap();
        let value = value.trim().trim_end_matches(';');
        if let Some(hc_rest) = value.strip_prefix("high-contrast ?") {
            let (hc_expr, std_expr) = hc_rest.split_once(") :").unwrap();
            let (hc_light, hc_dark) = split_pair(hc_expr);
            let (light, dark) = split_pair(std_expr);
            out.insert(name.trim().to_string(), TokenPalette { light, dark, hc_light, hc_dark });
            continue;
        }
        let (dark, light) = value.strip_prefix("dark ?").unwrap().split_once(':').unwrap();
        let (dark, light) = (dark.trim(), light.trim());
        // Translucent colours (the scrim) aren't text or control colours.
        if dark.len() != 7 || light.len() != 7 {
            continue;
        }
        let (light, dark) = (hex(light), hex(dark));
        out.insert(name.trim().to_string(), TokenPalette { light, dark, hc_light: light, hc_dark: dark });
    }
    out
}

fn luminance((r, g, b): Rgb) -> f64 {
    let f = |v: f64| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b)
}

/// The WCAG contrast ratio.
fn ratio(a: Rgb, b: Rgb) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Slint's `color.brighter(f)`: the HSV value times `1 + f`.
fn brighter((r, g, b): Rgb, f: f64) -> Rgb {
    let max = r.max(g).max(b);
    if max == 0.0 {
        return (r, g, b);
    }
    let scale = (max * (1.0 + f)).min(1.0) / max;
    (r * scale, g * scale, b * scale)
}

fn colour(tokens: &HashMap<String, TokenPalette>, name: &str, dark: bool, hc: bool) -> Rgb {
    let (base, bright) = if let Some(adjusted) = name.strip_suffix('%') {
        let sign = adjusted.rfind(['+', '-']).unwrap();
        let delta = adjusted[sign..].parse::<f64>().unwrap() / 100.0;
        // Slint's darker(f) divides the HSV value by 1 + f.
        (&adjusted[..sign], if delta < 0.0 { 1.0 / (1.0 - delta) - 1.0 } else { delta })
    } else {
        (name, 0.0)
    };
    let pal = tokens.get(base).unwrap_or_else(|| panic!("no colour {base} in theme.slint"));
    let base_rgb = match (hc, dark) {
        (false, false) => pal.light,
        (false, true) => pal.dark,
        (true, false) => pal.hc_light,
        (true, true) => pal.hc_dark,
    };
    brighter(base_rgb, bright)
}

#[test]
fn theme_colours_have_enough_contrast() {
    let tokens = tokens();
    assert!(tokens.len() >= 15, "theme.slint wasn't read: {} colours", tokens.len());
    let mut failures = vec![];
    for hc in [false, true] {
        for dark in [false, true] {
            let label = match (hc, dark) {
                (false, false) => "light",
                (false, true) => "dark",
                (true, false) => "hc-light",
                (true, true) => "hc-dark",
            };
            for &(fg, bg, min, what) in PAIRS {
                let req = if hc { if (min - TEXT).abs() < 0.01 { AAA_TEXT } else { AAA_PART } } else { min };
                let r = ratio(colour(&tokens, fg, dark, hc), colour(&tokens, bg, dark, hc));
                println!("{label:8} {fg:>10} on {bg:<12} {r:5.2}:1 (needs {req}:1) {what}");
                if r < req {
                    failures.push(format!("{label}: {fg} on {bg} is {r:.2}:1, needs {req}:1 ({what})"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "not enough contrast:\n{}", failures.join("\n"));
}

#[test]
fn the_formula() {
    // Black on white is 21:1, a colour on itself 1:1.
    assert!((ratio((0.0, 0.0, 0.0), (1.0, 1.0, 1.0)) - 21.0).abs() < 1e-9);
    assert!((ratio(hex("#777777"), hex("#777777")) - 1.0).abs() < 1e-9);
    // A known value: #767676 on white is the classic 4.54:1.
    assert!((ratio(hex("#767676"), hex("#FFFFFF")) - 4.54).abs() < 0.01);
    let (r, g, b) = brighter((0.5, 0.25, 0.0), 0.1);
    assert!((r - 0.55).abs() < 1e-9 && (g - 0.275).abs() < 1e-9 && b == 0.0);
    // The value can't go past full brightness.
    assert!((brighter((0.95, 0.5, 0.0), 0.5).0 - 1.0).abs() < 1e-9);
}
