//! 下载编排：本子 → 章节 → 图片 → 流式 PDF → 安全清理。
//!
//! 并发与可靠性设计：
//! - 本子级 / 章节级 / 图片级三级独立信号量，章节直下模式不受本子并发误截流；
//! - 全链路接入 `StopFlag::cancelled()`：用户点击“停止”后立即唤醒排队信号量与进行中请求，且取消项绝不误记为失败；
//! - 独立返回章节完成状态枚举，彻底消除多章并发下的全局失败数竞态漏计；
//! - 临时图片目录按 `[JM{id}]` 车号隔离，PDF 落盘前校验归属 tag 并自动消歧同名不同车号冲突；
//! - CPU / 磁盘密集的解密、编码与逐页流式 PDF 运行在 `spawn_blocking`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::api::JmClient;
use crate::config::{self, ClientKind, ImageFormat, Kind};
use crate::error::{brief, JmError, Result};
use crate::events::{
    log, log_err, log_ok, log_warn, Failure, LogSink, Progress, StopFlag, Summary,
};
use crate::imageio;
use crate::naming;
use crate::pdf;
use crate::types::{Album, Episode, Photo};

/// 一次下载任务的完整参数。
#[derive(Debug, Clone)]
pub struct JobSpec {
    pub kind: Kind,
    pub ids: Vec<String>,
    pub output_dir: PathBuf,
    pub client: ClientKind,
    pub image_format: ImageFormat,
    pub image_concurrency: usize,
    pub photo_concurrency: usize,
    pub album_concurrency: usize,
    pub proxy: String,
    pub retry: u32,
    pub decode_images: bool,
    pub download_cache: bool,
    /// 自定义接口域名（为空时自动探测/使用内置列表）
    pub domains: Option<Vec<String>>,
    /// 自定义图片 CDN 域名（为空时使用内置列表）
    pub image_domains: Option<Vec<String>>,
}

impl Default for JobSpec {
    fn default() -> Self {
        Self {
            kind: Kind::Album,
            ids: Vec::new(),
            output_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            client: ClientKind::Api,
            image_format: ImageFormat::Original,
            image_concurrency: config::DEFAULT_IMAGE_THREADS,
            photo_concurrency: config::DEFAULT_PHOTO_THREADS,
            album_concurrency: config::DEFAULT_ALBUM_THREADS,
            proxy: config::PROXY_SYSTEM.to_string(),
            retry: config::DEFAULT_RETRY_TIMES,
            decode_images: true,
            download_cache: true,
            domains: None,
            image_domains: None,
        }
    }
}

/// 同时进行的 PDF 生成数（流式写入，2 个足够跑满磁盘带宽并保持极低内存占用）。
const PDF_CONCURRENCY: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskOutcome {
    Completed,
    Failed,
    Stopped,
}

#[derive(Default)]
struct Stats {
    albums: usize,
    photos: usize,
    images: usize,
    pdfs: usize,
    failures: Vec<Failure>,
}

struct Shared {
    spec: JobSpec,
    client: Arc<JmClient>,
    sink: LogSink,
    stop: StopFlag,
    progress: Arc<Progress>,
    output_root: PathBuf,
    pdf_dir: PathBuf,
    photo_sem: Arc<Semaphore>,
    image_sem: Arc<Semaphore>,
    pdf_sem: Arc<Semaphore>,
    stats: Mutex<Stats>,
    /// 当前批次已占用的 PDF 文件名（小写文件名 → 归属标识），防止同名不同车号并发互相覆盖。
    claimed_pdfs: Mutex<HashMap<String, String>>,
}

impl Shared {
    fn is_stopped(&self) -> bool {
        self.stop.is_stopped()
    }

    fn fail(&self, scope: impl Into<String>, error: impl Into<String>) {
        let scope = scope.into();
        let error = error.into();
        log_err(&self.sink, format!("[失败] {scope}：{error}"));
        if let Ok(mut stats) = self.stats.lock() {
            stats.failures.push(Failure { scope, error });
        }
    }

