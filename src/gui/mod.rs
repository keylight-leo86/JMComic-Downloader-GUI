//! Windows 11 风格图形界面（egui/eframe）。
//!
//! 模块组织：
//! - `mod.rs`：应用状态、下载编排、快捷键、面板布局与失败重试；
//! - `theme.rs`：浅/深色调色板、系统强调色、字体与矢量图标；
//! - `widgets.rs`：分段控制器、可折叠摘要卡片、预设芯片、指标块；
//! - `log_view.rs`：语义分级着色日志、筛选与一键复制。

mod log_view;
mod theme;
mod widgets;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, CornerRadius, Margin, RichText, Stroke};

use crate::config::{self, ClientKind, ImageFormat, Kind};
use crate::download::{self, JobSpec};
use crate::events::{Failure, LogSink, Progress, ProgressSnapshot, StopFlag, Summary};
use crate::naming;
use crate::option;
use crate::settings::{effective_zoom, normalize_ui_scale, Settings};
use crate::updater::{self, CheckOutcome, ReleaseInfo, UpdateError, UpdateProgress};
use crate::win_theme::{self, SystemAppearance, ThemeMode};

use log_view::LogView;
use theme::{app_icon, apply_visuals, draw_brand_badge, effective_dark, install_fonts, Palette};

const PROXY_SYSTEM_LABEL: &str = "跟随系统";
const PROXY_NONE_LABEL: &str = "不使用代理";
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const THEME_POLL_INTERVAL: Duration = Duration::from_secs(3);
const UP_TO_DATE_BADGE_DURATION: Duration = Duration::from_secs(4);

/// 并发预设档位（本子 / 章节 / 图片）。
const CONCURRENCY_PRESETS: &[(&str, usize, usize, usize)] =
    &[("稳健", 2, 4, 16), ("均衡", 4, 8, 32), ("极速", 8, 16, 64)];

pub fn launch() -> Result<(), String> {
    let title = format!("{} {}", config::APP_NAME, config::APP_VERSION);
    let appearance = win_theme::detect();
    let icon = app_icon(appearance);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 940.0])
            .with_min_inner_size([1120.0, 780.0])
            .with_title(title.clone())
            .with_app_id("JMComic.Downloader.GUI")
            .with_icon(icon),
        ..Default::default()
    };

    eframe::run_native(&title, options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
        .map_err(|e| e.to_string())
}

enum UiEvent {
    Log(String),
    Finished(Summary, Duration),
}

enum UpdateEvent {
    Checked {
        manual: bool,
        result: Result<CheckOutcome, UpdateError>,
    },
    ApplyFinished(Result<PathBuf, UpdateError>),
}

enum UpdateDialog {
    None,
    Available(ReleaseInfo),
    Error(UpdateError),
}

struct ThemeWatcher {
    rx: Receiver<SystemAppearance>,
    alive: Arc<AtomicBool>,
}

impl ThemeWatcher {
    fn spawn(initial: SystemAppearance) -> Self {
        let (tx, rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_bg = alive.clone();

        std::thread::spawn(move || {
            let mut last = initial;
            while alive_bg.load(Ordering::Relaxed) {
                std::thread::sleep(THEME_POLL_INTERVAL);
                if !alive_bg.load(Ordering::Relaxed) {
                    break;
                }
                let current = win_theme::detect();
                if current != last {
                    last = current;
                    if tx.send(current).is_err() {
                        break;
                    }
                }
            }
        });

        Self { rx, alive }
    }

    fn poll(&self) -> Option<SystemAppearance> {
        let mut latest = None;
        while let Ok(value) = self.rx.try_recv() {
            latest = Some(value);
        }
        latest
    }
}

impl Drop for ThemeWatcher {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
}

pub struct App {
    settings: Settings,
    mode: Kind,
    ids_text: String,
    output: String,
    client: ClientKind,
    format: ImageFormat,
    image_threads: usize,
    photo_threads: usize,
    album_threads: usize,
    proxy: String,
    option_path: String,

    /// 折叠卡片状态：低频网络与高级配置默认折叠，保持首屏清爽。
    settings_expanded: bool,
    network_expanded: bool,

    log_view: LogView,
    status: String,
    notice: String,
    busy: bool,
    stop: StopFlag,
    progress: Arc<Progress>,
    receiver: Option<Receiver<UiEvent>>,
    worker: Option<std::thread::JoinHandle<()>>,
    started_at: Option<Instant>,
    finished_elapsed: Option<Duration>,
    summary: Option<Summary>,
    last_progress: ProgressSnapshot,

    theme_mode: ThemeMode,
    appearance: SystemAppearance,
    applied_visual: Option<(bool, Option<(u8, u8, u8)>)>,
    palette: Palette,
    theme_watcher: ThemeWatcher,
    /// 界面缩放（字号比例），1.0 = 100%
    ui_scale: f32,

    /// 软件版本检查与后台更新状态
    auto_check_update: bool,
    update_checking: bool,
    available_update: Option<ReleaseInfo>,
    up_to_date_at: Option<Instant>,
    update_applying: bool,
    update_progress: Arc<UpdateProgress>,
    update_tx: mpsc::Sender<UpdateEvent>,
    update_rx: Receiver<UpdateEvent>,
    update_dialog: UpdateDialog,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        updater::cleanup_old_binary();

        let settings = Settings::load();
        let appearance = win_theme::detect();
        let theme_mode = ThemeMode::from_key(&settings.theme);
        let ui_scale = normalize_ui_scale(settings.ui_scale);
        let dark = effective_dark(theme_mode, appearance);
        let palette = Palette::from_appearance(dark, appearance);

        install_fonts(&cc.egui_ctx);
        apply_visuals(&cc.egui_ctx, &palette, dark);
        cc.egui_ctx.set_zoom_factor(effective_zoom(ui_scale));

        let proxy = match settings.proxy.trim() {
            "system" | "" => PROXY_SYSTEM_LABEL.to_string(),
            "none" => PROXY_NONE_LABEL.to_string(),
            other => other.to_string(),
        };

        let has_custom_network = proxy != PROXY_SYSTEM_LABEL || !settings.option.trim().is_empty();
        let auto_check_update = settings.auto_check_update;
        let (update_tx, update_rx) = mpsc::channel();

