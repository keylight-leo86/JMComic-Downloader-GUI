//! Windows 11 风格图形界面（egui/eframe）。
//!
//! 模块组织：
//! - `mod.rs`：应用状态、下载编排、快捷键、舒展排版、拖拽导入、滑动窗口实时网速与失败重试；
//! - `theme.rs`：浅/深色调色板、系统强调色、舒展字号与字间距、中英文基线校准与矢量图标；
//! - `widgets.rs`：定高居中工具栏、分段控制器、可折叠摘要卡片、预设芯片、指标块与步进微调框；
//! - `log_view.rs`：结构化分级着色日志、`Arc<Galley>` 折行缓存、关键词搜索与一键复制。

mod log_view;
mod theme;
mod widgets;

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::text::LayoutJob;
use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, Stroke};

use crate::config::{self, ClientKind, ImageFormat, Kind};
use crate::download::{self, JobSpec};
use crate::events::{
    Failure, LogEvent, LogLevel, LogSink, Progress, ProgressSnapshot, StopFlag, Summary,
};
use crate::http::detect_configured_windows_proxy;
use crate::naming;
use crate::option;
use crate::settings::{
    default_download_directory, effective_zoom, normalize_ui_scale, Settings,
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
};
use crate::updater::{self, CheckOutcome, ReleaseInfo, UpdateError, UpdateProgress};
use crate::win_theme::{self, SystemAppearance, ThemeMode};

use log_view::LogView;
use theme::{
    app_icon, apply_visuals, draw_brand_badge, effective_dark, install_fonts, spaced_plain,
    spaced_text, title_text, Palette,
};

const PROXY_SYSTEM_LABEL: &str = "跟随系统";
const PROXY_NONE_LABEL: &str = "不使用代理";
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const THEME_POLL_INTERVAL: Duration = Duration::from_secs(3);
const UP_TO_DATE_BADGE_DURATION: Duration = Duration::from_secs(4);
const SPEED_WINDOW: Duration = Duration::from_millis(2500);

/// 并发预设档位（本子 / 章节 / 图片）。
const CONCURRENCY_PRESETS: &[(&str, usize, usize, usize)] =
    &[("稳健", 2, 4, 16), ("均衡", 4, 8, 32), ("极速", 8, 16, 64)];

pub fn launch() -> Result<(), String> {
    let title = format!("{} {}", config::APP_NAME, config::APP_VERSION);
    let settings = Settings::load();
    let appearance = win_theme::detect();
    let icon = app_icon(appearance);

    let init_w = settings.window_width.unwrap_or(DEFAULT_WINDOW_WIDTH);
    let init_h = settings.window_height.unwrap_or(DEFAULT_WINDOW_HEIGHT);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([init_w, init_h])
            .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT])
            .with_drag_and_drop(true)
            .with_title(title.clone())
            .with_app_id("JMComic.Downloader.GUI")
            .with_icon(icon),
        ..Default::default()
    };

    eframe::run_native(&title, options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
        .map_err(|e| e.to_string())
}

enum UiEvent {
    Log(LogEvent),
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
    Available(Box<ReleaseInfo>),
    Error(UpdateError),
}

type AppliedVisual = (bool, Option<(u8, u8, u8)>);

/// 近 2.5 秒滑动窗口实时网速采样器（仅统计真实网络下载字节，排除本地缓存跳过项）。
#[derive(Default)]
struct SpeedMeter {
    samples: VecDeque<(Instant, u64)>,
    smoothed_mbps: f64,
}

impl SpeedMeter {
    fn reset(&mut self) {
        self.samples.clear();
        self.smoothed_mbps = 0.0;
    }

    fn update(&mut self, total_bytes: u64) -> f64 {
        let now = Instant::now();
        if self
            .samples
            .back()
            .map(|(t, _)| now.duration_since(*t) >= Duration::from_millis(180))
            .unwrap_or(true)
        {
            self.samples.push_back((now, total_bytes));
        }
        while self.samples.len() > 2 {
            if let Some(&(front_t, _)) = self.samples.front() {
                if now.duration_since(front_t) > SPEED_WINDOW {
                    self.samples.pop_front();
                    continue;
                }
            }
            break;
        }

        if let (Some(&(t0, b0)), Some(&(t1, b1))) = (self.samples.front(), self.samples.back()) {
            let dt = t1.saturating_duration_since(t0).as_secs_f64();
            if dt >= 0.18 {
                let inst = (b1.saturating_sub(b0) as f64) / dt / (1024.0 * 1024.0);
                self.smoothed_mbps = if self.smoothed_mbps <= 0.001 {
                    inst
                } else {
                    self.smoothed_mbps * 0.45 + inst * 0.55
                };
            }
        }
        self.smoothed_mbps
    }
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

    settings_expanded: bool,
    network_expanded: bool,
    last_window_size: Option<(f32, f32)>,

    log_view: LogView,
    status: String,
    notice: String,
    busy: bool,
    stop: StopFlag,
    progress: Arc<Progress>,
    speed_meter: SpeedMeter,
    receiver: Option<Receiver<UiEvent>>,
    worker: Option<std::thread::JoinHandle<()>>,
    started_at: Option<Instant>,
    finished_elapsed: Option<Duration>,
    summary: Option<Summary>,
    last_progress: ProgressSnapshot,

    theme_mode: ThemeMode,
    appearance: SystemAppearance,
    applied_visual: Option<AppliedVisual>,
    palette: Palette,
    theme_watcher: ThemeWatcher,
    ui_scale: f32,

    /// 本机 Windows 注册表登记的代理地址（去协议前缀，供预设芯片快捷点选）
    detected_local_proxy: Option<String>,

    auto_check_update: bool,
    skipped_version: String,
    update_checking: bool,
    available_update: Option<ReleaseInfo>,
    up_to_date_at: Option<Instant>,
    update_applying: bool,
    update_stop: StopFlag,
    update_speed_meter: SpeedMeter,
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
        let settings_expanded = settings.settings_expanded;
        let network_expanded = settings.network_expanded.unwrap_or(has_custom_network);
        let auto_check_update = settings.auto_check_update;
        let skipped_version = settings.skipped_version.trim().to_string();
        let detected_local_proxy = detect_configured_windows_proxy().map(|url| {
            url.trim_start_matches("http://")
                .trim_start_matches("https://")
                .to_string()
        });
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

            settings_expanded,
            network_expanded,
            last_window_size: None,

