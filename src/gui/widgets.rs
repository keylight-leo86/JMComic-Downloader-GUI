//! 可复用的现代 UI 控件：圆角卡片、矢量折叠卡片、分段控制器、高亮胶囊、自定义进度条与指标块。

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};

use super::theme::Palette;

/// 通用圆角卡片容器。
pub fn card(ui: &mut egui::Ui, palette: &Palette, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::default()
        .fill(palette.panel)
        .corner_radius(CornerRadius::same(12))
        .stroke(Stroke::new(1.0, palette.border))
        .inner_margin(Margin::symmetric(18, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    ui.add_space(11.0);
}

/// 绘制抗锯齿矢量折叠箭头（避免 Unicode 三角在部分字体下变成方框）。
fn draw_chevron(ui: &mut egui::Ui, color: Color32, expanded: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
    let c = rect.center();
    let stroke = Stroke::new(1.9, color);
    let painter = ui.painter();

    if expanded {
        let left = egui::pos2(c.x - 4.6, c.y - 2.2);
        let tip = egui::pos2(c.x, c.y + 2.8);
        let right = egui::pos2(c.x + 4.6, c.y - 2.2);
        painter.line_segment([left, tip], stroke);
        painter.line_segment([tip, right], stroke);
    } else {
        let top = egui::pos2(c.x - 2.2, c.y - 4.6);
        let tip = egui::pos2(c.x + 2.8, c.y);
        let bottom = egui::pos2(c.x - 2.2, c.y + 4.6);
        painter.line_segment([top, tip], stroke);
        painter.line_segment([tip, bottom], stroke);
    }

    resp
}

/// 带状态摘要的可折叠卡片：使用矢量箭头，折叠时一行展示关键配置，点击展开/收起。
pub fn collapsible_card(
    ui: &mut egui::Ui,
    palette: &Palette,
    title: &str,
    summary: &str,
    expanded: &mut bool,
    add_body: impl FnOnce(&mut egui::Ui),
) {
    card(ui, palette, |ui| {
        let mut toggle = false;
        let header_resp = ui
            .horizontal(|ui| {
                if draw_chevron(ui, palette.muted, *expanded).clicked() {
                    toggle = true;
                }
                let btn = ui.add(
                    egui::Button::new(RichText::new(title).size(17.0).strong().color(palette.text))
                        .frame(false),
                );
                if btn.clicked() {
                    toggle = true;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let badge = ui.add(
                        egui::Button::new(RichText::new(summary).size(13.8).color(palette.muted))
                            .fill(palette.panel_soft)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(12))
                            .min_size(egui::vec2(0.0, 29.0)),
                    );
                    if badge.clicked() {
                        toggle = true;
                    }
                });
            })
            .response;

        if toggle {
            *expanded = !*expanded;
        }
        if header_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        if *expanded {
            ui.add_space(10.0);
            add_body(ui);
        }
    });
}

/// 分段控制器（Segmented Control），精确贴合内容宽度且强制从左到右排列，避免在 right_to_left 布局中拉长或倒序。
pub fn segmented_control<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    palette: &Palette,
    current: &mut T,
    options: &[(T, &str)],
    height: f32,
) -> bool {
    let mut changed = false;
    let item_w = 60.0f32;
    let gap = 3.0f32;
    let total_w = item_w * options.len() as f32 + gap * options.len().saturating_sub(1) as f32;

    egui::Frame::default()
        .fill(palette.panel_soft)
        .corner_radius(CornerRadius::same(10))
        .stroke(Stroke::new(1.0, palette.border))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(total_w, height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for &(value, label) in options {
                        let selected = *current == value;
                        let text = if selected {
                            RichText::new(label)
                                .size(14.8)
                                .strong()
                                .color(palette.on_accent)
                        } else {
                            RichText::new(label).size(14.8).color(palette.muted)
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
                                .min_size(egui::vec2(item_w, height)),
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
        egui::Button::new(RichText::new(label).size(14.2).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(14))
            .min_size(egui::vec2(0.0, 31.0)),
    )
}

/// 轻量化工具栏小按钮。
pub fn subtle_button(ui: &mut egui::Ui, palette: &Palette, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(14.2).color(palette.muted))
            .fill(palette.panel_soft)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(CornerRadius::same(8))
            .min_size(egui::vec2(0.0, 31.0)),
    )
}

/// 自定义圆角进度条：0% 时保持干净完整的轨道槽，不再出现孤立圆点；准备阶段呈现流光动效。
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

/// 节标题。
pub fn section_title(ui: &mut egui::Ui, palette: &Palette, text: &str) {
    ui.label(RichText::new(text).size(17.0).strong().color(palette.text));
}

/// 表单字段名。
pub fn field_label(ui: &mut egui::Ui, palette: &Palette, text: &str) {
    ui.label(RichText::new(text).size(14.2).color(palette.muted));
}

/// 版本徽章。
pub fn version_chip(ui: &mut egui::Ui, palette: &Palette, version: &str) {
    egui::Frame::default()
        .fill(palette.accent_soft)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(10, 3))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!("v{version}"))
                    .size(13.2)
                    .strong()
                    .color(palette.accent),
            );
        });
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
        .inner_margin(Margin::symmetric(10, 3));
    if let Some(stroke_color) = border {
        frame = frame.stroke(Stroke::new(1.0, stroke_color));
    }
    frame.show(ui, |ui| {
        ui.label(RichText::new(text).size(13.8).color(fg));
    });
}

/// 状态指示芯片（彩色圆点 + 状态文案）。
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
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(11.0, 11.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 5.0, color);
        ui.label(RichText::new(status).size(15.4).color(palette.text));
    });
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
        .inner_margin(Margin::symmetric(14, 11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(label).size(13.8).color(palette.muted));
            ui.add_space(4.0);
            ui.label(
                RichText::new(value)
                    .size(21.5)
                    .strong()
                    .color(accent_color.unwrap_or(palette.text)),
            );
        });
}

/// 并发数微调框。
pub fn concurrency_input(ui: &mut egui::Ui, value: &mut usize, max: usize) {
    ui.horizontal(|ui| {
        ui.add(
            egui::DragValue::new(value)
                .range(1..=max)
                .speed(0.4)
                .fixed_decimals(0),
        );
        ui.label(
            RichText::new(format!("/ {max}"))
                .size(13.2)
                .color(ui.visuals().weak_text_color()),
        );
    });
}