        let mut app = Self {
            mode: if settings.mode == "photo" {
                Kind::Photo
            } else {
                Kind::Album
            },
            ids_text: String::new(),
            output: settings.initial_output_directory().display().to_string(),
            client: settings.client_kind(),
            format: settings.image_format(),
            image_threads: settings.image_threads,
            photo_threads: settings.photo_threads,
            album_threads: settings.album_threads,
            proxy,
            option_path: settings.option.clone(),

            settings_expanded: true,
            network_expanded: has_custom_network,

            log_view: LogView::new(),
            status: "就绪".to_string(),
            notice: String::new(),
            busy: false,
            stop: StopFlag::new(),
            progress: Progress::new(),
            receiver: None,
            worker: None,
            started_at: None,
            finished_elapsed: None,
            summary: None,
            last_progress: ProgressSnapshot::default(),

            theme_mode,
            appearance,
            // 留空确保首帧 update() 必然锁定应用完整样式，杜绝首帧与切换主题后观感不一致
            applied_visual: None,
            palette,
            theme_watcher: ThemeWatcher::spawn(appearance),
            ui_scale,

            auto_check_update,
            update_checking: false,
            available_update: None,
            up_to_date_at: None,
            update_applying: false,
            update_progress: UpdateProgress::new(),
            update_tx,
            update_rx,
            update_dialog: UpdateDialog::None,
            settings,
        };
        app.log_view
            .push("等待任务。粘贴车号或链接后点击“开始下载”（也可按 Ctrl+Enter）。");
        app.log_view.flush();

        // 启动时静默检查新版本（无网 / 超时 / 无需更新均不打扰）
        if app.auto_check_update {
            app.trigger_update_check(&cc.egui_ctx, false);
        }

        app
    }

    fn proxy_arg(&self) -> String {
        match self.proxy.trim() {
            PROXY_SYSTEM_LABEL | "system" | "" => config::PROXY_SYSTEM.to_string(),
            PROXY_NONE_LABEL | "none" => config::PROXY_NONE.to_string(),
            other => other.to_string(),
        }
    }

    fn save_settings(&mut self) {
        let mut settings = self.settings.clone();
        settings.mode = match self.mode {
            Kind::Album => "album".to_string(),
            Kind::Photo => "photo".to_string(),
        };
        settings.client = self.client.key().to_string();
        settings.format = self.format.key().to_string();
        settings.image_threads = self.image_threads;
        settings.photo_threads = self.photo_threads;
        settings.album_threads = self.album_threads;
        settings.proxy = self.proxy_arg();
        settings.option = self.option_path.trim().to_string();
        settings.theme = self.theme_mode.key().to_string();
        settings.ui_scale = self.ui_scale;
        settings.auto_check_update = self.auto_check_update;
        settings.apply_output(&self.output);
        let _ = settings.save();
        self.settings = settings;
    }

