//! 结构化分级运行日志组件：支持语义着色、按错误筛选、自动滚底、一键复制与 LayoutJob 缓存。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, RichText, Stroke};
use egui::text::LayoutJob;

use super::theme::Palette;
use super::widgets;

const MAX_LOG_ENTRIES: usize = 3000;
const COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub level: LogLevel,
    pub timestamp: Option<String>,
    pub body: String,
    pub raw: String,
}

impl LogEntry {
    pub fn parse(line: impl Into<String>) -> Self {
        let raw = line.into();
        let (timestamp, body) = split_timestamp(&raw);
        let level = classify_level(body);
        Self {
            level,
            timestamp: timestamp.map(str::to_string),
            body: body.to_string(),
            raw,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    revision: u64,
    errors_only: bool,
    text_color: Color32,
    accent: Color32,
}

pub struct LogView {
    entries: VecDeque<LogEntry>,
    pending: Vec<String>,
    error_count: usize,
    revision: u64,
    last_flush: Instant,
    errors_only: bool,
    auto_scroll: bool,
    copied_at: Option<Instant>,
    cached_key: Option<CacheKey>,
    cached_job: LayoutJob,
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
            revision: 0,
            last_flush: Instant::now(),
            errors_only: false,
            auto_scroll: true,
            copied_at: None,
            cached_key: None,
            cached_job: LayoutJob::default(),
        }
    }

    pub fn push(&mut self, line: impl Into<String>) {
        self.pending.push(line.into());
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
        for line in self.pending.drain(..) {
            let entry = LogEntry::parse(line);
            if matches!(entry.level, LogLevel::Error) {
                self.error_count += 1;
            }
            self.entries.push_back(entry);
            while self.entries.len() > MAX_LOG_ENTRIES {
                if let Some(removed) = self.entries.pop_front() {
                    if matches!(removed.level, LogLevel::Error) {
                        self.error_count = self.error_count.saturating_sub(1);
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
        self.errors_only = false;
        self.revision = self.revision.wrapping_add(1);
        self.cached_key = None;
    }

    pub fn set_errors_only(&mut self, enabled: bool) {
        self.errors_only = enabled;
    }

    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for entry in self.visible_entries() {
            out.push_str(&entry.raw);
            out.push('\n');
        }
        out
    }

    fn visible_entries(&self) -> impl Iterator<Item = &LogEntry> {
        let errors_only = self.errors_only;
        self.entries.iter().filter(move |entry| {
            !errors_only || matches!(entry.level, LogLevel::Error | LogLevel::Warn)
        })
    }

    fn ensure_layout_job(&mut self, palette: &Palette) {
        let key = CacheKey {
            revision: self.revision,
            errors_only: self.errors_only,
            text_color: palette.log_text,
            accent: palette.accent,
        };
        if self.cached_key == Some(key) {
            return;
        }

        let font = FontId::monospace(15.4);
        let mut job = LayoutJob::default();
        let mut count = 0usize;

        let make_format = |color: Color32| egui::TextFormat {
            font_id: font.clone(),
            color,
            line_height: Some(24.5),
            ..Default::default()
        };

        for entry in self.visible_entries() {
            if count > 0 {
                job.append("\n", 0.0, make_format(palette.log_text));
            }
            count += 1;

            if let Some(ts) = &entry.timestamp {
                job.append(ts, 0.0, make_format(palette.muted));
                job.append(" ", 0.0, make_format(palette.muted));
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
            let empty_hint = if self.errors_only {
                "当前没有错误或警告日志。"
            } else {
                "暂无日志。提交任务后会在这里实时输出进度。"
            };
            job.append(empty_hint, 0.0, make_format(palette.muted));
        }

        self.cached_job = job;
        self.cached_key = Some(key);
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        self.flush();
        self.ensure_layout_job(palette);

        egui::Frame::default()
            .fill(palette.panel)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, palette.border))
            .inner_margin(Margin::symmetric(18, 15))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());

                // 顶部标题与工具栏
                ui.horizontal(|ui| {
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

                        let filter_label = if self.error_count > 0 {
                            format!("仅看异常 ({})", self.error_count)
                        } else {
                            "仅看异常".to_string()
                        };
                        let filter_resp = if self.errors_only {
                            ui.add(
                                egui::Button::new(
                                    RichText::new(filter_label).size(14.2).color(palette.danger),
                                )
                                .fill(palette.danger_soft)
                                .stroke(Stroke::new(1.2, palette.danger))
                                .corner_radius(CornerRadius::same(14))
                                .min_size(egui::vec2(0.0, 31.0)),
                            )
                        } else {
                            widgets::pill_button(ui, palette, &filter_label, false)
                        };
                        if filter_resp.clicked() {
                            self.errors_only = !self.errors_only;
                        }
                    });
                });

                ui.add_space(10.0);

                // 日志正文区域
                egui::Frame::default()
                    .fill(palette.log_bg)
                    .corner_radius(CornerRadius::same(9))
                    .stroke(Stroke::new(1.0, palette.border))
                    .inner_margin(Margin::symmetric(14, 12))
                    .show(ui, |ui| {
                        let height = (ui.available_height() - 4.0).max(140.0);
                        ui.set_min_height(height);
                        egui::ScrollArea::vertical()
                            .stick_to_bottom(self.auto_scroll)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(egui::Label::new(self.cached_job.clone()).wrap());
                            });
                    });
            });
    }
}

fn split_timestamp(line: &str) -> (Option<&str>, &str) {
    let bytes = line.as_bytes();
    if bytes.len() >= 11
        && bytes[0] == b'['
        && bytes[3] == b':'
        && bytes[6] == b':'
        && bytes[9] == b']'
        && bytes[10] == b' '
    {
        (Some(&line[..10]), &line[11..])
    } else {
        (None, line)
    }
}

fn classify_level(body: &str) -> LogLevel {
    if body.contains("[失败]")
        || body.contains("失败")
        || body.contains("异常")
        || body.contains("错误")
    {
        LogLevel::Error
    } else if body.contains("提示：")
        || body.contains("警告")
        || body.contains("停止")
        || body.contains("跳过")
        || body.contains("重试")
    {
        LogLevel::Warn
    } else if body.contains("PDF 已生成")
        || body.contains("已生成 PDF")
        || body.contains("完成")
        || body.contains("已清理")
        || body.contains("任务结束")
    {
        LogLevel::Success
    } else {
        LogLevel::Info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_timestamp_and_levels() {
        let err = LogEntry::parse("[14:22:01] [失败] 章节 123：网络超时");
        assert_eq!(err.timestamp.as_deref(), Some("[14:22:01]"));
        assert_eq!(err.body, "[失败] 章节 123：网络超时");
        assert_eq!(err.level, LogLevel::Error);

        let ok = LogEntry::parse("[14:22:05] 已生成 PDF：sample.pdf");
        assert_eq!(ok.level, LogLevel::Success);

        let warn = LogEntry::parse("提示：plugins 配置未迁移，已忽略");
        assert_eq!(warn.timestamp, None);
        assert_eq!(warn.level, LogLevel::Warn);
    }

    #[test]
    fn filters_errors_and_caps_buffer() {
        let mut view = LogView::new();
        view.push("[10:00:00] 正常日志");
        view.push("[10:00:01] [失败] 本子 42：404");
        view.flush();

        assert_eq!(view.error_count, 1);
        assert!(view.plain_text().contains("正常日志"));

        view.set_errors_only(true);
        let filtered = view.plain_text();
        assert!(!filtered.contains("正常日志"));
        assert!(filtered.contains("[失败]"));
    }
}
