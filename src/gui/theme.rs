//! 界面视觉主题：浅色/深色双调色板、Win11 强调色适配、清晰字体加载与矢量图标绘制。

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontFamily, Stroke};

use crate::win_theme::{SystemAppearance, ThemeMode};

/// 界面调色板（浅色 / 深色两套，强调色自动跟随系统设置）。
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub panel: Color32,
    pub panel_soft: Color32,
    pub input_bg: Color32,
    pub input_border: Color32,
    pub border: Color32,
    pub track_bg: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub on_accent: Color32,
    pub success: Color32,
    pub success_soft: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,
    pub log_bg: Color32,
    pub log_text: Color32,
}

impl Palette {
    pub fn from_appearance(dark: bool, appearance: SystemAppearance) -> Self {
        let accent = accent_of(&appearance);
        if dark {
            Self::dark(accent)
        } else {
            Self::light(accent)
        }
    }

    pub fn light(accent: (u8, u8, u8)) -> Self {
        // 浅色下适当压深过亮的强调色，保证按钮与白字对比度清晰通透
        let raw_accent = rgb(accent);
        let accent = if luminance(raw_accent) > 165.0 {
            blend(raw_accent, Color32::from_rgb(0x0b, 0x24, 0x3b), 0.16)
        } else {
            raw_accent
        };
        let success = Color32::from_rgb(0x0e, 0x7c, 0x4d);
        let danger = Color32::from_rgb(0xc6, 0x28, 0x28);
        Self {
            bg: Color32::from_rgb(0xee, 0xf1, 0xf5),
            panel: Color32::from_rgb(0xff, 0xff, 0xff),
            panel_soft: Color32::from_rgb(0xf3, 0xf5, 0xf8),
            input_bg: Color32::from_rgb(0xff, 0xff, 0xff),
            input_border: Color32::from_rgb(0xc8, 0xd0, 0xdc),
            border: Color32::from_rgb(0xdc, 0xe2, 0xea),
            track_bg: Color32::from_rgb(0xe2, 0xe7, 0xef),
            text: Color32::from_rgb(0x16, 0x1a, 0x20),
            muted: Color32::from_rgb(0x52, 0x5d, 0x6b),
            accent,
            accent_soft: blend(accent, Color32::WHITE, 0.88),
            on_accent: color_on(accent),
            success,
            success_soft: blend(success, Color32::WHITE, 0.89),
            warning: Color32::from_rgb(0xb4, 0x69, 0x00),
            danger,
            danger_soft: blend(danger, Color32::WHITE, 0.91),
            log_bg: Color32::from_rgb(0xf7, 0xf9, 0xfb),
            log_text: Color32::from_rgb(0x1f, 0x26, 0x30),
        }
    }

    pub fn dark(accent: (u8, u8, u8)) -> Self {
        let accent = lighten(rgb(accent), 0.16);
        let panel = Color32::from_rgb(0x25, 0x28, 0x2e);
        let success = Color32::from_rgb(0x41, 0xc9, 0x84);
        let danger = Color32::from_rgb(0xff, 0x73, 0x66);
        Self {
            bg: Color32::from_rgb(0x19, 0x1b, 0x20),
            panel,
            panel_soft: Color32::from_rgb(0x2f, 0x33, 0x3b),
            input_bg: Color32::from_rgb(0x1e, 0x21, 0x26),
            input_border: Color32::from_rgb(0x46, 0x4c, 0x57),
            border: Color32::from_rgb(0x39, 0x3e, 0x47),
            track_bg: Color32::from_rgb(0x35, 0x3a, 0x44),
            text: Color32::from_rgb(0xf2, 0xf4, 0xf8),
            muted: Color32::from_rgb(0xa4, 0xad, 0xba),
            accent,
            accent_soft: blend(accent, panel, 0.78),
            on_accent: color_on(accent),
            success,
            success_soft: blend(success, panel, 0.82),
            warning: Color32::from_rgb(0xf2, 0xb6, 0x4c),
            danger,
            danger_soft: blend(danger, panel, 0.82),
            log_bg: Color32::from_rgb(0x17, 0x19, 0x1e),
            log_text: Color32::from_rgb(0xe3, 0xe7, 0xee),
        }
    }
}

pub fn effective_dark(mode: ThemeMode, appearance: SystemAppearance) -> bool {
    match mode {
        ThemeMode::Auto => appearance.dark,
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    }
}

pub fn accent_of(appearance: &SystemAppearance) -> (u8, u8, u8) {
    appearance.accent.unwrap_or((0x16, 0x85, 0x6b))
}