    fn bump<F>(&self, update: F)
    where
        F: FnOnce(&mut Stats),
    {
        if let Ok(mut stats) = self.stats.lock() {
            update(&mut stats);
        }
    }

    /// 解析最终 PDF 落盘路径与归属标签：无冲突时保持简洁的 `本子名.pdf`，遇到同名不同车号时自动消歧为 `本子名 [JMxxx].pdf`。
    fn resolve_pdf_target(&self, album: &Album, photo: &Photo) -> (PathBuf, String) {
        let owner_tag = format!("album:{}:photo:{}", album.id, photo.id);
        let default_name = naming::pdf_filename_for_photo(album, photo);
        let default_key = default_name.to_lowercase();
        let default_path = self.pdf_dir.join(&default_name);

        let mut guard = self
            .claimed_pdfs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let claimed_by_other = guard
            .get(&default_key)
            .map(|existing| existing != &owner_tag)
            .unwrap_or(false);

        let disk_owned_by_other = if !claimed_by_other && default_path.is_file() {
            pdf::read_pdf_owner_tag(&default_path)
                .map(|existing| existing != owner_tag)
                .unwrap_or(false)
        } else {
            false
        };

        let chosen_name = if claimed_by_other || disk_owned_by_other {
            let disambiguated = naming::pdf_disambiguated_filename(album, photo);
            guard.insert(disambiguated.to_lowercase(), owner_tag.clone());
            disambiguated
        } else {
            guard.insert(default_key, owner_tag.clone());
            default_name
        };

        (self.pdf_dir.join(chosen_name), owner_tag)
    }
}

/// 运行下载任务，失败项写入 `Summary.failures`，不会静默丢失。
pub async fn run(spec: JobSpec, sink: LogSink, stop: StopFlag, progress: Arc<Progress>) -> Summary {
    let error_sink = sink.clone();
    let stop_for_err = stop.clone();
    match run_inner(spec, sink, stop, progress).await {
        Ok(summary) => summary,
        Err(JmError::Cancelled) => {
            log_warn(&error_sink, "任务已被用户停止。");
            Summary {
                stopped: true,
                ..Default::default()
            }
        }
        Err(err) => {
            if stop_for_err.is_stopped() {
                log_warn(&error_sink, "任务已被用户停止。");
                Summary {
                    stopped: true,
                    ..Default::default()
                }
            } else {
                log_err(&error_sink, format!("任务异常结束：{}", brief(&err)));
                Summary {
                    failures: vec![Failure {
                        scope: "任务".to_string(),
                        error: brief(&err),
                    }],
                    ..Default::default()
                }
            }
        }
    }
}

