//! Canonical design tokens shared by Web Admin CSS and the native Desktop UI.
//!
//! Pure-Rust single source of truth for all light-theme surfaces, borders, text,
//! brand accents, semantic statuses, charts, focus rings, and elevation shadows.

use std::fmt::Write as _;

/// Opaque sRGB color value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub const fn with_alpha(self, a: u8) -> Rgba {
        Rgba {
            r: self.r,
            g: self.g,
            b: self.b,
            a,
        }
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

/// sRGB color value with 8-bit unmultiplied alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
    }
}

// ---- Surfaces --------------------------------------------------------------

pub const BG_APP: Rgb = Rgb::new(246, 248, 251); // #f6f8fb
pub const BG_CARD: Rgb = Rgb::new(255, 255, 255); // #ffffff
pub const SIDEBAR_RAISED: Rgb = Rgb::new(243, 246, 251); // #f3f6fb
pub const BG_SECTION: Rgb = Rgb::new(245, 247, 250); // #f5f7fa
pub const BG_METRIC: Rgb = Rgb::new(248, 250, 253); // #f8fafd
pub const BG_INPUT: Rgb = Rgb::new(252, 253, 255); // #fcfdff
pub const BG_ROW: Rgb = Rgb::new(246, 248, 252); // #f6f8fc
pub const BG_ROW_STRIPE: Rgb = Rgb::new(250, 251, 253); // #fafbfd
pub const BG_HOVER: Rgb = Rgb::new(248, 251, 255); // #f8fbff
pub const BG_HOVER_BLUE: Rgb = Rgb::new(244, 248, 255); // #f4f8ff
pub const BG_TINT: Rgb = Rgb::new(245, 248, 255); // #f5f8ff
pub const BG_TINT_SOFT: Rgb = Rgb::new(246, 249, 254); // #f6f9fe
pub const BG_TABLE_HEAD: Rgb = Rgb::new(241, 245, 252); // #f1f5fc
pub const BG_CHIP: Rgb = Rgb::new(240, 244, 251); // #f0f4fb
pub const BG_TAG_MUTED: Rgb = Rgb::new(238, 242, 247); // #eef2f7
pub const TRACK: Rgb = Rgb::new(233, 238, 246); // #e9eef6
pub const TRACK_SUBTLE: Rgb = Rgb::new(223, 231, 243); // #dfe7f3
pub const SWITCH_TRACK: Rgb = Rgb::new(195, 205, 220); // #c3cddc
pub const SWITCH_TRACK_HOVER: Rgb = Rgb::new(170, 184, 205); // #aab8cd
pub const BG_ENTRY_MID: Rgb = Rgb::new(245, 248, 253); // #f5f8fd
pub const BG_ENTRY_END: Rgb = Rgb::new(237, 243, 252); // #edf3fc
pub const BG_ILLUS_START: Rgb = Rgb::new(243, 248, 255); // #f3f8ff
pub const BG_ILLUS_END: Rgb = Rgb::new(233, 242, 255); // #e9f2ff
pub const BG_ILLUS_GLOW: Rgb = Rgb::new(212, 230, 255); // #d4e6ff

// ---- Borders ---------------------------------------------------------------

pub const BORDER_HAIR: Rgb = Rgb::new(238, 241, 246); // #eef1f6
pub const BORDER_ROW: Rgb = Rgb::new(241, 243, 247); // #f1f3f7
pub const BORDER_SUBTLE: Rgb = Rgb::new(230, 235, 242); // #e6ebf2
pub const BORDER_SOFT: Rgb = Rgb::new(233, 238, 244); // #e9eef4
pub const BORDER_CARD: Rgb = Rgb::new(223, 229, 237); // #dfe5ed
pub const BORDER_CONTROL: Rgb = Rgb::new(207, 216, 229); // #cfd8e5
pub const BORDER_HOVER: Rgb = Rgb::new(143, 176, 234); // #8fb0ea
pub const BORDER_ACCENT: Rgb = Rgb::new(181, 204, 245); // #b5ccf5
pub const BORDER_TINT: Rgb = Rgb::new(213, 226, 247); // #d5e2f7
pub const BORDER_TINT_SOFT: Rgb = Rgb::new(220, 230, 243); // #dce6f3
pub const BORDER_ACTIVE_SEG: Rgb = Rgb::new(218, 225, 236); // #dae1ec
pub const BORDER_CHECKBOX: Rgb = Rgb::new(127, 145, 170); // #7f91aa (>= 3:1 on white)