fn rgb((r, g, b): (u8, u8, u8)) -> Color32 {
    Color32::from_rgb(r, g, b)
}

pub fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let lerp = |x: u8, y: u8| -> u8 {
        (x as f32 * (1.0 - t) + y as f32 * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

fn lighten(color: Color32, amount: f32) -> Color32 {
    blend(color, Color32::WHITE, amount)
}

fn luminance(color: Color32) -> f32 {
    0.2126 * color.r() as f32 + 0.7152 * color.g() as f32 + 0.0722 * color.b() as f32
}

/// 根据强调色亮度选择前景色：除极浅色外均采用纯白字，保证高对比与通透感。
fn color_on(color: Color32) -> Color32 {
    if luminance(color) > 182.0 {
        Color32::from_rgb(0x14, 0x17, 0x1c)
    } else {
        Color32::WHITE
    }
}

/// 应用调色板到 egui 全局视觉样式（同时写入对应 Theme 的 style，避免首帧被 eframe 覆写）。
pub fn apply_visuals(ctx: &egui::Context, palette: &Palette, dark: bool) {
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    visuals.panel_fill = palette.panel;
    visuals.window_fill = palette.panel;
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.extreme_bg_color = palette.input_bg;
    visuals.faint_bg_color = palette.panel_soft;
    // 不使用 override_text_color（它会把 TextEdit 的淡灰 hint_text 也强行染成深黑）
    visuals.override_text_color = None;
    visuals.hyperlink_color = palette.accent;
    visuals.selection.bg_fill = palette.accent;
    visuals.selection.stroke = Stroke::new(1.0, palette.on_accent);

    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, palette.text);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, palette.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, palette.text);
    visuals.widgets.inactive.bg_fill = palette.panel_soft;
    visuals.widgets.inactive.weak_bg_fill = palette.panel_soft;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, palette.input_border);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.2, palette.text);
    visuals.widgets.hovered.bg_fill = if dark {
        lighten(palette.panel_soft, 0.08)
    } else {
        blend(palette.panel_soft, palette.border, 0.35)
    };
    visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.2, palette.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.4, palette.text);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, palette.accent);
    visuals.widgets.open.fg_stroke = Stroke::new(1.2, palette.text);
    visuals.widgets.open.bg_stroke = Stroke::new(1.2, palette.accent);

    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
        &mut visuals.widgets.noninteractive,
    ] {
        widget.corner_radius = CornerRadius::same(7);
    }

    let mut style = egui::Style {
        visuals,
        ..Default::default()
    };
    style.spacing.item_spacing = egui::vec2(10.0, 8.5);
    style.spacing.button_padding = egui::vec2(12.0, 6.5);
    style.spacing.text_edit_width = 260.0;
    style.spacing.scroll = egui::style::ScrollStyle::floating();
    style.spacing.scroll.bar_width = 6.0;
    style.spacing.scroll.floating_width = 3.0;
    style.spacing.scroll.foreground_color = false;
    style.interaction.selectable_labels = true;
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::new(16.2, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::new(15.4, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::new(13.8, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Monospace,
        egui::FontId::new(15.2, FontFamily::Monospace),
    );

    let theme = if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.set_style_of(theme, style);
    ctx.set_theme(theme);
}

/// 在标题栏左侧绘制与窗口图标呼应的圆角矢量小徽标。
pub fn draw_brand_badge(ui: &mut egui::Ui, palette: &Palette, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(rect, CornerRadius::same(9), palette.accent);

    let highlight_rect =
        egui::Rect::from_min_max(rect.min, egui::pos2(rect.max.x, rect.center().y));
    painter.rect_filled(
        highlight_rect,
        CornerRadius {
            nw: 9,
            ne: 9,
            sw: 0,
            se: 0,
        },
        Color32::from_rgba_unmultiplied(255, 255, 255, 26),
    );

    let c = rect.center();
    let fg = palette.on_accent;
    let stroke = Stroke::new((size * 0.085).clamp(2.2, 3.2), fg);
    let top = egui::pos2(c.x, rect.top() + size * 0.24);
    let tip = egui::pos2(c.x, rect.top() + size * 0.62);
    let wing = size * 0.17;
    let wing_y = tip.y - size * 0.16;

    painter.line_segment([top, tip], stroke);
    painter.line_segment([egui::pos2(c.x - wing, wing_y), tip], stroke);
    painter.line_segment([egui::pos2(c.x + wing, wing_y), tip], stroke);

    let bar_y = rect.bottom() - size * 0.22;
    painter.line_segment(
        [
            egui::pos2(rect.left() + size * 0.24, bar_y),
            egui::pos2(rect.right() - size * 0.24, bar_y),
        ],
        stroke,
    );
}

/// 安装清晰的系统字体：优先微软雅黑（笔画扎实清晰）与 Consolas，回退等线/黑体。
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    // 微软雅黑常规体（msyh.ttc index 0）在 Windows 屏幕小字号下远比等线清晰锐利
    let cjk = load_system_font(&["msyh.ttc", "simhei.ttf", "Deng.ttf", "simfang.ttf"]);
    let latin = load_system_font(&["segoeui.ttf"]);
    let mono = load_system_font(&["consola.ttf", "cour.ttf"]);

    let mut primary = Vec::new();
    if let Some(bytes) = cjk.clone() {
        fonts.font_data.insert(
            "ui-cjk".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        // 微软雅黑自带高清晰度拉丁字母与中文，放在首位可保证中英文粗细与基线完全一致
        primary.push("ui-cjk".to_string());
    }
    if let Some(bytes) = latin {
        fonts.font_data.insert(
            "ui-latin".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        primary.push("ui-latin".to_string());
    }

    let mut mono_primary = Vec::new();
    if let Some(bytes) = mono {
        fonts.font_data.insert(
            "ui-mono".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        mono_primary.push("ui-mono".to_string());
    }
    if cjk.is_some() {
        mono_primary.push("ui-cjk".to_string());
    }

    if !primary.is_empty() {
        if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
            let mut merged = primary.clone();
            merged.extend(family.iter().cloned());
            *family = merged;
        }
    }
    if !mono_primary.is_empty() {
        if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
            let mut merged = mono_primary.clone();
            merged.extend(family.iter().cloned());
            *family = merged;
        }
    }

    ctx.set_fonts(fonts);
}

fn load_system_font(candidates: &[&str]) -> Option<Vec<u8>> {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();

    for name in candidates {
        let mut paths = vec![PathBuf::from(&windir).join("Fonts").join(name)];
        if !local.is_empty() {
            paths.push(
                PathBuf::from(&local)
                    .join("Microsoft\\Windows\\Fonts")
                    .join(name),
            );
        }
        for path in paths {
            if let Ok(bytes) = std::fs::read(&path) {
                if bytes.len() > 4096 {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

/// 生成窗口与任务栏图标：圆角渐变方块 + 下载箭头。
pub fn app_icon(appearance: SystemAppearance) -> egui::IconData {
    const SIZE: u32 = 64;
    let (r, g, b) = accent_of(&appearance);
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];

    let half = SIZE as f32 / 2.0;
    let radius = 14.0f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            let qx = (px - half).abs() - (half - radius);
            let qy = (py - half).abs() - (half - radius);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let inside = qx.max(qy).min(0.0);
            let distance = outside + inside - radius;
            let coverage = (0.5 - distance).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }

            let t = (py / SIZE as f32) * 0.22;
            let base = [
                (r as f32 * (1.0 - t) + 255.0 * t) as u8,
                (g as f32 * (1.0 - t) + 255.0 * t) as u8,
                (b as f32 * (1.0 - t) + 255.0 * t) as u8,
            ];

            let stem = (28.0..=36.0).contains(&px) && (15.0..=34.0).contains(&py);
            let half_width = ((46.0 - py) * 0.95 + 2.0).clamp(0.0, 12.0);
            let head = py > 34.0 && py <= 46.0 && (px - 32.0).abs() <= half_width;
            let base_bar = (50.0..=54.0).contains(&py) && (18.0..=46.0).contains(&px);
            let white = stem || head || base_bar;

            let index = ((y * SIZE + x) * 4) as usize;
            let (cr, cg, cb) = if white {
                (255u8, 255u8, 255u8)
            } else {
                (base[0], base[1], base[2])
            };
            rgba[index] = cr;
            rgba[index + 1] = cg;
            rgba[index + 2] = cb;
            rgba[index + 3] = (coverage * 255.0) as u8;
        }
    }

    egui::IconData {
        rgba,
        width: SIZE,
        height: SIZE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_fonts_render_cjk_glyphs() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let width =
                ctx.fonts(|fonts| fonts.glyph_width(&egui::FontId::proportional(16.0), '中'));
            assert!(width > 8.0, "expected CJK glyph width > 8, got {width}");
        });
    }
}