async fn run_inner(
    spec: JobSpec,
    sink: LogSink,
    stop: StopFlag,
    progress: Arc<Progress>,
) -> Result<Summary> {
    let output_root = spec.output_dir.clone();
    std::fs::create_dir_all(&output_root).map_err(|e| {
        JmError::Io(std::io::Error::new(
            e.kind(),
            format!("无法创建保存目录 {}: {e}", output_root.display()),
        ))
    })?;
    let pdf_dir = output_root.join("PDF");
    std::fs::create_dir_all(&pdf_dir).map_err(|e| {
        JmError::Io(std::io::Error::new(
            e.kind(),
            format!("无法创建 PDF 目录 {}: {e}", pdf_dir.display()),
        ))
    })?;

    log(
        &sink,
        format!(
            "启动 JMComic 下载核心（Rust {}，客户端 {}）",
            config::APP_VERSION,
            spec.client.key()
        ),
    );
    log(&sink, format!("下载类型：{}", spec.kind.label()));
    log(&sink, format!("任务 ID：{}", spec.ids.join(", ")));
    log(&sink, format!("保存位置：{}", output_root.display()));
    log(&sink, format!("PDF 目录：{}", pdf_dir.display()));
    log(
        &sink,
        format!(
            "并发配置：本子 {} / 章节 {} / 图片 {}",
            spec.album_concurrency, spec.photo_concurrency, spec.image_concurrency
        ),
    );

    // 按下载模式分别初始化对应维度的总数，修复「章节模式」下概览计数错位
    match spec.kind {
        Kind::Album => progress.set_albums_total(spec.ids.len()),
        Kind::Photo => progress.set_photos_total(spec.ids.len()),
    }

    let client = JmClient::new(
        spec.client,
        &spec.proxy,
        spec.retry,
        sink.clone(),
        stop.clone(),
        spec.domains.clone(),
        spec.image_domains.clone(),
    )
    .await?;

    let shared = Arc::new(Shared {
        photo_sem: Arc::new(Semaphore::new(spec.photo_concurrency.max(1))),
        image_sem: Arc::new(Semaphore::new(spec.image_concurrency.max(1))),
        pdf_sem: Arc::new(Semaphore::new(PDF_CONCURRENCY)),
        spec,
        client,
        sink: sink.clone(),
        stop: stop.clone(),
        progress,
        output_root,
        pdf_dir,
        stats: Mutex::new(Stats::default()),
        claimed_pdfs: Mutex::new(HashMap::new()),
    });

    let album_sem = Arc::new(Semaphore::new(shared.spec.album_concurrency.max(1)));
    let kind = shared.spec.kind;

    let mut tasks = JoinSet::new();
    for id in shared.spec.ids.clone() {
        let shared = shared.clone();
        let album_sem = album_sem.clone();
        tasks.spawn(async move {
            if shared.is_stopped() {
                return;
            }
            match kind {
                Kind::Album => {
                    let permit = tokio::select! {
                        biased;
                        _ = shared.stop.cancelled() => return,
                        p = album_sem.acquire_owned() => p.ok(),
                    };
                    if !shared.is_stopped() {
                        process_album(shared.clone(), id).await;
                    }
                    drop(permit);
                }
                Kind::Photo => {
                    // 章节直下模式直接由 photo_sem 控制章节并发，不受 album_sem 截流
                    let _ = process_photo(shared.clone(), id, None, 0).await;
                }
            }
        });
    }
    while tasks.join_next().await.is_some() {}

    let (summary, failures) = {
        let stats = shared.stats.lock().unwrap_or_else(|e| e.into_inner());
        (
            Summary {
                albums: stats.albums,
                photos: stats.photos,
                images: stats.images,
                pdfs: stats.pdfs,
                failures: stats.failures.clone(),
                stopped: shared.is_stopped(),
            },
            stats.failures.len(),
        )
    };

    if summary.stopped {
        log_warn(&sink, "任务已被用户停止。");
    }
    if failures > 0 {
        log_err(
            &sink,
            format!(
                "任务结束，共提交 {} 项，生成 {} 个 PDF，失败 {} 项。",
                shared.spec.ids.len(),
                summary.pdfs,
                failures
            ),
        );
    } else if !summary.stopped {
        log_ok(
            &sink,
            format!(
                "全部完成，共处理 {} 项，生成 {} 个 PDF。",
                shared.spec.ids.len(),
                summary.pdfs
            ),
        );
    }

    Ok(summary)
}

