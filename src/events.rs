//! 事件、结构化日志与进度：核心层与 GUI / CLI 的统一接口。

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;

/// 结构化日志级别（彻底避免根据漫画标题关键字误判错误/警告）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Success,
    Warn,
    Error,
}

/// 一条带级别与时间戳的日志事件。
#[derive(Debug, Clone)]
pub struct LogEvent {
    pub level: LogLevel,
    pub timestamp: String,
    pub message: String,
}

impl LogEvent {
    pub fn new(level: LogLevel, message: impl Into<String>) -> Self {
        Self {
            level,
            timestamp: now_clock(),
            message: message.into(),
        }
    }

    /// 格式化为单行文本（供 CLI / 日志文件 / 剪贴板复制使用）。
    pub fn formatted(&self) -> String {
        format!("[{}] {}", self.timestamp, self.message)
    }
}

/// 日志输出函数。GUI 收集结构化事件，CLI 直接格式化打印。
pub type LogSink = Arc<dyn Fn(LogEvent) + Send + Sync>;

/// 写入指定级别的日志。
pub fn log_with_level(sink: &LogSink, level: LogLevel, message: impl Into<String>) {
    sink(LogEvent::new(level, message));
}

/// 写入普通信息日志（`LogLevel::Info`）。
pub fn log(sink: &LogSink, message: impl AsRef<str>) {
    log_with_level(sink, LogLevel::Info, message.as_ref());
}

/// 写入成功日志（`LogLevel::Success`）。
pub fn log_ok(sink: &LogSink, message: impl AsRef<str>) {
    log_with_level(sink, LogLevel::Success, message.as_ref());
}

/// 写入警告日志（`LogLevel::Warn`）。
pub fn log_warn(sink: &LogSink, message: impl AsRef<str>) {
    log_with_level(sink, LogLevel::Warn, message.as_ref());
}

/// 写入错误日志（`LogLevel::Error`）。
pub fn log_err(sink: &LogSink, message: impl AsRef<str>) {
    log_with_level(sink, LogLevel::Error, message.as_ref());
}

pub fn now_clock() -> String {
    let now = chrono::Local::now();
    now.format("%H:%M:%S").to_string()
}

#[derive(Debug, Default)]
struct StopInner {
    stopped: AtomicBool,
    notify: Notify,
}

/// 协作式停止标记：支持同步轮询与异步零延迟中断等待（`cancelled().await`）。
#[derive(Clone, Default, Debug)]
pub struct StopFlag(Arc<StopInner>);

impl StopFlag {
    pub fn new() -> Self {
        Self(Arc::new(StopInner::default()))
    }

    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    pub fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::SeqCst)
    }

    /// 异步等待停止信号；若已经停止则立即返回（先注册 waiter 再检查原子位，无丢失唤醒竞态）。
    pub async fn cancelled(&self) {
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_stopped() {
            return;
        }
        notified.await;
    }
}

/// 进度快照。
#[derive(Debug, Clone, Copy, Default)]
pub struct ProgressSnapshot {
    pub albums_done: usize,
    pub albums_total: usize,
    pub photos_done: usize,
    pub photos_total: usize,
    pub images_done: usize,
    pub images_total: usize,
    pub cached_images: usize,
    pub pdfs_done: usize,
    /// 真实通过网络下载落盘的图片字节数（不含本地缓存跳过项），用于准确计算实时网速。
    pub bytes: u64,
}

/// 进度计数器（无锁原子操作，可被多个任务并发更新）。
#[derive(Debug, Default)]
pub struct Progress {
    albums_done: AtomicUsize,
    albums_total: AtomicUsize,
    photos_done: AtomicUsize,
    photos_total: AtomicUsize,
    images_done: AtomicUsize,
    images_total: AtomicUsize,
    cached_images: AtomicUsize,
    pdfs_done: AtomicUsize,
    bytes: AtomicU64,
}

impl Progress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set_albums_total(&self, value: usize) {
        self.albums_total.store(value, Ordering::Relaxed);
    }

    pub fn add_album_done(&self) {
        self.albums_done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_photos_total(&self, value: usize) {
        self.photos_total.store(value, Ordering::Relaxed);
    }

    pub fn add_photos_total(&self, value: usize) {
        self.photos_total.fetch_add(value, Ordering::Relaxed);
    }

    pub fn add_photo_done(&self) {
        self.photos_done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_images_total(&self, value: usize) {
        self.images_total.fetch_add(value, Ordering::Relaxed);
    }

    pub fn add_image_done(&self) {
        self.images_done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_cached_image(&self) {
        self.cached_images.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_pdf_done(&self) {
        self.pdfs_done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_bytes(&self, value: u64) {
        self.bytes.fetch_add(value, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> ProgressSnapshot {
        ProgressSnapshot {
            albums_done: self.albums_done.load(Ordering::Relaxed),
            albums_total: self.albums_total.load(Ordering::Relaxed),
            photos_done: self.photos_done.load(Ordering::Relaxed),
            photos_total: self.photos_total.load(Ordering::Relaxed),
            images_done: self.images_done.load(Ordering::Relaxed),
            images_total: self.images_total.load(Ordering::Relaxed),
            cached_images: self.cached_images.load(Ordering::Relaxed),
            pdfs_done: self.pdfs_done.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }
}

/// 一条失败记录。
#[derive(Debug, Clone)]
pub struct Failure {
    /// 失败对象（车号 / 章节 / 图片）。
    pub scope: String,
    pub error: String,
}

/// 任务总结。
#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub albums: usize,
    pub photos: usize,
    pub images: usize,
    pub pdfs: usize,
    pub failures: Vec<Failure>,
    pub stopped: bool,
}

impl Summary {
    pub fn has_failures(&self) -> bool {
        !self.failures.is_empty()
    }
}
