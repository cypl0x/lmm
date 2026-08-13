//! Visual design tokens.
//!
//! Kept in one place and named by *role* rather than by colour, so that
//! "surface" and "danger" are the vocabulary the views use. Naming a token
//! `grey_800` is how a design drifts: the moment one view wants a slightly
//! different grey, there is no principle telling you whether it should.
//!
//! The palette is dark by default, because this is a tool that sits open
//! alongside a terminal and an editor.

use gpui::{Hsla, Rgba, rgb};

/// Semantic colour roles.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    /// Window background.
    pub background: Rgba,
    /// Raised panels and cards.
    pub surface: Rgba,
    /// Hovered or selected surface.
    pub surface_hover: Rgba,
    /// Hairlines and dividers.
    pub border: Rgba,

    /// Primary text.
    pub text: Rgba,
    /// Secondary text: labels, units, timestamps.
    pub text_muted: Rgba,
    /// Text on an accent-filled background.
    pub text_on_accent: Rgba,

    /// Interactive and identity.
    pub accent: Rgba,
    /// Available, healthy, succeeded.
    pub success: Rgba,
    /// Busy, paused, degraded.
    pub warning: Rgba,
    /// Failed.
    pub danger: Rgba,
}

impl Theme {
    pub const fn dark() -> Self {
        Self {
            background: Rgba {
                r: 0.071,
                g: 0.078,
                b: 0.094,
                a: 1.0,
            },
            surface: Rgba {
                r: 0.106,
                g: 0.114,
                b: 0.137,
                a: 1.0,
            },
            surface_hover: Rgba {
                r: 0.145,
                g: 0.157,
                b: 0.188,
                a: 1.0,
            },
            border: Rgba {
                r: 0.192,
                g: 0.208,
                b: 0.243,
                a: 1.0,
            },
            text: Rgba {
                r: 0.898,
                g: 0.910,
                b: 0.937,
                a: 1.0,
            },
            text_muted: Rgba {
                r: 0.549,
                g: 0.576,
                b: 0.639,
                a: 1.0,
            },
            text_on_accent: Rgba {
                r: 0.043,
                g: 0.047,
                b: 0.059,
                a: 1.0,
            },
            accent: Rgba {
                r: 0.376,
                g: 0.647,
                b: 0.980,
                a: 1.0,
            },
            success: Rgba {
                r: 0.286,
                g: 0.800,
                b: 0.518,
                a: 1.0,
            },
            warning: Rgba {
                r: 0.964,
                g: 0.741,
                b: 0.325,
                a: 1.0,
            },
            danger: Rgba {
                r: 0.937,
                g: 0.400,
                b: 0.400,
                a: 1.0,
            },
        }
    }

    pub const fn light() -> Self {
        Self {
            background: Rgba {
                r: 0.988,
                g: 0.988,
                b: 0.992,
                a: 1.0,
            },
            surface: Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
            surface_hover: Rgba {
                r: 0.949,
                g: 0.957,
                b: 0.969,
                a: 1.0,
            },
            border: Rgba {
                r: 0.878,
                g: 0.890,
                b: 0.910,
                a: 1.0,
            },
            text: Rgba {
                r: 0.086,
                g: 0.098,
                b: 0.125,
                a: 1.0,
            },
            text_muted: Rgba {
                r: 0.416,
                g: 0.447,
                b: 0.502,
                a: 1.0,
            },
            text_on_accent: Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
            accent: Rgba {
                r: 0.145,
                g: 0.388,
                b: 0.922,
                a: 1.0,
            },
            success: Rgba {
                r: 0.086,
                g: 0.639,
                b: 0.290,
                a: 1.0,
            },
            warning: Rgba {
                r: 0.706,
                g: 0.482,
                b: 0.035,
                a: 1.0,
            },
            danger: Rgba {
                r: 0.863,
                g: 0.149,
                b: 0.149,
                a: 1.0,
            },
        }
    }

