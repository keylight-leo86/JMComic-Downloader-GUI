//! 结构化分级运行日志组件：
//! - 直接消费后端 `LogEvent`（结构化 `LogLevel`），杜绝漫画标题含“停止/失败/异常”导致误标红；
//! - 采用 `Arc<egui::Galley>` 像素级缓存渲染，配以 15px 字号、`0.5px` 宽松字距与 `26px` 舒展行高，100% 缩放下阅读清爽不紧凑；
//! - 顶部工具栏采用定高 `toolbar_row` 水平居中对齐，内层日志框始终锁定撑满父卡片宽高。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, Stroke};
use egui::text::LayoutJob;

use crate::events::{now_clock, LogEvent, LogLevel};

use super::theme::{spaced_text, Palette};
use super::widgets;

const MAX_LOG_ENTRIES: usize = 4000;
const COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub level: LogLevel,
    pub timestamp: Option<String>,
    pub body: String,
    pub raw: String,
}

impl LogEntry {
    pub fn from_event(ev: LogEvent) -> Self {
        let ts = format!("[{}]", ev.timestamp);
        let raw = format!("{ts} {}", ev.message);
        Self {
            level: ev.level,
            timestamp: Some(ts),
            body: ev.message,
            raw,
        }
    }

    pub fn from_ui(level: LogLevel, message: impl Into<String>) -> Self {
        Self::from_event(LogEvent {
            level,
            timestamp: now_clock(),
            message: message.into(),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct GalleyCacheKey {
    revision: u64,
    errors_only: bool,
    query_lower: String,
    text_color: Color32,
    accent: Color32,
    wrap_width_px: i32,
}

pub struct LogView {
    entries: VecDeque<LogEntry>,
    pending: Vec<LogEntry>,
    error_count: usize,
    warn_count: usize,
    revision: u64,
    last_flush: Instant,
    errors_only: bool,
    auto_scroll: bool,
    search_query: String,
    copied_at: Option<Instant>,
    cached_galley: Option<(GalleyCacheKey, Arc<egui::Galley>)>,
    last_box_rect: Option<egui::Rect>,
}

impl Default for LogView {
    fn default() -> Self {
        Self::new()
    }
}

impl LogView {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(256),
            pending: Vec::with_capacity(64),
            error_count: 0,
            warn_count: 0,
            revision: 0,
            last_flush: Instant::now(),
            errors_only: false,
            auto_scroll: true,
            search_query: String::new(),
            copied_at: None,
            cached_galley: None,
            last_box_rect: None,
        }
    }

    pub fn push_event(&mut self, event: LogEvent) {
        self.pending.push(LogEntry::from_event(event));
        if self.pending.len() >= 128 {
            self.flush();
        }
    }

    pub fn push_ui(&mut self, level: LogLevel, message: impl Into<String>) {
        self.pending.push(LogEntry::from_ui(level, message));
        if self.pending.len() >= 128 {
            self.flush();
        }
    }

    pub fn flush_if_due(&mut self, interval: Duration) {
        if !self.pending.is_empty() && self.last_flush.elapsed() >= interval {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        for entry in self.pending.drain(..) {
            match entry.level {
                LogLevel::Error => self.error_count += 1,
                LogLevel::Warn => self.warn_count += 1,
                _ => {}
            }
            self.entries.push_back(entry);
            while self.entries.len() > MAX_LOG_ENTRIES {
                if let Some(removed) = self.entries.pop_front() {
                    match removed.level {
                        LogLevel::Error => self.error_count = self.error_count.saturating_sub(1),
                        LogLevel::Warn => self.warn_count = self.warn_count.saturating_sub(1),
                        _ => {}
                    }
                }
            }
        }
        self.revision = self.revision.wrapping_add(1);
        self.last_flush = Instant::now();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.pending.clear();
        self.error_count = 0;
        self.warn_count = 0;
        self.errors_only = false;
        self.revision = self.revision.wrapping_add(1);
        self.cached_galley = None;
    }

    pub fn set_errors_only(&mut self, enabled: bool) {
        self.errors_only = enabled;
    }

    fn matches_filter(entry: &LogEntry, errors_only: bool, query_lower: &str) -> bool {
        if errors_only && !matches!(entry.level, LogLevel::Error | LogLevel::Warn) {
            return false;
        }
        if !query_lower.is_empty() && !entry.raw.to_lowercase().contains(query_lower) {
            return false;
        }
        true
    }

    pub fn plain_text(&self) -> String {
        let query_lower = self.search_query.trim().to_lowercase();
        let mut out = String::new();
        for entry in &self.entries {
            if Self::matches_filter(entry, self.errors_only, &query_lower) {
                out.push_str(&entry.raw);
                out.push('\n');
            }
        }
        out
    }

    fn galley_for(
        &mut self,
        ui: &egui::Ui,
        palette: &Palette,
        wrap_width: f32,
    ) -> Arc<egui::Galley> {
        let wrap_width = wrap_width.max(80.0);
        let query_lower = self.search_query.trim().to_lowercase();
        let key = GalleyCacheKey {
            revision: self.revision,
            errors_only: self.errors_only,
            query_lower: query_lower.clone(),
            text_color: palette.log_text,
            accent: palette.accent,
            wrap_width_px: wrap_width.round() as i32,
        };

        if let Some((cached_key, galley)) = &self.cached_galley {
            if cached_key == &key {
                return Arc::clone(galley);
            }
        }

        // 15px 清晰字号 + 0.5px 字距 + 26px 宽裕行高，长句换行也有充足上下呼吸感
        let font = FontId::monospace(15.0);
        let mut job = LayoutJob::default();
        job.wrap.max_width = wrap_width;
        let mut count = 0usize;

        let make_format = |color: Color32| egui::TextFormat {
            font_id: font.clone(),
            color,
            extra_letter_spacing: 0.5,
            line_height: Some(26.0),
            ..Default::default()
        };

        for entry in &self.entries {
            if !Self::matches_filter(entry, self.errors_only, &query_lower) {
                continue;
            }
            if count > 0 {
                job.append("\n", 0.0, make_format(palette.log_text));
            }
            count += 1;

            if let Some(ts) = &entry.timestamp {
                job.append(ts, 0.0, make_format(palette.muted));
                job.append("  ", 0.0, make_format(palette.muted));
            }

            let color = match entry.level {
                LogLevel::Info => palette.log_text,
                LogLevel::Success => palette.success,
                LogLevel::Warn => palette.warning,
                LogLevel::Error => palette.danger,
            };
            job.append(&entry.body, 0.0, make_format(color));
        }

        if count == 0 {
            let empty_hint = if !query_lower.is_empty() {
                "没有匹配当前搜索词的日志。"
            } else if self.errors_only {
                "当前没有错误或警告日志。"
            } else {
                "暂无日志。粘贴车号后点击“开始下载”（Ctrl+Enter）即可实时查看进度。"
            };
            job.append(empty_hint, 0.0, make_format(palette.muted));
        }

        let galley = ui.fonts(|fonts| fonts.layout_job(job));
        self.cached_galley = Some((key, Arc::clone(&galley)));
        galley
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        self.flush();

        egui::Frame::default()
            .fill(palette.panel)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, palette.border))
            .inner_margin(Margin::symmetric(18, 15))
            .show(ui, |ui| {
                let card_inner_w = ui.available_width();
                ui.set_width(card_inner_w);

                widgets::toolbar_row(ui, 32.0, |ui| {
                    widgets::section_title(ui, palette, "运行日志");
                    widgets::tone_badge(
                        ui,
                        &format!("{} 条", self.entries.len()),
                        palette.panel_soft,
                        palette.muted,
                        Some(palette.border),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::subtle_button(ui, palette, "清空").clicked() {
                            self.clear();
                        }

                        let copied_recently = self
                            .copied_at
                            .map(|t| t.elapsed() < COPY_FEEDBACK_DURATION)
                            .unwrap_or(false);
                        let copy_label = if copied_recently {
                            "已复制"
                        } else {
                            "复制"
                        };
                        if widgets::pill_button(ui, palette, copy_label, copied_recently).clicked()
                        {
                            ui.ctx().copy_text(self.plain_text());
                            self.copied_at = Some(Instant::now());
                        }

                        if widgets::pill_button(ui, palette, "自动滚底", self.auto_scroll).clicked()
                        {
                            self.auto_scroll = !self.auto_scroll;
                        }

                        let issue_total = self.error_count + self.warn_count;
                        let filter_label = if self.error_count > 0 {
                            format!("仅看异常 ({})", self.error_count)
                        } else if issue_total > 0 {
                            format!("仅看异常 ({issue_total})")
                        } else {
                            "仅看异常".to_string()
                        };
                        let filter_resp = if self.errors_only {
                            ui.add(
                                egui::Button::new(spaced_text(filter_label, 14.0, palette.danger))
                                    .fill(palette.danger_soft)
                                    .stroke(Stroke::new(1.2, palette.danger))
                                    .corner_radius(CornerRadius::same(15))
                                    .min_size(egui::vec2(0.0, 31.0)),
                            )
                        } else {
                            widgets::pill_button(ui, palette, &filter_label, false)
                        };
                        if filter_resp.clicked() {
                            self.errors_only = !self.errors_only;
                        }

                        let remain = ui.available_width();
                        if remain >= 96.0 {
                            ui.add_space(4.0);
                            if !self.search_query.is_empty()
                                && widgets::subtle_button(ui, palette, "×")
                                    .on_hover_text("清除搜索词")
                                    .clicked()
                            {
                                self.search_query.clear();
                            }
                            let search_w = (ui.available_width() - 8.0).clamp(84.0, 200.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.search_query)
                                    .font(FontId::proportional(14.0))
                                    .hint_text(spaced_text("搜索日志…", 14.0, palette.muted))
                                    .desired_width(search_w)
                                    .margin(Margin::symmetric(10, 6)),
                            );
                        }
                    });
                });

                ui.add_space(10.0);

                let box_resp = egui::Frame::default()
                    .fill(palette.log_bg)
                    .corner_radius(CornerRadius::same(9))
                    .stroke(Stroke::new(1.0, palette.border))
                    .inner_margin(Margin::symmetric(15, 13))
                    .show(ui, |ui| {
                        let inner_w = ui.available_width();
                        let inner_h = (ui.available_height() - 2.0).max(140.0);
                        ui.set_min_size(egui::vec2(inner_w, inner_h));
                        ui.set_width(inner_w);

                        egui::ScrollArea::vertical()
                            .stick_to_bottom(self.auto_scroll)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let text_w = ui.available_width();
                                ui.set_width(text_w);
                                let galley = self.galley_for(ui, palette, (text_w - 6.0).max(80.0));
                                ui.add(egui::Label::new(galley).selectable(true));
                            });
                    });