async fn process_album(shared: Arc<Shared>, id: String) {
    if shared.is_stopped() {
        return;
    }
    log(&shared.sink, format!("开始处理本子：{id}"));

    let album = match shared.client.album(&id).await {
        Ok(album) => album,
        Err(JmError::Cancelled) => return,
        Err(err) => {
            if !shared.is_stopped() {
                shared.fail(format!("本子 {id}"), brief(&err));
                shared.progress.add_album_done();
            }
            return;
        }
    };

    log(
        &shared.sink,
        format!(
            "本子获取成功：{} [{}]，作者：{}，章节数：{}",
            album.name,
            album.id,
            album.author(),
            album.episodes.len()
        ),
    );
    shared.progress.add_photos_total(album.episodes.len());

    let mut tasks = JoinSet::new();
    for episode in album.episodes.clone() {
        let shared = shared.clone();
        let album = album.clone();
        tasks.spawn(async move {
            process_photo(
                shared,
                episode.photo_id,
                Some(album),
                episode.index as usize,
            )
            .await
        });
    }

    let mut all_completed = true;
    let mut any_stopped = false;
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(TaskOutcome::Completed) => {}
            Ok(TaskOutcome::Failed) => all_completed = false,
            Ok(TaskOutcome::Stopped) => {
                all_completed = false;
                any_stopped = true;
            }
            Err(_) => all_completed = false,
        }
    }

    if any_stopped || shared.is_stopped() {
        return;
    }

    shared.progress.add_album_done();
    if all_completed {
        shared.bump(|stats| stats.albums += 1);
        log_ok(
            &shared.sink,
            format!("本子处理完成：{} [{}]", album.name, album.id),
        );
    } else {
        log_warn(
            &shared.sink,
            format!(
                "本子部分章节失败，已保留相关图片：{} [{}]",
                album.name, album.id
            ),
        );
    }
}

/// 章节任务入口：统一负责并发许可、精确完成态返回与进度统计。
async fn process_photo(
    shared: Arc<Shared>,
    photo_id: String,
    album_hint: Option<Album>,
    index_hint: usize,
) -> TaskOutcome {
    if shared.is_stopped() {
        return TaskOutcome::Stopped;
    }
    let permit = tokio::select! {
        biased;
        _ = shared.stop.cancelled() => return TaskOutcome::Stopped,
        p = shared.photo_sem.clone().acquire_owned() => p.ok(),
    };
    if shared.is_stopped() {
        return TaskOutcome::Stopped;
    }

    let outcome = download_photo_inner(shared.clone(), photo_id, album_hint, index_hint).await;
    drop(permit);

    match outcome {
        TaskOutcome::Completed => {
            shared.bump(|stats| stats.photos += 1);
            shared.progress.add_photo_done();
        }
        TaskOutcome::Failed => {
            shared.progress.add_photo_done();
        }
        TaskOutcome::Stopped => {}
    }

    outcome
}