    fn start(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        self.notice.clear();

        let ids = match naming::parse_ids(&self.ids_text) {
            Ok(ids) => ids,
            Err(err) => {
                self.notice = err.to_string();
                return;
            }
        };

        let output = self.output.trim().to_string();
        if output.is_empty() {
            self.notice = "请选择下载保存位置".to_string();
            return;
        }

        let option_path = self.option_path.trim().to_string();
        if !option_path.is_empty() && !Path::new(&option_path).is_file() {
            self.notice = "高级 YAML 配置文件不存在".to_string();
            return;
        }

        let mut spec = JobSpec {
            kind: self.mode,
            ids: ids.clone(),
            output_dir: PathBuf::from(&output),
            client: self.client,
            image_format: self.format,
            image_concurrency: self.image_threads,
            photo_concurrency: self.photo_threads,
            album_concurrency: self.album_threads,
            proxy: self.proxy_arg(),
            retry: config::DEFAULT_RETRY_TIMES,
            decode_images: true,
            download_cache: true,
            domains: None,
            image_domains: None,
        };

        let mut prelude_logs = Vec::new();
        if !option_path.is_empty() {
            match option::load(Path::new(&option_path)) {
                Ok((overrides, notes)) => {
                    prelude_logs.push(format!("已载入高级配置：{option_path}"));
                    for note in notes {
                        prelude_logs.push(format!("提示：{note}"));
                    }
                    overrides.apply_to(&mut spec);
                }
                Err(err) => {
                    self.notice = format!("读取高级配置失败：{err}");
                    return;
                }
            }
        }

        spec.image_concurrency = spec.image_concurrency.clamp(1, config::MAX_IMAGE_THREADS);
        spec.photo_concurrency = spec.photo_concurrency.clamp(1, config::MAX_PHOTO_THREADS);
        spec.album_concurrency = spec.album_concurrency.clamp(1, config::MAX_ALBUM_THREADS);

        self.save_settings();
        self.log_view.clear();
        self.summary = None;
        self.finished_elapsed = None;
        self.last_progress = ProgressSnapshot::default();
        for line in prelude_logs {
            self.log_view.push(line);
        }
        self.log_view.push(format!(
            "已提交 {} 项{}任务。",
            ids.len(),
            spec.kind.label()
        ));
        self.log_view.push(format!(
            "并发配置：本子 {} / 章节 {} / 图片 {}",
            spec.album_concurrency, spec.photo_concurrency, spec.image_concurrency
        ));
        self.log_view.flush();

        let (tx, rx) = mpsc::channel::<UiEvent>();
        self.receiver = Some(rx);
        self.progress = Progress::new();
        self.stop = StopFlag::new();
        self.busy = true;
        self.started_at = Some(Instant::now());
        self.status = "正在下载".to_string();

        let tx_log = tx.clone();
        let ctx_log = ctx.clone();
        let sink: LogSink = Arc::new(move |line: String| {
            let _ = tx_log.send(UiEvent::Log(line));
            ctx_log.request_repaint();
        });

        let stop = self.stop.clone();
        let progress = self.progress.clone();
        let tx_done = tx;
        let ctx_done = ctx.clone();

        self.worker = Some(std::thread::spawn(move || {
            let started = Instant::now();
            let summary = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(download::run(spec, sink, stop, progress)),
                Err(err) => Summary {
                    failures: vec![Failure {
                        scope: "异步运行时".to_string(),
                        error: err.to_string(),
                    }],
                    ..Default::default()
                },
            };
            let _ = tx_done.send(UiEvent::Finished(summary, started.elapsed()));
            ctx_done.request_repaint();
        }));
    }

    fn poll_events(&mut self) {
        let Some(receiver) = self.receiver.take() else {
            return;
        };

        let mut finished: Option<(Summary, Duration)> = None;
        let mut disconnected = false;

        loop {
            match receiver.try_recv() {
                Ok(UiEvent::Log(line)) => self.log_view.push(line),
                Ok(UiEvent::Finished(summary, elapsed)) => {
                    finished = Some((summary, elapsed));
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }

        if finished.is_none() && !disconnected {
            self.receiver = Some(receiver);
        }

        if let Some((summary, elapsed)) = finished {
            self.busy = false;
            self.receiver = None;
            self.worker = None;
            self.finished_elapsed = Some(elapsed);
            self.summary = Some(summary.clone());
            self.last_progress = self.progress.snapshot();
            self.status = if summary.stopped {
                "任务已停止".to_string()
            } else if !summary.has_failures() {
                format!(
                    "完成 · {} 个 PDF · {:.1}s",
                    summary.pdfs,
                    elapsed.as_secs_f64()
                )
            } else {
                format!("存在 {} 项失败", summary.failures.len())
            };
            self.log_view.push(format!(
                "任务结束：本子 {}，章节 {}，图片 {}，PDF {}，失败 {}。",
                summary.albums,
                summary.photos,
                summary.images,
                summary.pdfs,
                summary.failures.len()
            ));
            self.log_view.flush();
        } else if disconnected && self.busy {
            self.busy = false;
            self.receiver = None;
            self.status = "下载线程异常结束".to_string();
            self.log_view.push("[失败] 下载线程异常结束，请查看日志。");
            self.log_view.flush();
        }
    }

    fn resolved_output_dir(&self) -> PathBuf {
        let base = self.output.trim();
        if base.is_empty() {
            crate::settings::default_download_directory()
        } else {
            PathBuf::from(base)
        }
    }

    fn open_output_dir(&self) {
        let path = self.resolved_output_dir();
        let _ = std::fs::create_dir_all(&path);
        let _ = std::process::Command::new("explorer").arg(&path).spawn();
    }

    fn open_pdf_dir(&self) {
        let path = self.resolved_output_dir().join("PDF");
        let _ = std::fs::create_dir_all(&path);
        let _ = std::process::Command::new("explorer").arg(&path).spawn();
    }

    fn open_settings_dir(&self) {
        let path = crate::settings::settings_path();
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(crate::settings::app_directory);
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer").arg(&dir).spawn();
    }

    /// 接收后台线程检测到的系统深浅色或强调色变化，不阻塞 UI 线程。
    fn sync_theme(&mut self, ctx: &egui::Context) {
        if let Some(updated) = self.theme_watcher.poll() {
            self.appearance = updated;
        }

        let dark = effective_dark(self.theme_mode, self.appearance);
        let target = (dark, self.appearance.accent);
        if self.applied_visual == Some(target) {
            return;
        }
        self.applied_visual = Some(target);
        self.palette = Palette::from_appearance(dark, self.appearance);
        apply_visuals(ctx, &self.palette, dark);
    }

    fn set_ui_scale(&mut self, ctx: &egui::Context, scale: f32) {
        let scale = normalize_ui_scale(scale);
        if (scale - self.ui_scale).abs() < 0.001 {
            return;
        }
        self.ui_scale = scale;
        ctx.set_zoom_factor(effective_zoom(scale));
        self.save_settings();
    }

    fn refill_failed_targets(&mut self) {
        let Some(summary) = &self.summary else {
            return;
        };
        let Some((target_kind, ids)) = extract_retry_targets(&summary.failures) else {
            self.notice = "未能从失败记录中提取车号，请点击“仅看异常”核对具体报错。".to_string();
            self.log_view.set_errors_only(true);
            return;
        };
        self.mode = target_kind;
        self.ids_text = ids.join("\n");
        self.notice.clear();
        self.log_view.push(format!(
            "提示：已回填 {} 个失败{}车号（已自动切换为“{}”模式），可直接重新开始。",
            ids.len(),
            target_kind.label(),
            target_kind.label()
        ));
        self.log_view.flush();
    }

    fn trigger_update_check(&mut self, ctx: &egui::Context, manual: bool) {
        if self.update_checking || self.update_applying {
            return;
        }
        self.update_checking = true;
        if manual {
            self.up_to_date_at = None;
        }

        let proxy = self.proxy_arg();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let result = updater::check_latest(&proxy);
            let _ = tx.send(UpdateEvent::Checked { manual, result });
            ctx.request_repaint();
        });
    }

    fn start_background_update(&mut self, ctx: &egui::Context, release: ReleaseInfo) {
        if self.update_applying || self.busy {
            return;
        }
        self.update_applying = true;
        self.update_progress = UpdateProgress::new();
        self.update_progress.set_stage("正在连接 GitHub…");

        let proxy = self.proxy_arg();
        let progress = self.update_progress.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let result = updater::download_and_apply(&release, &proxy, &progress);
            let _ = tx.send(UpdateEvent::ApplyFinished(result));
            ctx.request_repaint();
        });
    }

    fn poll_update_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.update_rx.try_recv() {
            match event {
                UpdateEvent::Checked { manual, result } => {
                    self.update_checking = false;
                    match result {
                        Ok(CheckOutcome::Available(info)) => {
                            self.up_to_date_at = None;
                            self.available_update = Some(info.clone());
                            if manual {
                                self.update_dialog = UpdateDialog::Available(info);
                            }
                        }
                        Ok(CheckOutcome::UpToDate { .. }) => {
                            self.available_update = None;
                            if manual {
                                self.up_to_date_at = Some(Instant::now());
                            }
                        }
                        Err(err) => {
                            // 启动静默检查遇到无网/超时/限流完全静默，不弹窗不打扰；
                            // 仅手动检查时弹出无声友好提示 + 一键打开浏览器 Release 兜底。
                            if manual {
                                self.update_dialog = UpdateDialog::Error(err);
                            }
                        }
                    }
                }
                UpdateEvent::ApplyFinished(result) => {
                    self.update_applying = false;
                    match result {
                        Ok(_) => {
                            self.save_settings();
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Err(err) => {
                            self.update_dialog = UpdateDialog::Error(err);
                        }
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    /// 用当前主题画布色作为 OpenGL 清屏背景色，彻底避免面板间隙或窗口缩放时透出纯黑条纹。
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.palette.bg.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.sync_theme(ctx);
        self.poll_events();
        self.poll_update_events(ctx);

        if self.busy || self.update_applying {
            ctx.request_repaint_after(Duration::from_millis(120));
        } else if self
            .up_to_date_at
            .map(|t| t.elapsed() < UP_TO_DATE_BADGE_DURATION)
            .unwrap_or(false)
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.log_view.flush_if_due(LOG_FLUSH_INTERVAL);

        if ctx.input(|input| input.viewport().close_requested()) {
            if self.busy {
                self.stop.stop();
            }
            self.save_settings();
        }

        if ctx.input(|input| input.modifiers.ctrl && input.key_pressed(egui::Key::Enter)) {
            self.start(ctx);
        }

        if ctx.input(|input| input.modifiers.ctrl) {
            let (zoom_in, zoom_out, reset) = ctx.input(|input| {
                (
                    input.key_pressed(egui::Key::Plus) || input.key_pressed(egui::Key::Equals),
                    input.key_pressed(egui::Key::Minus),
                    input.key_pressed(egui::Key::Num0),
                )
            });
            if zoom_in {
                self.set_ui_scale(ctx, self.ui_scale + 0.05);
            }
            if zoom_out {
                self.set_ui_scale(ctx, self.ui_scale - 0.05);
            }
            if reset {
                self.set_ui_scale(ctx, 1.0);
            }
        }

        self.header(ctx);
        self.footer(ctx);
        self.sidebar(ctx);
        self.workspace_panel(ctx);
        self.update_modal(ctx);
    }
}

impl App {
    fn header(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        let mut theme_changed = false;
        let mut scale_changed: Option<f32> = None;

        egui::TopBottomPanel::top("titlebar")
            .show_separator_line(false)
            .frame(
                egui::Frame::default()
                    .fill(palette.panel)
                    .inner_margin(Margin::symmetric(24, 15)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    draw_brand_badge(ui, &palette, 44.0);
                    ui.add_space(7.0);

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.5;
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("JMComic Downloader")
                                    .size(23.5)
                                    .strong()
                                    .color(palette.text),
                            );
                            widgets::version_chip(ui, &palette, config::APP_VERSION);
                            self.header_update_button(ui, ctx, &palette);
                        });
                        ui.label(
                            RichText::new("批量下载 · 近乎无损 PDF · 安全清理 · 实时日志")
                                .size(14.2)
                                .color(palette.muted),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 界面缩放
                        let mut scale = self.ui_scale;
                        let combo = egui::ComboBox::from_id_salt("ui_scale")
                            .selected_text(format!("{:.0}%", scale * 100.0))
                            .width(88.0)
                            .show_ui(ui, |ui| {
                                for value in [1.0f32, 1.1, 1.25, 1.5] {
                                    ui.selectable_value(
                                        &mut scale,
                                        value,
                                        format!("{:.0}%", value * 100.0),
                                    );
                                }
                            });
                        combo
                            .response
                            .on_hover_text("快捷键：Ctrl+= 放大 / Ctrl+- 缩小 / Ctrl+0 复位");
                        if (scale - self.ui_scale).abs() > 0.001 {
                            scale_changed = Some(scale);
                        }
                        ui.label(RichText::new("缩放").size(14.8).color(palette.muted));

                        ui.add_space(12.0);

                        // 三段式主题切换器（顺序：自动 / 浅色 / 深色）
                        let theme_options = [
                            (ThemeMode::Auto, "自动"),
                            (ThemeMode::Light, "浅色"),
                            (ThemeMode::Dark, "深色"),
                        ];
                        if widgets::segmented_control(
                            ui,
                            &palette,
                            &mut self.theme_mode,
                            &theme_options,
                            31.0,
                        ) {
                            theme_changed = true;
                        }
                    });
                });

                let rect = ui.max_rect();
                ui.painter().hline(
                    rect.x_range(),
                    rect.bottom() + 15.0,
                    Stroke::new(1.0, palette.border),
                );
            });

        if theme_changed {
            self.applied_visual = None;
            self.save_settings();
        }
        if let Some(scale) = scale_changed {
            self.set_ui_scale(ctx, scale);
        }
    }

    fn footer(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        let failed = self
            .summary
            .as_ref()
            .map(Summary::has_failures)
            .unwrap_or(false);
        let stopped = self.summary.as_ref().map(|s| s.stopped).unwrap_or(false);

        egui::TopBottomPanel::bottom("footer")
            .show_separator_line(false)
            .frame(
                egui::Frame::default()
                    .fill(palette.panel)
                    .inner_margin(Margin::symmetric(24, 14)),
            )
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.painter().hline(
                    rect.x_range(),
                    rect.top() - 14.0,
                    Stroke::new(1.0, palette.border),
                );

                let narrow = ui.available_width() < 860.0;
                ui.horizontal(|ui| {
                    widgets::status_chip(ui, &palette, &self.status, self.busy, failed, stopped);

                    if !narrow {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("Ctrl+Enter 开始下载")
                                .size(14.2)
                                .color(palette.muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            self.footer_actions(ui, &palette);
                        });
                    }
                });

                if narrow {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            self.footer_actions(ui, &palette);
                        });
                    });
                }
            });
    }

    fn footer_actions(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let start_enabled = !self.busy;
        let start = ui.add_enabled(
            start_enabled,
            egui::Button::new(
                RichText::new("开始下载")
                    .size(16.0)
                    .color(palette.on_accent)
                    .strong(),
            )
            .fill(if start_enabled {
                palette.accent
            } else {
                palette.border
            })
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(9))
            .min_size(egui::vec2(146.0, 42.0)),
        );
        if start.clicked() {
            let ctx = ui.ctx().clone();
            self.start(&ctx);
        }

        let stop = ui.add_enabled(
            self.busy,
            egui::Button::new(RichText::new("停止").size(15.4).color(palette.danger))
                .corner_radius(CornerRadius::same(9))
                .min_size(egui::vec2(90.0, 42.0)),
        );
        if stop.clicked() {
            self.stop.stop();
            self.status = "正在停止…".to_string();
            self.log_view
                .push("提示：已请求停止，等待当前图片收尾后退出。");
            self.log_view.flush();
        }

        if ui
            .add(
                egui::Button::new(RichText::new("打开 PDF 目录").size(15.4))
                    .corner_radius(CornerRadius::same(9))
                    .min_size(egui::vec2(150.0, 42.0)),
            )
            .clicked()
        {
            self.open_pdf_dir();
        }
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        egui::SidePanel::left("sidebar")
            .exact_width(sidebar_width(ctx))
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::default()
                    .fill(palette.bg)
                    .inner_margin(Margin {
                        left: 18,
                        right: 10,
                        top: 16,
                        bottom: 14,
                    }),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_max_width(ui.available_width());

                        self.task_card(ui, &palette);
                        self.output_card(ui, &palette);
                        self.settings_card(ui, &palette);
                        self.network_card(ui, &palette);

                        if !self.notice.is_empty() {
                            egui::Frame::default()
                                .fill(palette.danger_soft)
                                .corner_radius(CornerRadius::same(9))
                                .stroke(Stroke::new(1.0, palette.danger))
                                .inner_margin(Margin::symmetric(12, 10))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        RichText::new(&self.notice)
                                            .size(13.5)
                                            .color(palette.danger),
                                    );
                                });
                            ui.add_space(6.0);
                        }
                    });
            });
    }

    /// 卡片 1：下载类型 + 车号批量输入 + 实时解析反馈。
    fn task_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        widgets::card(ui, palette, |ui| {
            ui.horizontal(|ui| {
                widgets::section_title(ui, palette, "下载任务");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let modes = [(Kind::Album, "本子"), (Kind::Photo, "章节")];
                    widgets::segmented_control(ui, palette, &mut self.mode, &modes, 30.0);
                });
            });

            ui.add_space(7.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(match self.mode {
                        Kind::Album => "整本下载（包含该本全部章节）",
                        Kind::Photo => "单章下载（仅下载输入的章节 ID）",
                    })
                    .size(14.2)
                    .color(palette.muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !self.ids_text.trim().is_empty() {
                        if widgets::subtle_button(ui, palette, "清空").clicked() {
                            self.ids_text.clear();
                            self.notice.clear();
                        }
                        if widgets::subtle_button(ui, palette, "整理")
                            .on_hover_text("从链接与混合文本中提取纯车号并去重")
                            .clicked()
                        {
                            if let Ok(ids) = naming::parse_ids(&self.ids_text) {
                                self.ids_text = ids.join("\n");
                                self.notice.clear();
                            }
                        }
                    }
                });
            });

            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::multiline(&mut self.ids_text)
                    .desired_rows(4)
                    .margin(Margin::symmetric(10, 9))
                    .desired_width(ui.available_width())
                    .hint_text(
                        "粘贴车号或链接（支持空格、逗号、分号、换行分隔）\n例如：1455254  JM1455255\nhttps://devapp.18comic.cc/comic/detail?id=1455254",
                    )
                    .font(egui::TextStyle::Monospace),
            );

            ui.add_space(8.0);
            if self.ids_text.trim().is_empty() {
                ui.label(
                    RichText::new("可配合浏览器扩展一键复制标签页车号后直接粘贴")
                        .size(13.8)
                        .color(palette.muted),
                );
            } else {
                match naming::parse_ids_with_stats(&self.ids_text) {
                    Ok((ids, duplicates)) => {
                        ui.horizontal_wrapped(|ui| {
                            widgets::tone_badge(
                                ui,
                                &format!("已识别 {} 个车号", ids.len()),
                                palette.success_soft,
                                palette.success,
                                None,
                            );
                            if duplicates > 0 {
                                widgets::tone_badge(
                                    ui,
                                    &format!("自动去重 {} 项", duplicates),
                                    palette.panel_soft,
                                    palette.muted,
                                    Some(palette.border),
                                );
                            }
                        });
                    }
                    Err(err) => {
                        ui.label(
                            RichText::new(err.to_string())
                                .size(13.0)
                                .color(palette.danger),
                        );
                    }
                }
            }
        });
    }

    /// 卡片 2：保存位置。
    fn output_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        widgets::card(ui, palette, |ui| {
            ui.horizontal(|ui| {
                widgets::section_title(ui, palette, "保存位置");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::subtle_button(ui, palette, "打开目录").clicked() {
                        self.open_output_dir();
                    }
                });
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let row_width = ui.available_width();
                ui.add(
                    egui::TextEdit::singleline(&mut self.output)
                        .margin(Margin::symmetric(11, 8))
                        .desired_width((row_width - 104.0).max(120.0))
                        .hint_text("选择下载目录"),
                );
                if ui
                    .add(
                        egui::Button::new(RichText::new("浏览…").size(14.8))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(egui::vec2(84.0, 35.0)),
                    )
                    .clicked()
                {
                    let dialog = rfd::FileDialog::new()
                        .set_title("选择下载目录")
                        .set_directory(initial_dir(&self.output));
                    if let Some(dir) = dialog.pick_folder() {
                        self.output = dir.display().to_string();
                    }
                }
            });
            ui.add_space(7.0);
            ui.label(
                RichText::new("PDF 输出到保存目录下的 PDF 文件夹，校验后自动清理中间图")
                    .size(13.8)
                    .color(palette.muted),
            );
        });
    }

    /// 卡片 3：下载与并发设置（可折叠，折叠时展示参数摘要）。
    fn settings_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let summary = format!(
            "{} · {} · {}/{}/{}",
            match self.client {
                ClientKind::Api => "API",
                ClientKind::Html => "HTML",
            },
            match self.format {
                ImageFormat::Original => "原格式",
                ImageFormat::Jpg => "JPG",
                ImageFormat::Png => "PNG",
                ImageFormat::Webp => "WebP",
            },
            self.album_threads,
            self.photo_threads,
            self.image_threads
        );

        let mut expanded = self.settings_expanded;
        widgets::collapsible_card(
            ui,
            palette,
            "下载与并发",
            &summary,
            &mut expanded,
            |ui| {
                let column = ((ui.available_width() - 18.0) / 2.0).max(132.0);

                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        widgets::field_label(ui, palette, "客户端");
                        widgets::field_label(ui, palette, "图片格式");
                        ui.end_row();

                        egui::ComboBox::from_id_salt("client")
                            .selected_text(self.client.label())
                            .width(column)
                            .show_ui(ui, |ui| {
                                for kind in [ClientKind::Api, ClientKind::Html] {
                                    ui.selectable_value(&mut self.client, kind, kind.label());
                                }
                            });
                        egui::ComboBox::from_id_salt("format")
                            .selected_text(self.format.label())
                            .width(column)
                            .show_ui(ui, |ui| {
                                for format in [
                                    ImageFormat::Original,
                                    ImageFormat::Jpg,
                                    ImageFormat::Png,
                                    ImageFormat::Webp,
                                ] {
                                    ui.selectable_value(&mut self.format, format, format.label());
                                }
                            });
                        ui.end_row();
                    });

                ui.add_space(12.0);
                widgets::field_label(ui, palette, "并发预设");
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    for &(name, albums, photos, images) in CONCURRENCY_PRESETS {
                        let active = self.album_threads == albums
                            && self.photo_threads == photos
                            && self.image_threads == images;
                        let label = format!("{name} {albums}/{photos}/{images}");
                        if widgets::pill_button(ui, palette, &label, active).clicked() {
                            self.album_threads = albums;
                            self.photo_threads = photos;
                            self.image_threads = images;
                        }
                    }
                });

                ui.add_space(12.0);
                egui::Grid::new("concurrency_grid")
                    .num_columns(3)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        widgets::field_label(ui, palette, "本子并发");
                        widgets::field_label(ui, palette, "章节并发");
                        widgets::field_label(ui, palette, "图片并发");
                        ui.end_row();

                        widgets::concurrency_input(
                            ui,
                            &mut self.album_threads,
                            config::MAX_ALBUM_THREADS,
                        );
                        widgets::concurrency_input(
                            ui,
                            &mut self.photo_threads,
                            config::MAX_PHOTO_THREADS,
                        );
                        widgets::concurrency_input(
                            ui,
                            &mut self.image_threads,
                            config::MAX_IMAGE_THREADS,
                        );
                        ui.end_row();
                    });
            },
        );
        self.settings_expanded = expanded;
    }

    /// 卡片 4：网络代理与高级 YAML（默认折叠，保持左侧首屏整洁）。
    fn network_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let proxy_brief = match self.proxy.trim() {
            "" | PROXY_SYSTEM_LABEL | "system" => "跟随系统".to_string(),
            PROXY_NONE_LABEL | "none" => "直连".to_string(),
            other => other.to_string(),
        };
        let summary = if self.option_path.trim().is_empty() {
            proxy_brief
        } else {
            format!("{proxy_brief} · YAML")
        };

        let mut expanded = self.network_expanded;
        widgets::collapsible_card(
            ui,
            palette,
            "网络与高级配置",
            &summary,
            &mut expanded,
            |ui| {
                widgets::field_label(ui, palette, "网络代理");
                ui.add_space(5.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.proxy)
                        .margin(Margin::symmetric(10, 7))
                        .desired_width(ui.available_width())
                        .hint_text("跟随系统 / 不使用代理 / 127.0.0.1:7890"),
                );
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    for preset in [
                        PROXY_SYSTEM_LABEL,
                        PROXY_NONE_LABEL,
                        "127.0.0.1:7890",
                        "127.0.0.1:10809",
                    ] {
                        let active = self.proxy.trim() == preset;
                        if widgets::pill_button(ui, palette, preset, active).clicked() {
                            self.proxy = preset.to_string();
                        }
                    }
                });

                ui.add_space(12.0);
                widgets::field_label(ui, palette, "高级 YAML 配置（可选）");
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    let row_width = ui.available_width();
                    ui.add(
                        egui::TextEdit::singleline(&mut self.option_path)
                            .margin(Margin::symmetric(10, 7))
                            .desired_width((row_width - 166.0).max(96.0))
                            .hint_text("留空表示不使用"),
                    );
                    if ui
                        .add(
                            egui::Button::new(RichText::new("选择…").size(13.5))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(egui::vec2(72.0, 32.0)),
                        )
                        .clicked()
                    {
                        let dialog = rfd::FileDialog::new()
                            .set_title("选择 JMComic 配置文件")
                            .add_filter("YAML 配置", &["yml", "yaml"])
                            .set_directory(crate::settings::app_directory());
                        if let Some(file) = dialog.pick_file() {
                            self.option_path = file.display().to_string();
                        }
                    }
                    if ui
                        .add(
                            egui::Button::new(RichText::new("清除").size(13.5))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(egui::vec2(64.0, 32.0)),
                        )
                        .clicked()
                    {
                        self.option_path.clear();
                    }
                });

                ui.add_space(12.0);
                if ui
                    .checkbox(&mut self.auto_check_update, "启动时自动静默检查更新")
                    .changed()
                {
                    self.save_settings();
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("设置保存在 AppData 本地目录")
                            .size(12.5)
                            .color(palette.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::subtle_button(ui, palette, "打开配置目录").clicked() {
                            self.open_settings_dir();
                        }
                    });
                });
            },
        );
        self.network_expanded = expanded;
    }

    /// 右侧主工作区：顶部实时任务概览卡 + 主体分级日志卡。
    fn workspace_panel(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::default()
                    .fill(palette.bg)
                    .inner_margin(Margin {
                        left: 6,
                        right: 18,
                        top: 16,
                        bottom: 14,
                    }),
            )
            .show(ctx, |ui| {
                self.overview_card(ui, &palette);
                self.log_view.ui(ui, &palette);
            });
    }

    fn overview_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let snapshot = if self.busy {
            self.progress.snapshot()
        } else {
            self.last_progress
        };
        let elapsed = if self.busy {
            self.started_at
                .map(|start| start.elapsed())
                .unwrap_or_default()
        } else {
            self.finished_elapsed.unwrap_or_default()
        };
        let fraction = progress_fraction(snapshot, self.busy, self.summary.as_ref());

        let mut retry_clicked = false;
        let mut show_errors_clicked = false;

        widgets::card(ui, palette, |ui| {
            // 第一行：4 个等宽 KPI 指标块
            ui.columns(4, |columns| {
                let albums_val = if snapshot.albums_total > 0 {
                    format!("{} / {}", snapshot.albums_done, snapshot.albums_total)
                } else {
                    "—".to_string()
                };
                let photos_val = if snapshot.photos_total > 0 {
                    format!("{} / {}", snapshot.photos_done, snapshot.photos_total)
                } else {
                    "—".to_string()
                };
                let images_val = if snapshot.images_total > 0 {
                    format!("{} / {}", snapshot.images_done, snapshot.images_total)
                } else {
                    "—".to_string()
                };
                let pdf_val = if snapshot.pdfs_done > 0 {
                    format!("{}", snapshot.pdfs_done)
                } else if self.summary.is_some() {
                    "0".to_string()
                } else {
                    "—".to_string()
                };

                widgets::metric_tile(&mut columns[0], palette, "本子", &albums_val, None);
                widgets::metric_tile(&mut columns[1], palette, "章节", &photos_val, None);
                widgets::metric_tile(&mut columns[2], palette, "图片", &images_val, None);
                widgets::metric_tile(
                    &mut columns[3],
                    palette,
                    "已生成 PDF",
                    &pdf_val,
                    if snapshot.pdfs_done > 0 {
                        Some(palette.success)
                    } else {
                        None
                    },
                );
            });

            ui.add_space(13.0);

            // 第二行：自定义圆角进度条 + 百分比 / 速度 / 耗时
            ui.horizontal(|ui| {
                let metric_text = if self.busy {
                    let speed = if elapsed.as_secs_f64() > 0.2 {
                        snapshot.bytes as f64 / elapsed.as_secs_f64() / (1024.0 * 1024.0)
                    } else {
                        0.0
                    };
                    format!(
                        "{:.0}% · {:.1} MB/s · {}",
                        fraction * 100.0,
                        speed,
                        format_duration(elapsed)
                    )
                } else if self.summary.is_some() {
                    format!(
                        "{:.0}% · 用时 {}",
                        fraction * 100.0,
                        format_duration(elapsed)
                    )
                } else {
                    "等待开始".to_string()
                };

                let reserve = if self.busy { 220.0 } else { 150.0 };
                let bar_width = (ui.available_width() - reserve).max(160.0);
                widgets::progress_bar(
                    ui,
                    palette,
                    bar_width,
                    10.0,
                    fraction,
                    self.busy && fraction <= 0.0,
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(metric_text).size(14.8).color(palette.muted));
                });
            });

            // 失败快捷处理条（仅在任务结束且有失败项时显示）
            if !self.busy {
                if let Some(summary) = &self.summary {
                    if summary.has_failures() {
                        ui.add_space(12.0);
                        egui::Frame::default()
                            .fill(palette.danger_soft)
                            .corner_radius(CornerRadius::same(9))
                            .stroke(Stroke::new(1.0, palette.danger))
                            .inner_margin(Margin::symmetric(12, 9))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "本次有 {} 项失败，已保留相关图片便于排查重试。",
                                            summary.failures.len()
                                        ))
                                        .size(13.5)
                                        .color(palette.danger),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("回填失败项")
                                                            .size(13.0)
                                                            .strong()
                                                            .color(palette.on_accent),
                                                    )
                                                    .fill(palette.danger)
                                                    .stroke(Stroke::NONE)
                                                    .corner_radius(CornerRadius::same(7))
                                                    .min_size(egui::vec2(0.0, 28.0)),
                                                )
                                                .clicked()
                                            {
                                                retry_clicked = true;
                                            }
                                            if widgets::subtle_button(ui, palette, "查看异常")
                                                .clicked()
                                            {
                                                show_errors_clicked = true;
                                            }
                                        },
                                    );
                                });
                            });
                    }
                }
            }
        });

        if retry_clicked {
            self.refill_failed_targets();
        }
        if show_errors_clicked {
            self.log_view.set_errors_only(true);
        }
    }

    /// 顶栏版本号旁边的圆角按钮：有新版本显示“可更新”，平时提供“检查更新”手动入口，后台更新时显示实时进度。
    fn header_update_button(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        if self.update_applying {
            let (downloaded, total, stage) = self.update_progress.snapshot();
            let label = if total > 0 && downloaded < total {
                let pct = ((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 99.0);
                format!("更新中 {:.0}%", pct)
            } else {
                "更新中…".to_string()
            };
            let resp = ui
                .add(
                    egui::Button::new(
                        RichText::new(label)
                            .size(13.2)
                            .strong()
                            .color(palette.accent),
                    )
                    .fill(palette.accent_soft)
                    .stroke(Stroke::new(1.0, palette.accent))
                    .corner_radius(CornerRadius::same(12))
                    .min_size(egui::vec2(0.0, 27.0)),
                )
                .on_hover_text(stage);
            if resp.clicked() {
                if let Some(info) = self.available_update.clone() {
                    self.update_dialog = UpdateDialog::Available(info);
                }
            }
            return;
        }

        if let Some(info) = self.available_update.clone() {
            let resp = ui
                .add(
                    egui::Button::new(
                        RichText::new("可更新")
                            .size(13.2)
                            .strong()
                            .color(palette.success),
                    )
                    .fill(palette.success_soft)
                    .stroke(Stroke::new(1.1, palette.success))
                    .corner_radius(CornerRadius::same(12))
                    .min_size(egui::vec2(0.0, 27.0)),
                )
                .on_hover_text(format!(
                    "发现新版本 v{}，点击后台下载校验并重启更新",
                    info.version
                ));
            if resp.clicked() {
                self.update_dialog = UpdateDialog::Available(info);
            }
            return;
        }

        if self.update_checking {
            ui.add_enabled(
                false,
                egui::Button::new(RichText::new("检查中…").size(13.2).color(palette.muted))
                    .fill(palette.panel_soft)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(12))
                    .min_size(egui::vec2(0.0, 27.0)),
            );
            return;
        }

        let recently_latest = self
            .up_to_date_at
            .map(|t| t.elapsed() < UP_TO_DATE_BADGE_DURATION)
            .unwrap_or(false);
        if recently_latest {
            widgets::tone_badge(ui, "已是最新", palette.success_soft, palette.success, None);
            return;
        }

        let resp = ui
            .add(
                egui::Button::new(RichText::new("检查更新").size(13.2).color(palette.muted))
                    .fill(palette.panel_soft)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(12))
                    .min_size(egui::vec2(0.0, 27.0)),
            )
            .on_hover_text("检查 GitHub 最新正式版本");
        if resp.clicked() {
            self.trigger_update_check(ctx, true);
        }
    }

    /// 居中无声模态弹窗：展示新版本确认/后台下载进度，或在直连 GitHub 超时/限流时提供浏览器 Release 兜底入口。
    fn update_modal(&mut self, ctx: &egui::Context) {
        if matches!(self.update_dialog, UpdateDialog::None) {
            return;
        }

        let palette = self.palette;
        let screen = ctx.screen_rect();

        // 半透明遮罩（阻止穿透点击底层控件）
        egui::Area::new(egui::Id::new("update_modal_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::ZERO,
                    egui::Color32::from_rgba_unmultiplied(15, 18, 24, 110),
                );
            });

        let mut close_dialog = false;
        let mut start_release: Option<ReleaseInfo> = None;
        let mut open_url: Option<String> = None;

        egui::Window::new("update_modal_window")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(480.0, 0.0))
            .frame(
                egui::Frame::default()
                    .fill(palette.panel)
                    .corner_radius(CornerRadius::same(14))
                    .stroke(Stroke::new(1.0, palette.border))
                    .inner_margin(Margin::symmetric(22, 20)),
            )
            .show(ctx, |ui| match &self.update_dialog {
                UpdateDialog::None => {}
                UpdateDialog::Available(release) => {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("发现新版本 v{}", release.version))
                                .size(18.0)
                                .strong()
                                .color(palette.text),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            widgets::tone_badge(
                                ui,
                                &format!("当前 v{}", config::APP_VERSION),
                                palette.panel_soft,
                                palette.muted,
                                Some(palette.border),
                            );
                        });
                    });

                    ui.add_space(12.0);

                    if self.update_applying {
                        let (downloaded, total, stage) = self.update_progress.snapshot();
                        let fraction = if total > 0 {
                            (downloaded as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };

                        ui.label(RichText::new(stage).size(14.0).color(palette.text));
                        ui.add_space(10.0);
                        widgets::progress_bar(
                            ui,
                            &palette,
                            ui.available_width(),
                            10.0,
                            fraction,
                            total == 0,
                        );
                        ui.add_space(8.0);
                        let detail = if total > 0 {
                            format!(
                                "{:.2} MB / {:.2} MB（{:.0}%） · 校验通过后将自动重启应用",
                                downloaded as f64 / (1024.0 * 1024.0),
                                total as f64 / (1024.0 * 1024.0),
                                fraction * 100.0
                            )
                        } else {
                            "完成后将自动校验 SHA-256 并安全重启应用".to_string()
                        };
                        ui.label(RichText::new(detail).size(12.5).color(palette.muted));

                        ui.add_space(16.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("转入后台").size(13.5),
                                            )
                                            .corner_radius(CornerRadius::same(8))
                                            .min_size(egui::vec2(96.0, 34.0)),
                                        )
                                        .clicked()
                                    {
                                        close_dialog = true;
                                    }
                                },
                            );
                        });
                    } else {
                        // 重启与安全校验提示框
                        egui::Frame::default()
                            .fill(palette.accent_soft)
                            .corner_radius(CornerRadius::same(9))
                            .inner_margin(Margin::symmetric(12, 9))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(
                                        "将在后台下载并通过 SHA-256 校验，替换完成后自动重启应用。",
                                    )
                                    .size(13.0)
                                    .color(palette.accent),
                                );
                            });

                        ui.add_space(12.0);
                        ui.label(RichText::new("更新内容").size(13.0).color(palette.muted));
                        ui.add_space(5.0);

                        egui::Frame::default()
                            .fill(palette.log_bg)
                            .corner_radius(CornerRadius::same(9))
                            .stroke(Stroke::new(1.0, palette.border))
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                egui::ScrollArea::vertical()
                                    .max_height(170.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        let notes = if release.body.is_empty() {
                                            "此版本未填写详细更新说明，可前往 Release 页面查看完整改动。"
                                        } else {
                                            release.body.as_str()
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(notes)
                                                    .size(13.5)
                                                    .color(palette.log_text),
                                            )
                                            .wrap(),
                                        );
                                    });
                            });

                        if self.busy {
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new("当前有下载任务正在运行，请等待完成或停止后再执行更新。")
                                    .size(12.5)
                                    .color(palette.warning),
                            );
                        }

                        ui.add_space(16.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let can_apply = !self.busy && release.asset_url.is_some();
                                    let apply_btn = ui.add_enabled(
                                        can_apply,
                                        egui::Button::new(
                                            RichText::new("后台更新并重启")
                                                .size(13.5)
                                                .strong()
                                                .color(palette.on_accent),
                                        )
                                        .fill(if can_apply {
                                            palette.accent
                                        } else {
                                            palette.border
                                        })
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(8))
                                        .min_size(egui::vec2(132.0, 36.0)),
                                    );
                                    if apply_btn.clicked() {
                                        start_release = Some(release.clone());
                                    }

                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("打开 Release 页").size(13.5),
                                            )
                                            .corner_radius(CornerRadius::same(8))
                                            .min_size(egui::vec2(124.0, 36.0)),
                                        )
                                        .clicked()
                                    {
                                        open_url = Some(release.html_url.clone());
                                    }

                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("稍后再说").size(13.5),
                                            )
                                            .corner_radius(CornerRadius::same(8))
                                            .min_size(egui::vec2(88.0, 36.0)),
                                        )
                                        .clicked()
                                    {
                                        close_dialog = true;
                                    }
                                },
                            );
                        });
                    }
                }
                UpdateDialog::Error(err) => {
                    ui.label(
                        RichText::new(err.title())
                            .size(18.0)
                            .strong()
                            .color(palette.text),
                    );
                    ui.add_space(10.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&err.message)
                                .size(14.0)
                                .color(palette.muted),
                        )
                        .wrap(),
                    );
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("前往 Release 页")
                                            .size(13.5)
                                            .strong()
                                            .color(palette.on_accent),
                                    )
                                    .fill(palette.accent)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(8))
                                    .min_size(egui::vec2(138.0, 36.0)),
                                )
                                .clicked()
                            {
                                open_url = Some(err.release_url.clone());
                                close_dialog = true;
                            }

                            if ui
                                .add(
                                    egui::Button::new(RichText::new("关闭").size(13.5))
                                        .corner_radius(CornerRadius::same(8))
                                        .min_size(egui::vec2(80.0, 36.0)),
                                )
                                .clicked()
                            {
                                close_dialog = true;
                            }
                        });
                    });
                }
            });

        if let Some(url) = open_url {
            updater::open_url_in_browser(&url);
        }
        if let Some(release) = start_release {
            self.start_background_update(ctx, release);
        }
        if close_dialog {
            self.update_dialog = UpdateDialog::None;
        }
    }
}