// ---- Text & Icons ----------------------------------------------------------

pub const TEXT_HEADING: Rgb = Rgb::new(12, 28, 56); // #0c1c38
pub const TEXT_PRIMARY: Rgb = Rgb::new(39, 54, 77); // #27364d
pub const TEXT_SECONDARY: Rgb = Rgb::new(56, 72, 98); // #384862
pub const TEXT_MUTED: Rgb = Rgb::new(88, 104, 128); // #586880
/// Accessible muted slate for disabled route entries (4.76:1 on white, 4.59:1 on hover).
pub const TEXT_DISABLED: Rgb = Rgb::new(100, 116, 139); // #64748b
/// Accessible placeholder text on white / BG_INPUT (4.68:1 on BG_INPUT).
pub const TEXT_PLACEHOLDER: Rgb = Rgb::new(100, 116, 139); // #64748b
/// Accessible muted icon color for controls at rest (4.48:1 on BG_ROW, >= 3:1 UI contrast).
pub const ICON_MUTED: Rgb = Rgb::new(100, 116, 139); // #64748b
pub const TEXT_CODE: Rgb = Rgb::new(35, 70, 124); // #23467c
pub const TEXT_ACCENT_SOFT: Rgb = Rgb::new(33, 73, 140); // #21498c
pub const TEXT_ON_PRIMARY: Rgb = Rgb::new(255, 255, 255); // #ffffff

// ---- Brand & Selection -----------------------------------------------------

pub const PRIMARY: Rgb = Rgb::new(32, 94, 219); // #205edb
pub const PRIMARY_HOVER: Rgb = Rgb::new(23, 79, 188); // #174fbc
pub const PRIMARY_BG: Rgb = Rgb::new(234, 242, 255); // #eaf2ff
pub const PRIMARY_BG_HOVER: Rgb = Rgb::new(229, 238, 255); // #e5eeff
pub const SELECTION_BG: Rgb = Rgb::new(212, 226, 253); // #d4e2fd
pub const SELECTION_TEXT: Rgb = Rgb::new(13, 40, 96); // #0d2860

// ---- Semantic Status: Success, Warning, Danger -----------------------------

pub const ACCENT_GREEN: Rgb = Rgb::new(18, 113, 78); // #12714e
pub const ACCENT_GREEN_BG: Rgb = Rgb::new(230, 247, 239); // #e6f7ef
pub const ACCENT_GREEN_BORDER: Rgb = Rgb::new(190, 228, 210); // #bee4d2
pub const DOT_GOOD: Rgb = Rgb::new(22, 163, 106); // #16a36a (3.24:1 on white)
pub const DOT_GOOD_HALO: Rgb = Rgb::new(224, 248, 239); // #e0f8ef

pub const WARNING_AMBER: Rgb = Rgb::new(149, 87, 9); // #955709
pub const WARNING_BG: Rgb = Rgb::new(255, 248, 235); // #fff8eb
pub const WARNING_BORDER: Rgb = Rgb::new(240, 215, 170); // #f0d7aa
pub const DOT_WARN: Rgb = Rgb::new(201, 117, 16); // #c97510 (3.44:1 on white)

pub const DANGER_RED: Rgb = Rgb::new(181, 50, 66); // #b53242
pub const DANGER_RED_HOVER: Rgb = Rgb::new(150, 36, 48); // #962430
pub const DANGER_RED_BG: Rgb = Rgb::new(255, 241, 242); // #fff1f2
pub const DANGER_RED_BG_STRONG: Rgb = Rgb::new(255, 232, 234); // #ffe8ea
pub const DANGER_RED_BORDER: Rgb = Rgb::new(243, 201, 206); // #f3c9ce
pub const DANGER_BAR_BG: Rgb = Rgb::new(246, 200, 205); // #f6c8cd
pub const DOT_BAD: Rgb = Rgb::new(219, 74, 87); // #db4a57 (4.09:1 on white)

pub const DOT_OFF: Rgb = Rgb::new(130, 146, 168); // #8292a8 (3.17:1 on white)

// ---- Charts & Tooltips -----------------------------------------------------

