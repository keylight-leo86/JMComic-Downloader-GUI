//! 可复用的现代 UI 控件：圆角卡片、定高水平居中工具栏、像素对齐矢量折叠卡片、分段控制器、高亮胶囊、自定义进度条、指标块与步进微调框。

use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, RichText, Stroke};

use super::theme::{blend, semibold_font, spaced_text, title_text, Palette};

/// 定高水平居中行容器：在放入首个左侧小控件前预先锁定整行高度，防止左侧小图标/标签偏上。
pub fn toolbar_row(
    ui: &mut egui::Ui,
    height: f32,
    add: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_height(height);
            add(ui);
        },
    )
    .response
}

/// 通用圆角卡片容器（宽裕呼吸留白）。
pub fn card(ui: &mut egui::Ui, palette: &Palette, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::default()
        .fill(palette.panel)
        .corner_radius(CornerRadius::same(12))
        .stroke(Stroke::new(1.0, palette.border))
        .inner_margin(Margin::symmetric(18, 15))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    ui.add_space(11.0);
}

/// 在完整行高内绘制抗锯齿矢量折叠箭头，使其几何中心与同行标题严格重合。
fn draw_chevron(
    ui: &mut egui::Ui,
    color: Color32,
    expanded: bool,
    row_height: f32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(17.0, row_height), egui::Sense::click());
    let c = egui::pos2(rect.center().x, rect.center().y + 0.5);
    let stroke = Stroke::new(1.85, color);
    let painter = ui.painter();

    if expanded {
        let left = egui::pos2(c.x - 4.6, c.y - 2.0);
        let tip = egui::pos2(c.x, c.y + 2.6);
        let right = egui::pos2(c.x + 4.6, c.y - 2.0);
        painter.line_segment([left, tip], stroke);
        painter.line_segment([tip, right], stroke);
    } else {
        let top = egui::pos2(c.x - 2.0, c.y - 4.6);
        let tip = egui::pos2(c.x + 2.6, c.y);
        let bottom = egui::pos2(c.x - 2.0, c.y + 4.6);
        painter.line_segment([top, tip], stroke);
        painter.line_segment([tip, bottom], stroke);
    }

    resp
}

/// 带状态摘要的可折叠卡片：箭头、舒展字距标题与右侧胶囊共享 `30pt` 定高中轴线。
pub fn collapsible_card(
    ui: &mut egui::Ui,
    palette: &Palette,
    title: &str,
    summary: &str,
    expanded: &mut bool,
    add_body: impl FnOnce(&mut egui::Ui),
) -> bool {
    let mut toggled = false;
    card(ui, palette, |ui| {
        const ROW_H: f32 = 30.0;
        let header_resp = toolbar_row(ui, ROW_H, |ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            if draw_chevron(ui, palette.muted, *expanded, ROW_H).clicked() {
                toggled = true;
            }
            let title_resp = ui.add(
                egui::Label::new(title_text(title, 17.0, palette.text))
                    .selectable(false)
                    .sense(egui::Sense::click()),
            );
            if title_resp.clicked() {
                toggled = true;
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let badge = ui.add(
                    egui::Button::new(spaced_text(summary, 14.0, palette.muted))
                        .fill(palette.panel_soft)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(CornerRadius::same(13))
                        .min_size(egui::vec2(0.0, ROW_H)),
                );
                if badge.clicked() {
                    toggled = true;
                }
            });
        });

        if toggled {
            *expanded = !*expanded;
        }
        if header_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        if *expanded {
            ui.add_space(11.0);
            add_body(ui);
        }
    });
    toggled
}

