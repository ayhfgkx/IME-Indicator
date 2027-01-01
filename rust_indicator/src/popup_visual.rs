//! Shared text popup geometry and color policy for preview and runtime.

pub const RADIUS: f32 = 8.0;
pub const FONT_SIZE: f32 = 14.0;
pub const FONT_LINE_HEIGHT: f32 = 17.0;

pub fn line_height(font_size: u32) -> f32 {
    FONT_LINE_HEIGHT * font_size as f32 / FONT_SIZE
}
pub const FALLBACK_BG_ARGB: u32 = 0xFF454B55;
pub const FONT_FAMILY: &str = "Segoe UI";
pub const TEXT: u32 = 0xFAF8F7;
pub const CAPS_TEXT: u32 = TEXT;

pub fn popup_window_key(foreground: isize, editable_focus: isize, repeat_on_focus: bool) -> isize {
    if repeat_on_focus { editable_focus } else { foreground }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VisualSpec {
    pub width: f32,
    pub height: f32,
    pub opacity: f32,
}

pub fn visual_spec(text_width: f32, font_height: f32, padding_x: u32, padding_y: u32, opacity_percent: u32) -> VisualSpec {
    VisualSpec {
        width: text_width + 2.0 * padding_x.min(256) as f32,
        height: font_height + 2.0 * padding_y.min(256) as f32,
        opacity: opacity_percent.min(100) as f32 / 100.0,
    }
}

/// Return the configured RGB fill; zero means the fallback color.
pub fn background(config_argb: u32) -> u32 {
    if config_argb == 0 { FALLBACK_BG_ARGB } else { 0xff00_0000 | (config_argb & 0x00ff_ffff) }
}

pub fn argb_to_colorref(argb: u32) -> u32 {
    ((argb & 0x0000_00ff) << 16) | (argb & 0x0000_ff00) | ((argb >> 16) & 0x0000_00ff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_text_matches_regular_popup_text() {
        assert_eq!(CAPS_TEXT, TEXT);
        assert_eq!(CAPS_TEXT, 0xFAF8F7);
    }

    #[test]
    fn popup_window_key_tracks_top_level_unless_repeat_is_enabled() {
        assert_eq!(popup_window_key(10, 101, false), 10);
        assert_eq!(popup_window_key(10, 102, false), 10);
        assert_ne!(popup_window_key(10, 101, true), popup_window_key(10, 102, true));
    }

    #[test]
    fn popup_spec_includes_padding_and_opacity() {
        let line_height = line_height(FONT_SIZE as u32);
        let spec = visual_spec(12.0, line_height, 10, 6, 87);
        assert_eq!((spec.width, spec.height, spec.opacity), (32.0, 29.0, 0.87));
        assert_eq!(visual_spec(12.0, line_height, 0, 0, 150).opacity, 1.0);
    }

    #[test]
    fn line_height_scales_with_configured_font_size() {
        assert_eq!(line_height(14), 17.0);
        assert_eq!(line_height(28), 34.0);
    }

    #[test]
    fn background_uses_fallback_and_keeps_status_rgb() {
        assert_eq!(background(0), FALLBACK_BG_ARGB);
        assert_eq!(background(0x5512_3456), 0xff12_3456);
    }

    #[test]
    fn argb_channels_convert_to_colorref_order() {
        assert_eq!(argb_to_colorref(0xff11_2233), 0x0033_2211);
    }
}