pub const LINE_BLUE: Rgb = Rgb::new(47, 109, 224); // #2f6de0 (4.79:1 on white)
pub const LINE_BLUE_AREA: Rgba = LINE_BLUE.with_alpha(20); // #2f6de014
pub const LINE_RED: Rgb = DOT_BAD; // #db4a57
pub const BAR_GOOD: Rgb = Rgb::new(77, 130, 234); // #4d82ea
pub const BAR_BAD: Rgb = Rgb::new(226, 98, 108); // #e2626c
pub const BAR_CANCEL: Rgb = Rgb::new(180, 192, 212); // #b4c0d4
pub const CHART_GUIDE: Rgb = Rgb::new(157, 182, 230); // #9db6e6
pub const TOOLTIP_BG: Rgb = Rgb::new(21, 39, 74); // #15274a
pub const TOOLTIP_TEXT: Rgb = Rgb::new(228, 236, 250); // #e4ecfa
pub const TOOLTIP_ERROR: Rgb = Rgb::new(255, 179, 185); // #ffb3b9

// ---- Focus & Elevation -----------------------------------------------------

pub const FOCUS_BORDER: Rgb = PRIMARY; // #205edb
pub const FOCUS_RING: Rgb = Rgb::new(133, 180, 253); // #85b4fd
pub const FOCUS_RING_SOFT: Rgba = Rgba::new(133, 180, 253, 115); // #85b4fd73
pub const FOCUS_HALO: Rgb = Rgb::new(219, 233, 255); // #dbe9ff

pub const SHADOW_PRIMARY: Rgba = Rgba::new(24, 74, 204, 20);
pub const SHADOW_CARD: Rgba = Rgba::new(43, 80, 135, 43);
pub const SHADOW_SUBTLE: Rgba = Rgba::new(30, 68, 119, 6);
pub const SHADOW_ICON: Rgba = Rgba::new(36, 71, 138, 10);
pub const SHADOW_CONTROL: Rgba = Rgba::new(21, 53, 96, 16);
pub const SHADOW_POPOVER: Rgba = Rgba::new(20, 45, 89, 31);
pub const SHADOW_POPOVER_STRONG: Rgba = Rgba::new(20, 45, 89, 38);
pub const SHADOW_DIALOG: Rgba = Rgba::new(14, 43, 84, 42);
pub const SHADOW_MENU: Rgba = Rgba::new(23, 36, 61, 48);
pub const SHADOW_TAB: Rgba = Rgba::new(44, 64, 83, 25);
pub const SHADOW_HAIR: Rgba = Rgba::new(0, 0, 0, 4);
pub const SHADOW_KNOB: Rgba = Rgba::new(12, 28, 56, 64);
pub const BACKDROP: Rgba = Rgba::new(16, 36, 66, 80);
pub const DOT_PATTERN: Rgba = Rgba::new(145, 183, 236, 80);