/// 分段控制器（Segmented Control），字距舒展、按钮宽度充裕。
pub fn segmented_control<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    palette: &Palette,
    current: &mut T,
    options: &[(T, &str)],
    height: f32,
) -> bool {
    let mut changed = false;
    let item_w = 62.0f32;
    let gap = 3.0f32;
    let inner_h = (height - 6.0).max(24.0);
    let total_w = item_w * options.len() as f32 + gap * options.len().saturating_sub(1) as f32;

    egui::Frame::default()
        .fill(palette.panel_soft)
        .corner_radius(CornerRadius::same(10))
        .stroke(Stroke::new(1.0, palette.border))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(total_w, inner_h),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for &(value, label) in options {
                        let selected = *current == value;
                        let text = if selected {
                            title_text(label, 15.0, palette.on_accent)
                        } else {
                            spaced_text(label, 15.0, palette.muted)
                        };
                        let fill = if selected {
                            palette.accent
                        } else {
                            Color32::TRANSPARENT
                        };
                        let resp = ui.add(
                            egui::Button::new(text)
                                .fill(fill)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(7))
                                .min_size(egui::vec2(item_w, inner_h)),
                        );
                        if resp.clicked() && !selected {
                            *current = value;
                            changed = true;
                        }
                    }
                },
            );
        });
    changed
}

/// 可选高亮的胶囊芯片按钮（代理预设、并发预设、日志筛选等）。
pub fn pill_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    selected: bool,
) -> egui::Response {
    let (fill, stroke, text_color) = if selected {
        (
            palette.accent_soft,
            Stroke::new(1.2, palette.accent),
            palette.accent,
        )
    } else {
        (
            palette.panel_soft,
            Stroke::new(1.0, palette.border),
            palette.muted,
        )
    };
    ui.add(
        egui::Button::new(spaced_text(label, 14.0, text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(15))
            .min_size(egui::vec2(0.0, 31.0)),
    )
}

/// 轻量化工具栏小按钮。
pub fn subtle_button(ui: &mut egui::Ui, palette: &Palette, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(spaced_text(label, 14.0, palette.muted))
            .fill(palette.panel_soft)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(CornerRadius::same(8))
            .min_size(egui::vec2(0.0, 30.0)),
    )
}

/// 自定义圆角进度条。
pub fn progress_bar(
    ui: &mut egui::Ui,
    palette: &Palette,
    width: f32,
    height: f32,
    fraction: f32,
    indeterminate: bool,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    let radius = CornerRadius::same((height / 2.0).round() as u8);

    painter.rect_filled(rect, radius, palette.track_bg);

    if indeterminate {
        let t = ui.input(|i| i.time) as f32;
        let phase = (t * 0.75) % 1.4 - 0.2;
        let seg_w = rect.width() * 0.28;
        let left = (rect.left() + rect.width() * phase).clamp(rect.left(), rect.right());
        let right = (left + seg_w).clamp(rect.left(), rect.right());
        if right - left > 4.0 {
            let fill_rect = egui::Rect::from_min_max(
                egui::pos2(left, rect.top()),
                egui::pos2(right, rect.bottom()),
            );
            painter.rect_filled(fill_rect, radius, palette.accent);
        }
        ui.ctx().request_repaint();
    } else if fraction > 0.001 {
        let fill_w = (rect.width() * fraction.clamp(0.0, 1.0)).max(height);
        let fill_rect =
            egui::Rect::from_min_size(rect.min, egui::vec2(fill_w.min(rect.width()), height));
        painter.rect_filled(fill_rect, radius, palette.accent);
    }
}

/// 节标题（17px + 舒展字距）。
pub fn section_title(ui: &mut egui::Ui, palette: &Palette, text: &str) {
    ui.label(title_text(text, 17.0, palette.text));
}

/// 表单字段名（14px + 舒展字距）。
pub fn field_label(ui: &mut egui::Ui, palette: &Palette, text: &str) {
    ui.label(spaced_text(text, 14.0, palette.muted));
}

