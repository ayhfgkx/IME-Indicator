//! Shared text popup geometry and color policy for preview and runtime.

pub const WIDTH: f32 = 36.0;
pub const HEIGHT: f32 = 28.0;
pub const RADIUS: f32 = 8.0;
pub const FONT_SIZE: f32 = 14.0;
pub const FALLBACK_BG_ARGB: u32 = 0xFF454B55;
pub const FONT_FAMILY: &str = "Segoe UI";
pub const FONT_LINE_OFFSET: f32 = -1.0;
pub const TEXT: u32 = 0xFAF8F7;
pub const CAPS_TEXT: u32 = 0xF2B84B;

/// Return the configured ARGB fill; zero means the opaque fallback.
pub fn background(config_argb: u32) -> u32 {
    if config_argb == 0 {
        FALLBACK_BG_ARGB
    } else {
        config_argb
    }
}

/// Convert 0xAARRGGBB to Win32 COLORREF (0x00BBGGRR).
pub fn argb_to_colorref(argb: u32) -> u32 {
    ((argb & 0x0000_00ff) << 16) | (argb & 0x0000_ff00) | ((argb >> 16) & 0x0000_00ff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_keeps_status_alpha_and_uses_fallback_for_off() {
        assert_eq!(background(0xDD12_3456), 0xDD12_3456);
        assert_eq!(background(0), FALLBACK_BG_ARGB);
    }

    #[test]
    fn argb_channels_convert_to_colorref_order() {
        assert_eq!(argb_to_colorref(0xFF11_2233), 0x0033_2211);
    }
}
