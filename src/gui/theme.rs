//! 界面视觉主题：浅色/深色双调色板、Win11 强调色适配、舒展字号与字间距辅助、中英文基线对齐与矢量图标绘制。

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, FontTweak, RichText, Stroke};

use crate::win_theme::{SystemAppearance, ThemeMode};

const SEMIBOLD_FAMILY_NAME: &str = "ui-semibold";

/// 全界面默认字间距（逻辑像素），让 100% 缩放下的中文与中英混排呼吸感舒展、不拥挤。
pub const LETTER_SPACING_BODY: f32 = 0.55;
pub const LETTER_SPACING_TITLE: f32 = 0.75;

/// 半粗体字体族：西文与数字采用 `Segoe UI Semibold` 提供层次感，
/// 中文仍采用笔画清爽开阔的 `微软雅黑 Regular`（避免 Windows 粗体雅黑在小字号下笔画粘连发闷）。
pub fn semibold_family() -> FontFamily {
    FontFamily::Name(SEMIBOLD_FAMILY_NAME.into())
}

pub fn semibold_font(size: f32) -> FontId {
    FontId::new(size.round(), semibold_family())
}

/// 生成带舒适字间距、跟随控件状态自动着色的常规文本（用于下拉菜单项、标准按钮等，选中高亮时可自动反白）。
pub fn spaced_plain(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text)
        .font(FontId::proportional(size.round()))
        .extra_letter_spacing(LETTER_SPACING_BODY)
}

/// 生成带舒适字间距的指定颜色常规文本。
pub fn spaced_text(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    spaced_plain(text, size).color(color)
}

/// 生成带舒适字间距的重点/标题文本（西文半粗体 + 中文清爽常规体）。
pub fn title_text(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(semibold_font(size))
        .extra_letter_spacing(LETTER_SPACING_TITLE)
        .color(color)
}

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
            input_bg: Color32::from_rgb(0xf8, 0xfa, 0xfc),
            input_border: Color32::from_rgb(0xc3, 0xcc, 0xd9),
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
            input_bg: Color32::from_rgb(0x1c, 0x1f, 0x24),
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

fn color_on(color: Color32) -> Color32 {
    if luminance(color) > 182.0 {
        Color32::from_rgb(0x14, 0x17, 0x1c)
    } else {
        Color32::WHITE
    }
}

/// 应用调色板与舒展的 100% 基准字号/控件间距。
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
        widget.corner_radius = CornerRadius::same(8);
    }

    let mut style = egui::Style {
        visuals,
        ..Default::default()
    };
    // 放宽控件水平与垂直呼吸间距，100% 缩放下不局促
    style.spacing.item_spacing = egui::vec2(10.5, 9.0);
    style.spacing.button_padding = egui::vec2(13.0, 6.5);
    style.spacing.text_edit_width = 260.0;
    style.spacing.scroll = egui::style::ScrollStyle::floating();
    style.spacing.scroll.bar_width = 7.0;
    style.spacing.scroll.floating_width = 4.0;
    style.spacing.scroll.foreground_color = false;
    style.interaction.selectable_labels = true;

    // 100% 缩放下采用大气舒展的整数字号（16 / 15 / 14）
    style.text_styles.insert(
        egui::TextStyle::Heading,
        FontId::new(22.0, semibold_family()),
    );
    style.text_styles.insert(
        egui::TextStyle::Body,
        FontId::new(16.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        FontId::new(15.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Small,
        FontId::new(14.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Monospace,
        FontId::new(15.0, FontFamily::Monospace),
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

/// 安装系统字体族：
/// - 保持汉字 `1.0` 原始字宽比例（不再压缩 `0.98`），中文统一采用笔画通透的微软雅黑常规体（避免粗体粘连挤压）；
/// - 西文与数字使用 `Segoe UI`（常规 / Semibold），等宽优先 `Cascadia Mono`。
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    let latin_reg = load_system_font(&["segoeui.ttf"]);
    let latin_sb = load_system_font(&["seguisb.ttf", "segoeuib.ttf"]);
    let cjk_reg = load_system_font(&["msyh.ttc", "Deng.ttf", "simhei.ttf", "simfang.ttf"]);
    let mono = load_system_font(&["CascadiaMono.ttf", "consola.ttf", "cour.ttf"]);

    // 保持 1.0 完整原始字宽，仅做 -0.015 极细微基线对齐
    let cjk_tweak = FontTweak {
        scale: 1.0,
        y_offset_factor: -0.015,
        y_offset: 0.0,
        baseline_offset_factor: 0.0,
    };

    let mono_tweak = FontTweak {
        scale: 0.98,
        y_offset_factor: 0.0,
        y_offset: 0.0,
        baseline_offset_factor: 0.0,
    };

    let mut prop_chain = Vec::new();
    if let Some(bytes) = latin_reg.clone() {
        fonts.font_data.insert(
            "ui-latin".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        prop_chain.push("ui-latin".to_string());
    }
    if let Some(bytes) = cjk_reg.clone() {
        fonts.font_data.insert(
            "ui-cjk".to_string(),
            Arc::new(egui::FontData::from_owned(bytes).tweak(cjk_tweak)),
        );
        prop_chain.push("ui-cjk".to_string());
    }

    // 半粗体族：西文/数字用 Segoe UI Semibold 提亮重点，中文复用通透不拥挤的常规雅黑
    let mut sb_chain = Vec::new();
    if let Some(bytes) = latin_sb.or(latin_reg) {
        fonts.font_data.insert(
            "ui-latin-sb".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        sb_chain.push("ui-latin-sb".to_string());
    }
    if cjk_reg.is_some() {
        sb_chain.push("ui-cjk".to_string());
    }

    let mut mono_chain = Vec::new();
    if let Some(bytes) = mono {
        fonts.font_data.insert(
            "ui-mono".to_string(),
            Arc::new(egui::FontData::from_owned(bytes).tweak(mono_tweak)),
        );
        mono_chain.push("ui-mono".to_string());
    }
    if cjk_reg.is_some() {
        mono_chain.push("ui-cjk".to_string());
    }

    if !prop_chain.is_empty() {
        if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
            let mut merged = prop_chain.clone();
            merged.extend(family.iter().cloned());
            *family = merged;
        }
    }

    let fallback_defaults: Vec<String> = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let mut sb_merged = sb_chain;
    for item in fallback_defaults {
        if !sb_merged.contains(&item) {
            sb_merged.push(item);
        }
    }
    fonts.families.insert(semibold_family(), sb_merged);

    if !mono_chain.is_empty() {
        if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
            let mut merged = mono_chain;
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
    fn installed_fonts_render_cjk_and_align_multiline_heights() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let reg_w =
                ctx.fonts(|fonts| fonts.glyph_width(&FontId::proportional(16.0), '中'));
            assert!(reg_w > 8.0, "expected CJK glyph width > 8, got {reg_w}");

            let sample = "粘贴车号或链接（支持空格、逗号、分号、换行分隔）\n例如：1455254  JM1455255\nhttps://devapp.18comic.cc/comic/detail?id=1455254";
            let galley = ctx.fonts(|fonts| {
                fonts.layout_no_wrap(sample.to_string(), FontId::proportional(15.0), Color32::BLACK)
            });
            assert_eq!(galley.rows.len(), 3);
            let h0 = galley.rows[0].rect.height();
            let h1 = galley.rows[1].rect.height();
            let h2 = galley.rows[2].rect.height();
            assert!(
                (h0 - h2).abs() < 1.5 && (h1 - h2).abs() < 1.5,
                "三行行高应保持一致：h0={h0}, h1={h1}, h2={h2}"
            );
        });
    }
}