            log_view: LogView::new(),
            status: "就绪".to_string(),
            notice: String::new(),
            busy: false,
            stop: StopFlag::new(),
            progress: Progress::new(),
            speed_meter: SpeedMeter::default(),
            receiver: None,
            worker: None,
            started_at: None,
            finished_elapsed: None,
            summary: None,
            last_progress: ProgressSnapshot::default(),

            theme_mode,
            appearance,
            applied_visual: None,
            palette,
            theme_watcher: ThemeWatcher::spawn(appearance),
            ui_scale,
            detected_local_proxy,

            auto_check_update,
            skipped_version,
            update_checking: false,
            available_update: None,
            up_to_date_at: None,
            update_applying: false,
            update_stop: StopFlag::new(),
            update_speed_meter: SpeedMeter::default(),
            update_progress: UpdateProgress::new(),
            update_tx,
            update_rx,
            update_dialog: UpdateDialog::None,
            settings,
        };
        app.log_view.push_ui(
            LogLevel::Info,
            "等待任务。点击“粘贴”或输入车号/链接后按“开始下载”（Ctrl+Enter）；也支持拖入文件夹或 TXT/YAML。",
        );
        app.log_view.flush();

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
        settings.skipped_version = self.skipped_version.clone();
        settings.settings_expanded = self.settings_expanded;
        settings.network_expanded = Some(self.network_expanded);
        if let Some((w, h)) = self.last_window_size {
            settings.window_width = Some(w);
            settings.window_height = Some(h);
        }
        settings.apply_output(&self.output);
        settings.normalize();
        let _ = settings.save();
        self.settings = settings;
    }

    fn start(&mut self, ctx: &egui::Context) {
        if self.busy || self.update_applying {
            if self.update_applying {
                self.notice = "正在后台应用软件更新，请等待更新完成后再开始下载".to_string();
            }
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
            self.notice = "高级 YAML 配置文件不存在，请检查“网络与高级配置”".to_string();
            self.network_expanded = true;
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

        let mut prelude_logs: Vec<(LogLevel, String)> = Vec::new();
        if !option_path.is_empty() {
            match option::load(Path::new(&option_path)) {
                Ok((overrides, notes)) => {
                    prelude_logs.push((LogLevel::Info, format!("已载入高级配置：{option_path}")));
                    for note in notes {
                        prelude_logs.push((LogLevel::Warn, format!("提示：{note}")));
                    }
                    overrides.apply_to(&mut spec);
                }
                Err(err) => {
                    self.notice = format!("读取高级配置失败：{err}");
                    self.network_expanded = true;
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
        self.speed_meter.reset();

        for (lvl, line) in prelude_logs {
            self.log_view.push_ui(lvl, line);
        }
        self.log_view.push_ui(
            LogLevel::Info,
            format!("已提交 {} 项{}任务。", ids.len(), spec.kind.label()),
        );
        self.log_view.push_ui(
            LogLevel::Info,
            format!(
                "并发配置：本子 {} / 章节 {} / 图片 {}",
                spec.album_concurrency, spec.photo_concurrency, spec.image_concurrency
            ),
        );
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
        let sink: LogSink = Arc::new(move |event: LogEvent| {
            let _ = tx_log.send(UiEvent::Log(event));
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
                Ok(UiEvent::Log(event)) => self.log_view.push_event(event),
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
            self.speed_meter.reset();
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
            let summary_level = if summary.has_failures() {
                LogLevel::Error
            } else if summary.stopped {
                LogLevel::Warn
            } else {
                LogLevel::Success
            };
            self.log_view.push_ui(
                summary_level,
                format!(
                    "任务汇总：本子 {}，章节 {}，图片 {}，PDF {}，失败 {}。",
                    summary.albums,
                    summary.photos,
                    summary.images,
                    summary.pdfs,
                    summary.failures.len()
                ),
            );
            self.log_view.flush();
        } else if disconnected && self.busy {
            self.busy = false;
            self.receiver = None;
            self.speed_meter.reset();
            self.status = "下载线程异常结束".to_string();
            self.log_view
                .push_ui(LogLevel::Error, "[失败] 下载线程异常结束，请查看日志。");
            self.log_view.flush();
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if dropped.is_empty() {
            return;
        }

        for item in dropped {
            let Some(path) = item.path else { continue };
            if path.is_dir() {
                self.output = path.display().to_string();
                self.notice.clear();
                self.log_view.push_ui(
                    LogLevel::Info,
                    format!("已通过拖拽更新保存位置：{}", self.output),
                );
                self.save_settings();
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            match ext.as_str() {
                "yml" | "yaml" => {
                    self.option_path = path.display().to_string();
                    self.network_expanded = true;
                    self.notice.clear();
                    self.log_view.push_ui(
                        LogLevel::Info,
                        format!("已通过拖拽载入高级 YAML 配置：{}", self.option_path),
                    );
                    self.save_settings();
                }
                "txt" | "csv" | "md" => {
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        self.append_input_text(&content);
                        self.log_view.push_ui(
                            LogLevel::Info,
                            format!("已从拖入文件导入文本：{}", path.display()),
                        );
                    }
                }
                _ => {}
            }
        }
        self.log_view.flush();
    }

    fn append_input_text(&mut self, incoming: &str) {
        let trimmed = incoming.trim();
        if trimmed.is_empty() {
            return;
        }
        if !self.ids_text.trim().is_empty() && !self.ids_text.ends_with('\n') {
            self.ids_text.push('\n');
        }
        self.ids_text.push_str(trimmed);
        self.notice.clear();
    }

    fn paste_from_clipboard(&mut self) {
        match read_clipboard_text() {
            Some(text) if !text.trim().is_empty() => {
                self.append_input_text(&text);
            }
            _ => {
                self.notice = "系统剪贴板中没有可用的文本内容".to_string();
            }
        }
    }

    fn tidy_ids_input(&mut self) {
        match naming::parse_ids(&self.ids_text) {
            Ok(ids) => {
                self.ids_text = ids.join("\n");
                self.notice.clear();
            }
            Err(_) => {
                let extracted = extract_valid_ids_lenient(&self.ids_text);
                if extracted.is_empty() {
                    self.notice = "未在输入文本中找到可识别的车号或链接".to_string();
                } else {
                    self.ids_text = extracted.join("\n");
                    self.notice.clear();
                }
            }
        }
    }

    fn resolved_output_dir(&self) -> PathBuf {
        let base = self.output.trim();
        if base.is_empty() {
            default_download_directory()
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
        self.log_view.push_ui(
            LogLevel::Warn,
            format!(
                "提示：已回填 {} 个失败{}车号（已自动切换为“{}”模式），可直接点击开始下载补下。",
                ids.len(),
                target_kind.label(),
                target_kind.label()
            ),
        );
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
        self.update_stop = StopFlag::new();
        self.update_speed_meter.reset();
        self.update_progress = UpdateProgress::new();
        self.update_progress.set_stage("正在连接 GitHub…");

        let proxy = self.proxy_arg();
        let progress = self.update_progress.clone();
        let stop = self.update_stop.clone();
        let tx = self.update_tx.clone();
        let ctx = ctx.clone();

        std::thread::spawn(move || {
            let result = updater::download_and_apply(&release, &proxy, &progress, &stop);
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
                            let info = *info;
                            self.up_to_date_at = None;
                            if manual {
                                // 手动点击检查时：即使此前跳过过该版本，也正常展示并解除跳过标记
                                if self.skipped_version == info.version {
                                    self.skipped_version.clear();
                                    self.save_settings();
                                }
                                self.available_update = Some(info.clone());
                                self.update_dialog = UpdateDialog::Available(Box::new(info));
                            } else if self.skipped_version != info.version {
                                self.available_update = Some(info);
                            }
                        }
                        Ok(CheckOutcome::UpToDate { .. }) => {
                            self.available_update = None;
                            if manual {
                                self.up_to_date_at = Some(Instant::now());
                            }
                        }
                        Err(err) => {
                            if manual {
                                self.update_dialog = UpdateDialog::Error(err);
                            }
                        }
                    }
                }
                UpdateEvent::ApplyFinished(result) => {
                    self.update_applying = false;
                    self.update_speed_meter.reset();
                    match result {
                        Ok(_) => {
                            self.save_settings();
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Err(err) if err.is_cancelled() => {
                            self.log_view
                                .push_ui(LogLevel::Warn, "已取消本次后台软件更新下载。");
                            self.log_view.flush();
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
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.palette.bg.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.sync_theme(ctx);
        self.poll_events();
        self.poll_update_events(ctx);
        self.handle_dropped_files(ctx);

        let screen_size = ctx.screen_rect().size();
        if screen_size.x >= MIN_WINDOW_WIDTH && screen_size.y >= MIN_WINDOW_HEIGHT {
            self.last_window_size = Some((screen_size.x, screen_size.y));
        }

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

/// 生成带舒适字间距与 24px 宽松行高的多行文本 `LayoutJob`（用于车号输入框的正文与提示词）。
fn make_airy_multiline_job(text: &str, color: Color32, wrap_width: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: FontId::proportional(15.0),
            color,
            extra_letter_spacing: 0.5,
            line_height: Some(24.0),
            ..Default::default()
        },
    );
    job
}

impl App {
    /// 单行定高居中标题栏（去除冗余小字副标题，所有元素沿 38pt 中线严格对齐）。
    fn header(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        let mut theme_changed = false;
        let mut scale_changed: Option<f32> = None;

        let panel_resp = egui::TopBottomPanel::top("titlebar")
            .show_separator_line(false)
            .frame(
                egui::Frame::default()
                    .fill(palette.panel)
                    .inner_margin(Margin::symmetric(24, 12)),
            )
            .show(ctx, |ui| {
                widgets::toolbar_row(ui, 38.0, |ui| {
                    draw_brand_badge(ui, &palette, 36.0);
                    ui.add_space(5.0);
                    ui.label(title_text("JMComic Downloader", 22.0, palette.text));
                    widgets::version_chip(ui, &palette, config::APP_VERSION);
                    self.header_update_button(ui, ctx, &palette);

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut scale = self.ui_scale;
                        let combo = egui::ComboBox::from_id_salt("ui_scale")
                            .selected_text(spaced_plain(format!("{:.0}%", scale * 100.0), 15.0))
                            .width(88.0)
                            .show_ui(ui, |ui| {
                                for value in [1.0f32, 1.1, 1.25, 1.5] {
                                    ui.selectable_value(
                                        &mut scale,
                                        value,
                                        spaced_plain(format!("{:.0}%", value * 100.0), 15.0),
                                    );
                                }
                            });
                        combo
                            .response
                            .on_hover_text("快捷键：Ctrl+= 放大 / Ctrl+- 缩小 / Ctrl+0 复位");
                        if (scale - self.ui_scale).abs() > 0.001 {
                            scale_changed = Some(scale);
                        }
                        ui.label(spaced_text("缩放", 15.0, palette.muted));

                        ui.add_space(12.0);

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
                            32.0,
                        ) {
                            theme_changed = true;
                        }
                    });
                });
            });

        let rect = panel_resp.response.rect;
        ctx.layer_painter(panel_resp.response.layer_id).hline(
            rect.x_range(),
            rect.bottom() - 0.5,
            Stroke::new(1.0, palette.border),
        );

        if theme_changed {
            self.applied_visual = None;
            self.save_settings();
        }
        if let Some(scale) = scale_changed {
            self.set_ui_scale(ctx, scale);
        }
    }

    /// 定高 40pt 居中底栏。
    fn footer(&mut self, ctx: &egui::Context) {
        let palette = self.palette;
        let failed = self
            .summary
            .as_ref()
            .map(Summary::has_failures)
            .unwrap_or(false);
        let stopped = self.summary.as_ref().map(|s| s.stopped).unwrap_or(false);

        let panel_resp = egui::TopBottomPanel::bottom("footer")
            .show_separator_line(false)
            .frame(
                egui::Frame::default()
                    .fill(palette.panel)
                    .inner_margin(Margin::symmetric(24, 12)),
            )
            .show(ctx, |ui| {
                let narrow = ui.available_width() < 860.0;
                widgets::toolbar_row(ui, 40.0, |ui| {
                    widgets::status_chip(ui, &palette, &self.status, self.busy, failed, stopped);

                    if !narrow {
                        ui.add_space(12.0);
                        let hint = if !self.notice.is_empty() {
                            spaced_text(&self.notice, 14.0, palette.danger)
                        } else if self.busy {
                            spaced_text(
                                "下载期间已锁定左侧参数，可随时点击“停止”安全收尾",
                                14.0,
                                palette.muted,
                            )
                        } else {
                            spaced_text(
                                "Ctrl+Enter 开始下载 · 支持拖入目录或 TXT/YAML",
                                14.0,
                                palette.muted,
                            )
                        };
                        ui.label(hint);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            self.footer_actions(ui, &palette);
                        });
                    }
                });

                if narrow {
                    ui.add_space(8.0);
                    widgets::toolbar_row(ui, 40.0, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            self.footer_actions(ui, &palette);
                        });
                    });
                }
            });

        let rect = panel_resp.response.rect;
        ctx.layer_painter(panel_resp.response.layer_id).hline(
            rect.x_range(),
            rect.top() + 0.5,
            Stroke::new(1.0, palette.border),
        );
    }

    fn footer_actions(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let parsed = naming::parse_ids(&self.ids_text);
        let start_ready = !self.busy && !self.update_applying && parsed.is_ok();
        let disabled_reason = if self.busy {
            "任务正在运行中"
        } else if self.update_applying {
            "正在后台应用软件更新，请稍候"
        } else if self.ids_text.trim().is_empty() {
            "请先在左侧输入或点击“粘贴”填入车号/链接"
        } else {
            "输入中包含无法识别的文本，请点击“整理”或修正后再试"
        };

        let (start_fill, start_fg, start_stroke) = if start_ready {
            (palette.accent, palette.on_accent, Stroke::NONE)
        } else {
            (
                palette.panel_soft,
                palette.muted,
                Stroke::new(1.0, palette.border),
            )
        };

        let start = ui
            .add_enabled(
                start_ready,
                egui::Button::new(title_text("开始下载", 16.0, start_fg))
                    .fill(start_fill)
                    .stroke(start_stroke)
                    .corner_radius(CornerRadius::same(9))
                    .min_size(egui::vec2(146.0, 40.0)),
            )
            .on_disabled_hover_text(disabled_reason);
        if start.clicked() {
            let ctx = ui.ctx().clone();
            self.start(&ctx);
        }

        let (stop_fill, stop_fg, stop_stroke) = if self.busy {
            (
                palette.danger_soft,
                palette.danger,
                Stroke::new(1.1, palette.danger),
            )
        } else {
            (
                palette.panel_soft,
                palette.muted,
                Stroke::new(1.0, palette.border),
            )
        };
        let stop = ui.add_enabled(
            self.busy,
            egui::Button::new(spaced_text("停止", 15.0, stop_fg))
                .fill(stop_fill)
                .stroke(stop_stroke)
                .corner_radius(CornerRadius::same(9))
                .min_size(egui::vec2(90.0, 40.0)),
        );
        if stop.clicked() {
            self.stop.stop();
            self.status = "正在停止…".to_string();
            self.log_view.push_ui(
                LogLevel::Warn,
                "提示：已发送停止信号，正在立即中断未完成请求并安全保留已下图片。",
            );
            self.log_view.flush();
        }

        if ui
            .add(
                egui::Button::new(spaced_text("打开 PDF 目录", 15.0, palette.text))
                    .corner_radius(CornerRadius::same(9))
                    .min_size(egui::vec2(148.0, 40.0)),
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
                    });
            });
    }

    /// 卡片 1：下载类型 + 常驻一键粘贴/整理 + 24px 行高宽松多行车号框。
    fn task_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let busy = self.busy;
        widgets::card(ui, palette, |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                widgets::toolbar_row(ui, 32.0, |ui| {
                    widgets::section_title(ui, palette, "下载任务");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let modes = [(Kind::Album, "本子"), (Kind::Photo, "章节")];
                        if widgets::segmented_control(ui, palette, &mut self.mode, &modes, 32.0) {
                            self.save_settings();
                        }
                    });
                });

                ui.add_space(7.0);
                widgets::toolbar_row(ui, 30.0, |ui| {
                    ui.label(spaced_text(
                        match self.mode {
                            Kind::Album => "整本下载（含全部章节）",
                            Kind::Photo => "单章下载（仅指定章节 ID）",
                        },
                        14.0,
                        palette.muted,
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !self.ids_text.trim().is_empty() {
                            if widgets::subtle_button(ui, palette, "清空").clicked() {
                                self.ids_text.clear();
                                self.notice.clear();
                            }
                            if widgets::subtle_button(ui, palette, "整理")
                                .on_hover_text("自动提取有效车号/链接、剔除无关文字并去重")
                                .clicked()
                            {
                                self.tidy_ids_input();
                            }
                        }
                        if widgets::subtle_button(ui, palette, "粘贴")
                            .on_hover_text("一键粘贴剪贴板中的车号或浏览器扩展复制的链接")
                            .clicked()
                        {
                            self.paste_from_clipboard();
                        }
                    });
                });

                ui.add_space(8.0);
                let text_color = palette.text;
                let hint_job = make_airy_multiline_job(
                    "粘贴车号或链接（支持空格、逗号、分号、换行分隔）\n例如：1455254  JM1455255\nhttps://devapp.18comic.cc/comic/detail?id=1455254",
                    palette.muted.gamma_multiply(0.78),
                    f32::INFINITY,
                );
                let mut layouter = |ui: &egui::Ui, string: &str, wrap_width: f32| {
                    let job = make_airy_multiline_job(string, text_color, wrap_width);
                    ui.fonts(|f| f.layout_job(job))
                };

                let edit_resp = ui.add(
                    egui::TextEdit::multiline(&mut self.ids_text)
                        .desired_rows(4)
                        .margin(Margin::symmetric(12, 10))
                        .desired_width(ui.available_width())
                        .hint_text(hint_job)
                        .layouter(&mut layouter),
                );
                if edit_resp.changed() && !self.notice.is_empty() {
                    self.notice.clear();
                }
            });

            ui.add_space(8.0);
            if !self.notice.is_empty() {
                egui::Frame::default()
                    .fill(palette.danger_soft)
                    .corner_radius(CornerRadius::same(8))
                    .stroke(Stroke::new(1.0, palette.danger))
                    .inner_margin(Margin::symmetric(11, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(spaced_text(&self.notice, 14.0, palette.danger));
                    });
            } else if self.ids_text.trim().is_empty() {
                ui.label(spaced_text(
                    "可配合浏览器扩展一键复制标签页后点“粘贴”直接开下",
                    14.0,
                    palette.muted,
                ));
            } else {
                match naming::parse_ids_with_stats(&self.ids_text) {
                    Ok((ids, duplicates)) => {
                        ui.horizontal_wrapped(|ui| {
                            widgets::tone_badge(
                                ui,
                                &format!("已识别 {} 个{}车号", ids.len(), self.mode.label()),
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
                        ui.horizontal_wrapped(|ui| {
                            ui.label(spaced_text(err.to_string(), 14.0, palette.danger));
                            if !extract_valid_ids_lenient(&self.ids_text).is_empty() {
                                ui.label(spaced_text(
                                    "（可点右上角“整理”自动过滤杂项）",
                                    13.0,
                                    palette.muted,
                                ));
                            }
                        });
                    }
                }
            }
        });
    }

    /// 卡片 2：保存位置。
    fn output_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let busy = self.busy;
        let default_dir = default_download_directory();
        let is_custom = !self.output.trim().is_empty()
            && Path::new(self.output.trim()) != default_dir.as_path();

        widgets::card(ui, palette, |ui| {
            widgets::toolbar_row(ui, 30.0, |ui| {
                widgets::section_title(ui, palette, "保存位置");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::subtle_button(ui, palette, "打开目录").clicked() {
                        self.open_output_dir();
                    }
                    if is_custom
                        && !busy
                        && widgets::subtle_button(ui, palette, "默认")
                            .on_hover_text("恢复为程序同级目录下的“下载”文件夹")
                            .clicked()
                    {
                        self.output = default_dir.display().to_string();
                        self.save_settings();
                    }
                });
            });
            ui.add_space(8.0);
            ui.add_enabled_ui(!busy, |ui| {
                widgets::toolbar_row(ui, 36.0, |ui| {
                    let row_width = ui.available_width();
                    let full_tip = format!(
                        "完整保存目录：{}\nPDF 输出目录：{}",
                        self.resolved_output_dir().display(),
                        self.resolved_output_dir().join("PDF").display()
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.output)
                            .font(FontId::proportional(15.0))
                            .margin(Margin::symmetric(11, 8))
                            .desired_width((row_width - 98.0).max(120.0))
                            .hint_text(spaced_text("选择下载目录", 15.0, palette.muted)),
                    )
                    .on_hover_text(full_tip);

                    if ui
                        .add(
                            egui::Button::new(spaced_text("浏览…", 15.0, palette.text))
                                .corner_radius(CornerRadius::same(8))
                                .min_size(egui::vec2(86.0, 36.0)),
                        )
                        .clicked()
                    {
                        let dialog = rfd::FileDialog::new()
                            .set_title("选择下载目录")
                            .set_directory(initial_dir(&self.output));
                        if let Some(dir) = dialog.pick_folder() {
                            self.output = dir.display().to_string();
                            self.save_settings();
                        }
                    }
                });
            });
            ui.add_space(7.0);
            ui.label(spaced_text(
                "PDF 输出到保存目录下的 PDF 文件夹，校验后自动清理中间图",
                14.0,
                palette.muted,
            ));
        });
    }

    /// 卡片 3：下载与并发设置。
    fn settings_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let busy = self.busy;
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
        let toggled = widgets::collapsible_card(
            ui,
            palette,
            "下载与并发",
            &summary,
            &mut expanded,
            |ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    let column = ((ui.available_width() - 16.0) / 2.0).max(132.0);

                    egui::Grid::new("settings_grid")
                        .num_columns(2)
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            widgets::field_label(ui, palette, "客户端");
                            widgets::field_label(ui, palette, "图片格式");
                            ui.end_row();

                            egui::ComboBox::from_id_salt("client")
                                .selected_text(spaced_plain(self.client.label(), 15.0))
                                .width(column)
                                .show_ui(ui, |ui| {
                                    for kind in [ClientKind::Api, ClientKind::Html] {
                                        ui.selectable_value(
                                            &mut self.client,
                                            kind,
                                            spaced_plain(kind.label(), 15.0),
                                        );
                                    }
                                });
                            egui::ComboBox::from_id_salt("format")
                                .selected_text(spaced_plain(self.format.label(), 15.0))
                                .width(column)
                                .show_ui(ui, |ui| {
                                    for format in [
                                        ImageFormat::Original,
                                        ImageFormat::Jpg,
                                        ImageFormat::Png,
                                        ImageFormat::Webp,
                                    ] {
                                        ui.selectable_value(
                                            &mut self.format,
                                            format,
                                            spaced_plain(format.label(), 15.0),
                                        );
                                    }
                                });
                            ui.end_row();
                        });

                    ui.add_space(11.0);
                    widgets::field_label(ui, palette, "并发预设");
                    ui.add_space(5.0);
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

                    ui.add_space(11.0);
                    egui::Grid::new("concurrency_grid")
                        .num_columns(3)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            widgets::field_label(ui, palette, "本子并发");
                            widgets::field_label(ui, palette, "章节并发");
                            widgets::field_label(ui, palette, "图片并发");
                            ui.end_row();

                            widgets::concurrency_input(
                                ui,
                                palette,
                                &mut self.album_threads,
                                config::MAX_ALBUM_THREADS,
                            );
                            widgets::concurrency_input(
                                ui,
                                palette,
                                &mut self.photo_threads,
                                config::MAX_PHOTO_THREADS,
                            );
                            widgets::concurrency_input(
                                ui,
                                palette,
                                &mut self.image_threads,
                                config::MAX_IMAGE_THREADS,
                            );
                            ui.end_row();
                        });
                });
            },
        );
        self.settings_expanded = expanded;
        if toggled {
            self.save_settings();
        }
    }

    /// 卡片 4：网络代理与高级 YAML。
    fn network_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let busy = self.busy;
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
        let toggled = widgets::collapsible_card(
            ui,
            palette,
            "网络与高级配置",
            &summary,
            &mut expanded,
            |ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    widgets::field_label(ui, palette, "网络代理");
                    ui.add_space(5.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.proxy)
                            .font(FontId::proportional(15.0))
                            .margin(Margin::symmetric(11, 8))
                            .desired_width(ui.available_width())
                            .hint_text(spaced_text(
                                "跟随系统 / 不使用代理 / 127.0.0.1:7890",
                                15.0,
                                palette.muted,
                            )),
                    );
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        let mut presets =
                            vec![PROXY_SYSTEM_LABEL.to_string(), PROXY_NONE_LABEL.to_string()];
                        if let Some(local) = &self.detected_local_proxy {
                            if !local.is_empty() && !presets.contains(local) {
                                presets.push(local.clone());
                            }
                        }
                        for fallback in ["127.0.0.1:7890", "127.0.0.1:10809"] {
                            if !presets.iter().any(|p| p == fallback) {
                                presets.push(fallback.to_string());
                            }
                        }
                        for preset in presets {
                            let active = self.proxy.trim() == preset;
                            if widgets::pill_button(ui, palette, &preset, active).clicked() {
                                self.proxy = preset;
                            }
                        }
                    });

                    ui.add_space(11.0);
                    widgets::field_label(ui, palette, "高级 YAML 配置（可选）");
                    ui.add_space(5.0);
                    widgets::toolbar_row(ui, 34.0, |ui| {
                        let row_width = ui.available_width();
                        let tip = if self.option_path.trim().is_empty() {
                            "留空表示不使用外部 YAML（支持直接将 .yml/.yaml 文件拖入窗口）"
                                .to_string()
                        } else {
                            format!("当前 YAML 路径：{}", self.option_path)
                        };
                        ui.add(
                            egui::TextEdit::singleline(&mut self.option_path)
                                .font(FontId::proportional(15.0))
                                .margin(Margin::symmetric(10, 7))
                                .desired_width((row_width - 162.0).max(96.0))
                                .hint_text(spaced_text("留空表示不使用", 15.0, palette.muted)),
                        )
                        .on_hover_text(tip);

                        if ui
                            .add(
                                egui::Button::new(spaced_text("选择…", 14.0, palette.text))
                                    .corner_radius(CornerRadius::same(7))
                                    .min_size(egui::vec2(72.0, 33.0)),
                            )
                            .clicked()
                        {
                            let dialog = rfd::FileDialog::new()
                                .set_title("选择 JMComic 配置文件")
                                .add_filter("YAML 配置", &["yml", "yaml"])
                                .set_directory(crate::settings::app_directory());
                            if let Some(file) = dialog.pick_file() {
                                self.option_path = file.display().to_string();
                                self.save_settings();
                            }
                        }
                        if ui
                            .add(
                                egui::Button::new(spaced_text("清除", 14.0, palette.text))
                                    .corner_radius(CornerRadius::same(7))
                                    .min_size(egui::vec2(64.0, 33.0)),
                            )
                            .clicked()
                        {
                            self.option_path.clear();
                            self.save_settings();
                        }
                    });

                    ui.add_space(11.0);
                    if ui
                        .checkbox(
                            &mut self.auto_check_update,
                            spaced_text("启动时自动静默检查更新", 14.0, palette.text),
                        )
                        .changed()
                    {
                        self.save_settings();
                    }
                });

                ui.add_space(8.0);
                widgets::toolbar_row(ui, 30.0, |ui| {
                    ui.label(spaced_text(
                        "设置保存在 AppData 本地目录",
                        13.0,
                        palette.muted,
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::subtle_button(ui, palette, "打开配置目录").clicked() {
                            self.open_settings_dir();
                        }
                    });
                });
            },
        );
        self.network_expanded = expanded;
        if toggled {
            self.save_settings();
        }
    }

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
        let live_speed_mbps = if self.busy {
            self.speed_meter.update(snapshot.bytes)
        } else {
            0.0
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
            ui.columns(4, |columns| {
                let is_photo_job = snapshot.albums_total == 0 && snapshot.photos_total > 0;
                let albums_val = if snapshot.albums_total > 0 {
                    format!("{} / {}", snapshot.albums_done, snapshot.albums_total)
                } else if is_photo_job {
                    "单章直下".to_string()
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

                widgets::metric_tile(
                    &mut columns[0],
                    palette,
                    "本子",
                    &albums_val,
                    if is_photo_job {
                        Some(palette.muted)
                    } else {
                        None
                    },
                );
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

            ui.add_space(12.0);

            widgets::toolbar_row(ui, 24.0, |ui| {
                let cache_note = if snapshot.cached_images > 0 {
                    format!(" · 缓存跳过 {}", snapshot.cached_images)
                } else {
                    String::new()
                };
                let metric_text = if self.busy {
                    format!(
                        "{:.0}% · {:.1} MB/s{} · {}",
                        fraction * 100.0,
                        live_speed_mbps,
                        cache_note,
                        format_duration(elapsed)
                    )
                } else if self.summary.is_some() {
                    format!(
                        "{:.0}%{} · 用时 {}",
                        fraction * 100.0,
                        cache_note,
                        format_duration(elapsed)
                    )
                } else {
                    "等待开始".to_string()
                };

                let reserve = if self.busy {
                    if snapshot.cached_images > 0 {
                        295.0
                    } else {
                        225.0
                    }
                } else if snapshot.cached_images > 0 {
                    225.0
                } else {
                    155.0
                };
                let bar_width = (ui.available_width() - reserve).max(140.0);
                widgets::progress_bar(
                    ui,
                    palette,
                    bar_width,
                    10.0,
                    fraction,
                    self.busy && fraction <= 0.0,
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(spaced_text(metric_text, 15.0, palette.muted));
                });
            });

            if !self.busy {
                if let Some(summary) = &self.summary {
                    if summary.has_failures() {
                        ui.add_space(11.0);
                        egui::Frame::default()
                            .fill(palette.danger_soft)
                            .corner_radius(CornerRadius::same(9))
                            .stroke(Stroke::new(1.0, palette.danger))
                            .inner_margin(Margin::symmetric(12, 9))
                            .show(ui, |ui| {
                                widgets::toolbar_row(ui, 30.0, |ui| {
                                    ui.label(spaced_text(
                                        format!(
                                            "本次有 {} 项失败，已完整保留已下图片便于断点补下。",
                                            summary.failures.len()
                                        ),
                                        14.0,
                                        palette.danger,
                                    ));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(spaced_text(
                                                        "回填失败项",
                                                        14.0,
                                                        palette.on_accent,
                                                    ))
                                                    .fill(palette.danger)
                                                    .stroke(Stroke::NONE)
                                                    .corner_radius(CornerRadius::same(7))
                                                    .min_size(egui::vec2(0.0, 29.0)),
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

    fn header_update_button(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        if self.update_applying {
            let (downloaded, total, stage) = self.update_progress.snapshot();
            let label = if total > 0 && downloaded < total {
                let pct = ((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 99.0);
                format!("更新中 {:.0}%", pct)
            } else {
                "更新中…".to_string()
            };
            let resp = widgets::header_pill(
                ui,
                spaced_text(label, 13.0, palette.accent),
                palette.accent_soft,
                Stroke::new(1.0, palette.accent),
                Some(palette.accent),
                true,
            )
            .on_hover_text(format!("{stage}（点击查看进度或取消）"));
            if resp.clicked() {
                if let Some(info) = self.available_update.clone() {
                    self.update_dialog = UpdateDialog::Available(Box::new(info));
                }
            }
            return;
        }

        if let Some(info) = self.available_update.clone() {
            let resp = widgets::header_pill(
                ui,
                spaced_text(format!("可更新 v{}", info.version), 13.0, palette.success),
                palette.success_soft,
                Stroke::new(1.1, palette.success),
                Some(palette.success),
                true,
            )
            .on_hover_text(format!(
                "发现新版本 v{}，点击查看更新说明并一键后台升级",
                info.version
            ));
            if resp.clicked() {
                self.update_dialog = UpdateDialog::Available(Box::new(info));
            }
            return;
        }

        if self.update_checking {
            widgets::header_pill(
                ui,
                spaced_text("检查中…", 13.0, palette.muted),
                palette.panel_soft,
                Stroke::new(1.0, palette.border),
                None,
                false,
            );
            return;
        }

        let recently_latest = self
            .up_to_date_at
            .map(|t| t.elapsed() < UP_TO_DATE_BADGE_DURATION)
            .unwrap_or(false);
        if recently_latest {
            widgets::header_pill(
                ui,
                spaced_text("已是最新", 13.0, palette.success),
                palette.success_soft,
                Stroke::new(
                    1.0,
                    theme::blend(palette.success_soft, palette.success, 0.35),
                ),
                Some(palette.success),
                false,
            );
            return;
        }

        let resp = widgets::header_pill(
            ui,
            spaced_text("检查更新", 13.0, palette.muted),
            palette.panel_soft,
            Stroke::new(1.0, palette.border),
            None,
            true,
        )
        .on_hover_text("检查 GitHub 最新正式版本");
        if resp.clicked() {
            self.trigger_update_check(ctx, true);
        }
    }

    fn update_modal(&mut self, ctx: &egui::Context) {
        if matches!(self.update_dialog, UpdateDialog::None) {
            return;
        }

        let palette = self.palette;
        let screen = ctx.screen_rect();
        let mut close_dialog =
            !self.update_applying && ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut cancel_update = false;
        let mut skip_version: Option<String> = None;

        egui::Area::new(egui::Id::new("update_modal_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::ZERO,
                    egui::Color32::from_rgba_unmultiplied(15, 18, 24, 110),
                );
                if resp.clicked() && !self.update_applying {
                    close_dialog = true;
                }
            });

        let mut start_release: Option<ReleaseInfo> = None;
        let mut open_url: Option<String> = None;
        let live_update_speed = if self.update_applying {
            let (downloaded, _, _) = self.update_progress.snapshot();
            self.update_speed_meter.update(downloaded)
        } else {
            0.0
        };

        egui::Window::new("update_modal_window")
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(510.0, 0.0))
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
                    widgets::toolbar_row(ui, 30.0, |ui| {
                        ui.label(title_text(
                            format!("发现新版本 v{}", release.version),
                            18.0,
                            palette.text,
                        ));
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

                    // 安装包大小与发布日期副信息栏
                    let mut meta_parts = Vec::new();
                    if release.asset_size > 0 {
                        meta_parts.push(format!(
                            "安装包 {:.1} MB",
                            release.asset_size as f64 / (1024.0 * 1024.0)
                        ));
                    }
                    if let Some(date) = &release.published_date {
                        meta_parts.push(format!("发布于 {date}"));
                    }
                    meta_parts.push("SHA-256 完整性校验".to_string());
                    ui.add_space(4.0);
                    ui.label(spaced_text(meta_parts.join(" · "), 13.0, palette.muted));

                    ui.add_space(12.0);

                    if self.update_applying {
                        let (downloaded, total, stage) = self.update_progress.snapshot();
                        let fraction = if total > 0 {
                            (downloaded as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };

                        ui.label(spaced_text(stage, 15.0, palette.text));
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
                        let speed_part = if live_update_speed > 0.01 {
                            format!(" · {:.2} MB/s", live_update_speed)
                        } else {
                            String::new()
                        };
                        let detail = if total > 0 {
                            format!(
                                "{:.2} MB / {:.2} MB（{:.0}%）{} · 校验通过后将自动重启",
                                downloaded as f64 / (1024.0 * 1024.0),
                                total as f64 / (1024.0 * 1024.0),
                                fraction * 100.0,
                                speed_part
                            )
                        } else {
                            format!("正在接收数据{speed_part} · 完成后将自动校验 SHA-256 并重启")
                        };
                        ui.label(spaced_text(detail, 13.0, palette.muted));

                        ui.add_space(16.0);
                        widgets::toolbar_row(ui, 36.0, |ui| {
                            if ui
                                .add(
                                    egui::Button::new(spaced_text(
                                        "取消更新",
                                        14.0,
                                        palette.danger,
                                    ))
                                    .fill(palette.danger_soft)
                                    .stroke(Stroke::new(1.0, palette.danger))
                                    .corner_radius(CornerRadius::same(8))
                                    .min_size(egui::vec2(96.0, 36.0)),
                                )
                                .clicked()
                            {
                                cancel_update = true;
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(spaced_text(
                                                "转入后台",
                                                14.0,
                                                palette.text,
                                            ))
                                            .corner_radius(CornerRadius::same(8))
                                            .min_size(egui::vec2(98.0, 36.0)),
                                        )
                                        .clicked()
                                    {
                                        close_dialog = true;
                                    }
                                },
                            );
                        });
                    } else {
                        egui::Frame::default()
                            .fill(palette.accent_soft)
                            .corner_radius(CornerRadius::same(9))
                            .inner_margin(Margin::symmetric(12, 9))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(spaced_text(
                                    "将在后台下载并校验 SHA-256 签名，替换完成后自动无黑框重启应用。",
                                    14.0,
                                    palette.accent,
                                ));
                            });

                        ui.add_space(12.0);
                        ui.label(spaced_text("更新内容", 14.0, palette.muted));
                        ui.add_space(5.0);

                        egui::Frame::default()
                            .fill(palette.log_bg)
                            .corner_radius(CornerRadius::same(9))
                            .stroke(Stroke::new(1.0, palette.border))
                            .inner_margin(Margin::symmetric(13, 11))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                egui::ScrollArea::vertical()
                                    .max_height(190.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        let notes = if release.body.is_empty() {
                                            "此版本未填写详细更新说明，可前往 Release 页面查看完整改动。"
                                        } else {
                                            release.body.as_str()
                                        };
                                        render_release_notes_markdown(ui, &palette, notes);
                                    });
                            });

                        if self.busy {
                            ui.add_space(10.0);
                            ui.label(spaced_text(
                                "当前有下载任务正在运行，请等待完成或停止后再执行更新。",
                                13.0,
                                palette.warning,
                            ));
                        }

                        ui.add_space(16.0);
                        widgets::toolbar_row(ui, 36.0, |ui| {
                            if widgets::subtle_button(ui, &palette, "跳过此版本")
                                .on_hover_text("下次启动不再自动提示该版本（手动点击“检查更新”仍可查看）")
                                .clicked()
                            {
                                skip_version = Some(release.version.clone());
                                close_dialog = true;
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let can_apply = !self.busy && release.asset_url.is_some();
                                    let apply_btn = ui.add_enabled(
                                        can_apply,
                                        egui::Button::new(spaced_text(
                                            "后台更新并重启",
                                            14.0,
                                            palette.on_accent,
                                        ))
                                        .fill(if can_apply {
                                            palette.accent
                                        } else {
                                            palette.border
                                        })
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(8))
                                        .min_size(egui::vec2(138.0, 36.0)),
                                    );
                                    if apply_btn.clicked() {
                                        start_release = Some((**release).clone());
                                    }

                                    if ui
                                        .add(
                                            egui::Button::new(spaced_text(
                                                "打开 Release 页",
                                                14.0,
                                                palette.text,
                                            ))
                                            .corner_radius(CornerRadius::same(8))
                                            .min_size(egui::vec2(124.0, 36.0)),
                                        )
                                        .clicked()
                                    {
                                        open_url = Some(release.html_url.clone());
                                    }

                                    if ui
                                        .add(
                                            egui::Button::new(spaced_text(
                                                "稍后再说",
                                                14.0,
                                                palette.text,
                                            ))
                                            .corner_radius(CornerRadius::same(8))
                                            .min_size(egui::vec2(86.0, 36.0)),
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
                    ui.label(title_text(err.title(), 18.0, palette.text));
                    ui.add_space(10.0);
                    ui.add(egui::Label::new(spaced_text(&err.message, 15.0, palette.muted)).wrap());
                    ui.add_space(18.0);
                    widgets::toolbar_row(ui, 36.0, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(spaced_text(
                                        "前往 Release 页",
                                        14.0,
                                        palette.on_accent,
                                    ))
                                    .fill(palette.accent)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(8))
                                    .min_size(egui::vec2(142.0, 36.0)),
                                )
                                .clicked()
                            {
                                open_url = Some(err.release_url.clone());
                                close_dialog = true;
                            }

                            if ui
                                .add(
                                    egui::Button::new(spaced_text("关闭", 14.0, palette.text))
                                        .corner_radius(CornerRadius::same(8))
                                        .min_size(egui::vec2(84.0, 36.0)),
                                )
                                .clicked()
                            {
                                close_dialog = true;
                            }
                        });
                    });
                }
            });

        if cancel_update {
            self.update_stop.stop();
        }
        if let Some(ver) = skip_version {
            self.skipped_version = ver;
            self.available_update = None;
            self.save_settings();
        }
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

/// 轻量级 Release Notes Markdown 排版器：美化标题（`##`）、列表（`- / *`）与强调文字（`**bold**` / `` `code` ``）。
fn render_release_notes_markdown(ui: &mut egui::Ui, palette: &Palette, markdown: &str) {
    ui.spacing_mut().item_spacing.y = 5.0;
    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            ui.add_space(3.0);
            continue;
        }
        if let Some(heading) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            ui.add_space(3.0);
            ui.label(title_text(heading.trim(), 15.0, palette.text));
            continue;
        }
        let cleaned = if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            format!("•  {}", strip_inline_markdown(item.trim()))
        } else {
            strip_inline_markdown(trimmed)
        };
        ui.add(egui::Label::new(spaced_text(cleaned, 14.0, palette.log_text)).wrap());
    }
}

