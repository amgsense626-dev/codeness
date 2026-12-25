//! Paired foregrounds and surfaces for the default RGB themes. Other modes keep
//! their own ANSI and color-vision-friendly palettes.

use ratatui::style::Color;

pub(crate) fn color(name: &str, role: &str) -> Option<Color> {
    let light = match name {
        "dark" => false,
        "light" => true,
        _ => return None,
    };
    let (dark, paper) = match role {
        "background" => (0x0018_1B20, 0x00FA_FAF8),
        "text" => (0x00E8_E8E8, 0x0024_2424),
        "userMessageBackground" => (0x0037_3737, 0x00F0_F0F0),
        "messageActionsBackground" => (0x0026_2B32, 0x00ED_F0F2),
        "userMessageBackgroundHover" => (0x0030_3640, 0x00E1_E6E9),
        "selectionBg" => (0x0030_4355, 0x00C9_DDF0),
        "promptBorder" => (0x0071_808C, 0x0078_8590),
        "suggestion" | "syntaxFunction" => (0x0093_CCFF, 0x0016_4D81),
        "permission" | "syntaxKeyword" => (0x00D2_AEF7, 0x0069_348A),
        "success" | "syntaxString" => (0x0094_D9B2, 0x0019_5C43),
        "warning" => (0x00F2_C482, 0x0079_4900),
        "error" => (0x00FF_ADB0, 0x0098_2E43),
        _ => return None,
    };
    let [_, r, g, b] = u32::to_be_bytes(if light { paper } else { dark });
    Some(Color::Rgb(r, g, b))
}