                self.last_box_rect = Some(box_resp.response.rect);
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::theme::install_fonts;
    use crate::win_theme::SystemAppearance;

    #[test]
    fn structured_levels_never_misclassify_comic_titles() {
        let mut view = LogView::new();
        view.push_event(LogEvent {
            level: LogLevel::Info,
            timestamp: "14:22:01".to_string(),
            message: "本子获取成功：时间停止与催眠失败的异常日常 [123456]".to_string(),
        });
        view.push_event(LogEvent {
            level: LogLevel::Success,
            timestamp: "14:22:05".to_string(),
            message: "PDF 生成完成：D:\\Comics\\PDF\\时间停止.pdf（24 页）".to_string(),
        });
        view.flush();

        assert_eq!(view.error_count, 0);
        view.set_errors_only(true);
        assert!(view.plain_text().is_empty());
    }

    #[test]
    fn filters_errors_and_search_query() {
        let mut view = LogView::new();
        view.push_ui(LogLevel::Info, "正常日志 alpha");
        view.push_ui(LogLevel::Error, "[失败] 本子 42：404");
        view.flush();

        assert_eq!(view.error_count, 1);
        assert!(view.plain_text().contains("正常日志"));

        view.search_query = "404".to_string();
        let searched = view.plain_text();
        assert!(!searched.contains("正常日志"));
        assert!(searched.contains("404"));

        view.search_query.clear();
        view.set_errors_only(true);
        let filtered = view.plain_text();
        assert!(!filtered.contains("正常日志"));
        assert!(filtered.contains("[失败]"));
    }

    #[test]
    fn empty_and_filtered_log_box_always_fills_full_panel_width() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let palette = Palette::from_appearance(false, SystemAppearance::default());
        let mut view = LogView::new();
        view.set_errors_only(true);

        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };

        let _ = ctx.run(raw_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                view.ui(ui, &palette);
            });
        });

        let box_rect = view.last_box_rect.expect("log box rect recorded");
        assert!(
            box_rect.width() > 720.0,
            "空状态日志内框应撑满面板全宽（期望 > 720，实际 {}）",
            box_rect.width()
        );
        assert!(
            box_rect.height() > 450.0,
            "空状态日志内框应撑满剩余高度（期望 > 450，实际 {}）",
            box_rect.height()
        );
    }
}