    /// The colour a peer's capacity should be shown in.
    ///
    /// Centralised because it is the one signal users scan for, and it must
    /// mean the same thing in every view that shows it.
    pub fn capacity_colour(&self, accepting: bool, free_slots: usize) -> Rgba {
        // Paused and full are different situations but the same answer to the
        // only question being asked: can this peer take work right now?
        if !accepting || free_slots == 0 {
            self.warning
        } else {
            self.success
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

/// Spacing scale, in pixels.
///
/// A small fixed set, so spacing is chosen from a scale rather than invented
/// per view — the usual cause of layouts that look almost aligned.
pub mod space {
    pub const XS: f32 = 4.0;
    pub const SM: f32 = 8.0;
    pub const MD: f32 = 12.0;
    pub const LG: f32 = 16.0;
    pub const XL: f32 = 24.0;
    pub const XXL: f32 = 32.0;
}

/// Type scale, in pixels.
pub mod text {
    pub const SM: f32 = 12.0;
    pub const BASE: f32 = 14.0;
    pub const LG: f32 = 16.0;
    pub const XL: f32 = 20.0;
    pub const DISPLAY: f32 = 28.0;
}

/// Corner radii.
pub mod radius {
    pub const SM: f32 = 4.0;
    pub const MD: f32 = 6.0;
    pub const LG: f32 = 10.0;
}

/// Convert to gpui's colour type.
pub fn hsla(c: Rgba) -> Hsla {
    c.into()
}

/// Parse a hex literal, for one-off colours in examples.
pub fn hex(value: u32) -> Rgba {
    rgb(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_themes_are_legible() {
        // Text must actually contrast with the surface it sits on; a theme
        // that fails this is unusable no matter how it was chosen.
        for (name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let contrast = relative_luminance(theme.text) - relative_luminance(theme.background);
            assert!(
                contrast.abs() > 0.5,
                "{name}: text and background are too close ({contrast})"
            );

            // Muted text is secondary, but must still be readable.
            let muted = relative_luminance(theme.text_muted) - relative_luminance(theme.background);
            assert!(
                muted.abs() > 0.15,
                "{name}: muted text is illegible ({muted})"
            );
        }
    }

    #[test]
    fn dark_and_light_are_actually_inverted() {
        // Guards against a copy-paste that leaves one theme a near-duplicate.
        let dark = relative_luminance(Theme::dark().background);
        let light = relative_luminance(Theme::light().background);
        assert!(dark < 0.2, "dark background is not dark: {dark}");
        assert!(light > 0.8, "light background is not light: {light}");
    }

    #[test]
    fn text_on_accent_contrasts_with_the_accent() {
        for (name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let c = relative_luminance(theme.text_on_accent) - relative_luminance(theme.accent);
            assert!(c.abs() > 0.25, "{name}: text on accent is unreadable ({c})");
        }
    }

    #[test]
    fn capacity_colour_is_consistent_with_the_tui() {
        // Green means usable, yellow means not. The same rule as the terminal
        // dashboard, so a user reading both is not being told two things.
        let t = Theme::dark();
        assert_eq!(t.capacity_colour(true, 3), t.success);
        assert_eq!(t.capacity_colour(true, 0), t.warning);
        assert_eq!(t.capacity_colour(false, 4), t.warning);
    }

    #[test]
    fn scales_are_monotonic() {
        // A scale that is not ordered is not a scale. Checked over slices so
        // this is a real runtime assertion rather than a constant clippy can
        // fold away — and so adding a step to a scale is covered automatically.
        let ordered = |name: &str, values: &[f32]| {
            for pair in values.windows(2) {
                assert!(
                    pair[0] < pair[1],
                    "{name} scale is not increasing: {} then {}",
                    pair[0],
                    pair[1]
                );
            }
        };

        ordered(
            "space",
            &[
                space::XS,
                space::SM,
                space::MD,
                space::LG,
                space::XL,
                space::XXL,
            ],
        );
        ordered(
            "text",
            &[text::SM, text::BASE, text::LG, text::XL, text::DISPLAY],
        );
        ordered("radius", &[radius::SM, radius::MD, radius::LG]);
    }

    /// Perceptual luminance, for contrast assertions.
    fn relative_luminance(c: Rgba) -> f32 {
        let lin = |v: f32| {
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
    }
}