async fn download_photo_inner(
    shared: Arc<Shared>,
    photo_id: String,
    album_hint: Option<Album>,
    index_hint: usize,
) -> TaskOutcome {
    let mut photo = match shared.client.photo_detail(&photo_id, album_hint).await {
        Ok(photo) => photo,
        Err(JmError::Cancelled) => return TaskOutcome::Stopped,
        Err(err) => {
            if shared.is_stopped() {
                return TaskOutcome::Stopped;
            }
            shared.fail(format!("章节 {photo_id}"), brief(&err));
            return TaskOutcome::Failed;
        }
    };
    if index_hint > 0 {
        let hinted = index_hint as u32;
        photo.index = if photo.is_single_album() && hinted == 2 {
            1
        } else {
            hinted
        };
    }

    if photo.images.is_empty() {
        shared.fail(
            format!("章节 {photo_id}"),
            "章节没有可下载的图片（可能已下架或需要登录）",
        );
        return TaskOutcome::Failed;
    }

    let album = photo
        .album
        .clone()
        .unwrap_or_else(|| fallback_album(&photo));

    // 中间图片目录附带 `[JM{id}]` 隔离，防止同名不同车号本子并发读写或误删彼此文件
    let image_dir = shared
        .output_root
        .join(naming::isolated_album_dir_name(&album))
        .join(photo.index.max(1).to_string());

    log(
        &shared.sink,
        format!(
            "开始下载章节 {}（{} 张，序号 {}）：{}",
            photo.id,
            photo.images.len(),
            photo.index,
            photo.name
        ),
    );

    let photo = Arc::new(photo);
    let image_dir = Arc::new(image_dir);
    let total = photo.images.len();
    shared.progress.add_images_total(total);

    let mut tasks = JoinSet::new();
    for index in 0..total {
        let shared = shared.clone();
        let photo = photo.clone();
        let image_dir = image_dir.clone();
        tasks.spawn(async move {
            if shared.is_stopped() {
                return (index, Err(JmError::Cancelled));
            }
            let permit = tokio::select! {
                biased;
                _ = shared.stop.cancelled() => return (index, Err(JmError::Cancelled)),
                p = shared.image_sem.clone().acquire_owned() => p.ok(),
            };
            let result = download_one_image(&shared, &photo, index, &image_dir).await;
            drop(permit);
            (index, result)
        });
    }

    let mut paths: Vec<Option<PathBuf>> = vec![None; total];
    let mut failed = 0usize;
    let mut cancelled = 0usize;

    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((index, Ok(path))) => paths[index] = Some(path),
            Ok((_index, Err(JmError::Cancelled))) => {
                cancelled += 1;
            }
            Ok((index, Err(err))) => {
                if shared.is_stopped() {
                    cancelled += 1;
                } else {
                    failed += 1;
                    shared.fail(format!("章节 {} 第{}张", photo.id, index + 1), brief(&err));
                }
            }
            Err(join_error) => {
                if join_error.is_cancelled() || shared.is_stopped() {
                    cancelled += 1;
                } else {
                    failed += 1;
                    shared.fail(
                        format!("章节 {}", photo.id),
                        format!("图片任务异常：{join_error}"),
                    );
                }
            }
        }
    }

    if failed > 0 {
        log_warn(
            &shared.sink,
            format!(
                "章节 {} 有 {} 张图片失败，跳过 PDF 并保留已下载图片，便于排查或重试。",
                photo.id, failed
            ),
        );
        TaskOutcome::Failed
    } else if cancelled > 0 || shared.is_stopped() {
        log_warn(
            &shared.sink,
            format!("章节 {} 已停止，跳过 PDF 生成并保留已下载图片。", photo.id),
        );
        TaskOutcome::Stopped
    } else {
        build_pdf_and_cleanup(&shared, &photo, &album, &paths).await
    }
}

async fn download_one_image(
    shared: &Arc<Shared>,
    photo: &Arc<Photo>,
    index: usize,
    image_dir: &Path,
) -> Result<PathBuf> {
    if shared.is_stopped() {
        return Err(JmError::Cancelled);
    }

    let source_suffix = photo.image_suffix(index).to_string();
    let gif = photo.is_gif(index);
    let target_suffix = if gif {
        source_suffix.clone()
    } else {
        shared
            .spec
            .image_format
            .suffix()
            .map(str::to_string)
            .unwrap_or_else(|| source_suffix.clone())
    };
    let stem = photo.image_stem(index).to_string();
    let file_name = format!("{}{}", naming::fix_windir_name(&stem), target_suffix);
    let target = image_dir.join(file_name);

    // 断点续传：校验文件头合法且非空后跳过；不计入网络流量字节，防止虚增实时下载网速
    if shared.spec.download_cache && imageio::is_valid_cached_image(&target) {
        shared.progress.add_image_done();
        shared.progress.add_cached_image();
        shared.bump(|stats| stats.images += 1);
        log(
            &shared.sink,
            format!("图片已缓存，跳过：{}", target.display()),
        );
        return Ok(target);
    }

    let bytes = shared.client.fetch_image(photo, index).await?;
    if shared.is_stopped() {
        return Err(JmError::Cancelled);
    }

    let scramble_id = photo.scramble_id.clone();
    let aid = photo.id.clone();
    let decode = shared.spec.decode_images && !gif;
    let source_for_task = source_suffix.clone();
    let target_suffix_for_task = target_suffix.clone();
    let target_for_task = target.clone();
    let stem_for_task = stem.clone();

    let saved = tokio::task::spawn_blocking(move || {
        imageio::save_image(
            &bytes,
            &source_for_task,
            &target_suffix_for_task,
            &target_for_task,
            &scramble_id,
            &aid,
            &stem_for_task,
            decode,
        )
    })
    .await
    .map_err(|e| JmError::Msg(format!("图片处理任务异常：{e}")))??;

    shared.progress.add_image_done();
    shared.progress.add_bytes(saved.bytes);
    shared.bump(|stats| stats.images += 1);
    log(
        &shared.sink,
        format!(
            "图片完成 {}/{}：{} ({}x{}, {:.0} KB{})",
            index + 1,
            photo.images.len(),
            saved
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            saved.width,
            saved.height,
            saved.bytes as f64 / 1024.0,
            if saved.descrambled {
                "，已解密"
            } else {
                ""
            }
        ),
    );

    Ok(saved.path)
}