/// 顶栏统一规格胶囊（固定高度 `27pt`、半圆端头 `CornerRadius(13)`），用于版本号与检查更新全状态按钮，保证紧邻排列时等高同曲率、切换零跳动。
pub fn header_pill(
    ui: &mut egui::Ui,
    text: RichText,
    fill: Color32,
    stroke: Stroke,
    dot_color: Option<Color32>,
    interactive: bool,
) -> egui::Response {
    const PILL_H: f32 = 27.0;
    const PAD_X: f32 = 11.0;

    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Small,
    );
    let dot_extra = if dot_color.is_some() { 11.0 } else { 0.0 };
    let total_w = (PAD_X * 2.0 + dot_extra + galley.size().x).ceil();
    let sense = if interactive {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };

    let (rect, resp) = ui.allocate_exact_size(egui::vec2(total_w, PILL_H), sense);
    let hovered = interactive && resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let bg = if hovered {
        blend(fill, stroke.color, 0.14)
    } else {
        fill
    };
    let border = if hovered && stroke != Stroke::NONE {
        Stroke::new((stroke.width + 0.25).min(1.6), stroke.color)
    } else {
        stroke
    };

    let painter = ui.painter();
    let radius = CornerRadius::same(13);
    painter.rect_filled(rect, radius, bg);
    if border != Stroke::NONE {
        painter.rect_stroke(rect, radius, border, egui::StrokeKind::Inside);
    }

    let mut text_x = rect.left() + PAD_X;
    if let Some(dot) = dot_color {
        let dot_center = egui::pos2(text_x + 3.5, rect.center().y);
        painter.circle_filled(dot_center, 3.5, dot);
        text_x += dot_extra;
    }

    let text_pos = egui::pos2(text_x, rect.center().y - galley.size().y * 0.5);
    painter.galley(text_pos, galley, Color32::TRANSPARENT);
    resp
}

/// 版本徽章（与右侧“检查更新”按钮严格同高 `27pt` 同曲率）。
pub fn version_chip(ui: &mut egui::Ui, palette: &Palette, version: &str) -> egui::Response {
    header_pill(
        ui,
        RichText::new(format!("v{version}"))
            .font(semibold_font(13.0))
            .extra_letter_spacing(0.35)
            .color(palette.accent),
        palette.accent_soft,
        Stroke::new(1.0, blend(palette.accent_soft, palette.accent, 0.28)),
        None,
        false,
    )
}

/// 小巧的彩色信息胶囊（如已识别车号数量）。
pub fn tone_badge(
    ui: &mut egui::Ui,
    text: &str,
    bg: Color32,
    fg: Color32,
    border: Option<Color32>,
) {
    let mut frame = egui::Frame::default()
        .fill(bg)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(11, 4));
    if let Some(stroke_color) = border {
        frame = frame.stroke(Stroke::new(1.0, stroke_color));
    }
    frame.show(ui, |ui| {
        ui.label(spaced_text(text, 14.0, fg));
    });
}

/// 状态指示芯片（彩色圆点在整行可用高度内严格居中 + 状态文案）。
pub fn status_chip(
    ui: &mut egui::Ui,
    palette: &Palette,
    status: &str,
    busy: bool,
    failed: bool,
    stopped: bool,
) {
    let color = if busy {
        palette.accent
    } else if failed {
        palette.danger
    } else if stopped {
        palette.warning
    } else {
        palette.success
    };
    let row_h = ui.available_height().max(24.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(11.0, row_h), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.8, color);
    ui.label(spaced_text(status, 15.0, palette.text));
}

/// 任务概览中的小指标块（KPI Tile）。
pub fn metric_tile(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    value: &str,
    accent_color: Option<Color32>,
) {
    egui::Frame::default()
        .fill(palette.panel_soft)
        .corner_radius(CornerRadius::same(10))
        .stroke(Stroke::new(1.0, palette.border))
        .inner_margin(Margin::symmetric(15, 11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(spaced_text(label, 14.0, palette.muted));
            ui.add_space(5.0);
            ui.label(
                RichText::new(value)
                    .font(semibold_font(21.0))
                    .extra_letter_spacing(0.4)
                    .color(accent_color.unwrap_or(palette.text)),
            );
        });
}