fn strip_inline_markdown(line: &str) -> String {
    line.replace("**", "").replace('`', "")
}

fn extract_valid_ids_lenient(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for token in raw.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '，' | '；')) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if let Ok(ids) = naming::parse_ids(token) {
            for id in ids {
                if seen.insert(id.clone()) {
                    out.push(id);
                }
            }
        }
    }
    out
}

#[cfg(windows)]
fn read_clipboard_text() -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(h_wnd_new_owner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> isize;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(h_mem: isize) -> *const u16;
        fn GlobalUnlock(h_mem: isize) -> i32;
    }

    unsafe {
        if OpenClipboard(0) == 0 {
            return None;
        }
        let result = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle == 0 {
                return None;
            }
            let ptr = GlobalLock(handle);
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(handle);
            Some(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(not(windows))]
fn read_clipboard_text() -> Option<String> {
    None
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
                && (summary.pdfs > 0 || summary.albums > 0 || summary.photos > 0)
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

fn sidebar_width(ctx: &egui::Context) -> f32 {
    let available = ctx.screen_rect().width();
    (available * 0.43).clamp(420.0, 515.0)
}

fn initial_dir(output: &str) -> PathBuf {
    let path = PathBuf::from(output.trim());
    if path.is_dir() {
        path
    } else {
        default_download_directory()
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

    #[test]
    fn lenient_extractor_strips_chatter_and_deduplicates() {
        let messy =
            "推荐几个： JM1455254 ，还有 https://18comic.vip/album/99999 以及重复的 1455254 很好看";
        assert_eq!(
            extract_valid_ids_lenient(messy),
            vec!["1455254".to_string(), "99999".to_string()]
        );
    }

    #[test]
    fn photo_mode_completion_reaches_full_progress() {
        let summary = Summary {
            photos: 2,
            pdfs: 2,
            ..Default::default()
        };
        let frac = progress_fraction(ProgressSnapshot::default(), false, Some(&summary));
        assert_eq!(frac, 1.0);
    }
}