/// Formats the canonical `:root` CSS custom property block for Web Admin.
pub fn css_root_block() -> String {
    let rgb_tokens: &[(&str, Rgb)] = &[
        // Surfaces
        ("--canvas", BG_APP),
        ("--surface", BG_CARD),
        ("--sidebar-raised", SIDEBAR_RAISED),
        ("--bg-section", BG_SECTION),
        ("--bg-metric", BG_METRIC),
        ("--bg-input", BG_INPUT),
        ("--bg-row", BG_ROW),
        ("--bg-row-stripe", BG_ROW_STRIPE),
        ("--bg-hover", BG_HOVER),
        ("--bg-hover-blue", BG_HOVER_BLUE),
        ("--bg-tint", BG_TINT),
        ("--bg-tint-soft", BG_TINT_SOFT),
        ("--bg-table-head", BG_TABLE_HEAD),
        ("--bg-chip", BG_CHIP),
        ("--bg-tag-muted", BG_TAG_MUTED),
        ("--track", TRACK),
        ("--track-subtle", TRACK_SUBTLE),
        ("--switch-track", SWITCH_TRACK),
        ("--switch-track-hover", SWITCH_TRACK_HOVER),
        ("--bg-entry-mid", BG_ENTRY_MID),
        ("--bg-entry-end", BG_ENTRY_END),
        ("--bg-illus-start", BG_ILLUS_START),
        ("--bg-illus-end", BG_ILLUS_END),
        ("--bg-illus-glow", BG_ILLUS_GLOW),
        // Borders
        ("--border-hair", BORDER_HAIR),
        ("--border-row", BORDER_ROW),
        ("--border-subtle", BORDER_SUBTLE),
        ("--soft", BORDER_SOFT),
        ("--line", BORDER_CARD),
        ("--border-control", BORDER_CONTROL),
        ("--border-hover", BORDER_HOVER),
        ("--border-accent", BORDER_ACCENT),
        ("--border-tint", BORDER_TINT),
        ("--border-tint-soft", BORDER_TINT_SOFT),
        ("--border-active-seg", BORDER_ACTIVE_SEG),
        ("--border-checkbox", BORDER_CHECKBOX),
        // Text & Icons
        ("--ink", TEXT_HEADING),
        ("--text", TEXT_PRIMARY),
        ("--label", TEXT_SECONDARY),
        ("--muted", TEXT_MUTED),
        ("--text-disabled", TEXT_DISABLED),
        ("--placeholder", TEXT_PLACEHOLDER),
        ("--icon-muted", ICON_MUTED),
        ("--text-code", TEXT_CODE),
        ("--text-accent-soft", TEXT_ACCENT_SOFT),
        ("--on-primary", TEXT_ON_PRIMARY),
        // Brand & Selection
        ("--blue", PRIMARY),
        ("--deep", PRIMARY_HOVER),
        ("--wash", PRIMARY_BG),
        ("--wash-hover", PRIMARY_BG_HOVER),
        ("--selection-bg", SELECTION_BG),
        ("--selection-text", SELECTION_TEXT),
        // Statuses
        ("--green", ACCENT_GREEN),
        ("--green-bg", ACCENT_GREEN_BG),
        ("--green-border", ACCENT_GREEN_BORDER),
        ("--dot-good", DOT_GOOD),
        ("--dot-good-halo", DOT_GOOD_HALO),
        ("--amber", WARNING_AMBER),
        ("--warning-bg", WARNING_BG),
        ("--warning-border", WARNING_BORDER),
        ("--dot-warn", DOT_WARN),
        ("--red", DANGER_RED),
        ("--red-hover", DANGER_RED_HOVER),
        ("--danger-bg", DANGER_RED_BG),
        ("--danger-bg-strong", DANGER_RED_BG_STRONG),
        ("--danger-border", DANGER_RED_BORDER),
        ("--danger-bar-bg", DANGER_BAR_BG),
        ("--dot-bad", DOT_BAD),
        ("--dot-off", DOT_OFF),
        // Charts & Tooltips
        ("--chart-blue", LINE_BLUE),
        ("--chart-red", LINE_RED),
        ("--bar-good", BAR_GOOD),
        ("--bar-bad", BAR_BAD),
        ("--bar-cancel", BAR_CANCEL),
        ("--chart-guide", CHART_GUIDE),
        ("--tooltip-bg", TOOLTIP_BG),
        ("--tooltip-text", TOOLTIP_TEXT),
        ("--tooltip-error", TOOLTIP_ERROR),
        // Focus
        ("--focus-border", FOCUS_BORDER),
        ("--focus-ring", FOCUS_RING),
        ("--focus-halo", FOCUS_HALO),
    ];

    let rgba_tokens: &[(&str, Rgba)] = &[
        ("--chart-blue-area", LINE_BLUE_AREA),
        ("--focus-ring-soft", FOCUS_RING_SOFT),
        ("--shadow-primary", SHADOW_PRIMARY),
        ("--shadow-card", SHADOW_CARD),
        ("--shadow-subtle", SHADOW_SUBTLE),
        ("--shadow-icon", SHADOW_ICON),
        ("--shadow-control", SHADOW_CONTROL),
        ("--shadow-popover", SHADOW_POPOVER),
        ("--shadow-popover-strong", SHADOW_POPOVER_STRONG),
        ("--shadow-dialog", SHADOW_DIALOG),
        ("--shadow-menu", SHADOW_MENU),
        ("--shadow-tab", SHADOW_TAB),
        ("--shadow-hair", SHADOW_HAIR),
        ("--shadow-knob", SHADOW_KNOB),
        ("--backdrop", BACKDROP),
        ("--dot-pattern", DOT_PATTERN),
    ];

    let mut out = String::with_capacity(2800);
    out.push_str(":root {\n");
    for (name, rgb) in rgb_tokens {
        let _ = writeln!(out, "    {name}: {};", rgb.to_hex());
    }
    for (name, rgba) in rgba_tokens {
        let _ = writeln!(out, "    {name}: {};", rgba.to_hex());
    }
    out.push('}');
    out
}

/// Prepends `@charset "UTF-8";` and the generated `:root` token block ahead of `css`.
pub fn web_stylesheet(css: &str) -> String {
    let body = css
        .strip_prefix("@charset \"UTF-8\";")
        .unwrap_or(css)
        .trim_start_matches(['\r', '\n']);
    format!("@charset \"UTF-8\";\n{}\n{}", css_root_block(), body)
}