/// 带 `−` / `+` 步进按钮与悬停提示的并发数微调框（定高 `30pt` 居中对齐）。
pub fn concurrency_input(ui: &mut egui::Ui, palette: &Palette, value: &mut usize, max: usize) {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 30.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 3.5;
            let dec = ui.add_enabled(
                *value > 1,
                egui::Button::new(
                    RichText::new("−")
                        .font(FontId::proportional(15.0))
                        .color(palette.muted),
                )
                .fill(palette.panel_soft)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(CornerRadius::same(6))
                .min_size(egui::vec2(24.0, 29.0)),
            );
            if dec.clicked() && *value > 1 {
                *value -= 1;
            }

            ui.add(
                egui::DragValue::new(value)
                    .range(1..=max)
                    .speed(0.35)
                    .fixed_decimals(0),
            )
            .on_hover_text(format!("点击输入或左右拖动微调（范围 1–{max}）"));

            let inc = ui.add_enabled(
                *value < max,
                egui::Button::new(
                    RichText::new("+")
                        .font(FontId::proportional(15.0))
                        .color(palette.muted),
                )
                .fill(palette.panel_soft)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(CornerRadius::same(6))
                .min_size(egui::vec2(24.0, 29.0)),
            );
            if inc.clicked() && *value < max {
                *value += 1;
            }

            ui.label(
                RichText::new(format!("/{max}"))
                    .font(FontId::proportional(13.0))
                    .color(ui.visuals().weak_text_color()),
            );
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::theme::install_fonts;
    use crate::win_theme::SystemAppearance;

    #[test]
    fn toolbar_row_vertically_aligns_chevron_title_and_badge() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let palette = Palette::from_appearance(false, SystemAppearance::default());

        let mut chevron_y = 0.0f32;
        let mut title_y = 0.0f32;
        let mut badge_y = 0.0f32;

        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(500.0, 200.0),
            )),
            ..Default::default()
        };

        let _ = ctx.run(raw_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                toolbar_row(ui, 30.0, |ui| {
                    chevron_y = draw_chevron(ui, palette.muted, true, 30.0).rect.center().y;
                    title_y = ui
                        .add(
                            egui::Label::new(title_text("下载与并发", 17.0, palette.text))
                                .sense(egui::Sense::click()),
                        )
                        .rect
                        .center()
                        .y;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        badge_y = ui
                            .add(
                                egui::Button::new("API · 原格式 · 4/8/32")
                                    .min_size(egui::vec2(0.0, 30.0)),
                            )
                            .rect
                            .center()
                            .y;
                    });
                });
            });
        });

        assert!(
            (chevron_y - title_y).abs() < 1.0 && (title_y - badge_y).abs() < 1.0,
            "折叠箭头、标题与右侧胶囊应处于同一水平中线：chevron={chevron_y}, title={title_y}, badge={badge_y}"
        );
    }

    #[test]
    fn version_chip_and_update_pill_share_exact_height_and_centerline() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let palette = Palette::from_appearance(false, SystemAppearance::default());

        let mut ver_rect = egui::Rect::NOTHING;
        let mut btn_rect = egui::Rect::NOTHING;

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                toolbar_row(ui, 38.0, |ui| {
                    ver_rect = version_chip(ui, &palette, "2.0.0").rect;
                    btn_rect = header_pill(
                        ui,
                        spaced_text("检查更新", 13.0, palette.muted),
                        palette.panel_soft,
                        Stroke::new(1.0, palette.border),
                        None,
                        true,
                    )
                    .rect;
                });
            });
        });

        assert_eq!(ver_rect.height(), 27.0);
        assert_eq!(btn_rect.height(), 27.0);
        assert!((ver_rect.center().y - btn_rect.center().y).abs() < 0.1);
    }
}