async fn build_pdf_and_cleanup(
    shared: &Arc<Shared>,
    photo: &Arc<Photo>,
    album: &Album,
    paths: &[Option<PathBuf>],
) -> TaskOutcome {
    let files: Vec<PathBuf> = paths.iter().flatten().cloned().collect();
    if files.is_empty() {
        shared.fail(
            format!("章节 {}", photo.id),
            "没有可用于生成 PDF 的图片".to_string(),
        );
        return TaskOutcome::Failed;
    }

    let pdf_permit = tokio::select! {
        biased;
        _ = shared.stop.cancelled() => return TaskOutcome::Stopped,
        p = shared.pdf_sem.clone().acquire_owned() => p.ok(),
    };
    if shared.is_stopped() {
        return TaskOutcome::Stopped;
    }

    let (pdf_path, owner_tag) = shared.resolve_pdf_target(album, photo);
    let pdf_name = pdf_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| naming::pdf_filename_for_photo(album, photo));
    let title = pdf_path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| pdf_name.clone());

    let pdf_path_for_task = pdf_path.clone();
    let files_for_task = files.clone();
    let task = tokio::task::spawn_blocking(move || -> Result<usize> {
        pdf::write_verified_pdf_from_files(
            &files_for_task,
            &pdf_path_for_task,
            &title,
            Some(&owner_tag),
        )
    })
    .await;
    drop(pdf_permit);

    match task {
        Ok(Ok(page_count)) => {
            let removed = remove_downloaded_images(&files, &shared.output_root, &shared.pdf_dir)
                .unwrap_or_else(|err| {
                    log_warn(&shared.sink, format!("清理中间图片失败：{}", brief(&err)));
                    0
                });
            shared.progress.add_pdf_done();
            shared.bump(|stats| stats.pdfs += 1);
            log_ok(
                &shared.sink,
                format!(
                    "PDF 生成完成：{}（{} 页，已清理 {} 张中间图片）",
                    pdf_path.display(),
                    page_count,
                    removed
                ),
            );
            TaskOutcome::Completed
        }
        Ok(Err(err)) => {
            shared.fail(format!("PDF {pdf_name}"), brief(&err));
            TaskOutcome::Failed
        }
        Err(join_error) => {
            shared.fail(
                format!("PDF {pdf_name}"),
                format!("PDF 任务异常：{join_error}"),
            );
            TaskOutcome::Failed
        }
    }
}