fn progress_fraction(snapshot: ProgressSnapshot, busy: bool, summary: Option<&Summary>) -> f32 {
    if snapshot.images_total > 0 {
        return (snapshot.images_done as f32 / snapshot.images_total as f32).clamp(0.0, 1.0);
    }
    if snapshot.photos_total > 0 {
        return (snapshot.photos_done as f32 / snapshot.photos_total as f32).clamp(0.0, 1.0);
    }
    if !busy {
        if let Some(summary) = summary {
            if !summary.stopped
                && !summary.has_failures()
                && (summary.pdfs > 0 || summary.albums > 0)
            {
                return 1.0;
            }
        }
    }
    0.0
}

fn format_duration(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

/// 从失败记录中提取可重试的车号列表（优先按失败粒度决定本子或章节模式）。
fn extract_retry_targets(failures: &[Failure]) -> Option<(Kind, Vec<String>)> {
    let mut album_ids = Vec::new();
    let mut photo_ids = Vec::new();
    let mut seen_albums = HashSet::new();
    let mut seen_photos = HashSet::new();

    for failure in failures {
        let scope = failure.scope.trim();
        if let Some(rest) = scope.strip_prefix("本子 ") {
            if let Some(id) = first_digits_token(rest) {
                if seen_albums.insert(id.clone()) {
                    album_ids.push(id);
                }
            }
        } else if let Some(rest) = scope.strip_prefix("章节 ") {
            if let Some(id) = first_digits_token(rest) {
                if seen_photos.insert(id.clone()) {
                    photo_ids.push(id);
                }
            }
        }
    }

    if !album_ids.is_empty() {
        Some((Kind::Album, album_ids))
    } else if !photo_ids.is_empty() {
        Some((Kind::Photo, photo_ids))
    } else {
        None
    }
}

fn first_digits_token(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?;
    if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
        Some(token.to_string())
    } else {
        None
    }
}