/// 校验通过后删除图片与残留 `.part` 临时文件，并清理空目录；绝不删除下载根目录与 PDF 目录中的文件。
fn remove_downloaded_images(
    paths: &[PathBuf],
    output_root: &Path,
    pdf_dir: &Path,
) -> Result<usize> {
    let root = output_root
        .canonicalize()
        .unwrap_or_else(|_| output_root.to_path_buf());
    let pdf_root = pdf_dir
        .canonicalize()
        .unwrap_or_else(|_| pdf_dir.to_path_buf());

    let mut deleted = 0usize;
    let mut parents: Vec<PathBuf> = Vec::new();

    for path in paths {
        let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());

        if !resolved.starts_with(&root) {
            return Err(JmError::Msg(format!(
                "拒绝删除下载目录外的图片：{}",
                resolved.display()
            )));
        }
        if resolved.starts_with(&pdf_root) {
            return Err(JmError::Msg(format!(
                "拒绝删除 PDF 目录内的文件：{}",
                resolved.display()
            )));
        }

        if let Some(parent) = resolved.parent() {
            parents.push(parent.to_path_buf());
        }

        match std::fs::remove_file(&resolved) {
            Ok(()) => deleted += 1,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(JmError::Io(std::io::Error::new(
                    err.kind(),
                    format!("删除图片失败 {}: {err}", resolved.display()),
                )))
            }
        }
    }

    parents.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    parents.dedup();
    for parent in parents {
        // 顺带清除章节目录内上次崩溃可能遗留的隐藏 `.part` 临时文件，保证空目录可被干净回收
        if parent != root && parent.starts_with(&root) && !parent.starts_with(&pdf_root) {
            if let Ok(entries) = std::fs::read_dir(&parent) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if name_str.starts_with('.') && name_str.ends_with(".part") {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }

        let mut current = parent;
        while current != root && current.starts_with(&root) {
            if std::fs::remove_dir(&current).is_err() {
                break;
            }
            match current.parent() {
                Some(parent) => current = parent.to_path_buf(),
                None => break,
            }
        }
    }

    Ok(deleted)
}

fn fallback_album(photo: &Photo) -> Album {
    Album {
        id: photo.album_id.clone(),
        name: if photo.name.is_empty() {
            format!("JM{}", photo.album_id)
        } else {
            photo.name.clone()
        },
        authors: Vec::new(),
        tags: Vec::new(),
        description: String::new(),
        page_count: 0,
        scramble_id: photo.scramble_id.clone(),
        episodes: vec![Episode {
            photo_id: photo.id.clone(),
            index: photo.index,
            name: photo.name.clone(),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_refuses_paths_outside_root() {
        let dir = std::env::temp_dir().join(format!("jm_cleanup_{}", std::process::id()));
        let root = dir.join("下载");
        let pdf_dir = root.join("PDF");
        std::fs::create_dir_all(&pdf_dir).unwrap();

        let outside = dir.join("outside.png");
        std::fs::write(&outside, b"x").unwrap();

        let err =
            remove_downloaded_images(std::slice::from_ref(&outside), &root, &pdf_dir).unwrap_err();
        assert!(err.to_string().contains("拒绝删除"));

        let inside_pdf = pdf_dir.join("a.pdf");
        std::fs::write(&inside_pdf, b"x").unwrap();
        let err = remove_downloaded_images(&[inside_pdf], &root, &pdf_dir).unwrap_err();
        assert!(err.to_string().contains("拒绝删除"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_deletes_images_part_files_and_empty_dirs() {
        let dir = std::env::temp_dir().join(format!("jm_cleanup_ok_{}", std::process::id()));
        let root = dir.join("下载");
        let pdf_dir = root.join("PDF");
        let image_dir = root.join("本子 [JM1]").join("1");
        std::fs::create_dir_all(&image_dir).unwrap();
        std::fs::create_dir_all(&pdf_dir).unwrap();

        let image = image_dir.join("00001.jpg");
        let stale_part = image_dir.join(".00002.jpg.99.0.part");
        std::fs::write(&image, b"data").unwrap();
        std::fs::write(&stale_part, b"half").unwrap();

        let deleted =
            remove_downloaded_images(std::slice::from_ref(&image), &root, &pdf_dir).unwrap();
        assert_eq!(deleted, 1);
        assert!(!image.exists());
        assert!(!stale_part.exists());
        assert!(root.exists());
        assert!(!root.join("本子 [JM1]").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