/// 侧栏宽度：默认 520pt；高缩放窄窗口时按比例收窄，保证日志区仍宽敞可读。
fn sidebar_width(ctx: &egui::Context) -> f32 {
    let available = ctx.screen_rect().width();
    (available * 0.44).clamp(420.0, 520.0)
}

fn initial_dir(output: &str) -> PathBuf {
    let path = PathBuf::from(output.trim());
    if path.is_dir() {
        path
    } else {
        crate::settings::default_download_directory()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_failed_album_and_photo_ids() {
        let failures = vec![
            Failure {
                scope: "章节 8888 第3张".into(),
                error: "timeout".into(),
            },
            Failure {
                scope: "章节 8888 第5张".into(),
                error: "timeout".into(),
            },
            Failure {
                scope: "章节 9999".into(),
                error: "404".into(),
            },
        ];
        let (kind, ids) = extract_retry_targets(&failures).expect("photo retries");
        assert_eq!(kind, Kind::Photo);
        assert_eq!(ids, vec!["8888", "9999"]);

        let album_failures = vec![Failure {
            scope: "本子 1455254".into(),
            error: "network".into(),
        }];
        let (kind, ids) = extract_retry_targets(&album_failures).expect("album retries");
        assert_eq!(kind, Kind::Album);
        assert_eq!(ids, vec!["1455254"]);
    }
}
